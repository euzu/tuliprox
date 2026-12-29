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
use tuliprox_session::ResolvedIdentity;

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
    identity: &ResolvedIdentity,
    virtual_id: u32,
    req_headers: &HeaderMap,
) -> GuardedAdmission {
    let playback_session_token =
        create_session_fingerprint_with_identity(identity, fingerprint, &user.username, virtual_id, false);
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

/// Drops header bindings of users missing from the published api-proxy
/// config, so a user removed from the config leaves nothing behind for a
/// later user with the same name.
pub(crate) async fn sync_tp_bindings_with_config(app_state: &Arc<AppState>) {
    if let Some(api_proxy) = app_state.app_config.api_proxy.load().as_ref() {
        let mut usernames: std::collections::HashSet<String> = api_proxy
            .user
            .iter()
            .flat_map(|target_user| target_user.credentials.iter())
            .map(|user| user.username.clone())
            .collect();
        // Internal users never appear in the config but hold sessions too.
        usernames.insert("api_user".to_string());
        usernames.insert(tuliprox_core::model::RECORDING_PROXY_USERNAME.to_string());
        app_state.active_users.retain_tp_binding_users(&usernames).await;
        app_state.active_users.retain_manual_switch_preference_users(&usernames).await;
    }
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
#[cfg(test)]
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

/// The socket-aware identity component built from a resolved identity:
/// a header identity keeps `tp:<id>` plus the peer address, the classic
/// identity becomes the peer address itself.
fn identity_component(identity: &ResolvedIdentity, fingerprint: &Fingerprint, socket_bound: bool) -> String {
    if !socket_bound {
        return identity.component();
    }
    match identity {
        ResolvedIdentity::Tp(id) => format!("tp:{id}@{}", fingerprint.addr),
        ResolvedIdentity::Classic(_) => fingerprint.addr.to_string(),
    }
}

/// Builds a session token from the identity resolved at route entry
/// (a header identity or the classic fingerprint key) instead of the
/// fingerprint alone.
pub fn create_session_fingerprint_with_identity(
    identity: &ResolvedIdentity,
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u32,
    socket_bound: bool,
) -> String {
    create_session_fingerprint_u64_with_identity(identity, fingerprint, username, u64::from(virtual_id), socket_bound)
}

pub fn create_session_fingerprint_u64_with_identity(
    identity: &ResolvedIdentity,
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u64,
    socket_bound: bool,
) -> String {
    concat_string!(
        &identity_component(identity, fingerprint, socket_bound),
        "|",
        username,
        "|",
        &virtual_id.to_string()
    )
}

pub(crate) fn create_playback_session_fingerprint_with_identity(
    identity: &ResolvedIdentity,
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u32,
    item_type: PlaylistItemType,
    extension: Option<&str>,
) -> String {
    let session_bound = is_session_based_playback(item_type, extension);
    let socket_bound = !session_bound && is_socket_bound_playback_session(item_type, extension);
    create_session_fingerprint_with_identity(identity, fingerprint, username, virtual_id, socket_bound)
}

#[cfg(test)]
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

/// The identity a caller resolved at route entry, or a fresh one when it
/// passed none. HEAD requests peek and record no binding.
pub(crate) async fn resolve_attempt_identity(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    fingerprint: &Fingerprint,
    is_head: bool,
    attempt_identity: Option<&ResolvedIdentity>,
) -> ResolvedIdentity {
    match attempt_identity {
        Some(identity) => identity.clone(),
        None => app_state.active_users.request_identity(&user.username, fingerprint, is_head).await,
    }
}
