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
        model::{AppState, LastFmSessionData, LASTFM_PENDING_TTL_MS},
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

/// The public status built from status fields. Credential presence
/// only: no token and no session key anywhere in this value. The
/// mutating endpoints pass the fields their epoch-checked mutation
/// just committed, so the answer describes the account the mutation
/// changed even when it was renamed right afterwards.
fn status_json(state: &AppState, listenbrainz_configured: bool, lastfm_username: Option<&str>) -> Value {
    let scrobbling = scrobbling_config(state);
    json!({
        "listenbrainz": { "configured": listenbrainz_configured },
        "lastfm": {
            "connected": lastfm_username.is_some(),
            "username": lastfm_username,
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

/// The music state key of the named configured account. An account
/// without a music id has no key and no music state access.
fn user_key(state: &AppState, username: &str) -> Option<String> {
    state.app_config.get_user_credentials(username).and_then(|credentials| credentials.music_state_key())
}

/// Logs why a configured account has no music state access: without
/// a music id the account gets none until the next startup or an API
/// save assigns one.
fn log_no_music_id(state: &AppState, username: &str) {
    let has_no_id = state
        .app_config
        .get_user_credentials(username)
        .is_some_and(|credentials| credentials.normalized_music_id().is_none());
    if has_no_id {
        log::warn!(
            "Music state of {username} unavailable: the account has no music id; restart tuliprox or \
             save the account once to assign one"
        );
    }
}

/// The credential status fields of one user, read from the meta
/// part of the state inside the store read. Only these two
/// scalars clone out.
async fn load_status(state: &AppState, username: &str) -> Result<(bool, Option<String>), StatusCode> {
    let Some(key) = user_key(state, username) else {
        log_no_music_id(state, username);
        log::warn!("Loading Subsonic state of {username} failed: user not found");
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    state
        .subsonic_users
        .read(&key, |data| {
            (data.listenbrainz_token.is_some(), data.lastfm.as_ref().map(|session| session.username.clone()))
        })
        .await
        .map_err(|err| {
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
    match load_status(&state, &username).await {
        Ok((listenbrainz_configured, lastfm_username)) => {
            Json(status_json(&state, listenbrainz_configured, lastfm_username.as_deref())).into_response()
        }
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
    let Some(key) = user_key(&state, &username) else {
        log_no_music_id(&state, &username);
        return error_response(StatusCode::NOT_FOUND, "User not found");
    };
    let epoch = state.subsonic_users.epoch(&key);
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
    let saved = state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            if data.set_listenbrainz_token(token.clone()) {
                data.bump_listenbrainz_connection();
            }
            Ok((data.listenbrainz_token.is_some(), data.lastfm.as_ref().map(|session| session.username.clone())))
        })
        .await;
    match saved {
        Ok((listenbrainz_configured, lastfm_username)) => {
            // The token change answers only after it is on disk:
            // after a stop before a debounced flush, the stored
            // credential must not come back as the active one.
            // The flush binds to the epoch that committed: an
            // account removed and re-added meanwhile must not
            // certify the successor entry, so it answers 409.
            if let Err(err) = state.subsonic_users.flush_user_if_epoch(&key, epoch).await {
                if matches!(err, crate::api::model::UserStateError::Stale | crate::api::model::UserStateError::Retired)
                {
                    return error_response(StatusCode::CONFLICT, "The user state changed while saving; try again");
                }
                log::warn!("Flushing the ListenBrainz token of {username} failed: {err}");
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the user state");
            }
            Json(status_json(&state, listenbrainz_configured, lastfm_username.as_deref())).into_response()
        }
        Err(err) => {
            if matches!(err, crate::api::model::UserStateError::Stale | crate::api::model::UserStateError::Retired) {
                return error_response(StatusCode::CONFLICT, "The user state changed while saving; try again");
            }
            log::warn!("Saving the ListenBrainz token of {username} failed: {err}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the user state")
        }
    }
}

/// The configured public origin for `username`, when one exists:
/// scheme, host and port without any path. Client URLs come from the
/// named server info of the api-proxy config, so the callback prefers
/// that entry. A specific `api.host` also counts as configured; a
/// wildcard bind or an empty host does not, because neither names an
/// address a browser can reach. The path of a server entry is the
/// reverse proxy subdirectory tuliprox is hosted under, so it stays;
/// the caller appends the web UI prefix exactly once.
/// The explicit public server entry for one user, without the
/// bind address fallback: only an entry written for publication
/// counts as configured here.
fn configured_server_base(state: &AppState, username: &str) -> Option<String> {
    let app_config = &state.app_config;
    let server_info = app_config
        .get_user_credentials(username)
        .and_then(|user| app_config.get_user_server_info(&user))
        .or_else(|| app_config.get_server_info("default"));
    let info = server_info?;
    if info.host.trim().is_empty() || info.protocol.trim().is_empty() {
        return None;
    }
    Some(info.get_base_url())
}

fn configured_public_base(state: &AppState, username: &str) -> Option<String> {
    if let Some(base) = configured_server_base(state, username) {
        return Some(base);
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
    Some(base)
}

/// The public callback URL `Last.fm` redirects the browser to. The
/// route is mounted under the web UI path, so the URL is the public
/// base (configured first, reverse proxy subdirectory included) plus
/// that prefix exactly once. A configured public address wins over
/// the request headers, because forwarded headers are only as
/// trustworthy as the proxy that set them. The headers apply only
/// when nothing is configured, and the listener address of this
/// server is the last resort.
/// First entry of a forwarded header value. Multi-hop proxies
/// append their values with commas, so only the first entry names
/// the client-facing host or scheme.
fn first_header_value(value: &str) -> Option<&str> {
    value.split(',').next().map(str::trim).filter(|segment| !segment.is_empty())
}

/// The origin a request's own headers name: forwarded host and
/// scheme first, then the Host header.
fn header_origin(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get("x-forwarded-host")
        .and_then(|value| value.to_str().ok())
        .and_then(first_header_value)
        .or_else(|| headers.get(header::HOST).and_then(|value| value.to_str().ok()).and_then(first_header_value))?;
    let forwarded_proto = headers.get("x-forwarded-proto").and_then(|value| value.to_str().ok());
    let scheme = if forwarded_proto
        .and_then(|value| value.split(',').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
    {
        "https"
    } else {
        "http"
    };
    Some(format!("{scheme}://{host}"))
}

fn listener_origin(state: &AppState) -> String {
    state.app_config.config.load().api.local_server_info().get_base_url().trim_end_matches('/').to_string()
}

/// The public origin of this server for one user: the configured
/// base (server entry or bind address) first, then the forwarded
/// host and scheme, then the Host header, then the local
/// listener. A configured entry keeps its reverse proxy
/// subdirectory; callers that mount at the server root keep that
/// behavior from the configured URLs they already built. No
/// trailing slash. The callback URL uses this ordering so a
/// forwarded header cannot redirect it to an attacker host.
pub(crate) fn public_origin(state: &AppState, username: &str, headers: &HeaderMap) -> String {
    if let Some(base) = configured_public_base(state, username) {
        return base.trim_end_matches('/').to_string();
    }
    header_origin(headers).unwrap_or_else(|| listener_origin(state))
}

/// The public origin for station URLs handed to external
/// players: the explicit server entry first, then the request
/// headers, then the bind address, then the local listener. The
/// bind address names only this machine, so behind a public
/// reverse proxy it must not win over the arriving host.
pub(crate) fn station_public_origin(state: &AppState, username: &str, headers: &HeaderMap) -> String {
    if let Some(base) = configured_server_base(state, username) {
        return base.trim_end_matches('/').to_string();
    }
    if let Some(origin) = header_origin(headers) {
        return origin;
    }
    if let Some(base) = configured_public_base(state, username) {
        return base.trim_end_matches('/').to_string();
    }
    listener_origin(state)
}

fn callback_url(state: &AppState, username: &str, headers: &HeaderMap) -> String {
    let loaded = state.app_config.config.load();
    let web_ui_path = loaded.web_ui.as_ref().and_then(|ui| ui.path.as_deref()).unwrap_or_default();
    let path = concat_path_leading_slash(web_ui_path, "/api/v1/subsonic/lastfm/callback");
    format!("{}{path}", public_origin(state, username, headers))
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
    // Claim the next authorization attempt before talking to
    // Last.fm, and bind the token to it below. A disconnect or a
    // newer connect bumps the counter while this request is in
    // flight; the callback then rejects the stale attempt instead of
    // installing its session.
    let Some(key) = user_key(state, username) else {
        log_no_music_id(state, username);
        return Err(ConnectError::Upstream);
    };
    let (attempt, epoch) = state.subsonic_users.begin_lastfm_auth(&key).await.map_err(|_err| ConnectError::Upstream)?;
    let client = state.http_clients.default.load_full();
    let token = crate::api::model::lastfm_fetch_token(&client, base, api_key, api_secret)
        .await
        .map_err(|_err| ConnectError::Upstream)?;
    let expires_at_ms = now_ms().saturating_add(LASTFM_PENDING_TTL_MS);
    state.subsonic_users.store_lastfm_pending(token.clone(), key, username.to_string(), expires_at_ms, attempt, epoch);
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
    if !scrobbling.lastfm.enabled {
        return CallbackOutcome::Failed;
    }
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
    // The attempt check runs inside the update closure, in the same
    // critical section as the commit: a disconnect or a newer connect
    // that landed while the session exchange was in flight has already
    // bumped the counter, and this callback must not overwrite it.
    let committed = state
        .subsonic_users
        .update_if_epoch(&pending.key, pending.epoch, |data| {
            if data.lastfm_auth_attempt != pending.attempt {
                return Err(crate::api::model::UserStateError::Stale);
            }
            data.set_lastfm(Some(LastFmSessionData { session_key: session_key.clone(), username: stored_username }));
            data.bump_lastfm_connection();
            Ok(())
        })
        .await;
    match committed {
        Ok(()) => CallbackOutcome::Connected(lastfm_username),
        Err(crate::api::model::UserStateError::Stale | crate::api::model::UserStateError::Retired) => {
            CallbackOutcome::BadRequest
        }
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
    method: axum::http::Method,
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<CallbackQuery>,
) -> Response {
    if method == axum::http::Method::HEAD {
        return html_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "Last.fm connection failed",
            "The authorization callback requires a GET request.",
        );
    }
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
    // Disconnect also starts a new attempt number, so a callback of
    // an authorization that began before it cannot install a session
    // afterwards.
    let Some(key) = user_key(&state, &username) else {
        log_no_music_id(&state, &username);
        return error_response(StatusCode::NOT_FOUND, "User not found");
    };
    let epoch = state.subsonic_users.epoch(&key);
    let attempt = state.subsonic_users.next_lastfm_attempt();
    let cleared = state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            data.set_lastfm(None);
            data.bump_lastfm_connection();
            data.lastfm_auth_attempt = attempt;
            Ok((data.listenbrainz_token.is_some(), data.lastfm.as_ref().map(|session| session.username.clone())))
        })
        .await;
    match cleared {
        Ok((listenbrainz_configured, lastfm_username)) => {
            // The disconnect answers only after it is on disk: a
            // stop before a debounced flush must not resurrect
            // the stored session for fresh browser reports that
            // forward with the Web UI even with REST off.
            // The flush binds to the epoch that committed: an
            // account removed and re-added meanwhile must not
            // certify the successor entry, so it answers 409.
            if let Err(err) = state.subsonic_users.flush_user_if_epoch(&key, epoch).await {
                if matches!(err, crate::api::model::UserStateError::Stale | crate::api::model::UserStateError::Retired)
                {
                    return error_response(StatusCode::CONFLICT, "The user state changed while saving; try again");
                }
                log::warn!("Flushing the Last.fm disconnect of {username} failed: {err}");
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the user state");
            }
            Json(status_json(&state, listenbrainz_configured, lastfm_username.as_deref())).into_response()
        }
        Err(err) => {
            if matches!(err, crate::api::model::UserStateError::Stale | crate::api::model::UserStateError::Retired) {
                return error_response(StatusCode::CONFLICT, "The user state changed while saving; try again");
            }
            log::warn!("Clearing the Last.fm session of {username} failed: {err}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the user state")
        }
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
                    music_id: Some("alice-id".to_string()),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let api_proxy = ApiProxyConfig::from(&dto);
        state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
        state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id"))]);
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
            .update("music:alice-id", |data| {
                data.set_listenbrainz_token(Some("lb-secret-token".to_string()));
                data.set_lastfm(Some(LastFmSessionData {
                    session_key: "lf-secret-key".to_string(),
                    username: "lfuser".into(),
                }));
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
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(stored.lastfm.is_none());
    }

    #[tokio::test]
    async fn delete_lastfm_persists_the_disconnect_before_answering() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        set_credentials(&state).await;
        state.subsonic_users.flush_user("music:alice-id").await.expect("credentials on disk");
        let (status, body) =
            call(open_router(&state), "DELETE", "/subsonic/users/alice/scrobbling/lastfm", None, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["lastfm"]["connected"], false);
        let reopened = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let stored = reopened.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(stored.lastfm.is_none(), "the disconnect is on disk before the answer");
        assert_eq!(stored.listenbrainz_token.as_deref(), Some("lb-secret-token"), "the other credential stays");
    }

    #[tokio::test]
    async fn disconnect_and_token_clear_answer_an_error_when_the_flush_fails() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        set_credentials(&state).await;
        state.subsonic_users.set_test_fail_dir_sync("music:alice-id", true);
        let first = state.subsonic_users.flush_user("music:alice-id").await;
        assert!(first.is_err(), "the injected chain sync failure surfaces: {first:?}");
        let (status, _) =
            call(open_router(&state), "DELETE", "/subsonic/users/alice/scrobbling/lastfm", None, None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "a failed flush must not answer disconnected");
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(stored.lastfm.is_none(), "the in-memory state stays disconnected in this process");
        let (status, _) = call(
            open_router(&state),
            "PUT",
            "/subsonic/users/alice/scrobbling/listenbrainz",
            None,
            Some(json!({ "token": null })),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "a failed flush must not answer cleared");
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(stored.listenbrainz_token, None, "the in-memory token stays cleared in this process");
    }

    #[tokio::test]
    async fn disconnect_and_token_clear_answer_conflict_when_the_account_is_replaced_before_the_flush() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        set_credentials(&state).await;
        state.subsonic_users.flush_user("music:alice-id").await.expect("credentials on disk");

        let replace_account = |state: &Arc<AppState>| {
            state.subsonic_users.seed_accounts_for_test(&[]);
            state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id"))]);
        };

        // Last.fm disconnect: the account leaves and returns under
        // the same music id between the commit and the flush.
        let hold = state.subsonic_users.arm_test_hold("music:alice-id", crate::api::model::TestGatePoint::BeforeFlush);
        let router = open_router(&state);
        let request =
            tokio::spawn(
                async move { call(router, "DELETE", "/subsonic/users/alice/scrobbling/lastfm", None, None).await },
            );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while hold.entered_count() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the disconnect reaches the flush");
        replace_account(&state);
        hold.release();
        let (status, body) = request.await.expect("disconnect request");
        assert_eq!(status, StatusCode::CONFLICT, "a replaced entry must not certify the disconnect: {body}");
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(stored.lastfm.is_some(), "the on-disk Last.fm session survives the conflict");

        // ListenBrainz clear under the same replacement.
        let hold = state.subsonic_users.arm_test_hold("music:alice-id", crate::api::model::TestGatePoint::BeforeFlush);
        let router = open_router(&state);
        let request = tokio::spawn(async move {
            call(router, "PUT", "/subsonic/users/alice/scrobbling/listenbrainz", None, Some(json!({ "token": null })))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while hold.entered_count() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the token clear reaches the flush");
        replace_account(&state);
        hold.release();
        let (status, body) = request.await.expect("token clear request");
        assert_eq!(status, StatusCode::CONFLICT, "a replaced entry must not certify the clear: {body}");
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(stored.listenbrainz_token.as_deref(), Some("lb-secret-token"), "the on-disk token survives");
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
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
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
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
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
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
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
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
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

        state.subsonic_users.store_lastfm_pending(
            "tok-old".to_string(),
            "alice".to_string(),
            "alice".to_string(),
            0,
            0,
            state.subsonic_users.epoch("alice"),
        );
        let (status, _) = call(open_router(&state), "GET", "/subsonic/lastfm/callback?token=tok-old", None, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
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
        state.subsonic_users.seed_accounts_for_test(&[("ghost", Some("ghost-id"))]);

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

        let stored = state.subsonic_users.snapshot("music:ghost-id").await.expect("snapshot");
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
        set_api_proxy_users(&state, Vec::new());
        let mut headers = HeaderMap::new();
        headers.insert("host", "evil.example".parse().expect("host"));
        let auth_url = lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("connect");
        assert!(
            auth_url.contains("cb=http%3A%2F%2Fapi.example%3A8080%2Fapi%2Fv1%2Fsubsonic%2Flastfm%2Fcallback"),
            "{auth_url}"
        );
        assert!(!auth_url.contains("evil.example"), "{auth_url}");
    }

    #[tokio::test]
    async fn callback_url_keeps_the_proxy_subdirectory_and_adds_the_web_ui_path() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{\"token\":\"tok-media\"}")]).await;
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
                path: Some("/media".to_string()),
            }],
        );
        {
            let mut cfg = (**state.app_config.config.load()).clone();
            let web_ui = WebUiConfigDto { path: Some("/admin".to_string()), ..Default::default() };
            cfg.web_ui = Some((&web_ui).into());
            state.app_config.config.store(Arc::new(cfg));
        }
        let mut headers = HeaderMap::new();
        headers.insert("host", "evil.example".parse().expect("host"));
        let auth_url = lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("connect");
        assert!(
            auth_url.contains(
                "cb=https%3A%2F%2Fmusic.example%3A8443%2Fmedia%2Fadmin%2Fapi%2Fv1%2Fsubsonic%2Flastfm%2Fcallback"
            ),
            "{auth_url}"
        );
        assert_eq!(auth_url.matches("%2Fadmin%2F").count(), 1, "{auth_url}");
    }

    #[tokio::test]
    async fn callback_url_takes_the_first_forwarded_host_and_proto() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-host", "music.example, proxy.internal".parse().expect("forwarded host"));
        headers.insert("x-forwarded-proto", "https, http".parse().expect("forwarded proto"));
        assert_eq!(
            super::callback_url(&state, "alice", &headers),
            "https://music.example/api/v1/subsonic/lastfm/callback"
        );
    }

    #[tokio::test]
    async fn station_public_origin_prefers_request_host_over_the_bind_address() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        {
            let mut cfg = (**state.app_config.config.load()).clone();
            cfg.api.host = "127.0.0.1".to_string();
            cfg.api.port = 18080;
            state.app_config.config.store(Arc::new(cfg));
        }
        let mut headers = HeaderMap::new();
        headers.insert("host", "music.example".parse().expect("host"));
        assert_eq!(super::station_public_origin(&state, "alice", &headers), "http://music.example");

        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-host", "music.example".parse().expect("forwarded host"));
        headers.insert("x-forwarded-proto", "https".parse().expect("forwarded proto"));
        assert_eq!(super::station_public_origin(&state, "alice", &headers), "https://music.example");
    }

    #[tokio::test]
    async fn public_origin_falls_back_to_the_local_listener_without_headers() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let headers = HeaderMap::new();
        let origin = super::public_origin(&state, "alice", &headers);
        let expected = state.app_config.config.load().api.local_server_info().get_base_url();
        assert_eq!(origin, expected.trim_end_matches('/'));
        assert!(!origin.is_empty() && origin != "http://", "origin must name the local listener: {origin}");
    }

    #[tokio::test]
    async fn callback_after_disconnect_does_not_install_a_session() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(200, "{\"token\":\"tok-disc\"}"),
            MockResponse::new(200, "{\"session\":{\"name\":\"lfuser\",\"key\":\"lf-key-disc\"}}"),
        ])
        .await;
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let mut headers = HeaderMap::new();
        headers.insert("host", "tuliprox.example".parse().expect("host"));
        lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("connect");

        let (status, _) =
            call(open_router(&state), "DELETE", "/subsonic/users/alice/scrobbling/lastfm", None, None).await;
        assert_eq!(status, StatusCode::OK);

        let outcome = lastfm_callback_with_base(&state, "tok-disc", mock.url()).await;
        assert!(matches!(outcome, CallbackOutcome::BadRequest), "stale callback rejected");
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(stored.lastfm.is_none(), "disconnect-in-flight callback installed nothing");
    }

    #[tokio::test]
    async fn older_connect_finishing_last_does_not_overwrite_the_newer_one() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(200, "{\"token\":\"tok-first\"}"),
            MockResponse::new(200, "{\"token\":\"tok-second\"}"),
            MockResponse::new(200, "{\"session\":{\"name\":\"second\",\"key\":\"lf-key-2\"}}"),
            MockResponse::new(200, "{\"session\":{\"name\":\"first\",\"key\":\"lf-key-1\"}}"),
        ])
        .await;
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let mut headers = HeaderMap::new();
        headers.insert("host", "tuliprox.example".parse().expect("host"));
        lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("first connect");
        lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("second connect");

        let outcome = lastfm_callback_with_base(&state, "tok-second", mock.url()).await;
        assert!(matches!(outcome, CallbackOutcome::Connected(ref name) if name == "second"));
        let outcome = lastfm_callback_with_base(&state, "tok-first", mock.url()).await;
        assert!(matches!(outcome, CallbackOutcome::BadRequest), "older callback rejected");
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(
            stored.lastfm,
            Some(LastFmSessionData { session_key: "lf-key-2".to_string(), username: "second".to_string() })
        );
    }

    #[tokio::test]
    async fn head_callback_answers_405_and_keeps_the_pending_token() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        state.subsonic_users.store_lastfm_pending(
            "tok-head".to_string(),
            "alice".to_string(),
            "alice".to_string(),
            i64::MAX / 4,
            0,
            state.subsonic_users.epoch("alice"),
        );
        let (status, _) =
            call(open_router(&state), "HEAD", "/subsonic/lastfm/callback?token=tok-head", None, None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert!(
            state.subsonic_users.take_lastfm_pending("tok-head").is_some(),
            "HEAD must not consume the pending token"
        );
    }

    #[tokio::test]
    async fn callback_fails_when_lastfm_was_disabled_after_connect() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(200, "{\"token\":\"tok-dis\"}"),
            MockResponse::new(200, "{\"session\":{\"name\":\"lfuser\",\"key\":\"lf-key-dis\"}}"),
        ])
        .await;
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let mut headers = HeaderMap::new();
        headers.insert("host", "tuliprox.example".parse().expect("host"));
        lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("connect");
        {
            let mut cfg = (**state.app_config.config.load()).clone();
            if let Some(subsonic) = cfg.subsonic.as_mut() {
                subsonic.scrobbling.lastfm.enabled = false;
            }
            state.app_config.config.store(Arc::new(cfg));
        }
        let outcome = lastfm_callback_with_base(&state, "tok-dis", mock.url()).await;
        assert!(matches!(outcome, CallbackOutcome::Failed), "disabled Last.fm callback must fail");
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(stored.lastfm.is_none(), "disabled callback stored no session");
        assert_eq!(mock.request_count(), 1, "session exchange not attempted while disabled");
    }

    #[tokio::test]
    async fn callback_bound_to_a_stale_epoch_is_rejected_even_when_the_attempt_matches() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(200, "{\"token\":\"tok-e0\"}"),
            MockResponse::new(200, "{\"token\":\"tok-e1\"}"),
            MockResponse::new(200, "{\"session\":{\"name\":\"lfuser\",\"key\":\"lf-key-stale\"}}"),
        ])
        .await;
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        let mut headers = HeaderMap::new();
        headers.insert("host", "tuliprox.example".parse().expect("host"));
        let (_, old_epoch) = state.subsonic_users.begin_lastfm_auth("music:alice-id").await.expect("first begin");
        lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("first connect");
        state.subsonic_users.seed_accounts_for_test(&[]);
        state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id"))]);
        let (_, _) = state.subsonic_users.begin_lastfm_auth("music:alice-id").await.expect("second begin");
        lastfm_connect_with_base(&state, "alice", &headers, mock.url()).await.expect("second connect");
        let current_attempt =
            state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").lastfm_auth_attempt;
        state.subsonic_users.store_lastfm_pending(
            "tok-stale-epoch".to_string(),
            "music:alice-id".to_string(),
            "alice".to_string(),
            i64::MAX / 4,
            current_attempt,
            old_epoch,
        );
        let outcome = lastfm_callback_with_base(&state, "tok-stale-epoch", mock.url()).await;
        assert!(matches!(outcome, CallbackOutcome::BadRequest), "stale-epoch callback rejected");
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(stored.lastfm.is_none(), "stale-epoch callback installed nothing");
    }

    #[tokio::test]
    async fn user_key_comes_only_from_the_published_credentials() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        // The account map still carries Alice's old key, as it does
        // between publishing credentials without a music id and the
        // map sync right after.
        assert_eq!(super::user_key(&state, "alice").as_deref(), Some("music:alice-id"));
        let dto = ApiProxyConfigDto {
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
        state.app_config.set_api_proxy(ApiProxyConfig::from(&dto)).expect("api proxy stays valid");
        assert_eq!(
            super::user_key(&state, "alice"),
            None,
            "an account without a music id resolves no key from the stale account map"
        );
    }

    #[tokio::test]
    async fn status_projection_matches_fixed_state() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = test_state(dir.path(), "https://api.listenbrainz.org", false);
        set_credentials(&state).await;
        let (status, body) = call(open_router(&state), "GET", "/subsonic/users/alice/scrobbling", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "listenbrainz": { "configured": true },
                "lastfm": { "connected": true, "username": "lfuser" },
                "services": { "listenbrainz_enabled": true, "lastfm_enabled": true },
            })
        );
    }
}
