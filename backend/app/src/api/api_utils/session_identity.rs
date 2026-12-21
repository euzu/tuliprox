use super::{
    get_catchup_session_ttl_secs, get_stream_config_u64, resolve_playback_request_admission_with_playback_id,
    EvictionReentryGuard, PlaybackRequestClass,
};
use crate::{
    api::model::{AppState, CustomVideoStreamType, StreamDetails, UserSession},
    auth::Fingerprint,
    model::ProxyUserCredentials,
};
use axum::http::HeaderMap;
use shared::{
    concat_string,
    defaults::{default_hls_session_ttl_secs, DASH_EXT, HLS_EXT},
    model::PlaylistItemType,
};
use smallvec::SmallVec;
use std::{net::SocketAddr, sync::Arc};

pub(crate) const HEADER_TULIPROX_PLAYBACK_ID: &str = "X-Tuliprox-Playback-Id";
pub(crate) const HEADER_PLAYBACK_SESSION_ID: &str = "X-Playback-Session-Id";

fn parse_valid_playback_id_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let value = headers.get(name)?.to_str().ok()?;
    tuliprox_core::model::validate_client_id(value)
}

/// Extracts a client-generated playback identifier from `X-Tuliprox-Playback-Id`,
/// falling back to Apple's `X-Playback-Session-Id`. Values must be 1-128 visible
/// ASCII characters; anything else is ignored.
pub(crate) fn extract_valid_playback_id(headers: &HeaderMap) -> Option<&str> {
    parse_valid_playback_id_header(headers, HEADER_TULIPROX_PLAYBACK_ID)
        .or_else(|| parse_valid_playback_id_header(headers, HEADER_PLAYBACK_SESSION_ID))
}

/// Returns the effective client-generated playback identifier when the user has
/// Player API access and is not an internal recording proxy user.
pub(crate) fn effective_playback_id_for_user<'a>(
    config: &crate::model::Config,
    user: &crate::model::ProxyUserCredentials,
    headers: &'a HeaderMap,
) -> Option<&'a str> {
    if user.is_recording_proxy_user() || !crate::api::auth_middleware::player_api_reachable(config, user) {
        return None;
    }
    extract_valid_playback_id(headers)
}

/// Admission bundle of one guarded radio, TV, or local stream start:
/// the playback transition guard, the resolved admission (with the
/// grace mode the TV branch forwards), and the request class.
pub(crate) struct GuardedAdmission {
    pub playback_session_token: String,
    pub transition_guard: tokio::sync::OwnedMutexGuard<()>,
    pub admission: tuliprox_session::ConnectionAdmission,
    pub grace_mode: Option<tuliprox_session::GraceMode>,
    pub request_class: PlaybackRequestClass,
}

impl GuardedAdmission {
    pub(crate) fn is_reentry_suppressed(&self) -> bool { self.admission.is_reentry_suppressed() }
}

/// Takes the playback transition guard, refreshes the user session, and
/// resolves admission for one guarded stream start. The caller answers
/// a suppressed bundle with its own response shape.
pub(crate) async fn resolve_guarded_admission(
    app_state: &AppState,
    user: &ProxyUserCredentials,
    fingerprint: &Fingerprint,
    virtual_id: u32,
    req_headers: &HeaderMap,
) -> GuardedAdmission {
    let desired_token = create_session_fingerprint(fingerprint, &user.username, virtual_id, false);
    let classic_token = create_classic_session_fingerprint(fingerprint, &user.username, virtual_id, false);
    // Resolve before the transition gate so a header request and a header-less
    // request for one client start share one gate and one session. Creation
    // re-resolves under the connections write lock.
    let playback_session_token = app_state
        .active_users
        .resolve_session_token(
            &user.username,
            virtual_id,
            &desired_token,
            &classic_token,
            fingerprint.tp_session_id.as_deref(),
        )
        .await;
    let transition_guard =
        app_state.active_users.acquire_playback_transition(&user.username, &playback_session_token).await;
    let user_session =
        app_state.active_users.get_and_update_user_session(&user.username, &playback_session_token).await;
    let playback_id = effective_playback_id_for_user(&app_state.app_config.config.load(), user, req_headers);
    let (admission, grace_mode, request_class) = resolve_playback_request_admission_with_playback_id(
        &app_state.admission_ctx(),
        user,
        fingerprint,
        user_session.as_ref(),
        playback_session_token.as_str(),
        false,
        EvictionReentryGuard::Session(playback_session_token.as_str()),
        false,
        false,
        playback_id,
    )
    .await;
    GuardedAdmission { playback_session_token, transition_guard, admission, grace_mode, request_class }
}

/// Resolves the effective session token at route entry, before any transition
/// gate or session lookup. The classic token is the counterpart of the desired
/// token, or the desired token itself when it carries no header component.
/// Callers thread the returned token through every later call.
pub(crate) async fn resolve_token_for_route(
    app_state: &AppState,
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u32,
    desired_token: &str,
    socket_bound: bool,
) -> String {
    let classic_token = classic_counterpart_token(fingerprint, desired_token, socket_bound)
        .unwrap_or_else(|| desired_token.to_string());
    app_state
        .active_users
        .resolve_session_token(
            username,
            virtual_id,
            desired_token,
            &classic_token,
            fingerprint.tp_session_id.as_deref(),
        )
        .await
}

pub(crate) fn get_hls_session_ttl_secs(app_state: &Arc<AppState>) -> u64 {
    get_stream_config_u64(app_state, |stream| stream.hls_session_ttl_secs, default_hls_session_ttl_secs())
}

pub(crate) fn get_session_reservation_ttl_secs(app_state: &Arc<AppState>, item_type: PlaylistItemType) -> u64 {
    match item_type {
        PlaylistItemType::LiveHls | PlaylistItemType::LiveDash => get_hls_session_ttl_secs(app_state),
        PlaylistItemType::Catchup => get_catchup_session_ttl_secs(app_state),
        _ => 0,
    }
}

/// Whether the session should pin the provider account via `refresh_provider_reservation`.
///
/// A non-Provisioning custom video (`ChannelUnavailable`, `ProviderConnectionsExhausted`, …) means
/// the upstream open already failed. The provider connection slot was released by
/// `create_provider_stream`, and the custom video is a local fallback served to the client.
/// Pinning the provider via `refresh_provider_reservation` would hold the provider account for
/// the configured session TTL (e.g. `catchup_session_ttl_secs`), blocking other sessions of
/// the same family from using it even though the slot is already free.
///
/// Only `Provisioning` custom videos represent a real provider handoff that benefits from
/// keeping the same provider pinned, and real provider streams (`stream_info` carries no
/// `CustomVideoStreamType`) obviously qualify.
pub(crate) fn should_pin_provider_for_session(
    stream_details: &StreamDetails,
    _app_state: &Arc<AppState>,
    _item_type: PlaylistItemType,
) -> bool {
    !matches!(
        stream_details.stream_info.as_ref(),
        Some((_, _, _, Some(cv))) if *cv != CustomVideoStreamType::Provisioning
    )
}

pub fn create_session_fingerprint(
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u32,
    socket_bound: bool,
) -> String {
    create_session_fingerprint_u64(fingerprint, username, u64::from(virtual_id), socket_bound)
}

/// Like [`create_session_fingerprint`] for callers whose identity
/// hash is 64-bit, so two ids that collide at 32 bits stay apart.
pub fn create_session_fingerprint_u64(
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u64,
    socket_bound: bool,
) -> String {
    concat_string!(&fingerprint.master_component(socket_bound), "|", username, "|", &virtual_id.to_string())
}

/// The classic fingerprint token for the same identity, ignoring any header session id.
/// A request without the header derives this token and resolves it to the header session.
pub fn create_classic_session_fingerprint(
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u32,
    socket_bound: bool,
) -> String {
    create_classic_session_fingerprint_u64(fingerprint, username, u64::from(virtual_id), socket_bound)
}

pub fn create_classic_session_fingerprint_u64(
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u64,
    socket_bound: bool,
) -> String {
    concat_string!(&fingerprint.classic_component(socket_bound), "|", username, "|", &virtual_id.to_string())
}

/// Returns the classic counterpart of a master token built from `fingerprint`, when
/// the token carries a header component. Classic and sealed tokens return `None`.
pub(crate) fn classic_counterpart_token(fingerprint: &Fingerprint, token: &str, socket_bound: bool) -> Option<String> {
    let classic = fingerprint.classic_component(socket_bound);
    if let Some(rest) = token.strip_prefix("tp:") {
        let (_, tail) = rest.split_once('|')?;
        Some(concat_string!(&classic, "|", tail))
    } else if let Some(rest) = token.strip_prefix("catchup|tp:") {
        let (_, tail) = rest.split_once('|')?;
        Some(concat_string!("catchup|", &classic, "|", tail))
    } else if let Some(rest) = token.strip_prefix("m3u-catchup|tp:") {
        let (_, tail) = rest.split_once('|')?;
        Some(concat_string!("m3u-catchup|", &classic, "|", tail))
    } else {
        None
    }
}

/// The header link to store on a newly created session: the fingerprint header id
/// and the classic fallback token derived from the session token itself.
pub(crate) fn tp_link_for_session_token(
    fingerprint: &Fingerprint,
    token: &str,
    socket_bound: bool,
) -> (Option<Arc<str>>, Option<String>) {
    // A token that carries another header id never links this fingerprint.
    let token_tp_id = token
        .strip_prefix("m3u-catchup|tp:")
        .or_else(|| token.strip_prefix("catchup|tp:"))
        .or_else(|| token.strip_prefix("tp:"))
        .map(|rest| rest.split(['|', '@']).next().unwrap_or_default().to_string());
    if let (Some(own), Some(token_id)) = (&fingerprint.tp_session_id, &token_tp_id) {
        if own.as_ref() != token_id {
            return (None, None);
        }
    }
    // Without a header the id carried by the token itself binds the session,
    // so a header-less recreate of a tp token stays bound to that id.
    let tp_session_id = fingerprint.tp_session_id.clone().or_else(|| token_tp_id.map(|id| Arc::from(id.as_str())));
    (tp_session_id, classic_counterpart_token(fingerprint, token, socket_bound))
}

pub(crate) fn create_playback_session_fingerprint(
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u32,
    item_type: PlaylistItemType,
    extension: Option<&str>,
) -> String {
    // This scopes the session identity, not the session address-tracking policy.
    // Adaptive and seekable playback use the stable client fingerprint so follow-up
    // requests on new sockets reuse the same logical session. Plain live playback
    // remains socket-bound so a separate connection creates a separate session.
    let session_bound = is_session_based_playback(item_type, extension);
    let socket_bound = !session_bound && is_socket_bound_playback_session(item_type, extension);
    create_session_fingerprint(fingerprint, username, virtual_id, socket_bound)
}

pub(crate) fn is_session_based_playback(item_type: PlaylistItemType, extension: Option<&str>) -> bool {
    item_type.is_live_adaptive() || matches!(extension, Some(ext) if ext == HLS_EXT || ext == DASH_EXT)
}

pub(crate) fn is_socket_bound_playback_session(item_type: PlaylistItemType, extension: Option<&str>) -> bool {
    item_type.uses_socket_bound_session() && !is_session_based_playback(item_type, extension)
}

pub(super) fn session_reacquire_cleanup_addrs(
    user_session: &UserSession,
    current_addr: &SocketAddr,
) -> Vec<SocketAddr> {
    let mut addrs: SmallVec<[SocketAddr; 4]> = SmallVec::new();
    if user_session.addr != *current_addr {
        addrs.push(user_session.addr);
    }
    for addr in &user_session.active_addrs {
        if *addr != *current_addr && !addrs.contains(addr) {
            addrs.push(*addr);
        }
    }
    addrs.into_vec()
}
