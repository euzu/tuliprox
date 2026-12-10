use crate::{
    api::{auth_middleware::ApiUserContext, model::AppState},
    model::AppConfig,
};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json, Router,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use tuliprox_repository::sync_repository::{
    self, IfNoneMatch, SyncClock, SyncError, SyncGetOutcome, SyncPutOutcome, SyncPutRequest, MAX_BLOB_BYTES,
};

pub const DEFAULT_SYNC_HOURLY_LIMIT: u32 = 1200;

const HOUR_BUCKET_SECS: i64 = 3600;
const SWEEP_INTERVAL: Duration = Duration::from_hours(24);
const SYNC_DIR_NAME: &str = "sync";

const HEADER_VAULT_TOKEN: &str = "x-vault-token";
const HEADER_SYNC_DEVICE: &str = "x-sync-device";
const HEADER_SYNC_LABEL: &str = "x-sync-label";
const HEADER_SYNC_REVOKE: &str = "x-sync-revoke";
const HEADER_PLAYER_APP: &str = "x-player-app";
const HEADER_VESPERTV_APP: &str = "x-vespertv-app";

const HEADER_SYNC_ERROR: HeaderName = HeaderName::from_static("x-sync-error");
const HEADER_SYNC_MAX_DEVICES: HeaderName = HeaderName::from_static("x-sync-max-devices");

#[derive(Debug, Default)]
struct RateLimitState {
    active_bucket: Option<i64>,
    counts: HashMap<String, u32>,
}

/// Fixed-window per-username hourly request limiter shared across all Sync routes.
///
/// Entries belonging to older hour buckets are dropped whenever the active bucket advances,
/// keeping memory bounded by the number of users active in the current hour.
#[derive(Debug)]
pub struct SyncRateLimiter {
    limit_per_hour: u32,
    state: Mutex<RateLimitState>,
}

impl SyncRateLimiter {
    #[must_use]
    pub fn new(limit_per_hour: u32) -> Self { Self { limit_per_hour, state: Mutex::new(RateLimitState::default()) } }

    /// Records one request for `username` at unix timestamp `now` and returns whether it is permitted.
    pub fn allow(&self, username: &str, now: i64) -> bool {
        if self.limit_per_hour == 0 {
            return false;
        }
        let bucket = now.div_euclid(HOUR_BUCKET_SECS);
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.active_bucket {
            None => guard.active_bucket = Some(bucket),
            Some(active) if bucket > active => {
                guard.active_bucket = Some(bucket);
                guard.counts.clear();
            }
            Some(_) => {}
        }
        if let Some(count) = guard.counts.get_mut(username) {
            if *count >= self.limit_per_hour {
                return false;
            }
            *count += 1;
        } else {
            guard.counts.insert(username.to_owned(), 1);
        }
        true
    }
}

/// Remembers which deprecated sync names a user already used, so each one warns once per user
/// instead of once per request.
#[derive(Debug, Default)]
pub struct SyncDeprecationLog {
    seen: Mutex<std::collections::HashSet<(String, &'static str)>>,
}

impl SyncDeprecationLog {
    fn warn_once(&self, username: &str, kind: &'static str, message: &str) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.insert((username.to_owned(), kind)) {
            log::warn!("{message} (user '{username}')");
        }
    }

    #[cfg(test)]
    fn warned(&self, username: &str, kind: &'static str) -> bool {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner).contains(&(username.to_owned(), kind))
    }
}

/// Per-router sync dependencies shared by the handlers. One instance is built per mount; the new
/// and deprecated mounts share one rate limiter and one deprecation log.
#[derive(Debug)]
pub struct SyncRouteState {
    limiter: Arc<SyncRateLimiter>,
    clock: SyncClock,
    deprecation_log: Arc<SyncDeprecationLog>,
    deprecated_mount: bool,
}

fn sync_storage_root(app_config: &AppConfig) -> PathBuf { app_config.resolve_storage_dir().join(SYNC_DIR_NAME) }

/// Reads an optional header, distinguishing absent/empty (`Ok(None)`) from non-UTF-8/non-visible-ASCII (`Err(400)`).
fn strict_optional_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, StatusCode> {
    let Some(value) = headers.get(name) else {
        return Ok(None);
    };
    let Ok(text) = value.to_str() else {
        return Err(StatusCode::BAD_REQUEST);
    };
    Ok((!text.is_empty()).then_some(text))
}

fn optional_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    strict_optional_header(headers, name).ok().flatten()
}

fn parse_if_none_match_headers(headers: &HeaderMap) -> Option<IfNoneMatch> {
    let combined = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    (!combined.is_empty()).then(|| sync_repository::parse_if_none_match(&combined)).flatten()
}

fn etag_header_value(version: u64) -> HeaderValue {
    HeaderValue::from_str(&sync_repository::format_etag(version)).unwrap_or_else(|_| HeaderValue::from_static("\"0\""))
}

fn insert_no_store(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

/// Enforces `player_features.sync` and the per-user hourly rate limit, returning the sync storage root.
/// The deprecated route mount and the deprecated app header keep working and warn once per user.
#[allow(clippy::result_large_err)]
fn authorize_sync(
    app_state: &AppState,
    api_user: &ApiUserContext,
    route_state: &SyncRouteState,
    headers: &HeaderMap,
    now: i64,
) -> Result<PathBuf, Response> {
    if !api_user.user.player_features.sync {
        return Err((StatusCode::FORBIDDEN, "feature_disabled").into_response());
    }
    if !route_state.limiter.allow(&api_user.user.username, now) {
        return Err(StatusCode::TOO_MANY_REQUESTS.into_response());
    }
    if route_state.deprecated_mount {
        route_state.deprecation_log.warn_once(
            &api_user.user.username,
            "route",
            "Deprecated sync route used: /me/vesper-sync; migrate to /me/sync",
        );
    }
    if let Some(app) = optional_header(headers, HEADER_PLAYER_APP) {
        log::debug!("Sync request from '{}' (X-Player-App: {app})", api_user.user.username);
    }
    if let Some(app_version) = optional_header(headers, HEADER_VESPERTV_APP) {
        log::debug!("Sync request from '{}' (X-VesperTV-App: {app_version})", api_user.user.username);
        route_state.deprecation_log.warn_once(
            &api_user.user.username,
            "header",
            "Deprecated sync header used: X-VesperTV-App; migrate to X-Player-App",
        );
    }
    Ok(sync_storage_root(&app_state.app_config))
}

fn map_sync_error(sync_id: &str, err: SyncError) -> Response {
    match err {
        SyncError::InvalidInput("slot") | SyncError::NotFound => StatusCode::NOT_FOUND.into_response(),
        SyncError::InvalidInput(_) => StatusCode::BAD_REQUEST.into_response(),
        SyncError::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        SyncError::WrongToken => StatusCode::FORBIDDEN.into_response(),
        SyncError::DeviceRemoved => {
            let mut resp = StatusCode::FORBIDDEN.into_response();
            resp.headers_mut().insert(HEADER_SYNC_ERROR, HeaderValue::from_static("device-removed"));
            resp
        }
        SyncError::DeviceLimit { max } => {
            let mut resp = StatusCode::FORBIDDEN.into_response();
            resp.headers_mut().insert(HEADER_SYNC_ERROR, HeaderValue::from_static("device-limit"));
            resp.headers_mut().insert(HEADER_SYNC_MAX_DEVICES, HeaderValue::from(max));
            resp
        }
        SyncError::Revoked => StatusCode::GONE.into_response(),
        SyncError::VersionMismatch { current_version } => {
            let mut resp = StatusCode::PRECONDITION_FAILED.into_response();
            resp.headers_mut().insert(header::ETAG, etag_header_value(current_version));
            resp
        }
        SyncError::StorageFull => StatusCode::INSUFFICIENT_STORAGE.into_response(),
        SyncError::Io(io_err) => {
            log::warn!("Sync I/O error for sync '{sync_id}': {io_err}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn get_sync(
    State(app_state): State<Arc<AppState>>,
    Extension(route_state): Extension<Arc<SyncRouteState>>,
    api_user: ApiUserContext,
    Path(sync_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let sync_root = match authorize_sync(&app_state, &api_user, &route_state, &headers, route_state.clock.now()) {
        Ok(root) => root,
        Err(resp) => return resp,
    };
    let device_id = match strict_optional_header(&headers, HEADER_SYNC_DEVICE) {
        Ok(device_id) => device_id,
        Err(status) => return status.into_response(),
    };
    let label = optional_header(&headers, HEADER_SYNC_LABEL);
    let if_none_match = parse_if_none_match_headers(&headers);

    match sync_repository::get(
        &sync_root,
        &sync_id,
        device_id,
        label,
        if_none_match,
        &route_state.clock,
        &app_state.app_config.file_locks,
    )
    .await
    {
        Ok(SyncGetOutcome::Found { version, blob }) => {
            let mut resp = (StatusCode::OK, blob).into_response();
            let resp_headers = resp.headers_mut();
            resp_headers.insert(header::ETAG, etag_header_value(version));
            resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
            insert_no_store(resp_headers);
            resp
        }
        Ok(SyncGetOutcome::NotModified { version }) => {
            let mut resp = StatusCode::NOT_MODIFIED.into_response();
            let resp_headers = resp.headers_mut();
            resp_headers.insert(header::ETAG, etag_header_value(version));
            insert_no_store(resp_headers);
            resp
        }
        Err(err) => map_sync_error(&sync_id, err),
    }
}

async fn put_sync(
    State(app_state): State<Arc<AppState>>,
    Extension(route_state): Extension<Arc<SyncRouteState>>,
    api_user: ApiUserContext,
    Path(sync_id): Path<String>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let sync_root = match authorize_sync(&app_state, &api_user, &route_state, &headers, route_state.clock.now()) {
        Ok(root) => root,
        Err(resp) => return resp,
    };
    if let Err(err) = sync_repository::validate_sync_id(&sync_id) {
        return map_sync_error(&sync_id, err);
    }
    let Some(token) = optional_header(&headers, HEADER_VAULT_TOKEN) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let Err(err) = sync_repository::validate_token(token) {
        return map_sync_error(&sync_id, err);
    }
    let Some(expected_version) =
        optional_header(&headers, header::IF_MATCH.as_str()).and_then(sync_repository::parse_etag)
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let body = match Bytes::from_request(request, &app_state).await {
        Ok(bytes) => bytes,
        Err(rejection) => {
            return if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                StatusCode::PAYLOAD_TOO_LARGE.into_response()
            } else {
                StatusCode::BAD_REQUEST.into_response()
            };
        }
    };
    let revoke = optional_header(&headers, HEADER_SYNC_REVOKE) == Some("1");
    // An unreadable device header becomes an invalid id, so the repository rejects it with 400 only after the
    // token, revoked and version checks, the same order as a malformed ASCII device id.
    let device_id =
        if revoke { None } else { strict_optional_header(&headers, HEADER_SYNC_DEVICE).unwrap_or(Some("")) };
    let label = optional_header(&headers, HEADER_SYNC_LABEL);

    match sync_repository::put(
        &sync_root,
        &sync_id,
        SyncPutRequest {
            token,
            device_id,
            label,
            expected_version,
            revoke,
            created_by: &api_user.user.username,
            blob: &body,
        },
        &route_state.clock,
        &app_state.app_config.file_locks,
    )
    .await
    {
        Ok(SyncPutOutcome { version, .. }) => {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            let resp_headers = resp.headers_mut();
            resp_headers.insert(header::ETAG, etag_header_value(version));
            insert_no_store(resp_headers);
            resp
        }
        Err(err) => map_sync_error(&sync_id, err),
    }
}

async fn delete_sync(
    State(app_state): State<Arc<AppState>>,
    Extension(route_state): Extension<Arc<SyncRouteState>>,
    api_user: ApiUserContext,
    Path(sync_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let sync_root = match authorize_sync(&app_state, &api_user, &route_state, &headers, route_state.clock.now()) {
        Ok(root) => root,
        Err(resp) => return resp,
    };
    let Some(token) = optional_header(&headers, HEADER_VAULT_TOKEN) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    match sync_repository::delete_sync(
        &sync_root,
        &sync_id,
        token,
        &route_state.clock,
        &app_state.app_config.file_locks,
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => map_sync_error(&sync_id, err),
    }
}

async fn delete_sync_own_device(
    State(app_state): State<Arc<AppState>>,
    Extension(route_state): Extension<Arc<SyncRouteState>>,
    api_user: ApiUserContext,
    Path(sync_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let sync_root = match authorize_sync(&app_state, &api_user, &route_state, &headers, route_state.clock.now()) {
        Ok(root) => root,
        Err(resp) => return resp,
    };
    let Some(token) = optional_header(&headers, HEADER_VAULT_TOKEN) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(Some(device_id)) = strict_optional_header(&headers, HEADER_SYNC_DEVICE) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    match sync_repository::free_device(
        &sync_root,
        &sync_id,
        token,
        device_id,
        &route_state.clock,
        &app_state.app_config.file_locks,
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => map_sync_error(&sync_id, err),
    }
}

async fn get_sync_devices(
    State(app_state): State<Arc<AppState>>,
    Extension(route_state): Extension<Arc<SyncRouteState>>,
    api_user: ApiUserContext,
    Path(sync_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let sync_root = match authorize_sync(&app_state, &api_user, &route_state, &headers, route_state.clock.now()) {
        Ok(root) => root,
        Err(resp) => return resp,
    };
    let Some(token) = optional_header(&headers, HEADER_VAULT_TOKEN) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let device_id = optional_header(&headers, HEADER_SYNC_DEVICE);

    match sync_repository::list_devices(
        &sync_root,
        &sync_id,
        token,
        device_id,
        &route_state.clock,
        &app_state.app_config.file_locks,
    )
    .await
    {
        Ok(device_list) => {
            let mut resp = Json(device_list).into_response();
            insert_no_store(resp.headers_mut());
            resp
        }
        Err(err) => map_sync_error(&sync_id, err),
    }
}

async fn delete_sync_device_slot(
    State(app_state): State<Arc<AppState>>,
    Extension(route_state): Extension<Arc<SyncRouteState>>,
    api_user: ApiUserContext,
    Path((sync_id, slot)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let sync_root = match authorize_sync(&app_state, &api_user, &route_state, &headers, route_state.clock.now()) {
        Ok(root) => root,
        Err(resp) => return resp,
    };
    if let Err(err) = sync_repository::validate_sync_id(&sync_id) {
        return map_sync_error(&sync_id, err);
    }
    if let Err(err) = sync_repository::validate_device_slot(&slot) {
        return map_sync_error(&sync_id, err);
    }
    let Some(token) = optional_header(&headers, HEADER_VAULT_TOKEN) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    match sync_repository::remove_device(
        &sync_root,
        &sync_id,
        token,
        &slot,
        &route_state.clock,
        &app_state.app_config.file_locks,
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => map_sync_error(&sync_id, err),
    }
}

/// Builds the `/me/sync` and deprecated `/me/vesper-sync` sub-routers over one shared rate limiter
/// and deprecation log, so both mounts serve the same data under the same limits.
pub fn me_sync_api_routers() -> (Router<Arc<AppState>>, Router<Arc<AppState>>) {
    me_sync_api_routers_with_limit_clock_log(
        DEFAULT_SYNC_HOURLY_LIMIT,
        SyncClock::system,
        Arc::new(SyncDeprecationLog::default()),
    )
}

#[cfg(test)]
fn me_sync_api_router_with_limit_and_clock(limit_per_hour: u32, clock: SyncClock) -> Router<Arc<AppState>> {
    me_sync_api_router_for_mount(
        Arc::new(SyncRateLimiter::new(limit_per_hour)),
        clock,
        Arc::new(SyncDeprecationLog::default()),
        false,
    )
}

fn me_sync_api_routers_with_limit_clock_log(
    limit_per_hour: u32,
    make_clock: impl Fn() -> SyncClock,
    deprecation_log: Arc<SyncDeprecationLog>,
) -> (Router<Arc<AppState>>, Router<Arc<AppState>>) {
    let limiter = Arc::new(SyncRateLimiter::new(limit_per_hour));
    (
        me_sync_api_router_for_mount(Arc::clone(&limiter), make_clock(), Arc::clone(&deprecation_log), false),
        me_sync_api_router_for_mount(limiter, make_clock(), deprecation_log, true),
    )
}

fn me_sync_api_router_for_mount(
    limiter: Arc<SyncRateLimiter>,
    clock: SyncClock,
    deprecation_log: Arc<SyncDeprecationLog>,
    deprecated_mount: bool,
) -> Router<Arc<AppState>> {
    Router::new()
        .route("/{id}", axum::routing::get(get_sync).put(put_sync).delete(delete_sync))
        .route("/{id}/device", axum::routing::delete(delete_sync_own_device))
        .route("/{id}/devices", axum::routing::get(get_sync_devices))
        .route("/{id}/devices/{slot}", axum::routing::delete(delete_sync_device_slot))
        .layer(DefaultBodyLimit::max(MAX_BLOB_BYTES))
        .layer(Extension(Arc::new(SyncRouteState { limiter, clock, deprecation_log, deprecated_mount })))
}

async fn run_sync_sweep_with_clock(app_config: &AppConfig, clock: &SyncClock) {
    let root = sync_storage_root(app_config);
    match sync_repository::sweep_expired(&root, clock, &app_config.file_locks).await {
        Ok(stats) => {
            log::debug!(
                "Sync sweep completed: scanned={}, removed_expired={}, removed_orphan_blobs={}",
                stats.scanned,
                stats.removed_expired,
                stats.removed_orphan_blobs,
            );
        }
        Err(err) => {
            log::warn!("Sync sweep failed for {}: {err}", root.display());
        }
    }
    app_config.file_locks.prune_unused_locks().await;
}

/// Executes one Sync sweep cycle at unix timestamp `now` and prunes unused file locks.
#[cfg(test)]
async fn run_sync_sweep_once(app_config: &AppConfig, now: i64) {
    run_sync_sweep_with_clock(app_config, &SyncClock::fixed(now)).await;
}

/// Spawns the daily background sweep of expired Sync directories and orphan files.
pub(in crate::api) fn exec_sync_sweep(app_config: &Arc<AppConfig>, cancel: &CancellationToken) {
    let app_config = Arc::clone(app_config);
    let cancel = cancel.clone();
    tokio::spawn(async move {
        loop {
            run_sync_sweep_with_clock(&app_config, &SyncClock::system()).await;
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(SWEEP_INTERVAL) => {}
            }
        }
    });
}

#[cfg(test)]
#[allow(clippy::similar_names, clippy::too_many_lines)]
mod tests {
    use super::*;
    use crate::{
        api::{endpoints::v1_api::v1_api_register as real_v1_api_register, model::create_test_app_state},
        auth::create_jwt_api_user,
        model::{ApiProxyConfig, Config, ConfigSource, ConfigTarget, SourcesConfig},
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use shared::model::{
        ApiProxyConfigDto, PlayerFeaturesDto, ProxyUserCredentialsDto, TargetUserDto, UserId, WebAuthConfigDto,
        WebUiConfigDto,
    };
    use std::{
        net::SocketAddr,
        sync::atomic::{AtomicI64, Ordering},
    };
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_repository::sync_repository::{
        device_hash_hex, sync_dir_name, SyncDeviceList, DEVICE_IDLE_SECS, MIN_BLOB_BYTES, SYNC_RETENTION_SECS,
        SYNC_TOUCH_SECS,
    };

    const VALID_SYNC_ID: &str = "sync_0123456789abcdef012345";
    const UNKNOWN_SYNC_ID: &str = "unknown_0123456789abcdef0123";
    const VALID_TOKEN: &str = "vault_token_0123456789abcdef0123456789";
    const WRONG_TOKEN: &str = "wrong_token_0123456789abcdef0123456789";
    const DEVICE_A: &str = "device_alpha_0123456789";
    const DEVICE_B: &str = "device_bravo_0123456789";
    const LABEL_A: &str = "sealed_device_label_alpha_0123456789abcdef012345";

    struct TestEnv {
        _dir: TempDir,
        app_state: Arc<AppState>,
        alice_token: String, // sync: true
        bob_token: String,   // sync: true
        carol_token: String, // sync: false
    }

    fn mock_peer() -> axum::extract::connect_info::MockConnectInfo<SocketAddr> {
        axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)))
    }

    fn v1_api_register(
        web_auth_enabled: bool,
        app_state: &Arc<AppState>,
        web_ui_path: &str,
    ) -> axum::Router<Arc<AppState>> {
        real_v1_api_register(web_auth_enabled, app_state, web_ui_path).layer(mock_peer())
    }

    fn setup_test_env() -> TestEnv {
        let dir = TempDir::new().unwrap();
        let web_auth_dto = WebAuthConfigDto {
            enabled: true,
            issuer: "test".to_string(),
            secret: "test-secret".to_string(),
            ..Default::default()
        };
        let web_ui_dto =
            WebUiConfigDto { enabled: true, auth: Some(web_auth_dto), user_ui_enabled: true, ..Default::default() };
        let config = Config {
            storage_dir: dir.path().to_string_lossy().to_string(),
            web_ui: Some((&web_ui_dto).into()),
            ..Default::default()
        };
        let app_state = create_test_app_state(config);
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.storage_path = dir.path().to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }

        let target = Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "main".into(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: Vec::new(),
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        let sources = SourcesConfig {
            inputs: Vec::new(),
            sources: vec![ConfigSource { inputs: Vec::new(), targets: vec![Arc::clone(&target)] }],
            ..Default::default()
        };
        app_state.app_config.sources.store(Arc::new(sources));

        let api_proxy_dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: true,
                        max_connections: 5,
                        player_features: Some(PlayerFeaturesDto { sync: Some(true), ..Default::default() }),
                        ..Default::default()
                    },
                    ProxyUserCredentialsDto {
                        username: "bob".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: true,
                        max_connections: 2,
                        player_features: Some(PlayerFeaturesDto { sync: Some(true), ..Default::default() }),
                        ..Default::default()
                    },
                    ProxyUserCredentialsDto {
                        username: "carol".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: true,
                        max_connections: 2,
                        player_features: Some(PlayerFeaturesDto { sync: Some(false), ..Default::default() }),
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&api_proxy_dto);
        for tu in &mut api_proxy.user {
            for cred in &mut tu.credentials {
                Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).unwrap();

        let web_auth = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        let alice_token = create_jwt_api_user(&web_auth, "alice", UserId::api("alice")).unwrap();
        let bob_token = create_jwt_api_user(&web_auth, "bob", UserId::api("bob")).unwrap();
        let carol_token = create_jwt_api_user(&web_auth, "carol", UserId::api("carol")).unwrap();

        TestEnv { _dir: dir, app_state, alice_token, bob_token, carol_token }
    }

    fn make_blob(fill: u8, len: usize) -> Vec<u8> { vec![fill; len] }

    #[tokio::test]
    async fn auth_missing_returns_401_and_feature_disabled_returns_403_on_all_routes() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let slot = "0123456789abcdef0123456789abcdef";

        let routes = [
            ("GET", format!("/api/v1/me/sync/{VALID_SYNC_ID}")),
            ("PUT", format!("/api/v1/me/sync/{VALID_SYNC_ID}")),
            ("DELETE", format!("/api/v1/me/sync/{VALID_SYNC_ID}")),
            ("DELETE", format!("/api/v1/me/sync/{VALID_SYNC_ID}/device")),
            ("GET", format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices")),
            ("DELETE", format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices/{slot}")),
        ];

        for (method, uri) in &routes {
            let unauth_req = Request::builder().method(*method).uri(uri).body(Body::empty()).unwrap();
            let unauth_res = app.clone().oneshot(unauth_req).await.unwrap();
            assert_eq!(unauth_res.status(), StatusCode::UNAUTHORIZED, "unauthenticated {method} {uri}");

            let disabled_req = Request::builder()
                .method(*method)
                .uri(uri)
                .header("Authorization", format!("Bearer {}", env.carol_token))
                .body(Body::empty())
                .unwrap();
            let disabled_res = app.clone().oneshot(disabled_req).await.unwrap();
            assert_eq!(disabled_res.status(), StatusCode::FORBIDDEN, "feature disabled {method} {uri}");
            let body = to_bytes(disabled_res.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], b"feature_disabled", "feature disabled body for {method} {uri}");
        }
    }

    #[tokio::test]
    async fn full_sync_lifecycle_flow() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));

        let blob_v1 = make_blob(0xA1, 64);
        let blob_v2 = make_blob(0xB2, 96);
        let blob_revoke = make_blob(0xC3, 48);

        // 1. PUT If-Match "0" -> 204 ETag "1" + Cache-Control: no-store
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .header("X-Sync-Device", DEVICE_A)
                    .header("X-Sync-Label", LABEL_A)
                    .header("X-VesperTV-App", "1.2.3")
                    .body(Body::from(blob_v1.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::NO_CONTENT);
        assert_eq!(create_res.headers().get(header::ETAG).unwrap(), "\"1\"");
        assert_eq!(create_res.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");

        // 2. GET (from DEVICE_B) -> 200 blob + ETag "1" + octet-stream + no-store
        let get_v1_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.bob_token))
                    .header("X-Sync-Device", DEVICE_B)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_v1_res.status(), StatusCode::OK);
        assert_eq!(get_v1_res.headers().get(header::ETAG).unwrap(), "\"1\"");
        assert_eq!(get_v1_res.headers().get(header::CONTENT_TYPE).unwrap(), "application/octet-stream");
        assert_eq!(get_v1_res.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
        let get_v1_body = to_bytes(get_v1_res.into_body(), MAX_BLOB_BYTES).await.unwrap();
        assert_eq!(&get_v1_body[..], blob_v1.as_slice());

        // 3. GET If-None-Match "1" -> 304 + ETag "1" + no-store
        let get_304_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Sync-Device", DEVICE_A)
                    .header("If-None-Match", "\"1\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_304_res.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(get_304_res.headers().get(header::ETAG).unwrap(), "\"1\"");
        assert_eq!(get_304_res.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
        let get_304_body = to_bytes(get_304_res.into_body(), 1024).await.unwrap();
        assert_eq!(&get_304_body[..], b"");

        // 4. PUT If-Match "1" -> 204 ETag "2"
        let update_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"1\"")
                    .header("X-Sync-Device", DEVICE_A)
                    .body(Body::from(blob_v2.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(update_res.status(), StatusCode::NO_CONTENT);
        assert_eq!(update_res.headers().get(header::ETAG).unwrap(), "\"2\"");
        assert_eq!(update_res.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");

        // 5. Stale PUT If-Match "1" -> 412 ETag "2"
        let stale_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"1\"")
                    .body(Body::from(blob_v2.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_res.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(stale_res.headers().get(header::ETAG).unwrap(), "\"2\"");

        // 6. PUT on unknown id with If-Match "3" -> 412 ETag "0"
        let unknown_cas_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{UNKNOWN_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"3\"")
                    .body(Body::from(blob_v2.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_cas_res.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(unknown_cas_res.headers().get(header::ETAG).unwrap(), "\"0\"");

        // 7. Wrong token -> 403 without X-Sync-Error
        let wrong_token_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", WRONG_TOKEN)
                    .header("If-Match", "\"2\"")
                    .body(Body::from(blob_v2))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_token_res.status(), StatusCode::FORBIDDEN);
        assert_eq!(wrong_token_res.headers().get(HEADER_SYNC_ERROR), None);

        // 8. GET devices -> 200 JSON with you=true for caller (DEVICE_A), you=false for DEVICE_B
        let devices_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("X-Sync-Device", DEVICE_A)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(devices_res.status(), StatusCode::OK);
        assert_eq!(devices_res.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
        let devices_body = to_bytes(devices_res.into_body(), 64 * 1024).await.unwrap();
        let list: SyncDeviceList = serde_json::from_slice(&devices_body).unwrap();
        assert_eq!(list.max, 0);
        assert_eq!(list.idle, DEVICE_IDLE_SECS);
        assert_eq!(list.devices.len(), 2);

        let hash_a = device_hash_hex(DEVICE_A);
        let hash_b = device_hash_hex(DEVICE_B);
        let entry_a = list.devices.iter().find(|d| d.id == hash_a).unwrap();
        let entry_b = list.devices.iter().find(|d| d.id == hash_b).unwrap();
        assert!(entry_a.you);
        assert_eq!(entry_a.label.as_deref(), Some(LABEL_A));
        assert!(!entry_b.you);
        assert_eq!(entry_b.label, None);

        // 9. DELETE devices/<hash_b> -> 204
        let remove_b_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices/{hash_b}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(remove_b_res.status(), StatusCode::NO_CONTENT);

        // 10. Removed device's GET -> 403 + X-Sync-Error: device-removed
        let removed_get_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.bob_token))
                    .header("X-Sync-Device", DEVICE_B)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(removed_get_res.status(), StatusCode::FORBIDDEN);
        assert_eq!(removed_get_res.headers().get(HEADER_SYNC_ERROR).unwrap(), "device-removed");

        // 11. DELETE devices/not-hex -> 404
        let invalid_slot_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices/not-hex"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid_slot_res.status(), StatusCode::NOT_FOUND);

        // 12. Revoke PUT (X-Sync-Revoke: 1) -> 204 ETag "3"
        let revoke_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"2\"")
                    .header("X-Sync-Device", DEVICE_A)
                    .header("X-Sync-Revoke", "1")
                    .body(Body::from(blob_revoke.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoke_res.status(), StatusCode::NO_CONTENT);
        assert_eq!(revoke_res.headers().get(header::ETAG).unwrap(), "\"3\"");

        // 13. Later PUT -> 410 Gone
        let put_after_revoke_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"3\"")
                    .body(Body::from(blob_revoke))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_after_revoke_res.status(), StatusCode::GONE);

        // 14. GET devices after revoke -> 410 Gone
        let devices_after_revoke_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(devices_after_revoke_res.status(), StatusCode::GONE);

        // 15. DELETE /{id} -> 204
        let delete_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(delete_res.status(), StatusCode::NO_CONTENT);

        // 16. GET after DELETE -> 404
        let get_deleted_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_deleted_res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn body_bounds_invalid_sync_id_and_header_edge_cases() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));

        // Body over MAX_BLOB_BYTES -> 413
        let oversized = make_blob(0x11, MAX_BLOB_BYTES + 1);
        let res_413 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .body(Body::from(oversized))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_413.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Body of 28 bytes (MIN_BLOB_BYTES - 1) -> 400
        let too_small = make_blob(0x22, MIN_BLOB_BYTES - 1);
        let res_28 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .body(Body::from(too_small))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_28.status(), StatusCode::BAD_REQUEST);

        // Invalid sync id -> 400
        let res_bad_id = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/me/sync/short_id")
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_bad_id.status(), StatusCode::BAD_REQUEST);

        // Missing If-Match -> 400; missing token -> 400
        let min_blob = make_blob(0x33, MIN_BLOB_BYTES);
        let res_no_if_match = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .body(Body::from(min_blob.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_no_if_match.status(), StatusCode::BAD_REQUEST);

        let res_no_token = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("If-Match", "\"0\"")
                    .body(Body::from(min_blob))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_no_token.status(), StatusCode::BAD_REQUEST);

        // Exact MAX_BLOB_BYTES succeeds (204), proving DefaultBodyLimit is raised above Axum's 2 MiB default
        let max_blob = make_blob(0x44, MAX_BLOB_BYTES);
        let res_max = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .header("X-Sync-Device", DEVICE_A)
                    .body(Body::from(max_blob))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_max.status(), StatusCode::NO_CONTENT);
        assert_eq!(res_max.headers().get(header::ETAG).unwrap(), "\"1\"");

        // Unparsable If-None-Match is treated as absent -> 200 OK
        let req_bad_inm = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
            .header("Authorization", format!("Bearer {}", env.alice_token))
            .header("If-None-Match", "\"not-a-number\"")
            .body(Body::empty())
            .unwrap();
        let res_bad_inm = app.clone().oneshot(req_bad_inm).await.unwrap();
        assert_eq!(res_bad_inm.status(), StatusCode::OK);

        // DELETE /{id}/device frees own slot without blocking future GETs
        let free_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/device"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("X-Sync-Device", DEVICE_A)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(free_res.status(), StatusCode::NO_CONTENT);

        let devices_after_free = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(devices_after_free.status(), StatusCode::OK);
        let list_bytes = to_bytes(devices_after_free.into_body(), 4096).await.unwrap();
        let list: SyncDeviceList = serde_json::from_slice(&list_bytes).unwrap();
        assert_eq!(list.devices, Vec::new());
    }

    #[tokio::test]
    async fn rate_limit_enforces_injected_limit_per_username_and_rolls_over_buckets() {
        let env = setup_test_env();
        let clock_now = Arc::new(AtomicI64::new(1_799_999_999));
        let clock_handle = Arc::clone(&clock_now);
        let clock = SyncClock::custom(move || clock_handle.load(Ordering::SeqCst));
        let app = Router::new()
            .nest("/api/v1/me/sync", me_sync_api_router_with_limit_and_clock(2, clock))
            .layer(mock_peer())
            .with_state(Arc::clone(&env.app_state));

        for attempt in 1..=2 {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                        .header("Authorization", format!("Bearer {}", env.alice_token))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "attempt {attempt} should reach repository");
        }

        // Third request for alice -> 429
        let third_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(third_res.status(), StatusCode::TOO_MANY_REQUESTS);

        // Bob has an independent bucket -> still allowed
        let bob_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.bob_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bob_res.status(), StatusCode::NOT_FOUND);

        // Advance fixed clock across hour boundary: route-level window rolls over deterministically.
        clock_now.store(1_800_000_000, Ordering::SeqCst);
        let rollover_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rollover_res.status(), StatusCode::NOT_FOUND);

        // Direct bucket rollover check with explicit `now` (no sleep)
        let limiter = SyncRateLimiter::new(2);
        assert!(limiter.allow("alice", 100));
        assert!(limiter.allow("alice", 3599));
        assert!(!limiter.allow("alice", 3599));
        assert!(limiter.allow("bob", 3599));
        // Next hour bucket drops stale entries and resets alice's counter
        assert!(limiter.allow("alice", 3600));
        assert_eq!(limiter.state.lock().unwrap().counts.len(), 1);
    }

    #[tokio::test]
    async fn sweep_once_removes_expired_sync_and_keeps_active_sync() {
        let env = setup_test_env();
        let root = sync_storage_root(&env.app_state.app_config);
        let locks = &env.app_state.app_config.file_locks;
        let blob = make_blob(0x55, MIN_BLOB_BYTES);

        sync_repository::put(
            &root,
            VALID_SYNC_ID,
            SyncPutRequest {
                token: VALID_TOKEN,
                device_id: None,
                label: None,
                expected_version: 0,
                revoke: false,
                created_by: "alice",
                blob: &blob,
            },
            &SyncClock::fixed(1_000),
            locks,
        )
        .await
        .unwrap();

        sync_repository::put(
            &root,
            UNKNOWN_SYNC_ID,
            SyncPutRequest {
                token: VALID_TOKEN,
                device_id: None,
                label: None,
                expected_version: 0,
                revoke: false,
                created_by: "alice",
                blob: &blob,
            },
            &SyncClock::fixed(5_000),
            locks,
        )
        .await
        .unwrap();

        let sweep_time = 1_000 + SYNC_RETENTION_SECS + SYNC_TOUCH_SECS;
        run_sync_sweep_once(&env.app_state.app_config, sweep_time).await;

        assert!(!root.join(sync_dir_name(VALID_SYNC_ID)).exists());
        assert!(root.join(sync_dir_name(UNKNOWN_SYNC_ID)).exists());
    }

    #[test]
    fn error_mapping_covers_device_limit_storage_full_and_io() {
        let limit_res = map_sync_error(VALID_SYNC_ID, SyncError::DeviceLimit { max: 5 });
        assert_eq!(limit_res.status(), StatusCode::FORBIDDEN);
        assert_eq!(limit_res.headers().get(HEADER_SYNC_ERROR).unwrap(), "device-limit");
        assert_eq!(limit_res.headers().get(HEADER_SYNC_MAX_DEVICES).unwrap(), "5");

        let full_res = map_sync_error(VALID_SYNC_ID, SyncError::StorageFull);
        assert_eq!(full_res.status(), StatusCode::INSUFFICIENT_STORAGE);

        let io_res = map_sync_error(VALID_SYNC_ID, SyncError::Io(std::io::Error::other("disk error")));
        assert_eq!(io_res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn put_missing_token_with_oversized_body_returns_400() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let oversized = make_blob(0x11, MAX_BLOB_BYTES + 1);

        let res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("If-Match", "\"0\"")
                    .body(Body::from(oversized))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn put_valid_headers_with_oversized_body_returns_empty_413() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let oversized = make_blob(0x11, MAX_BLOB_BYTES + 1);

        let res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .body(Body::from(oversized))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = to_bytes(res.into_body(), 1024).await.unwrap();
        assert!(body.is_empty(), "413 body must be empty, got {body:?}");
    }

    #[tokio::test]
    async fn non_utf8_sync_device_header_returns_400_on_get_and_put() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let blob = make_blob(0x61, MIN_BLOB_BYTES);

        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .body(Body::from(blob.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::NO_CONTENT);

        // Non-UTF-8 X-Sync-Device on GET -> 400
        let mut get_bad = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
            .header("Authorization", format!("Bearer {}", env.alice_token))
            .body(Body::empty())
            .unwrap();
        get_bad.headers_mut().insert(HEADER_SYNC_DEVICE, HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap());
        let get_bad_res = app.clone().oneshot(get_bad).await.unwrap();
        assert_eq!(get_bad_res.status(), StatusCode::BAD_REQUEST);

        // Non-UTF-8 X-Sync-Device on PUT -> 400
        let mut put_bad = Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
            .header("Authorization", format!("Bearer {}", env.alice_token))
            .header("X-Vault-Token", VALID_TOKEN)
            .header("If-Match", "\"1\"")
            .body(Body::from(blob.clone()))
            .unwrap();
        put_bad.headers_mut().insert(HEADER_SYNC_DEVICE, HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap());
        let put_bad_res = app.clone().oneshot(put_bad).await.unwrap();
        assert_eq!(put_bad_res.status(), StatusCode::BAD_REQUEST);

        // The token is checked before the device header, so a wrong token wins over a non-UTF-8 device.
        let mut put_wrong_token = Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
            .header("Authorization", format!("Bearer {}", env.alice_token))
            .header("X-Vault-Token", "wrong_token_0123456789_abcdefghijkl")
            .header("If-Match", "\"1\"")
            .body(Body::from(blob.clone()))
            .unwrap();
        put_wrong_token.headers_mut().insert(HEADER_SYNC_DEVICE, HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap());
        let put_wrong_token_res = app.clone().oneshot(put_wrong_token).await.unwrap();
        assert_eq!(put_wrong_token_res.status(), StatusCode::FORBIDDEN);
        assert_eq!(put_wrong_token_res.headers().get(HEADER_SYNC_ERROR), None);

        // Non-UTF-8 X-Sync-Device on DELETE /{id}/device -> 400
        let mut del_bad = Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/device"))
            .header("Authorization", format!("Bearer {}", env.alice_token))
            .header("X-Vault-Token", VALID_TOKEN)
            .body(Body::empty())
            .unwrap();
        del_bad.headers_mut().insert(HEADER_SYNC_DEVICE, HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap());
        let del_bad_res = app.clone().oneshot(del_bad).await.unwrap();
        assert_eq!(del_bad_res.status(), StatusCode::BAD_REQUEST);

        // Non-UTF-8 X-Sync-Device stays ignored on GET /{id}/devices -> 200
        let mut list_bad = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices"))
            .header("Authorization", format!("Bearer {}", env.alice_token))
            .header("X-Vault-Token", VALID_TOKEN)
            .body(Body::empty())
            .unwrap();
        list_bad.headers_mut().insert(HEADER_SYNC_DEVICE, HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap());
        let list_bad_res = app.clone().oneshot(list_bad).await.unwrap();
        assert_eq!(list_bad_res.status(), StatusCode::OK);

        // Empty X-Sync-Device counts as absent -> 200 on GET, 204 on PUT
        let get_empty_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header(HEADER_SYNC_DEVICE, "")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_empty_res.status(), StatusCode::OK);

        let put_empty_res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"1\"")
                    .header(HEADER_SYNC_DEVICE, "")
                    .body(Body::from(blob))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_empty_res.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn put_revoke_and_non_revoke_device_validation_precedence() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let blob = make_blob(0x62, MIN_BLOB_BYTES);

        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .body(Body::from(blob.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::NO_CONTENT);

        // Non-revoke PUT with wrong token and malformed device -> 403 (token checked first)
        let wrong_tok_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", WRONG_TOKEN)
                    .header("If-Match", "\"1\"")
                    .header(HEADER_SYNC_DEVICE, "bad!")
                    .body(Body::from(blob.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_tok_res.status(), StatusCode::FORBIDDEN);

        // Non-revoke PUT with right token, right version and malformed device -> 400
        let bad_dev_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"1\"")
                    .header(HEADER_SYNC_DEVICE, "bad!")
                    .body(Body::from(blob.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_dev_res.status(), StatusCode::BAD_REQUEST);

        // Revoke PUT with malformed device -> 204
        let revoke_res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"1\"")
                    .header(HEADER_SYNC_REVOKE, "1")
                    .header(HEADER_SYNC_DEVICE, "bad!")
                    .body(Body::from(blob))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoke_res.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn delete_device_slot_on_revoked_sync_returns_410() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let blob = make_blob(0x63, MIN_BLOB_BYTES);

        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .header(HEADER_SYNC_DEVICE, DEVICE_A)
                    .body(Body::from(blob.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::NO_CONTENT);

        let revoke_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"1\"")
                    .header(HEADER_SYNC_REVOKE, "1")
                    .body(Body::from(blob))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoke_res.status(), StatusCode::NO_CONTENT);

        let slot_a = device_hash_hex(DEVICE_A);
        let del_slot_res = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}/devices/{slot_a}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_slot_res.status(), StatusCode::GONE);
    }

    #[test]
    fn rate_limiter_ignores_older_bucket_and_rolls_over_forward() {
        let limiter = SyncRateLimiter::new(2);
        assert!(limiter.allow("alice", 3600));
        assert!(limiter.allow("alice", 3700));
        assert!(!limiter.allow("alice", 3700));

        // Older bucket must not move active_bucket backward or reset counts.
        assert!(!limiter.allow("alice", 100));
        assert!(!limiter.allow("alice", 3701));

        // Normal forward rollover resets the window.
        assert!(limiter.allow("alice", 7200));
    }

    #[tokio::test]
    async fn if_none_match_supports_list_weak_and_wildcard() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let blob = make_blob(0x71, MIN_BLOB_BYTES);

        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .body(Body::from(blob))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::NO_CONTENT);

        // Comma-separated list containing weak tag matching version 1 -> 304
        let list_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("If-None-Match", "\"99\", W/\"1\", \"2\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(list_res.headers().get(header::ETAG).unwrap(), "\"1\"");

        // Wildcard `*` matches any existing sync -> 304
        let wildcard_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("If-None-Match", "*")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wildcard_res.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(wildcard_res.headers().get(header::ETAG).unwrap(), "\"1\"");

        // Comma inside quotes is not split -> 200 OK
        let quoted_comma_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("If-None-Match", "\"1,2\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(quoted_comma_res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn if_none_match_combines_multiple_header_lines() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let blob = make_blob(0x72, MIN_BLOB_BYTES);

        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .body(Body::from(blob))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::NO_CONTENT);

        // Two separate If-None-Match header lines ("99" and W/"1") on version 1 -> 304, same as one line.
        let multi_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("If-None-Match", "\"99\"")
                    .header("If-None-Match", "W/\"1\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(multi_res.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(multi_res.headers().get(header::ETAG).unwrap(), "\"1\"");

        let single_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("If-None-Match", "\"99\", W/\"1\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(single_res.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(single_res.headers().get(header::ETAG).unwrap(), "\"1\"");
    }

    #[tokio::test]
    async fn put_samples_clock_under_lock_and_returns_412_etag_0_after_expiry() {
        let env = setup_test_env();
        let base_now = 1_800_000_000i64;
        let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let call_count_handle = Arc::clone(&call_count);
        let clock = SyncClock::custom(move || {
            let idx = call_count_handle.fetch_add(1, Ordering::SeqCst);
            if idx <= 1 {
                // First request (create) and second request's rate limiter sample: before expiry.
                base_now
            } else {
                // Repository sample under the lock on the second request: past expiry.
                base_now + SYNC_RETENTION_SECS + SYNC_TOUCH_SECS
            }
        });
        let app = Router::new()
            .nest("/api/v1/me/sync", me_sync_api_router_with_limit_and_clock(10, clock))
            .layer(mock_peer())
            .with_state(Arc::clone(&env.app_state));
        let blob = make_blob(0x73, MIN_BLOB_BYTES);

        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .body(Body::from(blob.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::NO_CONTENT);

        let expired_put_res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"1\"")
                    .body(Body::from(blob))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(expired_put_res.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(expired_put_res.headers().get(header::ETAG).unwrap(), "\"0\"");
    }

    #[tokio::test]
    async fn sync_old_and_new_routes_serve_same_data() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));
        let blob = make_blob(0xD4, 64);

        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"0\"")
                    .header("X-Sync-Device", DEVICE_A)
                    .header("X-Sync-Label", LABEL_A)
                    .header("X-Player-App", "vespertv/1.2.3")
                    .body(Body::from(blob.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::NO_CONTENT);
        assert_eq!(create_res.headers().get(header::ETAG).unwrap(), "\"1\"");

        // The deprecated mount reads the same sync written through the new mount.
        let old_mount_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/vesper-sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.bob_token))
                    .header("X-Sync-Device", DEVICE_B)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(old_mount_res.status(), StatusCode::OK);
        assert_eq!(old_mount_res.headers().get(header::ETAG).unwrap(), "\"1\"");
        let old_mount_body = to_bytes(old_mount_res.into_body(), 1024).await.unwrap();
        assert_eq!(&old_mount_body[..], &blob[..]);

        // The deprecated mount writes the next version; the new mount sees it.
        let blob_v2 = make_blob(0xE5, 32);
        let update_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/me/vesper-sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-Vault-Token", VALID_TOKEN)
                    .header("If-Match", "\"1\"")
                    .header("X-Sync-Device", DEVICE_A)
                    .body(Body::from(blob_v2.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(update_res.status(), StatusCode::NO_CONTENT);
        assert_eq!(update_res.headers().get(header::ETAG).unwrap(), "\"2\"");

        let new_mount_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.bob_token))
                    .header("X-Sync-Device", DEVICE_B)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(new_mount_res.status(), StatusCode::OK);
        let new_mount_body = to_bytes(new_mount_res.into_body(), 1024).await.unwrap();
        assert_eq!(&new_mount_body[..], &blob_v2[..]);
    }

    #[tokio::test]
    async fn sync_deprecated_mount_keeps_feature_gate_and_old_header() {
        let env = setup_test_env();
        let app = v1_api_register(true, &env.app_state, "").with_state(Arc::clone(&env.app_state));

        let disabled_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/vesper-sync/{VALID_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.carol_token))
                    .header("X-VesperTV-App", "1.2.3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disabled_res.status(), StatusCode::FORBIDDEN);
        let disabled_body = to_bytes(disabled_res.into_body(), 1024).await.unwrap();
        assert_eq!(&disabled_body[..], b"feature_disabled");

        // Old app header on the new mount: accepted (404 for the unknown sync, not a header error).
        let old_header_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{UNKNOWN_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-VesperTV-App", "1.2.3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(old_header_res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn deprecated_names_warn_once_per_user() {
        let env = setup_test_env();
        let deprecation_log = Arc::new(SyncDeprecationLog::default());
        let (sync_router, deprecated_router) = me_sync_api_routers_with_limit_clock_log(
            10,
            || SyncClock::fixed(1_799_999_999),
            Arc::clone(&deprecation_log),
        );
        let app = Router::new()
            .nest("/api/v1/me/sync", sync_router)
            .nest("/api/v1/me/vesper-sync", deprecated_router)
            .layer(mock_peer())
            .with_state(Arc::clone(&env.app_state));

        // Old mount request: route warning for alice, none for bob, no header warning yet.
        let old_mount_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/vesper-sync/{UNKNOWN_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(old_mount_res.status(), StatusCode::NOT_FOUND);
        assert!(deprecation_log.warned("alice", "route"));
        assert!(!deprecation_log.warned("alice", "header"));
        assert!(!deprecation_log.warned("bob", "route"));

        // Old header on the new mount: header warning for alice.
        let old_header_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{UNKNOWN_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .header("X-VesperTV-App", "1.2.3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(old_header_res.status(), StatusCode::NOT_FOUND);
        assert!(deprecation_log.warned("alice", "header"));

        // New names only: no warnings for bob.
        let new_names_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{UNKNOWN_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.bob_token))
                    .header("X-Player-App", "vespertv/1.2.3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(new_names_res.status(), StatusCode::NOT_FOUND);
        assert!(!deprecation_log.warned("bob", "route"));
        assert!(!deprecation_log.warned("bob", "header"));
    }

    #[tokio::test]
    async fn sync_mounts_share_one_rate_limiter() {
        let env = setup_test_env();
        let (sync_router, deprecated_router) = me_sync_api_routers_with_limit_clock_log(
            2,
            || SyncClock::fixed(1_799_999_999),
            Arc::new(SyncDeprecationLog::default()),
        );
        let app = Router::new()
            .nest("/api/v1/me/sync", sync_router)
            .nest("/api/v1/me/vesper-sync", deprecated_router)
            .layer(mock_peer())
            .with_state(Arc::clone(&env.app_state));

        for (label, uri) in [
            ("new mount", format!("/api/v1/me/sync/{UNKNOWN_SYNC_ID}")),
            ("deprecated mount", format!("/api/v1/me/vesper-sync/{UNKNOWN_SYNC_ID}")),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(uri)
                        .header("Authorization", format!("Bearer {}", env.alice_token))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{label} must pass the shared limiter");
        }

        let third_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/me/sync/{UNKNOWN_SYNC_ID}"))
                    .header("Authorization", format!("Bearer {}", env.alice_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(third_res.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}
