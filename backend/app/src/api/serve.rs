use crate::api::model::{CloseConnectionSignal, ConnectionManager};
use axum::{body::Body, extract::Request, response::Response};
use futures::FutureExt;
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use log::{debug, error, trace};
use shared::model::DisconnectReason;
use socket2::{SockRef, TcpKeepalive};
use std::{convert::Infallible, fmt::Debug, net::SocketAddr, pin::pin, sync::Arc, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tower::{Service, ServiceExt};

#[derive(Debug)]
struct IncomingStream {
    remote_addr: SocketAddr,
}

impl IncomingStream {
    /// Returns the remote address that this stream is bound to.
    pub fn remote_addr(&self) -> &SocketAddr { &self.remote_addr }
}

impl axum::extract::connect_info::Connected<IncomingStream> for SocketAddr {
    fn connect_info(target: IncomingStream) -> SocketAddr { *target.remote_addr() }
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    router: axum::Router<()>,
    cancel_token: Option<CancellationToken>,
    connection_manager: &Arc<ConnectionManager>,
) {
    let (signal_tx, _signal_rx) = watch::channel(());
    let mut make_service = router.into_make_service_with_connect_info::<SocketAddr>();

    match cancel_token {
        Some(token) => loop {
            tokio::select! {
                () = token.cancelled() => {
                    break;
                }
                accept_result = listener.accept() => {
                    let Ok((socket, remote_addr)) = accept_result else { continue };
                    handle_connection(&mut make_service, &signal_tx, socket, remote_addr, Arc::clone(connection_manager)).await;
                }
            }
        },
        None => loop {
            let Ok((socket, remote_addr)) = listener.accept().await else { continue };
            handle_connection(&mut make_service, &signal_tx, socket, remote_addr, Arc::clone(connection_manager)).await;
        },
    }
}

async fn handle_connection<M, S>(
    make_service: &mut M,
    signal_tx: &watch::Sender<()>,
    socket: tokio::net::TcpStream,
    remote_addr: SocketAddr,
    connection_manager: Arc<ConnectionManager>,
) where
    M: Service<IncomingStream, Error = Infallible, Response = S> + Send + 'static,
    for<'a> <M as Service<IncomingStream>>::Future: Send,
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send,
{
    let Ok(tcp_stream_std) = socket.into_std() else {
        return;
    };
    //tcp_stream_std.set_nonblocking(true).ok(); // this is not necessary

    // Configure keep alive with socket2
    let sock_ref = SockRef::from(&tcp_stream_std);

    let keep_alive_first_probe = 10;
    let keep_alive_interval = 5;

    let mut keepalive = TcpKeepalive::new();
    keepalive = keepalive
        .with_time(Duration::from_secs(keep_alive_first_probe)) // Time until the first keepalive probe (idle time)
        .with_interval(Duration::from_secs(keep_alive_interval)); // Interval between keep alives
    #[cfg(not(target_os = "windows"))]
    {
        let keep_alive_retries = 3;
        keepalive = keepalive.with_retries(keep_alive_retries); // Number of failed probes before the connection is closed
    }

    if let Err(e) = sock_ref.set_tcp_keepalive(&keepalive) {
        error!("Failed to set keepalive for {remote_addr}: {e}");
    }

    // TCP_USER_TIMEOUT: max time (ms) that transmitted data may remain
    // unacknowledged before the kernel forcibly closes the connection.
    //
    // TCP keepalive only fires on *idle* connections and therefore does NOT
    // help for active live-streams where the server sends data continuously.
    // When a client changes IP (e.g. WiFi -> 4G) the old TCP connection dies
    // without a FIN; without this option the kernel retransmits with
    // exponential back-off for 2–15 minutes before giving up, holding the
    // user connection slot occupied the entire time.
    //
    // With TCP_USER_TIMEOUT = 30 s the kernel closes the dead connection
    // after at most 30 s of unacknowledged data, freeing the slot promptly.
    #[cfg(target_os = "linux")]
    if let Err(e) = sock_ref.set_tcp_user_timeout(Some(Duration::from_secs(30))) {
        error!("Failed to set TCP_USER_TIMEOUT for {remote_addr}: {e}");
    }

    let Ok(socket) = tokio::net::TcpStream::from_std(tcp_stream_std) else {
        return;
    };

    let io = TokioIo::new(socket);
    trace!("connection {remote_addr:?} accepted");

    make_service.ready().await.unwrap_or_else(|err| match err {});

    let tower_service = make_service
        .call(IncomingStream {
            // io: &io,
            remote_addr,
        })
        .await
        .unwrap_or_else(|err| match err {})
        .map_request(|req: Request<Incoming>| req.map(Body::new));

    let hyper_service = TowerToHyperService::new(tower_service);
    let signal_tx = signal_tx.clone();
    let addr = remote_addr;

    tokio::spawn(async move {
        #[allow(unused_mut)]
        let mut builder = Builder::new(TokioExecutor::new());
        // Pin<Box<T>> is Unpin, so conn is moveable and can be awaited without extra Pin<> wrappers.
        let mut conn = Box::pin(builder.serve_connection_with_upgrades(io, hyper_service));
        let mut signal_closed = pin!(signal_tx.closed().fuse());

        let connection_manager_clone = Arc::clone(&connection_manager);
        let mut addr_close_rx = connection_manager_clone.get_close_connection_channel();
        let mut close_rx = connection_manager_clone.register_close_socket(addr);

        trace!("Connection opened: {addr}");
        connection_manager.add_connection(&addr).await;

        // Every branch drops `conn` before it releases the connection. A request that was still running
        // may be queued for a lock the release needs, and nothing polls it any more to pass that lock on.
        loop {
            tokio::select! {
                result = conn.as_mut() => {
                    if let Err(err) = result {
                        trace!("failed to serve connection: {err:#}");
                    }
                    drop(conn);
                    connection_manager_clone.release_connection(&addr).await;
                    break;
                }
                () = &mut signal_closed => {
                    conn.as_mut().graceful_shutdown();
                    drop(conn);
                    connection_manager_clone.release_connection(&addr).await;
                    debug!("Connection gracefully closed: {remote_addr}");
                    break;
                }
                Ok(reason) = &mut close_rx => {
                    debug!("Forced client close {addr} reason={reason:?}");
                    conn.as_mut().graceful_shutdown();
                    drop(conn);
                    if matches!(reason, DisconnectReason::ClientKicked) {
                        connection_manager_clone.release_provider_deferred(&addr).await;
                    } else {
                        connection_manager_clone.release_connection_with_reason(&addr, reason).await;
                    }
                    break;
                }
                Ok(signal) = addr_close_rx.recv() => {
                    match signal {
                        CloseConnectionSignal::WithReason(msg, reason) if msg == addr => {
                            debug!("Forced client close {msg} reason={reason:?}");
                            conn.as_mut().graceful_shutdown();
                            drop(conn);
                            if matches!(reason, DisconnectReason::ClientKicked) {
                                connection_manager_clone.release_provider_deferred(&addr).await;
                            } else {
                                connection_manager_clone.release_connection_with_reason(&addr, reason).await;
                            }
                            break;
                        }
                        CloseConnectionSignal::WithReason(..) => {
                            trace!("Ignored CloseConnectionSignal for a different connection");
                        }
                    }
                }
            }
        }
        connection_manager_clone.unregister_close_socket(&addr);
    });
}

#[cfg(test)]
mod tests {
    use super::serve;
    use crate::{
        api::model::{
            create_active_client_stream, create_test_app_state, ActiveClientStreamParams, AppState, ConnectionKind,
            StreamDetails, StreamError,
        },
        auth::Fingerprint,
        model::{Config, ConfigInput, GracePeriodOptions, ProxyUserCredentials, SourcesConfig},
    };
    use axum::{
        body::Body,
        extract::{ConnectInfo, State},
        http::HeaderMap,
        response::Response,
        routing::get,
        Router,
    };
    use bytes::Bytes;
    use futures::Stream;
    use log::debug;
    use shared::{
        model::{
            InputFetchMethod, InputType, PlaylistItemType, StreamChannel, UserConnectionPermission, XtreamCluster,
        },
        utils::Internable,
    };
    use socket2::SockRef;
    use std::{
        collections::HashMap,
        net::SocketAddr,
        pin::Pin,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::{Context, Poll},
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };
    use tokio_util::sync::CancellationToken;

    fn configure_test_provider(app_state: &Arc<AppState>) {
        let input = Arc::new(ConfigInput {
            id: 1,
            name: "provider_1".intern(),
            input_type: InputType::Xtream,
            headers: HashMap::default(),
            url: "http://provider-1.example".to_string(),
            username: Some("user1".to_string()),
            password: Some("pass1".to_string()),
            enabled: true,
            priority: 0,
            max_connections: 5,
            method: InputFetchMethod::default(),
            aliases: None,
            ..ConfigInput::default()
        });
        let sources = SourcesConfig { inputs: vec![input], ..SourcesConfig::default() };
        app_state.app_config.sources.store(Arc::new(sources));
        app_state.active_provider.update_config(&app_state.app_config);
    }

    #[derive(Clone)]
    struct DisconnectTestState {
        app_state: Arc<AppState>,
        upstream_dropped: Arc<AtomicBool>,
    }

    struct PendingDropProbeStream {
        dropped: Arc<AtomicBool>,
    }

    impl Stream for PendingDropProbeStream {
        type Item = Result<Bytes, StreamError>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> { Poll::Pending }
    }

    impl Drop for PendingDropProbeStream {
        fn drop(&mut self) { self.dropped.store(true, Ordering::Release); }
    }

    async fn pending_direct_series_response(
        State(state): State<DisconnectTestState>,
        ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    ) -> Response {
        let mut user = ProxyUserCredentials::default();
        user.username = "socket-series-user".to_string();
        user.max_connections = 1;
        let fingerprint = Fingerprint::new(format!("socket-{addr}"), addr.ip().to_string(), addr);
        let stream_channel = StreamChannel {
            target_id: 1,
            virtual_id: 1,
            group_virtual_id: None,
            provider_id: 1,
            input_name: "input".intern(),
            item_type: PlaylistItemType::Series,
            cluster: XtreamCluster::Series,
            group: "Series".intern(),
            title: "Episode".intern(),
            url: "http://provider.example/series/1.mkv".intern(),
            shared: false,
            shared_joined_existing: None,
            shared_stream_id: None,
            technical: None,
            epg_channel_id: None,
            epg_reference_ts: None,
            upstream_user_agent: None,
        };
        let upstream = PendingDropProbeStream { dropped: Arc::clone(&state.upstream_dropped) };
        let handle = state.app_state.active_provider.acquire_connection_with_grace_for_session(
            &"provider_1".intern(),
            &addr,
            false,
            0,
            ConnectionKind::Normal,
            Some("socket-series-user"),
        );
        let mut stream_details = StreamDetails::from_stream(Box::pin(upstream), GracePeriodOptions::default());
        if let Some(handle) = handle {
            stream_details.provider_handle = Some(tuliprox_session::ManagedProviderHandle::new(
                Arc::clone(&state.app_state.active_provider),
                handle,
            ));
        }
        let stream = create_active_client_stream(ActiveClientStreamParams {
            stream_details,
            app_state: &state.app_state,
            user: &user,
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: ConnectionKind::Normal,
            fingerprint: &fingerprint,
            stream_channel,
            socket_bound: false,
            session_token: None,
            req_headers: &HeaderMap::new(),
            meter_uid: 0,
            meter_stream: false,
            group_failover: None,
        })
        .await
        .expect("test stream admission should succeed")
        .stream;
        Response::new(Body::from_stream(stream))
    }

    #[derive(Clone, Copy)]
    enum ClientDisconnect {
        Fin,
        Reset,
    }

    async fn assert_socket_disconnect_cleans_direct_series(disconnect: ClientDisconnect) {
        let app_state = create_test_app_state(Config::default());
        configure_test_provider(&app_state);
        let upstream_dropped = Arc::new(AtomicBool::new(false));
        let router =
            Router::new().route("/series", get(pending_direct_series_response)).with_state(DisconnectTestState {
                app_state: Arc::clone(&app_state),
                upstream_dropped: Arc::clone(&upstream_dropped),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("test listener");
        let server_addr = listener.local_addr().expect("listener address");
        let server_cancel = CancellationToken::new();
        let server_cancel_task = server_cancel.clone();
        let connection_manager = Arc::clone(&app_state.connection_manager);
        let server = tokio::spawn(async move {
            serve(listener, router, Some(server_cancel_task), &connection_manager).await;
        });

        let mut client = tokio::net::TcpStream::connect(server_addr).await.expect("test client connection");
        client
            .write_all(b"GET /series HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
            .await
            .expect("test request");
        let mut response_head = [0_u8; 1024];
        let read = tokio::time::timeout(Duration::from_secs(1), client.read(&mut response_head))
            .await
            .expect("response head timeout")
            .expect("response head read");
        assert!(read > 0, "streaming response should begin before client disconnects");
        assert_eq!(app_state.active_users.active_users_and_connections().await, (1, 1));
        assert_eq!(app_state.active_users.active_streams().await.len(), 1);
        assert_eq!(app_state.active_provider.get_provider_connections_count(), 1);

        match disconnect {
            ClientDisconnect::Fin => {
                client.shutdown().await.expect("client FIN");
                drop(client);
            }
            ClientDisconnect::Reset => {
                let client = client.into_std().expect("convert test client to std socket");
                SockRef::from(&client).set_linger(Some(Duration::ZERO)).expect("configure reset-on-close");
                drop(client);
            }
        }

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if app_state.active_users.active_users_and_connections().await == (0, 0)
                    && app_state.active_users.active_streams().await.is_empty()
                    && upstream_dropped.load(Ordering::Acquire)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("socket disconnect should release registry state and drop the upstream");
        assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);

        server_cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server shutdown timeout")
            .expect("server task");
    }

    #[derive(Clone)]
    struct GatedRequestState {
        app_state: Arc<AppState>,
        entered: Arc<Notify>,
        gate: Arc<Notify>,
        waiting: Arc<Notify>,
        dropped: Arc<Notify>,
    }

    struct NotifyOnDrop(Arc<Notify>);

    impl Drop for NotifyOnDrop {
        fn drop(&mut self) { self.0.notify_one(); }
    }

    async fn count_connections_after_gate(
        State(GatedRequestState { app_state, entered, gate, waiting, dropped }): State<GatedRequestState>,
    ) -> String {
        let _dropped = NotifyOnDrop(dropped);
        entered.notify_one();
        gate.notified().await;
        let mut lookup = std::pin::pin!(app_state.active_users.user_connections("viewer"));
        assert!(futures::poll!(lookup.as_mut()).is_pending(), "the test holds the connection table");
        waiting.notify_one();
        lookup.await.to_string()
    }

    /// The aborted request waits for the connection table and must not keep its turn while the
    /// closed connection is released.
    async fn assert_aborted_request_frees_the_connection_table(stop_server: bool) {
        let app_state = create_test_app_state(Config::default());
        let state = GatedRequestState {
            app_state: Arc::clone(&app_state),
            entered: Arc::new(Notify::new()),
            gate: Arc::new(Notify::new()),
            waiting: Arc::new(Notify::new()),
            dropped: Arc::new(Notify::new()),
        };
        let router = Router::new().route("/count", get(count_connections_after_gate)).with_state(state.clone());
        let GatedRequestState { entered, gate, waiting, dropped, .. } = state;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("test listener");
        let server_addr = listener.local_addr().expect("listener address");
        let server_cancel = CancellationToken::new();
        let server_cancel_task = server_cancel.clone();
        let connection_manager = Arc::clone(&app_state.connection_manager);
        let server = tokio::spawn(async move {
            serve(listener, router, Some(server_cancel_task), &connection_manager).await;
        });

        let mut client = tokio::net::TcpStream::connect(server_addr).await.expect("test client connection");
        client.write_all(b"GET /count HTTP/1.1\r\nHost: localhost\r\n\r\n").await.expect("test request");
        tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.expect("request reaches the handler");

        let table = app_state.active_users.lock_shared_stream_provider_projection(0).await;
        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(5), waiting.notified()).await.expect("handler waits for the table");
        let client = if stop_server {
            server_cancel.cancel();
            Some(client)
        } else {
            drop(client);
            None
        };
        tokio::time::timeout(Duration::from_secs(5), dropped.notified())
            .await
            .expect("the aborted request is dropped while the table is still locked");
        drop(table);

        tokio::time::timeout(Duration::from_secs(5), app_state.active_users.add_connection(&server_addr))
            .await
            .expect("the connection table must stay usable after an aborted request");
        drop(client);
        server_cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), server).await.expect("server shutdown timeout").expect("server");
    }

    #[tokio::test]
    async fn client_disconnect_does_not_lock_the_connection_table() {
        assert_aborted_request_frees_the_connection_table(false).await;
    }

    #[tokio::test]
    async fn server_stop_does_not_lock_the_connection_table() {
        assert_aborted_request_frees_the_connection_table(true).await;
    }

    #[tokio::test]
    async fn client_fin_cleans_direct_series_response() {
        assert_socket_disconnect_cleans_direct_series(ClientDisconnect::Fin).await;
    }

    #[tokio::test]
    async fn client_reset_cleans_direct_series_response() {
        assert_socket_disconnect_cleans_direct_series(ClientDisconnect::Reset).await;
    }

    #[tokio::test]
    async fn client_kicked_releases_user_immediately_and_provider_on_transport_close() {
        let app_state = create_test_app_state(Config::default());
        configure_test_provider(&app_state);
        let upstream_dropped = Arc::new(AtomicBool::new(false));
        let router =
            Router::new().route("/series", get(pending_direct_series_response)).with_state(DisconnectTestState {
                app_state: Arc::clone(&app_state),
                upstream_dropped: Arc::clone(&upstream_dropped),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("test listener");
        let server_addr = listener.local_addr().expect("listener address");
        let server_cancel = CancellationToken::new();
        let server_cancel_task = server_cancel.clone();
        let connection_manager = Arc::clone(&app_state.connection_manager);
        let server = tokio::spawn(async move {
            serve(listener, router, Some(server_cancel_task), &connection_manager).await;
        });

        let mut client = tokio::net::TcpStream::connect(server_addr).await.expect("test client connection");
        let client_addr = client.local_addr().expect("client local addr");
        client
            .write_all(b"GET /series HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
            .await
            .expect("test request");
        let mut response_head = [0_u8; 1024];
        let read = tokio::time::timeout(Duration::from_secs(1), client.read(&mut response_head))
            .await
            .expect("response head timeout")
            .expect("response head read");
        assert!(read > 0, "streaming response should begin before client disconnects");
        assert_eq!(app_state.active_users.active_users_and_connections().await, (1, 1));
        assert_eq!(app_state.active_users.active_streams().await.len(), 1);
        assert_eq!(app_state.active_provider.get_provider_connections_count(), 1);

        // Verify that kicking an unrelated address returns false and does not affect the active connection
        let unrelated_addr = SocketAddr::from(([127, 0, 0, 1], 54321));
        let kicked_unrelated =
            app_state.connection_manager.kick_connection(&unrelated_addr, shared::model::VirtualId::new(1), 0).await;
        assert!(!kicked_unrelated, "kick on unrelated address must return false even when active connections exist");
        assert_eq!(
            app_state.active_provider.get_provider_connections_count(),
            1,
            "active client must remain connected"
        );

        // Kick the active client connection
        let kicked =
            app_state.connection_manager.kick_connection(&client_addr, shared::model::VirtualId::new(1), 0).await;
        assert!(kicked, "kick_connection should return true when transport receiver is active");

        // User/session capacity is freed synchronously upon kick
        assert_eq!(
            app_state.active_users.active_users_and_connections().await,
            (0, 0),
            "user connections must be freed immediately upon kick"
        );
        assert!(
            app_state.active_users.active_streams().await.is_empty(),
            "active stream registry must be cleared immediately upon kick"
        );

        // The client DOES NOT disconnect or close the socket itself.
        // It stays connected and attempts to read more data.
        // Because the server drops the connection upon kick, the client receives EOF (0 bytes) or an error.
        let mut body_chunk = [0_u8; 1024];
        let read_result = tokio::time::timeout(Duration::from_secs(1), client.read(&mut body_chunk))
            .await
            .expect("read timeout after kick");
        match read_result {
            Ok(bytes_read) => assert_eq!(bytes_read, 0, "kicked client must receive EOF from closed connection"),
            Err(e) => {
                debug!("Client read error after kick (expected): {e}");
            }
        }

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if app_state.active_provider.get_provider_connections_count() == 0
                    && upstream_dropped.load(Ordering::Acquire)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("provider connection and upstream must be released after kick even if client stayed connected");

        server_cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server shutdown timeout")
            .expect("server task");
    }
}
