//! Admin API for per-user external scrobbling credentials.
//!
//! Status answers only say whether a credential exists; the
//! `ListenBrainz` token and the `Last.fm` session key never leave the
//! user state store. Writes follow the user management routes:
//! `user.read` for the status, `user.write` for changes, and no
//! layer at all when web authentication is off. The `Last.fm`
//! callback is the exception: the browser returns from last.fm
//! without an admin token, so it trusts only a pending token this
//! server issued minutes earlier.

use crate::{
    api::{
        auth_middleware::permission_layer,
        model::{AppState, LastFmSessionData, UserStateData, LASTFM_PENDING_TTL_MS},
    },
    model::ScrobblingConfig,
};
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use shared::{model::Permission, utils::concat_path_leading_slash};
use std::sync::Arc;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

fn scrobbling_config(state: &AppState) -> ScrobblingConfig {
    let loaded = state.app_config.config.load();
    loaded.subsonic.as_ref().map_or_else(ScrobblingConfig::default, |subsonic| subsonic.scrobbling.clone())
}

/// The public status of one user. Credential presence only: no token
/// and no session key anywhere in this value.
fn status_value(state: &AppState, data: &UserStateData) -> Value {
    let scrobbling = scrobbling_config(state);
    json!({
        "listenbrainz": { "configured": data.listenbrainz_token.is_some() },
        "lastfm": {
            "connected": data.lastfm.is_some(),
            "username": data.lastfm.as_ref().map(|session| session.username.clone()),
        },
        "services": {
            "listenbrainz_enabled": scrobbling.listenbrainz.enabled,
            "lastfm_enabled": scrobbling.lastfm.enabled,
        },
    })
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// The named user must exist in the api-proxy users, the same lookup
/// the music API sign-in uses. Settings for a missing user answer 404
/// instead of creating state for an account that is not there.
fn require_user(state: &AppState, username: &str) -> Option<Response> {
    if state.app_config.get_user_credentials(username).is_some() {
        None
    } else {
        Some(error_response(StatusCode::NOT_FOUND, "User not found"))
    }
}

async fn load_user(state: &AppState, username: &str) -> Result<UserStateData, StatusCode> {
    state.subsonic_users.snapshot(username).await.map_err(|err| {
        log::warn!("Loading Subsonic state of {username} failed: {err}");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

async fn get_scrobbling(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(username): axum::extract::Path<String>,
) -> Response {
    if let Some(response) = require_user(&state, &username) {
        return response;
    }
    match load_user(&state, &username).await {
        Ok(data) => Json(status_value(&state, &data)).into_response(),
        Err(status) => error_response(status, "Could not load the user state"),
    }
}

#[derive(Debug, Deserialize)]
struct ListenBrainzBody {
    token: Option<String>,
}

async fn put_listenbrainz(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(username): axum::extract::Path<String>,
    Json(body): Json<ListenBrainzBody>,
) -> Response {
    if let Some(response) = require_user(&state, &username) {
        return response;
    }
    let token = body.token.as_deref().map(str::trim).filter(|raw| !raw.is_empty()).map(str::to_string);
    if let Some(token) = token.as_deref() {
        let scrobbling = scrobbling_config(&state);
        let client = state.http_clients.default.load_full();
        match crate::api::model::listenbrainz_token_valid(&client, &scrobbling.listenbrainz.api_url, token).await {
            Ok(true) => {}
            Ok(false) => return error_response(StatusCode::BAD_REQUEST, "ListenBrainz token is invalid"),
            Err(_err) => return error_response(StatusCode::BAD_GATEWAY, "ListenBrainz validation request failed"),
        }
    }
    if let Err(err) = state
        .subsonic_users
        .update(&username, |data| {
            data.listenbrainz_token.clone_from(&token);
            Ok(())
        })
        .await
    {
        log::warn!("Saving the ListenBrainz token of {username} failed: {err}");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the user state");
    }
    match load_user(&state, &username).await {
        Ok(data) => Json(status_value(&state, &data)).into_response(),
        Err(status) => error_response(status, "Could not load the user state"),
    }
}

/// The configured public base URL for `username`, when one exists.
/// Client URLs come from the named server info of the api-proxy
/// config, so the callback prefers that entry. A specific `api.host`
/// also counts as configured; a wildcard bind or an empty host does
/// not, because neither names an address a browser can reach.
/// The flag tells whether the base already carries its path, so the
/// web UI prefix is not added twice.
fn configured_public_base(state: &AppState, username: &str) -> Option<(String, bool)> {
    let app_config = &state.app_config;
    let server_info = app_config
        .get_user_credentials(username)
        .and_then(|user| app_config.get_user_server_info(&user))
        .or_else(|| app_config.get_server_info("default"));
    if let Some(info) = server_info {
        if !info.host.trim().is_empty() && !info.protocol.trim().is_empty() {
            let includes_path = info.path.is_some();
            return Some((info.get_base_url(), includes_path));
        }
    }
    let loaded = state.app_config.config.load();
    let host = loaded.api.host.trim().trim_matches(['[', ']']);
    if host.is_empty() {
        return None;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if ip.is_unspecified() {
            return None;
        }
    }
    let host_display =
        if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
    let base = if loaded.api.port == 0 {
        format!("http://{host_display}")
    } else {
        format!("http://{host_display}:{}", loaded.api.port)
    };
    Some((base, false))
}

/// The public callback URL `Last.fm` redirects the browser to. A
/// configured public address wins over the request headers, because
/// forwarded headers are only as trustworthy as the proxy that set
/// them. The headers apply only when nothing is configured, and the
/// listener address of this server is the last resort.
fn callback_url(state: &AppState, username: &str, headers: &HeaderMap) -> String {
    let loaded = state.app_config.config.load();
    let web_ui_path = loaded.web_ui.as_ref().and_then(|ui| ui.path.as_deref()).unwrap_or_default();
    if let Some((base, includes_path)) = configured_public_base(state, username) {
        let base = base.trim_end_matches('/');
        if includes_path {
            return format!("{base}/api/v1/subsonic/lastfm/callback");
        }
        let path = concat_path_leading_slash(web_ui_path, "/api/v1/subsonic/lastfm/callback");
        return format!("{base}{path}");
    }
    let path = concat_path_leading_slash(web_ui_path, "/api/v1/subsonic/lastfm/callback");
    let host = headers
        .get("x-forwarded-host")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });
    if let Some(host) = host {
        let forwarded_proto = headers.get("x-forwarded-proto").and_then(|value| value.to_str().ok());
        let scheme = if forwarded_proto.is_some_and(|value| value.trim().eq_ignore_ascii_case("https")) {
            "https"
        } else {
            "http"
        };
        format!("{scheme}://{host}{path}")
    } else {
        let base = loaded.api.local_server_info().get_base_url();
        format!("{}{path}", base.trim_end_matches('/'))
    }
}

#[derive(Debug)]
enum ConnectError {
    NotConfigured,
    Upstream,
}

/// Starts a `Last.fm` authorization for one user against `base` and
/// returns the URL the admin browser continues to.
async fn lastfm_connect_with_base(
    state: &AppState,
    username: &str,
    headers: &HeaderMap,
    base: &str,
) -> Result<String, ConnectError> {
    let scrobbling = scrobbling_config(state);
    let api_key = scrobbling.lastfm.api_key.as_deref().map(str::trim).filter(|value| !value.is_empty());
    let api_secret = scrobbling.lastfm.api_secret.as_deref().map(str::trim).filter(|value| !value.is_empty());
    let (Some(api_key), Some(api_secret)) = (api_key, api_secret) else {
        return Err(ConnectError::NotConfigured);
    };
    if !scrobbling.lastfm.enabled {
        return Err(ConnectError::NotConfigured);
    }
    let client = state.http_clients.default.load_full();
    let token = crate::api::model::lastfm_fetch_token(&client, base, api_key, api_secret)
        .await
        .map_err(|_err| ConnectError::Upstream)?;
    let expires_at_ms = now_ms().saturating_add(LASTFM_PENDING_TTL_MS);
    state.subsonic_users.store_lastfm_pending(token.clone(), username.to_string(), expires_at_ms);
    let callback = callback_url(state, username, headers);
    let mut url = reqwest::Url::parse("https://www.last.fm/api/auth/").map_err(|_err| ConnectError::Upstream)?;
    url.query_pairs_mut().append_pair("api_key", api_key).append_pair("token", &token).append_pair("cb", &callback);
    Ok(url.to_string())
}

async fn connect_lastfm(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(username): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = require_user(&state, &username) {
        return response;
    }
    let base = crate::api::model::LASTFM_API_BASE_URL;
    match lastfm_connect_with_base(&state, &username, &headers, base).await {
        Ok(auth_url) => Json(json!({ "auth_url": auth_url })).into_response(),
        Err(ConnectError::NotConfigured) => error_response(StatusCode::BAD_REQUEST, "Last.fm is not configured"),
        Err(ConnectError::Upstream) => error_response(StatusCode::BAD_GATEWAY, "Last.fm authorization request failed"),
    }
}

#[derive(Debug, Deserialize)]
struct CallbackQuery {
    token: Option<String>,
}

enum CallbackOutcome {
    Connected(String),
    BadRequest,
    Failed,
}

/// Finishes one pending authorization against `base`. The pending
/// entry is consumed either way, so a token works at most once.
async fn lastfm_callback_with_base(state: &AppState, token: &str, base: &str) -> CallbackOutcome {
    let Some(pending) = state.subsonic_users.take_lastfm_pending(token) else {
        return CallbackOutcome::BadRequest;
    };
    if pending.expires_at_ms <= now_ms() {
        return CallbackOutcome::BadRequest;
    }
    let scrobbling = scrobbling_config(state);
    let (Some(api_key), Some(api_secret)) =
        (scrobbling.lastfm.api_key.as_deref(), scrobbling.lastfm.api_secret.as_deref())
    else {
        return CallbackOutcome::Failed;
    };
    let client = state.http_clients.default.load_full();
    let Ok((session_key, lastfm_username)) =
        crate::api::model::lastfm_fetch_session(&client, base, api_key, api_secret, token).await
    else {
        return CallbackOutcome::Failed;
    };
    let stored_username = lastfm_username.clone();
    match state
        .subsonic_users
        .update(&pending.username, |data| {
            data.lastfm = Some(LastFmSessionData { session_key: session_key.clone(), username: stored_username });
            Ok(())
        })
        .await
    {
        Ok(()) => CallbackOutcome::Connected(lastfm_username),
        Err(err) => {
            log::warn!("Saving the Last.fm session of {} failed: {err}", pending.username);
            CallbackOutcome::Failed
        }
    }
}

fn escape_html(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn html_response(status: StatusCode, heading: &str, message: &str) -> Response {
    let body = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{}</title></head><body><h1>{}</h1><p>{}</p></body></html>",
        escape_html(heading),
        escape_html(heading),
        escape_html(message)
    );
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(axum::body::Body::from(body))
        .map_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response(), IntoResponse::into_response)
}

async fn lastfm_callback(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<CallbackQuery>,
) -> Response {
    let token = query.token.as_deref().map(str::trim).filter(|raw| !raw.is_empty());
    let Some(token) = token else {
        return html_response(
            StatusCode::BAD_REQUEST,
            "Last.fm connection failed",
            "The authorization token is missing. Start the connection again from tuliprox.",
        );
    };
    let base = crate::api::model::LASTFM_API_BASE_URL;
    match lastfm_callback_with_base(&state, token, base).await {
        CallbackOutcome::Connected(lastfm_username) => html_response(
            StatusCode::OK,
            "Last.fm connected",
            &format!("{lastfm_username} is connected to Last.fm. You can close this tab now."),
        ),
        CallbackOutcome::BadRequest => html_response(
            StatusCode::BAD_REQUEST,
            "Last.fm connection failed",
            "The authorization token is unknown or expired. Start the connection again from tuliprox.",
        ),
        CallbackOutcome::Failed => html_response(
            StatusCode::BAD_GATEWAY,
            "Last.fm connection failed",
            "Tuliprox could not finish the Last.fm authorization. Please try again.",
        ),
    }
}

async fn delete_lastfm(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(username): axum::extract::Path<String>,
) -> Response {
    if let Some(response) = require_user(&state, &username) {
        return response;
    }
    if let Err(err) = state
        .subsonic_users
        .update(&username, |data| {
            data.lastfm = None;
            Ok(())
        })
        .await
    {
        log::warn!("Clearing the Last.fm session of {username} failed: {err}");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the user state");
    }
    match load_user(&state, &username).await {
        Ok(data) => Json(status_value(&state, &data)).into_response(),
        Err(status) => error_response(status, "Could not load the user state"),
    }
}

/// The scrobbling routes without an auth layer, for setups with web
/// authentication turned off. Same shape as the user management API.
pub fn subsonic_scrobbling_api_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router
        .route("/subsonic/users/{username}/scrobbling", get(get_scrobbling))
        .route("/subsonic/users/{username}/scrobbling/listenbrainz", put(put_listenbrainz))
        .route("/subsonic/users/{username}/scrobbling/lastfm/connect", post(connect_lastfm))
        .route("/subsonic/users/{username}/scrobbling/lastfm", delete(delete_lastfm))
}

/// The scrobbling routes behind the user permissions: reads need
/// `user.read`, changes need `user.write`.
pub fn subsonic_scrobbling_api_register_with_permissions(
    router: Router<Arc<AppState>>,
    app_state: &Arc<AppState>,
) -> Router<Arc<AppState>> {
    let read_routes = Router::new()
        .route("/users/{username}/scrobbling", get(get_scrobbling))
        .layer(permission_layer!(app_state, Permission::UserRead));
    let write_routes = Router::new()
        .route("/users/{username}/scrobbling/listenbrainz", put(put_listenbrainz))
        .route("/users/{username}/scrobbling/lastfm/connect", post(connect_lastfm))
        .route("/users/{username}/scrobbling/lastfm", delete(delete_lastfm))
        .layer(permission_layer!(app_state, Permission::UserWrite));
    router.nest("/subsonic", read_routes.merge(write_routes))
}

/// The `Last.fm` callback route. It stays outside every auth layer:
/// the pending token in the query is its credential.
pub fn subsonic_lastfm_callback_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router.route("/subsonic/lastfm/callback", get(lastfm_callback))
}

#[cfg(test)]
mod tests {
    use super::{
        lastfm_callback_with_base, lastfm_connect_with_base, subsonic_lastfm_callback_register,
        subsonic_scrobbling_api_register, subsonic_scrobbling_api_register_with_permissions, CallbackOutcome,
        ConnectError,
    };
    use crate::{
        api::model::{
            create_test_app_state,
            mock_http::{MockResponse, MockServer},
            AppState, LastFmSessionData,
        },
        auth::create_jwt_web_user,
        model::{
            ApiProxyConfig, Config, ConfigApi, LastFmConfig, ListenBrainzConfig, ScrobblingConfig, SubsonicConfig,
        },
    };
    use axum::{
        body::{to_bytes, Body},
        http::{HeaderMap, Request, StatusCode},
        Router,
    };
    use serde_json::{json, Value};
    use shared::model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, Permission, ProxyUserCredentialsDto, TargetUserDto, UserId,
        WebAuthConfigDto, WebUiConfigDto,
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    fn test_state(dir: &std::path::Path, listenbrainz_url: &str, web_auth: bool) -> Arc<AppState> {
        let web_ui = web_auth.then(|| {
            let dto = WebUiConfigDto {
                auth: Some(WebAuthConfigDto {
                    enabled: true,
                    issuer: "scrobbling-test".to_string(),
                    secret: "scrobbling-test-secret".to_string(),
                    ..WebAuthConfigDto::default()
                }),
                ..WebUiConfigDto::default()
            };
            (&dto).into()
        });
        let config = Config {
            subsonic: Some(SubsonicConfig {
                enabled: true,
                scrobbling: ScrobblingConfig {
                    listenbrainz: ListenBrainzConfig { enabled: true, api_url: listenbrainz_url.to_string() },
                    lastfm: LastFmConfig {
                        enabled: true,
                        api_key: Some("key123".to_string()),
                        api_secret: Some("secret456".to_string()),
                    },
                },
                ..SubsonicConfig::default()
            }),
            storage_dir: dir.to_string_lossy().into_owned(),
            web_ui,
            ..Config::default()
        };
        let state = create_test_app_state(config);
        set_api_proxy_users(&state, Vec::new());
        state
    }

    fn set_api_proxy_users(state: &AppState, servers: Vec<ApiProxyServerInfoDto>) {
        let dto = ApiProxyConfigDto {
            server: servers,
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "alicepass".to_string(),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let api_proxy = ApiProxyConfig::from(&dto);
        state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    }

    fn open_router(state: &Arc<AppState>) -> Router {
        subsonic_scrobbling_api_register(Router::new())
            .merge(subsonic_lastfm_callback_register(Router::new()))
            .with_state(Arc::clone(state))
            .layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))))
    }

    async fn call(
        router: Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_string(&value).expect("request json"))
            }
            None => Body::empty(),
        };
        let response = router.oneshot(builder.body(body).expect("request")).await.expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.expect("response body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn set_credentials(state: &AppState) {
        state
            .subsonic_users
            .update("alice", |data| {
                data.listenbrainz_token = Some("lb-secret-token".to_string());
                data.lastfm =
                    Some(LastFmSessionData { session_key: "lf-secret-key".to_string(), username: "lfuser".into() });
                Ok(())
            })
            .await
            .expect("credentials");
    }

    #[tokio::test]
    async fn status_never_returns_secrets_and_delete_disconnects_lastfm() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        set_credentials(&state).await;
        let (status, body) = call(open_router(&state), "GET", "/subsonic/users/alice/scrobbling", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let raw = body.to_string();
        assert!(!raw.contains("lb-secret-token"), "token leaked: {raw}");
        assert!(!raw.contains("lf-secret-key"), "session key leaked: {raw}");
        assert_eq!(body["listenbrainz"]["configured"], true);
        assert_eq!(body["lastfm"]["connected"], true);
        assert_eq!(body["lastfm"]["username"], "lfuser");
        assert_eq!(body["services"]["listenbrainz_enabled"], true);
        assert_eq!(body["services"]["lastfm_enabled"], true);

        let (status, body) =
            call(open_router(&state), "DELETE", "/subsonic/users/alice/scrobbling/lastfm", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["lastfm"]["connected"], false);
        let stored = state.subsonic_users.snapshot("alice").await.expect("snapshot");
        assert!(stored.lastfm.is_none());
    }

    #[tokio::test]
    async fn put_listenbrainz_validates_then_clears() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(200, "{\"valid\":true,\"user_name\":\"alice\"}"),
            MockResponse::new(200, "{\"valid\":false}"),
        ])
        .await;
        let state = test_state(dir.path(), mock.url(), false);
        let (status, body) = call(
            open_router(&state),
            "PUT",
            "/subsonic/users/alice/scrobbling/listenbrainz",
            None,
            Some(json!({ "token": "good-token" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["listenbrainz"]["configured"], true);
        let stored = state.subsonic_users.snapshot("alice").await.expect("snapshot");
        assert_eq!(stored.listenbrainz_token.as_deref(), Some("good-token"));

        let (status, _) = call(
            open_router(&state),
            "PUT",
            "/subsonic/users/alice/scrobbling/listenbrainz",
            None,
            Some(json!({ "token": "bad-token" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let stored = state.subsonic_users.snapshot("alice").await.expect("snapshot");
        assert_eq!(stored.listenbrainz_token.as_deref(), Some("good-token"), "invalid token not stored");

        let (status, body) = call(
            open_router(&state),
            "PUT",
            "/subsonic/users/alice/scrobbling/listenbrainz",
            None,
            Some(json!({ "token": null })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["listenbrainz"]["configured"], false);
        let stored = state.subsonic_users.snapshot("alice").await.expect("snapshot");
        assert_eq!(stored.listenbrainz_token, None);

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/1/validate-token");
        assert_eq!(requests[0].header("authorization"), Some("Token good-token"));
        assert_eq!(requests[1].header("authorization"), Some("Token bad-token"));
    }

    #[tokio::test]
    async fn connect_returns_auth_url_with_callback_and_stores_pending() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{\"token\":\"tok-abc\"}")]).await;
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let mut headers = HeaderMap::new();
        headers.insert("host", "tuliprox.example:8080".parse().expect("host"));
        let auth_url = lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("connect");
        assert!(auth_url.starts_with("https://www.last.fm/api/auth/?"), "{auth_url}");
        assert!(auth_url.contains("api_key=key123"), "{auth_url}");
        assert!(auth_url.contains("token=tok-abc"), "{auth_url}");
        assert!(
            auth_url.contains("cb=http%3A%2F%2Ftuliprox.example%3A8080%2Fapi%2Fv1%2Fsubsonic%2Flastfm%2Fcallback"),
            "{auth_url}"
        );
        let pending = state.subsonic_users.take_lastfm_pending("tok-abc").expect("pending stored");
        assert_eq!(pending.username, "alice");
        assert!(pending.expires_at_ms > 0);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].path.contains("method=auth.getToken"), "{}", requests[0].path);
        assert!(requests[0].path.contains("api_sig="), "{}", requests[0].path);
    }

    #[tokio::test]
    async fn connect_without_lastfm_config_answers_not_configured() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = Config {
            subsonic: Some(SubsonicConfig {
                enabled: true,
                scrobbling: ScrobblingConfig {
                    listenbrainz: ListenBrainzConfig::default(),
                    lastfm: LastFmConfig { enabled: false, api_key: None, api_secret: None },
                },
                ..SubsonicConfig::default()
            }),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Config::default()
        };
        let state = create_test_app_state(config);
        let headers = HeaderMap::new();
        let outcome = lastfm_connect_with_base(&state, "alice", &headers, "http://127.0.0.1:9").await;
        assert!(matches!(outcome, Err(ConnectError::NotConfigured)));
    }

    #[tokio::test]
    async fn callback_success_stores_the_session_once() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(200, "{\"token\":\"tok-xyz\"}"),
            MockResponse::new(200, "{\"session\":{\"name\":\"lfuser\",\"key\":\"lf-key-1\"}}"),
        ])
        .await;
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let mut headers = HeaderMap::new();
        headers.insert("host", "tuliprox.example".parse().expect("host"));
        lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("connect");

        let outcome = lastfm_callback_with_base(&state, "tok-xyz", mock.url()).await;
        assert!(matches!(outcome, CallbackOutcome::Connected(ref name) if name == "lfuser"));
        let stored = state.subsonic_users.snapshot("alice").await.expect("snapshot");
        assert_eq!(
            stored.lastfm,
            Some(LastFmSessionData { session_key: "lf-key-1".to_string(), username: "lfuser".to_string() })
        );

        let second = lastfm_callback_with_base(&state, "tok-xyz", mock.url()).await;
        assert!(matches!(second, CallbackOutcome::BadRequest), "token is single-use");
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].path.contains("method=auth.getSession"), "{}", requests[1].path);
    }

    #[tokio::test]
    async fn callback_rejects_unknown_expired_and_missing_tokens() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);

        let (status, _) =
            call(open_router(&state), "GET", "/subsonic/lastfm/callback?token=never-issued", None, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = call(open_router(&state), "GET", "/subsonic/lastfm/callback", None, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        state.subsonic_users.store_lastfm_pending("tok-old".to_string(), "alice".to_string(), 0);
        let (status, _) = call(open_router(&state), "GET", "/subsonic/lastfm/callback?token=tok-old", None, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let stored = state.subsonic_users.snapshot("alice").await.expect("snapshot");
        assert!(stored.lastfm.is_none(), "expired callback stored nothing");
        assert!(state.subsonic_users.take_lastfm_pending("tok-old").is_none(), "expired token consumed");
    }

    #[tokio::test]
    async fn scrobbling_routes_follow_the_user_permissions() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", true);
        let web_auth =
            state.app_config.config.load().web_ui.as_ref().and_then(|ui| ui.auth.as_ref()).cloned().expect("web auth");
        let reader =
            create_jwt_web_user(&web_auth, "reader", Permission::UserRead.into(), 0, UserId::from("web:reader"))
                .expect("reader token");
        let writer =
            create_jwt_web_user(&web_auth, "writer", Permission::UserWrite.into(), 0, UserId::from("web:writer"))
                .expect("writer token");
        let router = subsonic_scrobbling_api_register_with_permissions(Router::new(), &state)
            .with_state(Arc::clone(&state))
            .layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))));

        let (status, _) = call(router.clone(), "GET", "/subsonic/users/alice/scrobbling", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = call(router.clone(), "GET", "/subsonic/users/alice/scrobbling", Some(&reader), None).await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = call(
            router.clone(),
            "PUT",
            "/subsonic/users/alice/scrobbling/listenbrainz",
            Some(&reader),
            Some(json!({ "token": null })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = call(
            router.clone(),
            "PUT",
            "/subsonic/users/alice/scrobbling/listenbrainz",
            Some(&writer),
            Some(json!({ "token": null })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = call(router, "GET", "/subsonic/users/alice/scrobbling", Some(&writer), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn unknown_user_answers_404_on_every_route_and_stores_nothing() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);

        let (status, _) = call(open_router(&state), "GET", "/subsonic/users/ghost/scrobbling", None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = call(
            open_router(&state),
            "PUT",
            "/subsonic/users/ghost/scrobbling/listenbrainz",
            None,
            Some(json!({ "token": "ghost-token" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) =
            call(open_router(&state), "POST", "/subsonic/users/ghost/scrobbling/lastfm/connect", None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) =
            call(open_router(&state), "DELETE", "/subsonic/users/ghost/scrobbling/lastfm", None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let stored = state.subsonic_users.snapshot("ghost").await.expect("snapshot");
        assert_eq!(stored.listenbrainz_token, None);
        assert!(stored.lastfm.is_none());
    }

    #[tokio::test]
    async fn configured_public_server_wins_over_forwarded_headers() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{\"token\":\"tok-cfg\"}")]).await;
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        set_api_proxy_users(
            &state,
            vec![ApiProxyServerInfoDto {
                name: "default".to_string(),
                protocol: "https".to_string(),
                host: "music.example".to_string(),
                port: Some("8443".to_string()),
                timezone: "UTC".to_string(),
                message: String::new(),
                path: None,
            }],
        );
        let mut headers = HeaderMap::new();
        headers.insert("host", "evil.example".parse().expect("host"));
        headers.insert("x-forwarded-host", "evil.example".parse().expect("forwarded host"));
        headers.insert("x-forwarded-proto", "https".parse().expect("forwarded proto"));
        let auth_url = lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("connect");
        assert!(
            auth_url.contains("cb=https%3A%2F%2Fmusic.example%3A8443%2Fapi%2Fv1%2Fsubsonic%2Flastfm%2Fcallback"),
            "{auth_url}"
        );
        assert!(!auth_url.contains("evil.example"), "{auth_url}");
    }

    #[tokio::test]
    async fn configured_api_host_wins_over_headers_when_no_server_entry_exists() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{\"token\":\"tok-host\"}")]).await;
        let config = Config {
            api: ConfigApi { host: "api.example".to_string(), port: 8080, web_root: String::new() },
            subsonic: Some(SubsonicConfig {
                enabled: true,
                scrobbling: ScrobblingConfig {
                    listenbrainz: ListenBrainzConfig::default(),
                    lastfm: LastFmConfig {
                        enabled: true,
                        api_key: Some("key123".to_string()),
                        api_secret: Some("secret456".to_string()),
                    },
                },
                ..SubsonicConfig::default()
            }),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Config::default()
        };
        let state = create_test_app_state(config);
        let mut headers = HeaderMap::new();
        headers.insert("host", "evil.example".parse().expect("host"));
        let auth_url = lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("connect");
        assert!(
            auth_url.contains("cb=http%3A%2F%2Fapi.example%3A8080%2Fapi%2Fv1%2Fsubsonic%2Flastfm%2Fcallback"),
            "{auth_url}"
        );
        assert!(!auth_url.contains("evil.example"), "{auth_url}");
    }
}
