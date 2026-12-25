//! What the server asks a source for on behalf of a player.

use crate::{
    api::model::{ConnectionManager, PlayerSessions},
    auth::Fingerprint,
};
use axum::{
    body::Body,
    http::{header, HeaderMap},
};
use futures::StreamExt;
use shared::model::DisconnectReason;
use std::{
    net::{Ipv6Addr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::time::{sleep, timeout};
use tokio_util::sync::{CancellationToken, DropGuard};

/// How long a stream that was told to end may take to let go of its source.
const CLOSE_PATIENCE: Duration = Duration::from_secs(2);

/// Headers of the page a source may see. The sign-in token and cookies belong to this server.
pub(super) fn source_headers(headers: &HeaderMap) -> HeaderMap {
    [header::USER_AGENT, header::RANGE, header::IF_RANGE]
        .into_iter()
        .filter_map(|name| headers.get(&name).cloned().map(|value| (name, value)))
        .collect()
}

/// Address of a connection that has no socket. They come from the discard prefix of RFC 6666, which no client has.
fn own_address() -> SocketAddr {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    SocketAddr::from((Ipv6Addr::from((0x0100_u128 << 112) | u128::from(number)), 1))
}

/// The connection of a stream that this server reads itself.
///
/// A stream ends with the connection it was asked for over. The page only asks for the start and may hang up right
/// after the answer, as every reverse proxy without keep-alive does, while the stream has to go on.
pub(super) struct OwnConnection {
    addr: SocketAddr,
    closed: CancellationToken,
    _open: DropGuard,
}

impl OwnConnection {
    pub async fn open(manager: &Arc<ConnectionManager>, sessions: &Arc<PlayerSessions>, session_id: &str) -> Self {
        let addr = own_address();
        let (open, closed) = (CancellationToken::new(), CancellationToken::new());
        let mut close_rx = manager.register_close_socket(addr);
        let connection = Self { addr, closed: closed.clone(), _open: open.clone().drop_guard() };
        sessions.connection_opened(addr, session_id);
        let (task_manager, sessions) = (Arc::clone(manager), Arc::clone(sessions));
        tokio::spawn(async move {
            let manager = task_manager;
            tokio::select! {
                () = open.cancelled() => manager.release_connection(&addr).await,
                Ok(reason) = &mut close_rx => {
                    closed.cancel();
                    // The place at the provider is free when its stream is closed, not before.
                    let _ = timeout(CLOSE_PATIENCE, open.cancelled()).await;
                    if matches!(reason, DisconnectReason::ClientKicked) {
                        manager.release_provider_deferred(&addr).await;
                    } else {
                        manager.release_connection_with_reason(&addr, reason).await;
                    }
                }
            }
            // The provider counts the connection a little longer than the viewer.
            manager.wait_for_provider_release(&addr, CLOSE_PATIENCE).await;
            manager.unregister_close_socket(&addr);
            sessions.connection_closed(&addr);
        });
        manager.add_connection(&addr).await;
        connection
    }

    /// Waits until every connection of the session gave its place back, so that the next stream can have it.
    pub async fn wait_until_closed(sessions: &PlayerSessions, session_id: &str) {
        let closed = async {
            while sessions.is_connected(session_id) {
                sleep(Duration::from_millis(5)).await;
            }
        };
        // Both waits of the connection end first.
        let _ = timeout(CLOSE_PATIENCE * 3, closed).await;
    }

    /// Fires when somebody ends the stream, not when its body was read or dropped.
    pub fn ended(&self) -> CancellationToken { self.closed.clone() }

    /// The viewer, but on this connection.
    pub fn identify(&self, mut fingerprint: Fingerprint) -> Fingerprint {
        fingerprint.addr = self.addr;
        fingerprint
    }

    /// Keeps the connection open as long as `body` is read.
    pub fn carry(self, body: Body) -> Body {
        let closed = self.closed.clone().cancelled_owned();
        Body::from_stream(body.into_data_stream().take_until(closed).map(move |data| {
            let _open = &self;
            data
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::model::create_test_app_state, model::Config};
    use axum::http::HeaderValue;
    use futures::stream;
    use std::io;

    #[test]
    fn a_source_never_sees_the_sign_in() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (header::AUTHORIZATION, "Bearer secret"),
            (header::COOKIE, "session=secret"),
            (header::REFERER, "https://tv.example/player"),
            (header::CONTENT_TYPE, "application/json"),
            (header::USER_AGENT, "Browser"),
            (header::RANGE, "bytes=5-"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        let sent = source_headers(&headers);
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(
            (&sent[header::USER_AGENT], &sent[header::RANGE]),
            (&headers[header::USER_AGENT], &headers[header::RANGE])
        );
    }

    fn stage() -> (Arc<ConnectionManager>, Arc<PlayerSessions>) {
        let app = create_test_app_state(Config::default());
        (Arc::clone(&app.connection_manager), Arc::clone(&app.player_sessions))
    }

    async fn open(manager: &Arc<ConnectionManager>, sessions: &Arc<PlayerSessions>) -> OwnConnection {
        OwnConnection::open(manager, sessions, "session").await
    }

    fn endless() -> Body { Body::from_stream(stream::repeat_with(|| Ok::<_, io::Error>("data"))) }

    #[tokio::test]
    async fn the_page_hanging_up_does_not_end_the_stream() {
        let (manager, sessions) = stage();
        let page = Fingerprint::new("key".to_string(), "10.0.0.7".to_string(), "10.0.0.7:4711".parse().unwrap());
        let (first, second) = (open(&manager, &sessions).await, open(&manager, &sessions).await);
        let viewer = first.identify(page.clone());
        assert_ne!(viewer.addr, page.addr);
        assert_ne!(viewer.addr, second.identify(page.clone()).addr);
        assert_eq!((&viewer.key, &viewer.client_ip, viewer.trusted_ip), (&page.key, &page.client_ip, page.trusted_ip));

        let mut body = first.carry(endless()).into_data_stream();
        manager.close_connection_with_reason(&page.addr, DisconnectReason::ClientClosed);
        manager.release_connection(&page.addr).await;
        assert!(body.next().await.is_some_and(|data| data.is_ok()));
    }

    #[tokio::test]
    async fn an_administrator_can_end_the_stream() {
        let (manager, sessions) = stage();
        let connection = open(&manager, &sessions).await;
        let addr = connection.addr;
        let mut body = connection.carry(endless()).into_data_stream();
        assert!(body.next().await.is_some());
        assert!(manager.close_connection_with_reason(&addr, DisconnectReason::ClientKicked));
        let ended = async {
            while body.next().await.is_some() {
                tokio::task::yield_now().await;
            }
        };
        assert!(timeout(Duration::from_secs(5), ended).await.is_ok());
    }

    #[tokio::test]
    async fn the_place_is_free_only_after_the_stream_was_closed() {
        let (manager, sessions) = stage();
        let connection = open(&manager, &sessions).await;
        let addr = connection.addr;
        let body = connection.carry(endless());
        assert!(manager.close_connection_with_reason(&addr, DisconnectReason::ClientKicked));
        let mut closed = Box::pin(OwnConnection::wait_until_closed(&sessions, "session"));
        assert!(timeout(Duration::from_millis(50), &mut closed).await.is_err());
        drop(body);
        assert!(timeout(Duration::from_secs(1), closed).await.is_ok());
        assert!(!sessions.is_connected("session"));
    }

    #[tokio::test]
    async fn the_connection_ends_with_its_body() {
        let (manager, sessions) = stage();
        let connection = open(&manager, &sessions).await;
        let addr = connection.addr;
        drop(connection.carry(endless()));
        let closed = async {
            while manager.close_connection_with_reason(&addr, DisconnectReason::ClientClosed) {
                tokio::task::yield_now().await;
            }
        };
        assert!(timeout(Duration::from_secs(5), closed).await.is_ok());
    }
}
