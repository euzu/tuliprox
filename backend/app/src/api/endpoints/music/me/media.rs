use super::{
    super::subsonic::{
        auth::SubsonicUser,
        media,
        params::SubsonicParams,
        response::{SubsonicError, SubsonicErrorCode},
        SubsonicRequest,
    },
    access::{admin_music_subject, error_response, subsonic_params, ADMIN_LOCAL_ISSUER},
    radio::{admin_media_radio, media_radio},
};
use crate::{
    api::{
        auth_middleware::{can_api_user_access, ApiUserAccess},
        model::{AppState, MusicView},
    },
    auth::{scope, verify_bound_access_token, Fingerprint},
    repository::{
        evaluate_network_access, log_network_access_allowed_geoip_unavailable, log_network_access_denied,
        NetworkAccessDecision,
    },
};
use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
    routing::MethodFilter,
    Router,
};
use shared::utils::sanitize_sensitive_info;
use std::{net::SocketAddr, sync::Arc};

/// One media error with the media response headers. Stream and
/// cover responses never cache publicly and never send the token
/// URL as a referrer.
pub(super) fn media_error(status: StatusCode, code: &str) -> Response {
    let mut response = error_response(status, code);
    let headers = response.headers_mut();
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
    response
}

/// One Subsonic media handler error as a media error: not found
/// 404, not authorized 403, bad parameters 400.
pub(super) fn media_subsonic_error(err: SubsonicError) -> Response {
    let SubsonicError { code, message, .. } = err;
    if code == SubsonicErrorCode::NotFound.code() {
        media_error(StatusCode::NOT_FOUND, "not_found")
    } else if code == SubsonicErrorCode::NotAuthorized.code() {
        media_error(StatusCode::FORBIDDEN, "forbidden")
    } else if code == SubsonicErrorCode::MissingParameter.code() {
        media_error(StatusCode::BAD_REQUEST, "missing_parameter")
    } else {
        log::warn!("music media handler rejected the request: {}", sanitize_sensitive_info(&message));
        media_error(StatusCode::BAD_REQUEST, "invalid_request")
    }
}

/// Percent-decodes one URI path segment. Query decoding differs:
/// a plus in a path segment stays a plus.
pub(super) fn decode_path_segment(segment: &str) -> String {
    if !segment.is_ascii() {
        return segment.to_string();
    }
    let bytes = segment.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &segment[index + 1..index + 3];
            if hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    decoded.push(byte);
                    index += 3;
                    continue;
                }
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Whether one value has the shape of a subject handle: 32
/// lowercase hex chars. Anything else never reaches the lookup.
pub(super) fn valid_subject_handle(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The user a media token resolves to, with the target view of the
/// token subject. The subject is the music state key, so only an
/// account that still holds that key can match; a deleted and
/// recreated account with a new key has a new handle and never
/// verifies its old tokens.
pub(super) struct MediaUser {
    pub(super) user: SubsonicUser,
    pub(super) view: Arc<MusicView>,
}

#[allow(clippy::result_large_err)]
pub(super) async fn resolve_media_user(
    state: &Arc<AppState>,
    handle: &str,
    token: &str,
    token_scope: &str,
    resource: &str,
    headers: &HeaderMap,
    addr: SocketAddr,
) -> Result<MediaUser, Response> {
    let Some((key, username)) = state.subsonic_users.account_for_handle(handle) else {
        return Err(media_error(StatusCode::UNAUTHORIZED, "unauthorized"));
    };
    let secret = &state.app_config.access_token_secret;
    if !verify_bound_access_token(token, secret, token_scope, &key, resource) {
        return Err(media_error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let Some((credentials, target)) = state.app_config.get_target_for_username(&username) else {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    };
    if credentials.music_state_key().as_ref() != Some(&key) {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    // The token proved the subject; the account itself must still
    // be allowed, with the same checks the Subsonic stream uses.
    // The Player API check is the predicate the authenticated
    // issuance routes run, so a revoked Player API access stops
    // redemption of already issued URLs as well.
    let loaded = state.app_config.config.load();
    let player_api_allowed = can_api_user_access(loaded.web_ui.as_ref(), &credentials, ApiUserAccess::PlayerApi);
    if credentials.permission_denied(&state.app_config) || !player_api_allowed || !credentials.player_features.music {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let fingerprint = Fingerprint::from_headers_and_addr(headers, addr);
    let checked = fingerprint.trusted_ip.map_or_else(String::new, |ip| ip.to_string());
    let shown = if checked.is_empty() { "unknown" } else { checked.as_str() };
    let policy = state.app_config.get_geoip_unavailable_policy();
    match evaluate_network_access(&credentials, &checked, &state.geoip, policy) {
        NetworkAccessDecision::Allowed => {}
        NetworkAccessDecision::AllowedGeoIpUnavailable => {
            log_network_access_allowed_geoip_unavailable(&credentials.username, shown);
        }
        NetworkAccessDecision::Denied(reason) => {
            log_network_access_denied(&credentials.username, shown, reason.as_str());
            return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
        }
    }
    if state.subsonic_users.blocked_usernames_for_key(&key).is_some() {
        log::warn!(
            "music media token denied for '{}': accounts share the music key",
            sanitize_sensitive_info(&credentials.username)
        );
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let epoch = state.subsonic_users.epoch(&key);
    let index = state.music_index.load();
    let view = state.music_view(&target.name, index).await;
    let user = SubsonicUser { username: credentials.username.clone(), credentials, target, key, epoch };
    Ok(MediaUser { user, view })
}

/// The username admin playback streams count under. It names no
/// configured account, so it never collides with a user session.
pub(super) const ADMIN_MUSIC_USERNAME: &str = "tuliprox-admin-music";

/// The `s`, `u` and `token` values of one admin media request:
/// the target name, the issuing username (local sentinel when
/// absent) and the bound token. Target names carry no length
/// cap here; the config accepts what it accepts and the lookup
/// below answers for unknown names.
pub(super) fn admin_media_params(query: &SubsonicParams) -> Option<(String, String, String)> {
    let target_name = query.get("s").filter(|value| !value.is_empty())?.to_string();
    let issuer = query
        .get("u")
        .filter(|value| !value.is_empty())
        .map_or_else(|| ADMIN_LOCAL_ISSUER.to_string(), ToString::to_string);
    let token = query.get("token").filter(|token| !token.is_empty())?.to_string();
    Some((target_name, issuer, token))
}

/// Whether the issuing web user still exists and still holds the
/// playlist read permission the admin routes required at mint
/// time. Local-mode tokens (no account) skip the recheck.
pub(super) fn admin_issuer_still_allowed(state: &AppState, issuer: &str) -> bool {
    use shared::model::permission::Permission;
    if issuer == ADMIN_LOCAL_ISSUER {
        return true;
    }
    // Only the authenticated issuer kind follows the live account
    // checks; any other bare issuer string fails closed.
    let Some(username) = issuer.strip_prefix("user:") else {
        return false;
    };
    let loaded = state.app_config.config.load();
    if let Some(live) = loaded
        .web_ui
        .as_ref()
        .and_then(|ui| ui.auth.as_ref())
        .and_then(|auth| auth.resolve_permissions_if_known(username))
    {
        return live.contains(Permission::PlaylistRead);
    }
    match state.app_config.get_user_credentials(username) {
        Some(credentials) => {
            !credentials.permission_denied(&state.app_config)
                && tuliprox_core::model::api_user_permissions(&credentials.player_features)
                    .contains(Permission::PlaylistRead)
        }
        None => false,
    }
}

/// Resolves one admin media token to the synthetic admin user of
/// its target. The token binds the admin subject of the target
/// and issuer plus the resource under an admin scope, so a user
/// token never verifies here and an admin token never verifies
/// on the user media routes. A revoked or deleted issuer fails
/// the live permission recheck.
#[allow(clippy::result_large_err)]
pub(super) async fn resolve_admin_media_user(
    state: &Arc<AppState>,
    target_name: &str,
    issuer: &str,
    token: &str,
    token_scope: &str,
    resource: &str,
) -> Result<MediaUser, Response> {
    let subject = admin_music_subject(target_name, issuer);
    let secret = &state.app_config.access_token_secret;
    if !verify_bound_access_token(token, secret, token_scope, &subject, resource) {
        return Err(media_error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    if !admin_issuer_still_allowed(state, issuer) {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let Some(target) = state.app_config.sources.load().get_target_by_name(target_name).cloned() else {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    };
    if !state.app_config.target_has_music(target_name) {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let mut credentials = tuliprox_core::model::ProxyUserCredentials::default();
    credentials.username = ADMIN_MUSIC_USERNAME.to_string();
    credentials.max_connections = 10_000;
    credentials.player_features = tuliprox_core::model::PlayerFeatures { music: true, ..Default::default() };
    let credentials = Arc::new(credentials);
    let index = state.music_index.load();
    let view = state.music_view(target_name, index).await;
    let user = SubsonicUser { username: ADMIN_MUSIC_USERNAME.to_string(), credentials, target, key: subject, epoch: 0 };
    Ok(MediaUser { user, view })
}

/// Reads the parts the media routes need from the raw request,
/// like the Subsonic dispatch does: headers, peer address and the
/// media id as the last path segment.
pub(super) fn media_parts(
    parts: &axum::http::request::Parts,
) -> (String, SubsonicParams, HeaderMap, Fingerprint, Method) {
    let addr = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0), |info| info.0);
    let fingerprint = Fingerprint::from_headers_and_addr(&parts.headers, addr);
    let params = SubsonicParams::from_query_and_body(parts.uri.query(), None);
    let id = decode_path_segment(parts.uri.path().rsplit('/').next().unwrap_or_default());
    (id, params, parts.headers.clone(), fingerprint, parts.method.clone())
}

/// Builds the Subsonic request of one resolved media user.
pub(super) fn media_request(
    state: Arc<AppState>,
    resolved: MediaUser,
    params: SubsonicParams,
    headers: HeaderMap,
    fingerprint: Fingerprint,
    method: Method,
) -> SubsonicRequest {
    let index = resolved.view.index_arc();
    SubsonicRequest {
        state,
        params,
        web_adapter: false,
        user: Some(resolved.user),
        index,
        view: resolved.view,
        headers,
        fingerprint,
        method,
    }
}

pub(super) async fn media_stream(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some(handle) = query.get("s").filter(|handle| valid_subject_handle(handle)).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let Some(token) = query.get("token").filter(|token| !token.is_empty()).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let addr = fingerprint.addr;
    let resolved = match resolve_media_user(&state, &handle, &token, scope::MUSIC_STREAM, &id, &headers, addr).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    serve_media_stream(state, resolved, &id, &query, headers, fingerprint, method).await
}

pub(super) async fn admin_media_stream(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some((target_name, issuer, token)) = admin_media_params(&query) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let resolved =
        match resolve_admin_media_user(&state, &target_name, &issuer, &token, scope::ADMIN_MUSIC_STREAM, &id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    serve_media_stream(state, resolved, &id, &query, headers, fingerprint, method).await
}

pub(super) async fn serve_media_stream(
    state: Arc<AppState>,
    resolved: MediaUser,
    id: &str,
    query: &SubsonicParams,
    headers: HeaderMap,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    if resolved.view.index().track(id).is_none() {
        return media_error(StatusCode::NOT_FOUND, "not_found");
    }
    if resolved.view.track_by_id(id).is_none() {
        return media_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let format = query.get("format").map(str::to_string);
    let max_bitrate = query.get("max_bitrate").map(str::to_string);
    let time_offset = query.get("time_offset").map(str::to_string);
    let mut pairs: Vec<(&str, &str)> = vec![("id", id)];
    if let Some(format) = &format {
        pairs.push(("format", format.as_str()));
    }
    if let Some(max_bitrate) = &max_bitrate {
        pairs.push(("maxBitRate", max_bitrate.as_str()));
    }
    if let Some(time_offset) = &time_offset {
        pairs.push(("timeOffset", time_offset.as_str()));
    }
    let params = subsonic_params(&pairs);
    let transcoding_enabled = state.app_config.config.load().subsonic.as_ref().is_none_or(|config| config.transcoding);
    let request = media_request(state, resolved, params, headers, fingerprint, method);
    match media::stream_with_transcoding_enabled(request, transcoding_enabled).await {
        Ok(mut response) => {
            apply_stream_media_headers(&mut response);
            response
        }
        Err(err) => media_subsonic_error(err),
    }
}

/// Media headers of one stream answer: no referrer, and the cache
/// policy of the Subsonic media handler kept as it stands unless
/// the answer carries none.
pub(super) fn apply_stream_media_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
    }
}

pub(super) async fn media_cover(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some(handle) = query.get("s").filter(|handle| valid_subject_handle(handle)).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let Some(token) = query.get("token").filter(|token| !token.is_empty()).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let addr = fingerprint.addr;
    let resolved = match resolve_media_user(&state, &handle, &token, scope::MUSIC_COVER, &id, &headers, addr).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    serve_media_cover(state, resolved, &id, &query, headers, fingerprint, method).await
}

pub(super) async fn admin_media_cover(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some((target_name, issuer, token)) = admin_media_params(&query) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let resolved =
        match resolve_admin_media_user(&state, &target_name, &issuer, &token, scope::ADMIN_MUSIC_COVER, &id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    serve_media_cover(state, resolved, &id, &query, headers, fingerprint, method).await
}

pub(super) async fn serve_media_cover(
    state: Arc<AppState>,
    resolved: MediaUser,
    id: &str,
    query: &SubsonicParams,
    headers: HeaderMap,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    let index = resolved.view.index();
    let known =
        index.album(id).is_some() || index.artist(id).is_some() || index.track(id).is_some() || index.dir(id).is_some();
    if !known {
        return media_error(StatusCode::NOT_FOUND, "not_found");
    }
    let visible = resolved.view.album_by_id(id).is_some()
        || resolved.view.artist_by_id(id).is_some()
        || resolved.view.track_by_id(id).is_some()
        || resolved.view.dir_by_id(id).is_some();
    if !visible {
        return media_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let size = query.get("size").map(str::to_string);
    let mut pairs: Vec<(&str, &str)> = vec![("id", id)];
    if let Some(size) = &size {
        pairs.push(("size", size.as_str()));
    }
    let params = subsonic_params(&pairs);
    let request = media_request(state, resolved, params, headers, fingerprint, method);
    match media::get_cover_art(request).await {
        Ok(mut response) => {
            let headers = response.headers_mut();
            headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=900"));
            response
        }
        Err(err) => media_subsonic_error(err),
    }
}

/// Registers the bound-token media routes on the given router.
/// The routes carry `/music/...` and sit under the API prefix in
/// the public (no JWT) router of the v1 API.
pub fn music_media_api_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router
        .route(
            "/music/stream/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { media_stream(state.0, req).await },
            ),
        )
        .route(
            "/music/cover/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { media_cover(state.0, req).await },
            ),
        )
        .route(
            "/music/radio/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { media_radio(state.0, req).await },
            ),
        )
        .route(
            "/admin-music/stream/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { admin_media_stream(state.0, req).await },
            ),
        )
        .route(
            "/admin-music/cover/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { admin_media_cover(state.0, req).await },
            ),
        )
        .route(
            "/admin-music/radio/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { admin_media_radio(state.0, req).await },
            ),
        )
}
