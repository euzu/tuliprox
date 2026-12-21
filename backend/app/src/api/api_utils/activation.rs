use super::{
    classify_playback_request, resolve_admission_with_strategies_with_placeholder,
    resolve_playback_request_admission_with_placeholder, resolve_token_for_route, tp_link_for_session_token,
    AdmissionRequest, EvictionReentryGuard, PlaybackRequestClass, PlaybackRequestFacts,
};
use crate::{
    api::model::{AppState, PendingProviderReason},
    auth::Fingerprint,
    model::{ConfigInput, ProxyUserCredentials},
};
use shared::{
    model::{PlaylistItemType, UserConnectionPermission, VirtualId},
    utils::current_time_secs,
};
use std::{net::SocketAddr, sync::Arc};

pub(super) struct SessionActivationRequest<'a> {
    pub(super) fingerprint: &'a Fingerprint,
    pub(super) input: &'a ConfigInput,
    pub(super) user: &'a ProxyUserCredentials,
    pub(super) session_token: &'a str,
    pub(super) request_class: Option<PlaybackRequestClass>,
    pub(super) virtual_id: VirtualId,
    pub(super) item_type: PlaylistItemType,
    pub(super) stream_url: &'a str,
    pub(super) connection_permission: UserConnectionPermission,
    pub(super) connection_kind: crate::api::model::ConnectionKind,
    pub(super) granted_grace_mode: Option<crate::api::model::GraceMode>,
    pub(super) socket_bound: bool,
}

pub(super) struct PlaybackActivationResult {
    /// The resolved session token: every downstream call uses this token.
    pub(super) session_token: String,
    pub(super) admission: crate::api::model::ConnectionAdmission,
    pub(super) grace_mode: Option<crate::api::model::GraceMode>,
    pub(super) grace_context: Option<crate::api::model::GraceResolutionContext>,
    pub(super) placeholder_transition_version: Option<u64>,
    pub(super) placeholder_identity: Option<tuliprox_session::SessionIdentity>,
    /// True only when this activation inserted the placeholder.
    /// A reused placeholder keeps its identity but stays unowned:
    /// only the inserting call may arm a cleanup or termination
    /// guard for it.
    pub(super) placeholder_created: bool,
}

/// # Panics
#[cfg(test)]
#[allow(clippy::too_many_lines)]
pub(super) async fn activate_session_before_stream_open(
    app_state: &Arc<AppState>,
    request: SessionActivationRequest<'_>,
) -> PlaybackActivationResult {
    activate_session_before_stream_open_with_playback_id(app_state, request, None).await
}

#[allow(clippy::too_many_lines)]
pub(super) async fn activate_session_before_stream_open_with_playback_id(
    app_state: &Arc<AppState>,
    request: SessionActivationRequest<'_>,
    playback_id: Option<&str>,
) -> PlaybackActivationResult {
    let SessionActivationRequest {
        fingerprint,
        input,
        user,
        session_token,
        request_class,
        virtual_id,
        item_type,
        stream_url,
        connection_permission,
        connection_kind,
        granted_grace_mode,
        socket_bound,
    } = request;
    // Resolve first: gates, lookups, placeholders and cleanup guards below
    // all use the resolved token. Creation re-resolves under the write lock.
    let resolved_token =
        resolve_token_for_route(app_state, fingerprint, &user.username, virtual_id.get(), session_token, socket_bound)
            .await;
    let session_token = resolved_token.as_str();
    let mut result_token = resolved_token.clone();
    // Ends a placeholder this activation created when the caller
    // is cancelled before ownership passes on with the result.
    // Each creation point below arms it synchronously with the
    // returned identity, before its next await.
    let mut cleanup_guard = tuliprox_session::PlaceholderCleanupGuard::new(
        Arc::clone(&app_state.active_users),
        &user.username,
        session_token,
    );
    // Classify based on current session state, not the pre-computed value.
    // If caller passes FollowUp, verify the session is still counted under the guard.
    // A stale FollowUp would bypass admission — reclassify to catch this.
    let (effective_request_class, loaded_session) = if let Some(request_class) = request_class {
        if matches!(request_class, PlaybackRequestClass::FollowUp | PlaybackRequestClass::Activate) {
            // Re-read session under the guard to ensure the counted lease is still held or acquired.
            // If it is no longer counted, classify it from the current lifecycle so
            // stale FollowUp requests cannot bypass admission.
            // If it became counted, classify it so stale Activate requests don't double count.
            let current_session =
                app_state.active_users.get_and_update_user_session(&user.username, session_token).await;
            let classified = classify_playback_request(PlaybackRequestFacts {
                existing_session: current_session.as_ref(),
                prepare_only: false,
                terminate: false,
            });
            (classified, Some(current_session))
        } else {
            (request_class, None)
        }
    } else {
        let existing_session = app_state.active_users.get_and_update_user_session(&user.username, session_token).await;
        let classified = classify_playback_request(PlaybackRequestFacts {
            existing_session: existing_session.as_ref(),
            prepare_only: false,
            terminate: false,
        });
        (classified, Some(existing_session))
    };
    // Only a placeholder this activation inserted may be armed
    // for cancel cleanup: the created bit from the write lock
    // decides, never the session state observed earlier, which a
    // concurrent request for the same token may have changed.
    let limits_enabled = app_state.app_config.config.load().user_access_control
        && (user.max_connections > 0 || user.soft_connections > 0);
    // Prepare: session setup without admission cost. The caller handles the actual activation.
    // FollowUp: already counted, no re-admission needed.
    // GracePeriod: grace already granted, no re-evaluation needed.
    // No limits: skip admission entirely.
    // GracePeriod permission is already resolved — skip admission strategies (re-run
    // would evict the same session again). But we must still materialize the grace
    // lifecycle (PendingProvider / GraceActive) so the session state is consistent.
    let (tp_session_id, classic_fallback_token) = tp_link_for_session_token(fingerprint, session_token, socket_bound);
    let placeholder_params = crate::api::model::CreateUserSessionParams {
        user,
        session_token,
        virtual_id: virtual_id.get(),
        provider: input.name.as_ref(),
        stream_url,
        addr: &fingerprint.addr,
        client_ip: &fingerprint.client_ip,
        connection_permission,
        connection_kind: Some(connection_kind),
        socket_bound,
        tp_session_id,
        classic_fallback_token,
    };

    if connection_permission == UserConnectionPermission::GracePeriod {
        // Always ensure: inserting arms this call's cleanup, and
        // adopting advances the transition version under the
        // write lock, so a racing creator's late cleanup (fenced
        // by the insertion version) cannot end this retry.
        let (version, identity, created, placeholder_token) = app_state
            .active_users
            .ensure_user_session_placeholder_with_identity(placeholder_params, playback_id, true)
            .await;
        result_token = placeholder_token;
        let session_token = result_token.as_str();
        if created {
            cleanup_guard.retarget(&result_token);
            cleanup_guard.arm(identity, version);
        }
        let placeholder_identity = Some(identity);
        let mut transition_version = Some(version);
        // Materialize grace lifecycle under the guard so the
        // session state is consistent. Only a snapshot of the
        // ensured incarnation may drive the match, and a mark
        // that finds no session reports no grace success.
        let current_session = app_state
            .active_users
            .get_and_update_user_session(&user.username, &result_token)
            .await
            .filter(|session| session.identity() == identity);
        let (resolved_grace, materialized) = match current_session.as_ref().map(|s| &s.lifecycle) {
            Some(crate::api::model::PlaybackLifecycle::PendingProvider { .. }) => {
                // Session already in PendingProvider - refresh deadline.
                let deadline = current_time_secs().saturating_add(app_state.get_grace_options().timeout_secs);
                match app_state
                    .active_users
                    .mark_pending_provider_with_transition_version(
                        &user.username,
                        session_token,
                        PendingProviderReason::GraceHold,
                        deadline,
                    )
                    .await
                {
                    Some((_, committed_version)) => {
                        cleanup_guard.rearm_version(committed_version);
                        transition_version = Some(committed_version);
                        (Some(crate::api::model::GraceMode::Hold), true)
                    }
                    None => (None, false),
                }
            }
            Some(crate::api::model::PlaybackLifecycle::GraceActive) => {
                (Some(crate::api::model::GraceMode::Instant), true)
            }
            Some(_) => {
                let hold_stream = granted_grace_mode.map_or_else(
                    || item_type.is_live() || item_type.is_live_adaptive(),
                    |mode| matches!(mode, crate::api::model::GraceMode::Hold),
                );
                if hold_stream {
                    let deadline = current_time_secs().saturating_add(app_state.get_grace_options().timeout_secs);
                    match app_state
                        .active_users
                        .mark_pending_provider_with_transition_version(
                            &user.username,
                            session_token,
                            PendingProviderReason::GraceHold,
                            deadline,
                        )
                        .await
                    {
                        Some((_, committed_version)) => {
                            cleanup_guard.rearm_version(committed_version);
                            transition_version = Some(committed_version);
                            (Some(crate::api::model::GraceMode::Hold), true)
                        }
                        None => (None, false),
                    }
                } else {
                    match app_state
                        .active_users
                        .mark_grace_active_with_transition_version(&user.username, session_token)
                        .await
                    {
                        Some(committed_version) => {
                            cleanup_guard.rearm_version(committed_version);
                            transition_version = Some(committed_version);
                            (Some(crate::api::model::GraceMode::Instant), true)
                        }
                        None => (None, false),
                    }
                }
            }
            None => (None, false),
        };
        cleanup_guard.disarm();
        if !materialized {
            return PlaybackActivationResult {
                session_token: result_token,
                admission: crate::api::model::ConnectionAdmission::exhausted(
                    tuliprox_session::AdmissionRejectionReason::UserConnectionsExhausted,
                    Some(connection_kind),
                ),
                grace_mode: None,
                grace_context: None,
                placeholder_transition_version: transition_version,
                placeholder_identity,
                placeholder_created: created,
            };
        }
        return PlaybackActivationResult {
            session_token: result_token,
            admission: crate::api::model::ConnectionAdmission::from_permission(
                connection_permission,
                Some(connection_kind),
            ),
            grace_mode: resolved_grace,
            grace_context: None,
            placeholder_transition_version: transition_version,
            placeholder_identity,
            placeholder_created: created,
        };
    }
    let eviction_reentry_guard = if socket_bound {
        EvictionReentryGuard::SocketPlayback { virtual_id }
    } else {
        EvictionReentryGuard::Session(session_token)
    };
    // No limits: still honor playback-id replacement and atomic placeholder creation on non-follow-up / non-prepare requests.
    if !limits_enabled
        && effective_request_class != PlaybackRequestClass::FollowUp
        && effective_request_class != PlaybackRequestClass::Prepare
    {
        if let Some(playback_id) = playback_id {
            let (admission, _, _, placeholder_info) = resolve_playback_request_admission_with_placeholder(
                &app_state.admission_ctx(),
                user,
                fingerprint,
                None,
                session_token,
                true,
                eviction_reentry_guard,
                false,
                false,
                Some(playback_id),
                Some(placeholder_params),
            )
            .await;
            let (placeholder_transition_version, placeholder_identity, placeholder_created) = match placeholder_info {
                Some((version, identity, created, token)) => {
                    result_token = token;
                    (Some(version), Some(identity), created)
                }
                None => (None, None, false),
            };
            return PlaybackActivationResult {
                session_token: result_token,
                admission,
                grace_mode: None,
                grace_context: None,
                placeholder_transition_version,
                placeholder_identity,
                placeholder_created,
            };
        }
        app_state.active_users.clear_ended_session_for_activation(session_token).await;
    }
    // No limits: skip admission entirely. FollowUp / Prepare: no re-admission needed.
    if !limits_enabled
        || effective_request_class == PlaybackRequestClass::FollowUp
        || effective_request_class == PlaybackRequestClass::Prepare
    {
        let existing_identity =
            loaded_session.as_ref().and_then(|s| s.as_ref().map(tuliprox_session::UserSession::identity));
        return PlaybackActivationResult {
            session_token: result_token,
            admission: crate::api::model::ConnectionAdmission::from_permission(
                connection_permission,
                Some(connection_kind),
            ),
            grace_mode: None,
            grace_context: None,
            placeholder_transition_version: None,
            placeholder_identity: existing_identity,
            placeholder_created: false,
        };
    }

    let admission_request = AdmissionRequest {
        username: &user.username,
        max_connections: user.max_connections,
        soft_connections: user.soft_connections,
        client_ip: &fingerprint.client_ip,
        request_addr: &fingerprint.addr,
        use_session_admission: true,
        session_token: Some(session_token),
        activate_unbound_session: true,
        eviction_reentry_guard,
    };
    let (result, placeholder_transition_version, placeholder_identity, placeholder_created) = if playback_id.is_some() {
        let (result, placeholder_info) = resolve_admission_with_strategies_with_placeholder(
            &app_state.admission_ctx(),
            admission_request,
            playback_id,
            Some(placeholder_params),
        )
        .await;
        let (version, identity, created) = match placeholder_info {
            Some((version, identity, created, token)) => {
                result_token = token;
                (Some(version), Some(identity), created)
            }
            None => (None, None, false),
        };
        if created {
            if let Some(identity) = identity {
                if let Some(version) = version {
                    cleanup_guard.retarget(&result_token);
                    cleanup_guard.arm(identity, version);
                }
            }
        }
        (result, version, identity, created)
    } else {
        let (version, identity, created, token) =
            app_state.active_users.ensure_user_session_placeholder_with_identity(placeholder_params, None, true).await;
        result_token = token;
        if created {
            cleanup_guard.retarget(&result_token);
            cleanup_guard.arm(identity, version);
        }
        let (result, _) = resolve_admission_with_strategies_with_placeholder(
            &app_state.admission_ctx(),
            admission_request,
            None,
            None,
        )
        .await;
        (result, Some(version), Some(identity), created)
    };
    let mut admission = result.admission;
    let mut grace_mode = result.grace_mode;
    let mut grace_context = result.grace_context;
    let mut placeholder_transition_version = placeholder_transition_version;
    let session_token = result_token.as_str();

    if admission.permission() == UserConnectionPermission::GracePeriod {
        // Each mark advances the transition version this
        // activation's own guard fences by: follow it so a
        // cancel still ends the placeholder, and report the
        // committed version to the caller. A mark that finds
        // no session materialized nothing, so the grace
        // success must not stand.
        let committed_version = if matches!(grace_mode, Some(crate::api::model::GraceMode::Hold)) {
            // Hold: session waits for provider slot. Does not count until provider is acquired.
            let deadline = current_time_secs().saturating_add(app_state.get_grace_options().timeout_secs);
            Some(
                app_state
                    .active_users
                    .mark_pending_provider_with_transition_version(
                        &user.username,
                        session_token,
                        PendingProviderReason::GraceHold,
                        deadline,
                    )
                    .await
                    .map(|(_, committed_version)| committed_version),
            )
        } else if matches!(grace_mode, Some(crate::api::model::GraceMode::Instant)) {
            // Instant: session is provisionally active immediately. Counts against admission limits
            // until the grace window resolves (success -> Active, failure -> Expired).
            Some(app_state.active_users.mark_grace_active_with_transition_version(&user.username, session_token).await)
        } else {
            None
        };
        match committed_version {
            Some(Some(committed_version)) => {
                cleanup_guard.rearm_version(committed_version);
                placeholder_transition_version = Some(committed_version);
            }
            Some(None) => {
                admission = crate::api::model::ConnectionAdmission::exhausted(
                    tuliprox_session::AdmissionRejectionReason::UserConnectionsExhausted,
                    admission.kind(),
                );
                grace_mode = None;
                grace_context = None;
            }
            None => {}
        }
    }

    cleanup_guard.disarm();
    PlaybackActivationResult {
        session_token: result_token,
        admission,
        grace_mode,
        grace_context,
        placeholder_transition_version,
        placeholder_identity,
        placeholder_created,
    }
}

/// Session and account binding a forced resource request must still belong to after acquiring capacity.
#[derive(Clone, Copy)]
pub(super) struct CurrentSessionGuard<'a> {
    pub(super) username: &'a str,
    pub(super) token: &'a str,
    pub(super) identity: tuliprox_session::SessionIdentity,
}

pub(super) async fn cleanup_forced_reopen_addrs(
    app_state: &Arc<AppState>,
    session_owner: &str,
    cleanup_addrs: &[SocketAddr],
) {
    app_state.active_provider.release_playback_connections_await(session_owner, cleanup_addrs).await;
}
