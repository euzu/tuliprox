use super::{
    access::{
        admin_issuer_name, admin_music_subject, encode_path_segment, encode_query_value, media_base_from_path,
        music_not_available,
    },
    media::{
        admin_media_params, media_error, media_parts, resolve_admin_media_user, resolve_media_user,
        valid_subject_handle, MediaUser,
    },
};
use crate::{
    api::{auth_middleware::ApiUserContext, model::AppState},
    auth::{create_bound_access_token, music_stream_ttl_secs, scope, Fingerprint},
};
use axum::{
    body::Body,
    extract::{Extension, OriginalUri, Path, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use shared::model::MusicRadioStationDto;
use std::sync::Arc;

/// The radio access of one request: the music key checks of
/// music access without the catalog view gate, because a target
/// can carry stations while its music view is empty.
#[allow(clippy::result_large_err)]
pub(super) fn resolve_radio_access(
    state: &AppState,
    api_user: &ApiUserContext,
) -> Result<(String, Arc<tuliprox_core::model::ConfigTarget>), Response> {
    if !api_user.user.player_features.music {
        return Err(music_not_available());
    }
    let key = api_user.user.music_state_key().ok_or_else(music_not_available)?;
    if state.subsonic_users.blocked_usernames_for_key(&key).is_some() {
        return Err(music_not_available());
    }
    Ok((key, Arc::clone(&api_user.target)))
}

/// Stations visible in the user target, each with its bound browser
/// stream URL and current track when the playout covers now.
pub(super) async fn radio_response(
    state: &AppState,
    target: &tuliprox_core::model::ConfigTarget,
    subject: &str,
    subject_param: &str,
    issuer_param: Option<&str>,
    token_scope: &str,
    uri: &Uri,
) -> Response {
    let ttl = music_stream_ttl_secs(1800);
    let mut stations = Vec::new();
    for visible in crate::api::model::visible_radio_stations(&state.app_config, target).await {
        let token =
            create_bound_access_token(&state.app_config.access_token_secret, ttl, token_scope, subject, &visible.id);
        let issuer = issuer_param.map_or_else(String::new, |issuer| format!("&u={}", encode_query_value(issuer)));
        let stream_url = format!(
            "{}/radio/{}?s={}&token={}{}",
            media_base_from_path(uri.path()),
            encode_path_segment(&visible.id),
            encode_query_value(subject_param),
            token,
            issuer
        );
        let now_playing = state.radio.now_playing(state, &visible.id).await;
        stations.push(MusicRadioStationDto {
            id: visible.id,
            name: visible.name,
            logo: visible.logo,
            now_playing,
            stream_url,
        });
    }
    Json(stations).into_response()
}

pub(super) async fn get_radio(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let (key, target) = match resolve_radio_access(&state, &api_user) {
        Ok(access) => access,
        Err(response) => return response,
    };
    let subject_handle = tuliprox_core::model::music_state_subject_handle(&key);
    radio_response(&state, &target, &key, &subject_handle, None, scope::RADIO_STREAM, &uri).await
}

pub(super) async fn admin_get_radio(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if !state.app_config.target_has_music(&target_name) {
        return music_not_available();
    }
    let Some(target) = state.app_config.sources.load().get_target_by_name(&target_name).cloned() else {
        return music_not_available();
    };
    let issuer = admin_issuer_name(claims.as_ref());
    let subject = admin_music_subject(&target_name, &issuer);
    radio_response(&state, &target, &subject, &target_name, Some(&issuer), scope::ADMIN_RADIO_STREAM, &uri).await
}

/// Serves one station through the local radio path for a bound
/// token: the token proves the user key and station, the target
/// visibility check follows, then the listener counts as a user
/// stream like every other live route.
pub(super) async fn media_radio(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some(handle) = query.get("s").filter(|handle| valid_subject_handle(handle)).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let Some(token) = query.get("token").filter(|token| !token.is_empty()).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let addr = fingerprint.addr;
    let resolved = match resolve_media_user(&state, &handle, &token, scope::RADIO_STREAM, &id, &headers, addr).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    serve_media_radio(state, resolved, &id, headers, fingerprint, method).await
}

pub(super) async fn admin_media_radio(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some((target_name, issuer, token)) = admin_media_params(&query) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let resolved =
        match resolve_admin_media_user(&state, &target_name, &issuer, &token, scope::ADMIN_RADIO_STREAM, &id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    serve_media_radio(state, resolved, &id, headers, fingerprint, method).await
}

pub(super) async fn serve_media_radio(
    state: Arc<AppState>,
    resolved: MediaUser,
    id: &str,
    headers: HeaderMap,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    let visible = crate::api::model::visible_radio_stations(&state.app_config, &resolved.user.target).await;
    let Some(station) = visible.into_iter().find(|station| station.id == id) else {
        return media_error(StatusCode::FORBIDDEN, "forbidden");
    };
    let mut response = crate::api::api_utils::serve_visible_radio_station(
        &state,
        &resolved.user.target,
        &resolved.user.credentials,
        &station,
        &headers,
        &fingerprint,
        &method,
    )
    .await;
    // Token route answers follow the stream and cover media
    // headers: no referrer leaks the bound token URL, and the
    // cache stays private.
    let response_headers = response.headers_mut();
    response_headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if !response_headers.contains_key(header::CACHE_CONTROL) {
        response_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    response
}
