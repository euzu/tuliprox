use super::websocket_api::{close_unauthorized, RECHECK_INTERVAL};
use crate::{
    api::{
        auth_middleware::{authenticate_with_account, effective_permissions, sign_in_still_valid},
        http_layers::websocket_origin_allowed,
        model::AppState,
    },
    utils::{get_log_history, subscribe_logs, LogTargetFilter},
};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use log::{trace, warn};
use serde::Deserialize;
use shared::{
    model::{Claims, LogLevel, LogWsMessage, Permission, WsCloseCode},
    utils::concat_path_leading_slash,
};
use std::{net::SocketAddr, sync::Arc};

#[derive(Debug, Deserialize, Default)]
pub struct LogWsQuery {
    pub token: Option<String>,
    pub min_level: Option<String>,
    /// Exact log target, or a prefix when it ends with `*` (`plugin::*`). Absent: every target.
    pub target: Option<String>,
}

/// Whether the live rights of this sign-in include the log stream. An administrator of the Web UI counts too, but only
/// while the live user list still has the name in the admin group.
fn log_access_allowed(app_state: &Arc<AppState>, claims: &Claims) -> bool {
    if effective_permissions(app_state, claims).contains(Permission::SystemRead) {
        return true;
    }
    if !claims.is_admin() {
        return false;
    }
    let config = app_state.app_config.config.load();
    config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).is_some_and(|auth| auth.is_admin(&claims.username))
}

/// The full check of a log token: the same authentication as an HTTP request, then the live rights. The claims go back
/// to the caller for the rechecks of the running socket. A refusal is the message for the client.
async fn check_token_auth(app_state: &Arc<AppState>, token: &str) -> Result<Claims, LogWsMessage> {
    let claims = authenticate_with_account(app_state, token).await.map_err(|_| LogWsMessage::Unauthorized)?;
    if log_access_allowed(app_state, &claims) {
        Ok(claims)
    } else {
        Err(LogWsMessage::Forbidden)
    }
}

/// Why a running log socket has to end: the sign-in no longer counts, or the live rights lost the stream.
async fn log_session_refusal(app_state: &Arc<AppState>, claims: &Claims) -> Option<LogWsMessage> {
    if !sign_in_still_valid(app_state, claims).await {
        Some(LogWsMessage::Unauthorized)
    } else if log_access_allowed(app_state, claims) {
        None
    } else {
        Some(LogWsMessage::Forbidden)
    }
}

async fn refuse_log_socket(socket: &mut WebSocket, refusal: &LogWsMessage) {
    let _ = socket.send(Message::Text(serde_json::to_string(refusal).unwrap_or_default().into())).await;
    close_unauthorized(socket).await;
}

async fn wait_for_socket_auth(socket: &mut WebSocket, app_state: &Arc<AppState>) -> Option<Claims> {
    let auth_timeout = tokio::time::sleep(tokio::time::Duration::from_secs(10));
    tokio::pin!(auth_timeout);

    loop {
        tokio::select! {
            () = &mut auth_timeout => {
                let _ = socket.send(Message::Close(Some(CloseFrame {
                    code: WsCloseCode::Protocol.code(),
                    reason: "Auth timeout".into(),
                }))).await;
                return None;
            }
            msg = socket.recv() => {
                let Some(Ok(msg)) = msg else {
                    return None;
                };
                match msg {
                    Message::Text(text) => {
                        if let Ok(LogWsMessage::Auth(token)) = serde_json::from_str::<LogWsMessage>(&text) {
                            match check_token_auth(app_state, &token).await {
                                Ok(claims) => {
                                    let auth_ok = serde_json::to_string(&LogWsMessage::Authorized).unwrap_or_default();
                                    let _ = socket.send(Message::Text(auth_ok.into())).await;
                                    return Some(claims);
                                }
                                Err(refusal) => {
                                    refuse_log_socket(socket, &refusal).await;
                                    return None;
                                }
                            }
                        }
                    }
                    Message::Ping(p) => {
                        let _ = socket.send(Message::Pong(p)).await;
                    }
                    Message::Close(_) => return None,
                    _ => {}
                }
            }
        }
    }
}

/// The claims of a `token` in the address, or of the first `Auth` message. `None` means the socket is refused or gone.
async fn sign_in_log_socket(socket: &mut WebSocket, app_state: &Arc<AppState>, token: Option<&str>) -> Option<Claims> {
    let Some(token) = token else {
        return wait_for_socket_auth(socket, app_state).await;
    };
    match check_token_auth(app_state, token).await {
        Ok(claims) => Some(claims),
        Err(refusal) => {
            refuse_log_socket(socket, &refusal).await;
            None
        }
    }
}

async fn handle_socket(mut socket: WebSocket, app_state: Arc<AppState>, auth_required: bool, query: LogWsQuery) {
    let mut stored_claims: Option<Claims> = None;
    let mut min_level: Option<LogLevel> = query.min_level.as_deref().and_then(|s| s.parse().ok());
    // The `Filter` socket message carries only `min_level`; the target stays what the connection asked for.
    let target_filter = query.target.as_deref().and_then(LogTargetFilter::parse);

    if auth_required {
        stored_claims = sign_in_log_socket(&mut socket, &app_state, query.token.as_deref()).await;
        if stored_claims.is_none() {
            return;
        }
    }

    // Send history
    let history = get_log_history();
    let filtered_history: Vec<_> = history
        .into_iter()
        .filter(|e| {
            min_level.is_none_or(|lvl| e.level.matches(lvl))
                && LogTargetFilter::accepts(target_filter.as_ref(), &e.target)
        })
        .collect();

    if let Ok(history_json) = serde_json::to_string(&LogWsMessage::History(filtered_history)) {
        if socket.send(Message::Text(history_json.into())).await.is_err() {
            return;
        }
    }

    let mut rx = subscribe_logs();
    let mut recheck_interval =
        tokio::time::interval_at(tokio::time::Instant::now() + RECHECK_INTERVAL, RECHECK_INTERVAL);

    loop {
        tokio::select! {
            _ = recheck_interval.tick() => {
                // Ends a socket whose sign-in or log right no longer counts, also when no log line arrives.
                if auth_required {
                    let Some(claims) = stored_claims.as_ref() else {
                        break;
                    };
                    if let Some(refusal) = log_session_refusal(&app_state, claims).await {
                        refuse_log_socket(&mut socket, &refusal).await;
                        break;
                    }
                }
            }
            broadcast_res = rx.recv() => {
                match broadcast_res {
                    Ok(entry) => {
                        if min_level.is_none_or(|lvl| entry.level.matches(lvl))
                            && LogTargetFilter::accepts(target_filter.as_ref(), &entry.target)
                        {
                            if let Ok(entry_json) = serde_json::to_string(&LogWsMessage::Entry(entry)) {
                                if socket.send(Message::Text(entry_json.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!("Log stream client lagged, dropped {skipped} messages");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        break;
                    }
                }
            }
            msg = socket.recv() => {
                let Some(msg) = msg else {
                    break;
                };
                match msg {
                    Ok(Message::Text(text)) => {
                        if let Ok(LogWsMessage::Filter { min_level: new_level }) = serde_json::from_str::<LogWsMessage>(&text) {
                            if auth_required {
                                let Some(claims) = stored_claims.as_ref() else {
                                    break;
                                };
                                if let Some(refusal) = log_session_refusal(&app_state, claims).await {
                                    refuse_log_socket(&mut socket, &refusal).await;
                                    break;
                                }
                            }
                            min_level = new_level;
                        }
                    }
                    Ok(Message::Ping(payload)) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        }
    }
}

fn upgrade_log_websocket(
    query: LogWsQuery,
    app_state: Arc<AppState>,
    ws: WebSocketUpgrade,
    auth_required: bool,
) -> axum::response::Response {
    trace!("Log Websocket connected ({})", if auth_required { "auth required" } else { "no auth" });
    ws.on_upgrade(move |socket| handle_socket(socket, app_state, auth_required, query)).into_response()
}

async fn log_websocket_handler(
    Query(query): Query<LogWsQuery>,
    State(app_state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if !websocket_origin_allowed(&app_state.app_config.config.load(), &headers, peer.ip()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade_log_websocket(query, app_state, ws, false)
}

// The login token guards this socket, so the Origin is not checked.
async fn log_websocket_handler_auth(
    Query(query): Query<LogWsQuery>,
    State(app_state): State<Arc<AppState>>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    upgrade_log_websocket(query, app_state, ws, true)
}

pub fn log_ws_api_register(web_auth_enabled: bool, web_ui_path: &str) -> axum::Router<Arc<AppState>> {
    let path = concat_path_leading_slash(web_ui_path, "ws/logs");
    if web_auth_enabled {
        axum::Router::new().route(&path, axum::routing::get(log_websocket_handler_auth))
    } else {
        axum::Router::new().route(&path, axum::routing::get(log_websocket_handler))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{create_jwt_admin, create_jwt_web_user};
    use shared::model::permission::PermissionSet;

    #[test]
    fn test_log_ws_query_parsing() {
        let query: LogWsQuery = serde_html_form::from_str("token=secret123&min_level=warn").unwrap();
        assert_eq!(query.token.as_deref(), Some("secret123"));
        assert_eq!(query.min_level.as_deref(), Some("warn"));
        assert_eq!(query.target, None);

        let query: LogWsQuery = serde_html_form::from_str("target=plugin%3A%3Ademo&min_level=info").unwrap();
        assert_eq!(query.target.as_deref(), Some("plugin::demo"));
        assert_eq!(query.token, None);
    }

    #[tokio::test]
    async fn test_check_token_auth_permissions() {
        let web_ui_dto = shared::model::WebUiConfigDto {
            enabled: true,
            auth: Some(shared::model::WebAuthConfigDto {
                enabled: true,
                issuer: "tuliprox".to_string(),
                secret: "01234567890123456789012345678901".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = crate::model::Config { web_ui: Some((&web_ui_dto).into()), ..Default::default() };
        let app_state = crate::api::model::create_test_app_state(config);
        let auth_config = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        assert!(auth_config.t_users.is_none());

        let admin_token = create_jwt_admin(&auth_config, "admin", 0).unwrap();
        assert!(check_token_auth(&app_state, &admin_token).await.is_ok());

        let mut perms = PermissionSet::new();
        perms.set(Permission::SystemRead);
        let user_token =
            create_jwt_web_user(&auth_config, "user", perms, 0, shared::model::UserId::from("web:user")).unwrap();
        assert!(check_token_auth(&app_state, &user_token).await.is_ok());

        // Missing system read
        let empty_perms = PermissionSet::new();
        let token_no_perm =
            create_jwt_web_user(&auth_config, "user2", empty_perms, 0, shared::model::UserId::from("web:user2"))
                .unwrap();
        assert!(matches!(check_token_auth(&app_state, &token_no_perm).await, Err(LogWsMessage::Forbidden)));

        // Invalid secret
        let mut wrong_secret_config = auth_config.clone();
        wrong_secret_config.secret = "wrongsecretwrongsecretwrongsecret".to_string();
        let wrong_secret_token = create_jwt_admin(&wrong_secret_config, "admin", 0).unwrap();
        assert!(matches!(check_token_auth(&app_state, &wrong_secret_token).await, Err(LogWsMessage::Unauthorized)));

        // Right secret, wrong issuer: the token must not verify.
        let mut wrong_issuer_config = auth_config;
        wrong_issuer_config.issuer = "somebody-else".to_string();
        let wrong_issuer_token = create_jwt_admin(&wrong_issuer_config, "admin", 0).unwrap();
        assert!(matches!(check_token_auth(&app_state, &wrong_issuer_token).await, Err(LogWsMessage::Unauthorized)));
    }

    fn log_socket_state() -> (Arc<AppState>, crate::model::WebAuthConfig) {
        let web_ui_dto = shared::model::WebUiConfigDto {
            enabled: true,
            user_ui_enabled: true,
            auth: Some(shared::model::WebAuthConfigDto {
                enabled: true,
                issuer: "tuliprox".to_string(),
                secret: "0123456789abcdef0123456789abcdef".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut web_ui = crate::model::WebUiConfig::from(&web_ui_dto);
        if let Some(auth) = web_ui.auth.as_mut() {
            auth.t_users = Some(vec![
                crate::model::WebUiUser {
                    username: "alice".to_string(),
                    password_hash: "alice-secret".to_string(),
                    groups: vec!["viewer".to_string()],
                },
                crate::model::WebUiUser {
                    username: "bob".to_string(),
                    password_hash: "bob-secret".to_string(),
                    groups: vec!["sys".to_string()],
                },
                crate::model::WebUiUser {
                    username: "carol".to_string(),
                    password_hash: "carol-secret".to_string(),
                    groups: vec!["sys".to_string()],
                },
            ]);
            auth.t_groups = Some(vec![
                crate::model::RbacGroup { name: "viewer".to_string(), permissions: Permission::ConfigRead.into() },
                crate::model::RbacGroup { name: "sys".to_string(), permissions: Permission::SystemRead.into() },
            ]);
        }
        let config = crate::model::Config { web_ui: Some(web_ui), ..Default::default() };
        let state = crate::api::model::create_test_app_state(config);
        let web_auth = state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        (state, web_auth)
    }

    async fn start_log_server(state: Arc<AppState>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let router = super::log_ws_api_register(true, "").with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn log_socket_refuses_revoked_old_password_deleted_and_rights_lost_tokens() {
        use futures::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::{
            connect_async,
            tungstenite::{client::IntoClientRequest, Message as TungMessage},
        };

        let (state, web_auth) = log_socket_state();
        let all = shared::model::PERM_ALL;
        let alice_token = crate::auth::create_jwt_web_user(
            &web_auth,
            "alice",
            all,
            crate::model::WebAuthConfig::pwd_version_from_hash("alice-secret"),
            shared::model::UserId::web("alice"),
        )
        .unwrap();
        let bob_token = crate::auth::create_jwt_web_user(
            &web_auth,
            "bob",
            all,
            crate::model::WebAuthConfig::pwd_version_from_hash("bob-secret"),
            shared::model::UserId::web("bob"),
        )
        .unwrap();
        let carol_token = crate::auth::create_jwt_web_user(
            &web_auth,
            "carol",
            all,
            crate::model::WebAuthConfig::pwd_version_from_hash("carol-secret") + 1,
            shared::model::UserId::web("carol"),
        )
        .unwrap();
        let deleted_token =
            crate::auth::create_jwt_web_user(&web_auth, "mallory", all, 9, shared::model::UserId::web("mallory"))
                .unwrap();
        state.auth.token_revocations.revoke_subject(&shared::model::UserId::web("bob"), i64::MAX).await.unwrap();

        let (addr, handle) = start_log_server(Arc::clone(&state)).await;
        for (token, refusal) in [
            (alice_token, LogWsMessage::Forbidden),
            (bob_token, LogWsMessage::Unauthorized),
            (carol_token, LogWsMessage::Unauthorized),
            (deleted_token, LogWsMessage::Unauthorized),
        ] {
            let url = format!("ws://{addr}/ws/logs");
            let request = url.into_client_request().unwrap();
            let (mut socket, _) = connect_async(request).await.unwrap();
            let auth_text = serde_json::to_string(&LogWsMessage::Auth(token)).unwrap();
            socket.send(TungMessage::Text(auth_text.into())).await.unwrap();

            let frame = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next())
                .await
                .expect("auth answer must arrive")
                .unwrap()
                .unwrap();
            let TungMessage::Text(text) = frame else {
                panic!("expected unauthorized text, got: {frame:?}");
            };
            assert_eq!(text.as_str(), serde_json::to_string(&refusal).unwrap().as_str());

            let frame = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next())
                .await
                .expect("close must arrive")
                .unwrap()
                .unwrap();
            match frame {
                TungMessage::Close(Some(close)) => assert_eq!(u16::from(close.code), 1008),
                other => panic!("expected policy close, got: {other:?}"),
            }
        }
        handle.abort();
    }

    #[tokio::test]
    async fn log_socket_answers_a_refused_token_of_the_address_at_once() {
        use futures::StreamExt as _;

        let (state, web_auth) = log_socket_state();
        let (addr, handle) = start_log_server(state).await;
        for (name, version, expected) in [("alice", 0, LogWsMessage::Forbidden), ("bob", 1, LogWsMessage::Unauthorized)]
        {
            let token = crate::auth::create_jwt_web_user(
                &web_auth,
                name,
                shared::model::PERM_ALL,
                crate::model::WebAuthConfig::pwd_version_from_hash(&format!("{name}-secret")) + version,
                shared::model::UserId::web(name),
            )
            .unwrap();
            let url = format!("ws://{addr}/ws/logs?token={token}");
            let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            let frame = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next())
                .await
                .expect("the answer must not wait for a message")
                .unwrap()
                .unwrap();
            assert_eq!(frame.to_text().unwrap(), serde_json::to_string(&expected).unwrap());
        }
        handle.abort();
    }

    /// Opens a running log socket for bob, takes something away from him and answers with the next frames.
    async fn frames_after(take_away: impl AsyncFnOnce(&Arc<AppState>)) -> (LogWsMessage, u16) {
        use futures::StreamExt as _;
        use tokio_tungstenite::{connect_async, tungstenite::Message as TungMessage};

        let (state, web_auth) = log_socket_state();
        let bob_token = crate::auth::create_jwt_web_user(
            &web_auth,
            "bob",
            shared::model::PERM_ALL,
            crate::model::WebAuthConfig::pwd_version_from_hash("bob-secret"),
            shared::model::UserId::web("bob"),
        )
        .unwrap();
        let (addr, handle) = start_log_server(Arc::clone(&state)).await;
        let (mut socket, _) = connect_async(format!("ws://{addr}/ws/logs?token={bob_token}")).await.unwrap();
        let frame = socket.next().await.expect("history frame").unwrap();
        let message: LogWsMessage = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert!(matches!(message, LogWsMessage::History(_)), "got: {message:?}");

        take_away(&state).await;
        tokio::time::advance(std::time::Duration::from_secs(6)).await;

        let mut refusal = None;
        let code = loop {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(1), socket.next())
                .await
                .expect("socket must close")
                .unwrap()
                .unwrap();
            match frame {
                TungMessage::Text(text) => match serde_json::from_str(&text).unwrap() {
                    // Parallel tests write into the same log.
                    LogWsMessage::Entry(_) => {}
                    message => refusal = Some(message),
                },
                TungMessage::Close(Some(close)) => break u16::from(close.code),
                other => panic!("expected text or close, got: {other:?}"),
            }
        };
        handle.abort();
        (refusal.expect("the reason comes before the close"), code)
    }

    #[tokio::test(start_paused = true)]
    async fn log_running_socket_closes_after_revocation() {
        let (refusal, code) = frames_after(async |state: &Arc<AppState>| {
            state.auth.token_revocations.revoke_subject(&shared::model::UserId::web("bob"), i64::MAX).await.unwrap();
        })
        .await;
        assert!(matches!(refusal, LogWsMessage::Unauthorized), "got: {refusal:?}");
        assert_eq!(code, 1008);
    }

    #[tokio::test(start_paused = true)]
    async fn log_running_socket_tells_a_lost_right_from_a_lost_sign_in() {
        let (refusal, code) = frames_after(async |state: &Arc<AppState>| {
            let mut config = (*state.app_config.config.load_full()).clone();
            let auth = config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()).unwrap();
            for group in auth.t_groups.iter_mut().flatten() {
                group.permissions = Permission::ConfigRead.into();
            }
            state.app_config.config.store(Arc::new(config));
        })
        .await;
        assert!(matches!(refusal, LogWsMessage::Forbidden), "got: {refusal:?}");
        assert_eq!(code, 1008);
    }

    #[tokio::test]
    async fn log_ws_origin_check_with_auth_off() {
        use futures::StreamExt as _;
        use tokio_tungstenite::{
            connect_async,
            tungstenite::{client::IntoClientRequest as _, Error as TungError},
        };

        let state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let router = super::log_ws_api_register(false, "").with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
        });

        let url = format!("ws://{addr}/ws/logs");
        let mut foreign = url.as_str().into_client_request().unwrap();
        foreign.headers_mut().insert(axum::http::header::ORIGIN, "http://evil.example".parse().unwrap());
        match connect_async(foreign).await {
            Err(TungError::Http(resp)) => assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN),
            other => panic!("expected 403 for foreign Origin, got: {other:?}"),
        }

        let mut same_origin = url.as_str().into_client_request().unwrap();
        same_origin.headers_mut().insert(axum::http::header::ORIGIN, format!("http://{addr}").parse().unwrap());
        let (mut socket, resp) = connect_async(same_origin).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::SWITCHING_PROTOCOLS);
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next())
            .await
            .expect("history frame")
            .unwrap()
            .unwrap();
        let msg: LogWsMessage = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert!(matches!(msg, LogWsMessage::History(_)), "got: {msg:?}");
        drop(socket);

        let (mut socket, resp) = connect_async(url.as_str()).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::SWITCHING_PROTOCOLS);
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next())
            .await
            .expect("history frame")
            .unwrap()
            .unwrap();
        let msg: LogWsMessage = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert!(matches!(msg, LogWsMessage::History(_)), "got: {msg:?}");

        handle.abort();
    }
}
