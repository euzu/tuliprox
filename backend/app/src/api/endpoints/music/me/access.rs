use super::super::subsonic::{
    auth::SubsonicUser,
    params::SubsonicParams,
    response::{SubsonicError, SubsonicErrorCode},
    SubsonicRequest,
};
use crate::{
    api::{
        auth_middleware::ApiUserContext,
        model::{AppState, MusicView, UserStateData, UserStateError, MAX_PLAYLIST_ENTRIES, MAX_PLAY_QUEUE_ENTRIES},
    },
    auth::{create_cover_access_token_with_scope, scope, Fingerprint},
};
use axum::{
    extract::{rejection::JsonRejection, Extension},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use shared::{
    model::{MusicErrorDto, MusicPageDto},
    utils::sanitize_sensitive_info,
};
use std::{collections::HashMap, net::SocketAddr, sync::Arc};

pub(super) const DEFAULT_LIMIT: usize = 50;
/// Fixed Subsonic client name of the Web player. Its now
/// playing row rides under this name, separate from a REST
/// client that reports without a client name.
pub(super) const WEB_PLAYER_CLIENT_NAME: &str = "tuliprox-web";
/// Most edits one ops batch may carry, for both queue and
/// playlist batches. A larger batch answers the limit error
/// before anything expands or applies.
pub(super) const MAX_OPS_PER_BATCH: usize = 64;
/// Most expanded track ids one queue batch retains across all
/// its source expansions; identical sources share one expansion.
pub(super) const MAX_RETAINED_SOURCE_IDS: usize = 2 * MAX_PLAY_QUEUE_ENTRIES;
/// Most expanded track ids one playlist batch retains across all
/// its source expansions.
pub(super) const MAX_RETAINED_PLAYLIST_SOURCE_IDS: usize = 2 * MAX_PLAYLIST_ENTRIES;
pub(super) const MAX_LIMIT: usize = 500;
pub(super) const DAY_MS: i64 = 24 * 60 * 60 * 1000;
pub(super) const QUICK_PICKS_CAP: usize = 20;
pub(super) const LISTEN_AGAIN_CAP: usize = 12;
pub(super) const FORGOTTEN_CAP: usize = 20;
pub(super) const RECENTLY_ADDED_CAP: usize = 12;
pub(super) const HOME_GENRES_CAP: usize = 12;

pub(super) type Params = HashMap<String, String>;

pub(super) fn error_response(status: StatusCode, code: &str) -> Response {
    (status, Json(MusicErrorDto { error: code.to_string(), retry_after_secs: None })).into_response()
}

/// 429 answer carrying the wait in the body and the `Retry-After`
/// header, like the stream switch cooldown answers.
pub(super) fn too_many_requests(retry_after_secs: u64) -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(MusicErrorDto { error: "rate_limited".to_string(), retry_after_secs: Some(retry_after_secs) }),
    )
        .into_response();
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(retry_after_secs));
    response
}

pub(super) fn bad_request(code: &str) -> Response { error_response(StatusCode::BAD_REQUEST, code) }

pub(super) fn not_found() -> Response { error_response(StatusCode::NOT_FOUND, "not_found") }

pub(super) fn music_not_available() -> Response { error_response(StatusCode::NOT_FOUND, "music_not_available") }

/// The current unix time in milliseconds.
pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

/// Parses `offset` (default 0) and `limit` (default 50, maximum
/// 500). A limit of 0 or a malformed value answers 400.
#[allow(clippy::result_large_err)]
pub(super) fn parse_paging(params: &Params) -> Result<(usize, usize), Response> {
    let offset = match params.get("offset") {
        Some(raw) => raw.parse::<usize>().map_err(|_| bad_request("invalid_offset"))?,
        None => 0,
    };
    let limit = match params.get("limit") {
        Some(raw) => {
            let parsed: usize = raw.parse().map_err(|_| bad_request("invalid_limit"))?;
            if parsed == 0 {
                return Err(bad_request("invalid_limit"));
            }
            parsed.min(MAX_LIMIT)
        }
        None => DEFAULT_LIMIT,
    };
    Ok((offset, limit))
}

/// Parses the artist albums page: `albums_offset` (default 0)
/// and `albums_limit` (default and maximum 500), independent of
/// the top-tracks page `offset` and `limit` carry.
#[allow(clippy::result_large_err)]
pub(super) fn parse_albums_paging(params: &Params) -> Result<(usize, usize), Response> {
    let offset = match params.get("albums_offset") {
        Some(raw) => raw.parse::<usize>().map_err(|_| bad_request("invalid_offset"))?,
        None => 0,
    };
    let limit = match params.get("albums_limit") {
        Some(raw) => {
            let parsed: usize = raw.parse().map_err(|_| bad_request("invalid_limit"))?;
            if parsed == 0 {
                return Err(bad_request("invalid_limit"));
            }
            parsed.min(MAX_LIMIT)
        }
        None => MAX_LIMIT,
    };
    Ok((offset, limit))
}

/// Parses `sort` against the allowed values of one endpoint.
#[allow(clippy::result_large_err)]
pub(super) fn parse_sort<'a>(params: &'a Params, allowed: &[&str], default: &'a str) -> Result<&'a str, Response> {
    match params.get("sort") {
        Some(raw) if allowed.contains(&raw.as_str()) => Ok(raw.as_str()),
        Some(_) => Err(bad_request("invalid_sort")),
        None => Ok(default),
    }
}

/// Parses the `seed` of a random album page. A missing seed mints
/// a fresh one that the answer carries back, so the next page asks
/// for the same shuffle; a malformed seed answers 400.
#[allow(clippy::result_large_err)]
pub(super) fn parse_seed(params: &Params) -> Result<u64, Response> {
    match params.get("seed") {
        Some(raw) => raw.parse::<u64>().map_err(|_| bad_request("invalid_seed")),
        None => Ok(fastrand::u64(..)),
    }
}

/// One page slice of a full ordered list, with the pre-page total.
pub(super) fn page_of<T: Clone + PartialEq>(items: &[T], offset: usize, limit: usize) -> MusicPageDto<T> {
    MusicPageDto { items: items.iter().skip(offset).take(limit).cloned().collect(), total: items.len(), seed: None }
}

/// The resolved music access of one request: the state key and
/// incarnation captured for the read, plus the target view. The
/// view travels with its index snapshot, so one answer never mixes
/// two snapshots.
pub(crate) struct MusicAccess {
    pub(super) key: String,
    pub(super) epoch: u64,
    pub view: Arc<MusicView>,
}

/// Whether the user may browse music: the `music` player feature
/// is on, the account carries a music id that no other account
/// shares, and the user's target has a visible music catalog.
pub(crate) async fn music_access(state: &AppState, api_user: &ApiUserContext) -> Option<MusicAccess> {
    if !api_user.user.player_features.music {
        return None;
    }
    let key = api_user.user.music_state_key()?;
    if state.subsonic_users.blocked_usernames_for_key(&key).is_some() {
        return None;
    }
    let epoch = state.subsonic_users.epoch(&key);
    let index = state.music_index.load();
    let view = state.music_view(&api_user.target.name, index).await;
    if view.is_empty() {
        return None;
    }
    Some(MusicAccess { key, epoch, view })
}

/// Whether music browsing is available to the user, for the
/// `capabilities.music` flag.
pub(crate) async fn music_available(state: &AppState, api_user: &ApiUserContext) -> bool {
    music_access(state, api_user).await.is_some()
}

#[allow(clippy::result_large_err)]
pub(super) async fn resolve_access(state: &AppState, api_user: &ApiUserContext) -> Result<MusicAccess, Response> {
    music_access(state, api_user).await.ok_or_else(music_not_available)
}

/// Projects one answer out of the stored state inside the epoch
/// read, so the closure borrows the state and only the answer
/// clones out. A lost incarnation answers not available.
#[allow(clippy::result_large_err)]
pub(super) async fn read_projection<T>(
    state: &AppState,
    access: &MusicAccess,
    project: impl FnOnce(&UserStateData) -> T,
) -> Result<T, Response> {
    match state.subsonic_users.read_if_epoch(&access.key, access.epoch, project).await {
        Ok(Some(value)) => Ok(value),
        Ok(None) | Err(UserStateError::Stale | UserStateError::Retired) => Err(music_not_available()),
        Err(err) => {
            log::warn!("music user state load failed: {err}");
            Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))
        }
    }
}

/// Issuer name of admin media tokens minted without web auth
/// (local setup mode), where no account exists to recheck.
pub(super) const ADMIN_LOCAL_ISSUER: &str = "local";

/// The token subject of the admin music API for one target and
/// issuing web user. The media routes rebuild the same subject
/// from the `s` and `u` parameters, which carry the target name
/// and the issuer, then recheck that the issuer still holds the
/// admin read permission.
pub(super) fn admin_music_subject(target_name: &str, issuer: &str) -> String {
    format!("admin-music:{target_name}:{issuer}")
}

/// The issuing web username of one admin request, or the local
/// sentinel when the request carries no verified claims.
/// Authenticated issuers carry the `user:` kind prefix so an
/// account named `local` can never read as the local-mode issuer.
pub(super) fn admin_issuer_name(claims: Option<&Extension<crate::api::auth_middleware::VerifiedClaims>>) -> String {
    claims.map_or_else(|| ADMIN_LOCAL_ISSUER.to_string(), |extension| format!("user:{}", extension.0 .0.username))
}

/// One resolved read access for the shared browse handlers: the
/// target view, the epoch access of a user request (absent for the
/// admin API, which projects over an empty state), the media token
/// subject and scope, and the cover minter.
pub(super) struct MusicReadAccess {
    pub(super) view: Arc<MusicView>,
    pub(super) access: Option<MusicAccess>,
    pub(super) empty: UserStateData,
    pub(super) subject: String,
    pub(super) stream_scope: &'static str,
    pub(super) cover: CoverCtx,
}

#[allow(clippy::result_large_err)]
pub(super) async fn user_read_access(
    state: &AppState,
    api_user: &ApiUserContext,
    uri: &Uri,
) -> Result<MusicReadAccess, Response> {
    let access = resolve_access(state, api_user).await?;
    let subject = access.key.clone();
    let cover = CoverCtx::new(state, &access, uri);
    let view = Arc::clone(&access.view);
    Ok(MusicReadAccess {
        view,
        access: Some(access),
        empty: UserStateData::default(),
        subject,
        stream_scope: scope::MUSIC_STREAM,
        cover,
    })
}

/// The admin read access of one target: the same view the user
/// routes build, without any user state. A target without visible
/// music answers 404; an empty catalog still serves empty lists.
#[allow(clippy::result_large_err)]
pub(super) async fn admin_read_access(
    state: &AppState,
    target_name: &str,
    issuer: &str,
    uri: &Uri,
) -> Result<MusicReadAccess, Response> {
    if !state.app_config.target_has_music(target_name) {
        return Err(music_not_available());
    }
    let index = state.music_index.load();
    let view = state.music_view(target_name, index).await;
    let subject = admin_music_subject(target_name, issuer);
    let cover = CoverCtx::from_subject(
        state,
        &subject,
        target_name.to_string(),
        Some(issuer.to_string()),
        scope::ADMIN_MUSIC_COVER,
        uri,
    );
    Ok(MusicReadAccess {
        view,
        access: None,
        empty: UserStateData::default(),
        subject,
        stream_scope: scope::ADMIN_MUSIC_STREAM,
        cover,
    })
}

/// Projects one answer out of the state of a read access: inside
/// the epoch read for a user, over the empty state for the admin.
#[allow(clippy::result_large_err)]
pub(super) async fn read_access_projection<T>(
    state: &AppState,
    access: &MusicReadAccess,
    project: impl FnOnce(&UserStateData) -> T,
) -> Result<T, Response> {
    match &access.access {
        Some(user_access) => read_projection(state, user_access, project).await,
        None => Ok(project(&access.empty)),
    }
}

pub(super) fn forbidden() -> Response { error_response(StatusCode::FORBIDDEN, "forbidden") }

/// The media base path of one request: the part before the last
/// anchor in the request path plus the media mount of that API, so
/// minted URLs keep the server base path (for example a configured
/// `web_ui.path` that itself contains `/me/music`). The later
/// anchor wins, so a base path that contains the other API segment
/// never hijacks user URLs into the admin mount or back.
pub(super) fn media_base_from_path(path: &str) -> String {
    let admin = path.rfind("/api/v1/admin/music/");
    let user = path.rfind("/api/v1/me/music");
    match (admin, user) {
        (Some(admin_pos), Some(user_pos)) if user_pos > admin_pos => {
            format!("{}/api/v1/music", &path[..user_pos])
        }
        (Some(admin_pos), _) => format!("{}/api/v1/admin-music", &path[..admin_pos]),
        (None, Some(user_pos)) => format!("{}/api/v1/music", &path[..user_pos]),
        (None, None) => "/api/v1/music".to_string(),
    }
}

/// Percent-encodes one path segment. Unreserved bytes stay literal.
pub(super) fn encode_path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(char::from(byte)),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

pub(super) fn encode_query_value(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// The values needed to mint cover URLs for one request: the token
/// secret, the token subject (the user music key, or the admin
/// target subject), its public subject handle, and the media base
/// of the request path. Minted URLs are memoized per cover id for
/// the request, so a page of tracks on one cover mints its token once.
pub(super) struct CoverCtx {
    pub(super) secret: [u8; 32],
    pub(super) subject: String,
    pub(super) subject_handle: String,
    /// Issuing username for admin cover URLs (`u` parameter);
    /// `None` on user URLs, which bind the music key instead.
    pub(super) issuer_param: Option<String>,
    pub(super) cover_scope: &'static str,
    pub(super) media_base: String,
    pub(super) minted: std::sync::Mutex<HashMap<String, String>>,
}

impl CoverCtx {
    pub(super) fn new(state: &AppState, access: &MusicAccess, uri: &Uri) -> Self {
        Self::from_subject(
            state,
            &access.key,
            tuliprox_core::model::music_state_subject_handle(&access.key),
            None,
            scope::MUSIC_COVER,
            uri,
        )
    }

    fn from_subject(
        state: &AppState,
        subject: &str,
        subject_param: String,
        issuer_param: Option<String>,
        cover_scope: &'static str,
        uri: &Uri,
    ) -> Self {
        Self {
            secret: state.app_config.access_token_secret,
            subject: subject.to_string(),
            subject_handle: subject_param,
            issuer_param,
            cover_scope,
            media_base: media_base_from_path(uri.path()),
            minted: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Bucketed cover URL at size 300 for one cover id. The token
    /// binds only the subject and the cover id, never the size, so
    /// the UI picks other sizes by replacing `size`.
    pub(super) fn cover_url(&self, cover_id: &str) -> String {
        let mut minted = self.minted.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(url) = minted.get(cover_id) {
            return url.clone();
        }
        let token = create_cover_access_token_with_scope(&self.secret, self.cover_scope, &self.subject, cover_id);
        let issuer = self
            .issuer_param
            .as_deref()
            .map_or_else(String::new, |issuer| format!("&u={}", encode_query_value(issuer)));
        let url = format!(
            "{}/cover/{}?s={}&size=300&token={}{}",
            self.media_base,
            encode_path_segment(cover_id),
            encode_query_value(&self.subject_handle),
            token,
            issuer
        );
        minted.insert(cover_id.to_string(), url.clone());
        url
    }

    pub(super) fn url_for(&self, cover_id: Option<&str>) -> Option<String> { cover_id.map(|id| self.cover_url(id)) }
}

/// Subsonic handler parameters from ordered name and value pairs.
/// Repeated names keep their order, like the `/rest` query parsing.
pub(super) fn subsonic_params(pairs: &[(&str, &str)]) -> SubsonicParams {
    let mut query = String::new();
    for (name, value) in pairs {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(&encode_query_value(name));
        query.push('=');
        query.push_str(&encode_query_value(value));
    }
    SubsonicParams::from_query_and_body(Some(&query), None)
}

/// One Subsonic handler call of the requesting JWT user, built from
/// the same access snapshot as the browse reads. The write handlers
/// commit through the per-user store under this key and epoch.
pub(super) fn jwt_subsonic_request(
    state: Arc<AppState>,
    access: &MusicAccess,
    api_user: &ApiUserContext,
    params: SubsonicParams,
) -> SubsonicRequest {
    let headers = HeaderMap::new();
    let fingerprint = Fingerprint::from_headers_and_addr(&headers, SocketAddr::from(([127, 0, 0, 1], 0)));
    SubsonicRequest {
        state,
        params,
        web_adapter: true,
        user: Some(SubsonicUser {
            username: api_user.user.username.clone(),
            credentials: Arc::clone(&api_user.user),
            target: Arc::clone(&api_user.target),
            key: access.key.clone(),
            epoch: access.epoch,
        }),
        index: access.view.index_arc(),
        view: Arc::clone(&access.view),
        headers,
        fingerprint,
        method: Method::GET,
    }
}

/// Answers one Subsonic handler error as a JSON API error: unknown
/// or invisible ids 404, a lost incarnation 403, bad parameters 400.
pub(super) fn subsonic_error_response(err: SubsonicError) -> Response {
    let SubsonicError { code, message, internal, .. } = err;
    if internal {
        log::warn!("music user state write failed: {}", sanitize_sensitive_info(&message));
        error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
    } else if code == SubsonicErrorCode::NotFound.code() {
        not_found()
    } else if code == SubsonicErrorCode::Conflict.code() {
        error_response(StatusCode::CONFLICT, "queue_superseded")
    } else if code == SubsonicErrorCode::NotAuthorized.code() {
        forbidden()
    } else if code == SubsonicErrorCode::MissingParameter.code() {
        bad_request("missing_parameter")
    } else {
        log::warn!("music write handler rejected the request: {}", sanitize_sensitive_info(&message));
        bad_request("invalid_request")
    }
}

/// Answers one per-user store error like the Subsonic handlers: a
/// lost incarnation 403, a limit 400 with its message, other
/// failures 500 without internal detail.
pub(super) fn store_error_response(err: UserStateError) -> Response {
    match err {
        UserStateError::NotFound => not_found(),
        UserStateError::Stale | UserStateError::Retired => forbidden(),
        UserStateError::Superseded => error_response(StatusCode::CONFLICT, "queue_superseded"),
        UserStateError::PlaylistSuperseded => error_response(StatusCode::CONFLICT, "playlist_superseded"),
        UserStateError::PositionSuperseded => error_response(StatusCode::CONFLICT, "position_superseded"),
        UserStateError::InvalidPosition => bad_request("invalid_position"),
        UserStateError::Limit(message) => bad_request(&message),
        UserStateError::Io(message) => {
            log::warn!("music user state write failed: {}", sanitize_sensitive_info(&message));
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

/// One queue write conflict: the error code plus the stored
/// position version at the moment of the refusal, so the caller
/// can adopt it and retry instead of staying stuck on its own
/// newer acknowledgement after a restart.
pub(super) fn queue_conflict_response(code: &str, position_version: Option<u64>) -> Response {
    match position_version {
        Some(version) => {
            (StatusCode::CONFLICT, Json(serde_json::json!({ "error": code, "position_version": version })))
                .into_response()
        }
        None => error_response(StatusCode::CONFLICT, code),
    }
}

/// Records the position version one queue write closure refused
/// against, for its conflict answer.
pub(super) fn capture_position_version(captured: &Arc<std::sync::Mutex<Option<u64>>>, version: u64) {
    let mut slot = captured.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(version);
}

/// The position version one queue write closure captured, if any.
pub(super) fn captured_position_version(captured: &Arc<std::sync::Mutex<Option<u64>>>) -> Option<u64> {
    *captured.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Unpacks one JSON body, or answers 400 with a fixed code.
#[allow(clippy::result_large_err)]
pub(super) fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    body.map(|Json(value)| value).map_err(|_| bad_request("invalid_body"))
}
