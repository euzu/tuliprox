use super::{
    accepts_requested_stream_url, activate_session_before_stream_open_with_playback_id, blocks_new_playback,
    cleanup_failed_detected_catchup_hls, connection_priority_for_kind, create_stream_response_details,
    detected_catchup_hls_response,
    failover_group::{
        acquire_group_member, excluded_members, fixed_member_index_for, group_playback_settings, group_representative,
        group_shared_key, open_failure_class, open_group_member, reserved_group_member,
        shared_group_plays_other_member, wait_for_user_capacity, GroupOpenRequest, GroupSelectionFailure,
        GroupSelectionRequest, OpenedGroupMember, PlaybackSource, ProbedPayload,
    },
    failover_group_runtime::{GroupFailoverContext, GroupFailoverDriver, GroupFailoverStream},
    get_session_reservation_ttl_secs, get_stream_options, is_socket_bound_playback_session, is_stream_share_enabled,
    maintenance_rejection_response, mark_response_as_uncompressed, no_custom_video_fallback_status,
    prepare_body_stream, prepare_stream_metering, probe_catchup_payload, record_connect_failed_attempt,
    reentry_suppressed_response, resolve_request_url_for_logging, resolve_stalker_stream_for_account,
    resolve_xtream_vod_provider_url, select_provider_stream_url, should_pin_provider_for_session, stalker_stream_kind,
    stream_admission_rejected_response, try_shared_stream_response_if_any, try_unwrap_body, CatchupPayload,
    ConnectFailedAttempt, DetectedCatchupHlsResponseParams, ExactProviderAcquire, PlaybackRequestClass,
    SessionActivationRequest, StreamResponseMode, StreamingAcquireOptions, LEASE_EXPIRY_RECHECK_FLOOR,
};
use crate::{
    api::model::{
        create_active_client_stream, create_channel_unavailable_stream, create_custom_video_stream_response,
        create_provider_connections_exhausted_stream, get_stream_response_with_headers, AppState, BoxedProviderStream,
        CustomVideoStreamType, PlaybackLeaseRef, ProviderAllocation, ProviderStreamCustomReason, ProviderStreamInfo,
        ProviderStreamState, SharedStreamCtx, SharedStreamManager, StreamAdmissionError, StreamingStrategy,
    },
    auth::Fingerprint,
    model::{AppConfig, ConfigInput, ConfigTarget, PlaybackKind, ProxyUserCredentials},
    utils::debug_if_enabled,
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use futures::StreamExt;
use log::{debug, error, log_enabled, trace};
use shared::{
    model::{
        ConnectFailureReason, EventMessage, FailureStage, PlaylistItemType, StreamChannel, UserConnectionPermission,
        VirtualId,
    },
    utils::{extract_extension_from_url, sanitize_sensitive_info, Internable},
};
use std::{borrow::Cow, sync::Arc, time::Duration};
use tuliprox_session::{failover_group::FailureClass, ProviderSessionHeaders};

/// Custom channel-unavailable response for a stream URL that maps to no account of the allocated provider.
pub(super) fn create_unmapped_provider_stream(app_config: &AppConfig) -> ProviderStreamState {
    ProviderStreamState::Custom {
        response: create_channel_unavailable_stream(app_config, &[], StatusCode::OK),
        reason: ProviderStreamCustomReason::UnmappedProviderUrl,
    }
}

/// Splits a provider open into stream, response info and session headers. An upstream error
/// of a finite HLS resource carries no stream, only its status and forwarded headers.
pub(super) fn split_provider_stream_open(
    open: crate::api::model::ProviderStreamOpen,
) -> (Option<BoxedProviderStream>, ProviderStreamInfo, ProviderSessionHeaders) {
    match open {
        crate::api::model::ProviderStreamOpen::Stream(response) => {
            (Some(response.stream), response.info, response.provider_session_headers)
        }
        crate::api::model::ProviderStreamOpen::UpstreamStatus { status, headers } => {
            (None, Some((headers, status, None, None)), ProviderSessionHeaders::default())
        }
    }
}

/// Acquires a slot on exactly `request.provider`, waiting at most `capacity_wait` for one to
/// free up. Only slot and lease releases of this provider wake the waiter; reserved capacity
/// held by idle leases is retried when the next lease expires.
pub(crate) async fn acquire_exact_provider_handle(
    app_state: &Arc<AppState>,
    request: &ExactProviderAcquire<'_>,
    capacity_wait: Option<Duration>,
) -> Option<crate::api::model::ProviderHandle> {
    let deadline = capacity_wait.map(|wait| tokio::time::Instant::now() + wait);
    let acquire = || {
        app_state.active_provider.acquire_exact_connection_with_lease_for_session_until(
            request.provider,
            request.addr,
            request.allow_grace,
            request.priority,
            request.kind,
            request.lease,
            deadline,
        )
    };
    let Some(deadline) = deadline else {
        return acquire().await;
    };
    let capacity_notify = app_state.active_provider.provider_capacity_notify(request.provider);
    loop {
        let notified = capacity_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if app_state.connection_manager.is_shutting_down() || tokio::time::Instant::now() >= deadline {
            return None;
        }
        if let Some(handle) = acquire().await {
            return Some(handle);
        }
        let earliest_retry = tokio::time::Instant::now() + LEASE_EXPIRY_RECHECK_FLOOR;
        let wake_at = app_state
            .active_provider
            .next_lease_expiry()
            .map_or(deadline, |expiry| expiry.max(earliest_retry).min(deadline));
        tokio::select! {
            () = tokio::time::sleep_until(wake_at) => {},
            () = &mut notified => {},
        }
    }
}

/// Waits for finite resources to release capacity without superseding an active body.
pub(super) async fn acquire_exact_stream_provider_handle(
    app_state: &Arc<AppState>,
    provider: &Arc<str>,
    fingerprint: &Fingerprint,
    options: &StreamingAcquireOptions<'_>,
) -> Option<crate::api::model::ProviderHandle> {
    let request = ExactProviderAcquire {
        provider,
        addr: &fingerprint.addr,
        allow_grace: options.allow_provider_grace,
        priority: options.user_priority,
        kind: options.connection_kind,
        lease: options.session_owner.map(|owner| PlaybackLeaseRef::new(owner, options.playback_kind)),
    };
    acquire_exact_provider_handle(app_state, &request, options.capacity_wait_timeout).await
}

/// Acquires a provider slot for a stream: the forced provider first, then lineup allocation when fallback is
/// allowed. Without a forced provider the lineup decides.
pub(super) async fn acquire_stream_provider_handle(
    app_state: &Arc<AppState>,
    input: &ConfigInput,
    fingerprint: &Fingerprint,
    options: &StreamingAcquireOptions<'_>,
) -> Option<tuliprox_session::ManagedProviderHandle> {
    let lease = options.session_owner.map(|owner| PlaybackLeaseRef::new(owner, options.playback_kind));
    let managed = |handle| tuliprox_session::ManagedProviderHandle::new(Arc::clone(&app_state.active_provider), handle);
    match options.force_provider {
        Some(provider) => {
            // First try to stay on the exact pinned provider account without over-allocating.
            if let Some(handle) = acquire_exact_stream_provider_handle(app_state, provider, fingerprint, options).await
            {
                Some(managed(handle))
            } else if options.allow_forced_provider_fallback {
                debug_if_enabled!(
                    "Pinned provider {} unavailable for {}; falling back to lineup allocation",
                    sanitize_sensitive_info(provider),
                    sanitize_sensitive_info(&fingerprint.addr.to_string())
                );
                app_state
                    .active_provider
                    .acquire_connection_with_lease_for_session_await(
                        &input.name,
                        &fingerprint.addr,
                        options.allow_provider_grace,
                        options.user_priority,
                        options.connection_kind,
                        lease,
                    )
                    .await
                    .map(managed)
            } else {
                debug_if_enabled!(
                    "Pinned provider {} unavailable for {}; strict provider affinity prevents fallback",
                    sanitize_sensitive_info(provider),
                    sanitize_sensitive_info(&fingerprint.addr.to_string())
                );
                None
            }
        }
        None => app_state
            .active_provider
            .acquire_connection_with_lease_for_session_await(
                &input.name,
                &fingerprint.addr,
                options.allow_provider_grace,
                options.user_priority,
                options.connection_kind,
                lease,
            )
            .await
            .map(managed),
    }
}

/// Returns `true` for VOD and series items, whose streams may fail over to another account of the provider pool.
pub(super) fn allows_provider_pool_failover(item_type: PlaylistItemType) -> bool {
    matches!(
        item_type,
        PlaylistItemType::Video
            | PlaylistItemType::LocalVideo
            | PlaylistItemType::LocalAudio
            | PlaylistItemType::Series
            | PlaylistItemType::SeriesInfo
            | PlaylistItemType::LocalSeries
            | PlaylistItemType::LocalSeriesInfo
    )
}

/// Allocates (or takes over) a provider connection and selects the stream URL for the allocated account. A Stalker
/// URL owned by another account is replaced by a freshly resolved link for the allocated account.
pub(super) async fn resolve_streaming_strategy_with_provider_handle(
    app_state: &Arc<AppState>,
    stream_url: &str,
    fingerprint: &Fingerprint,
    input: &ConfigInput,
    options: StreamingAcquireOptions<'_>,
    stream_channel: Option<&StreamChannel>,
    preacquired_provider_handle: Option<tuliprox_session::ManagedProviderHandle>,
) -> StreamingStrategy {
    // Recording requests transfer the slot acquired by the worker into this
    // provider-body owner. Normal playback allocates here as before.
    let mut provider_connection_handle = match preacquired_provider_handle {
        Some(handle) => Some(handle),
        None => acquire_stream_provider_handle(app_state, input, fingerprint, &options).await,
    };

    // panel_api provisioning/loading is handled later in the stream creation flow

    let mut release_failed_mapping = false;
    let stream_response_params = if let Some(allocation) =
        provider_connection_handle.as_ref().and_then(|managed| managed.handle()).map(|ph| &ph.allocation)
    {
        match allocation {
            ProviderAllocation::Exhausted => {
                debug!("Provider {} is exhausted. No connections allowed.", input.name);
                let stream = create_provider_connections_exhausted_stream(&app_state.app_config, &[]);
                ProviderStreamState::Custom { response: stream, reason: ProviderStreamCustomReason::ProviderExhausted }
            }
            ProviderAllocation::Available(ref provider_cfg) | ProviderAllocation::GracePeriod(ref provider_cfg) => {
                // If a forced/pinned provider was requested but allocation fell back to another account,
                // the session's stream_url still points to the old provider and cannot be accepted as-is;
                // it must be resolved or rewritten for the newly allocated provider account.
                // Media-server stream refs of media-server inputs are accepted by `select_provider_stream_url`
                // itself; native media-server URLs are no longer accepted unchecked and must match the provider.
                let accept_requested_stream_url = accepts_requested_stream_url(
                    input,
                    options.force_provider,
                    options.stream_url_owner,
                    options.accept_requested_stream_url,
                    &provider_cfg.name,
                );
                let selected_stream = if input.input_type.is_stalker() && !accept_requested_stream_url {
                    // A Stalker URL is account-bound (MAC/session): resolve a fresh link for the allocated account.
                    match stream_channel {
                        Some(channel) => {
                            resolve_stalker_stream_for_account(
                                app_state,
                                input,
                                &provider_cfg.name,
                                channel.provider_id,
                                stalker_stream_kind(channel.cluster, channel.item_type),
                                false,
                            )
                            .await
                        }
                        None => None,
                    }
                } else {
                    // Keep the URL only when it already targets the selected provider account. Hot reload can leave
                    // old alias URLs in persisted playlists until the next processing run.
                    select_provider_stream_url(
                        stream_url,
                        input,
                        provider_cfg,
                        accept_requested_stream_url,
                        &app_state.app_config,
                    )
                    .await
                    .or_else(|| {
                        let url = resolve_xtream_vod_provider_url(stream_url, input, provider_cfg, stream_channel?)?;
                        Some((Arc::clone(&provider_cfg.name), url))
                    })
                };
                if let Some((selected_provider_name, url)) = selected_stream {
                    debug_if_enabled!(
                        "provider session: input={} provider_cfg={} user={} allocation={} stream_url={}",
                        sanitize_sensitive_info(&input.name),
                        sanitize_sensitive_info(&provider_cfg.name),
                        sanitize_sensitive_info(
                            provider_cfg.get_user_info().as_ref().map_or("?", |u| u.username.as_str())
                        ),
                        allocation.short_key(),
                        sanitize_sensitive_info(resolve_request_url_for_logging(input, &url).as_ref())
                    );

                    if matches!(allocation, ProviderAllocation::Available(_)) {
                        ProviderStreamState::Available(Some(selected_provider_name.intern()), url.intern())
                    } else {
                        ProviderStreamState::GracePeriod(Some(selected_provider_name.intern()), url.intern())
                    }
                } else {
                    debug_if_enabled!(
                        "provider session rejected: input={} provider_cfg={} allocation={} stream_url={} reason=unmapped_provider_url",
                        sanitize_sensitive_info(&input.name),
                        sanitize_sensitive_info(&provider_cfg.name),
                        allocation.short_key(),
                        sanitize_sensitive_info(resolve_request_url_for_logging(input, stream_url).as_ref())
                    );
                    release_failed_mapping = true;
                    create_unmapped_provider_stream(&app_state.app_config)
                }
            }
        }
    } else {
        debug!("Provider {} is exhausted. No connections allowed.", input.name);
        let stream = create_provider_connections_exhausted_stream(&app_state.app_config, &[]);
        ProviderStreamState::Custom { response: stream, reason: ProviderStreamCustomReason::ProviderExhausted }
    };

    if release_failed_mapping {
        // The managed owner releases the provider slot synchronously on drop; no
        // task-per-drop and no lossy cleanup message.
        drop(provider_connection_handle.take());
    }

    StreamingStrategy {
        provider_handle: provider_connection_handle,
        provider_stream_state: stream_response_params,
        input_headers: Some(input.headers.clone()),
    }
}

#[derive(Debug)]
pub(crate) struct StreamPlaybackOutcome {
    pub response: axum::response::Response,
    pub failure_class: Option<FailureClass>,
}

impl StreamPlaybackOutcome {
    pub fn success(response: axum::response::Response) -> Self { Self { response, failure_class: None } }

    pub fn failure(response: axum::response::Response, class: FailureClass) -> Self {
        Self { response, failure_class: Some(class) }
    }

    pub fn is_success(&self) -> bool { self.failure_class.is_none() && self.response.status().is_success() }
}

impl std::ops::Deref for StreamPlaybackOutcome {
    type Target = axum::response::Response;
    fn deref(&self) -> &Self::Target { &self.response }
}

impl std::ops::DerefMut for StreamPlaybackOutcome {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.response }
}

impl IntoResponse for StreamPlaybackOutcome {
    fn into_response(self) -> axum::response::Response { self.response }
}

pub(crate) fn shared_lookup_key<'a>(target: &ConfigTarget, source: &'a PlaybackSource<'_>) -> Cow<'a, str> {
    match source {
        PlaybackSource::Group { group, .. } => Cow::Owned(group_shared_key(target.id, group.group_vid.get())),
        PlaybackSource::Single { stream_url, .. } => Cow::Borrowed(*stream_url),
    }
}

pub(crate) async fn resolve_target_shared_lookup_key(
    app_config: &Arc<AppConfig>,
    playlists: &tuliprox_repository::PlaylistStorageState,
    target: &ConfigTarget,
    input: &Arc<ConfigInput>,
    virtual_id: u32,
    cluster: shared::model::XtreamCluster,
) -> Option<String> {
    let vid = VirtualId::new(virtual_id);
    let resolved_target = tuliprox_repository::classify_virtual_id(app_config, playlists, target, vid).await;

    let stream_url: Option<Arc<str>> = match &resolved_target {
        tuliprox_repository::ResolvedStreamTarget::Group(_)
        | tuliprox_repository::ResolvedStreamTarget::Member { .. } => None,
        tuliprox_repository::ResolvedStreamTarget::Item => {
            match tuliprox_repository::load_target_playlist_item(
                virtual_id,
                app_config,
                playlists,
                target,
                Some(cluster),
            )
            .await
            {
                Some(tuliprox_repository::LoadedTargetPlaylistItem::Xtream(pli)) => {
                    let sources = app_config.sources.load();
                    let (query_path, _) = crate::api::endpoints::xtream_api::get_query_path_with_sources(
                        "",
                        None,
                        &pli,
                        sources.as_ref(),
                    );
                    let context = crate::api::endpoints::xtream_api::ApiStreamContext::try_from(cluster)
                        .unwrap_or(crate::api::endpoints::xtream_api::ApiStreamContext::Live);
                    crate::api::endpoints::xtream_api::get_xtream_player_api_stream_url(
                        input,
                        context,
                        &query_path,
                        &pli.url,
                    )
                    .or(Some(pli.url))
                }
                Some(tuliprox_repository::LoadedTargetPlaylistItem::M3u(pli)) => Some(pli.url),
                None => None,
            }
        }
    };

    if matches!(resolved_target, tuliprox_repository::ResolvedStreamTarget::Item) && stream_url.is_none() {
        return None;
    }

    let bound_prefer = match &resolved_target {
        tuliprox_repository::ResolvedStreamTarget::Member { index, .. } => Some(*index),
        _ => None,
    };
    let stream_url_ref = stream_url.as_deref().unwrap_or_default();
    let source = crate::api::api_utils::failover_group::resolve_playback_source(
        &resolved_target,
        true,
        input,
        stream_url_ref,
        bound_prefer,
    );
    Some(shared_lookup_key(target, &source).into_owned())
}

/// Admits the user session, allocates a provider connection and builds the client stream response.
///
/// # Panics
/// Releases the unbound reservation of a failed open. `keep_session` is set for
/// a HEAD probe that found an existing session: the probe opened nothing, so
/// the reservation is not its own to release.
pub(super) async fn release_unbound_unless_kept(
    app_state: &Arc<AppState>,
    username: &str,
    session_token: &str,
    placeholder_transition_version: Option<u64>,
    keep_session: bool,
) {
    if keep_session {
        return;
    }
    app_state
        .active_users
        .release_unbound_session_reservation(
            username,
            session_token,
            placeholder_transition_version,
            placeholder_transition_version.is_some(),
        )
        .await;
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines, clippy::fn_params_excessive_bools)]
pub(crate) async fn stream_response_with_provider_handle(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    session_token: &str,
    request_class: Option<PlaybackRequestClass>,
    mut stream_channel: StreamChannel,
    source: PlaybackSource<'_>,
    pinned_provider: Option<&Arc<str>>,
    req_headers: &HeaderMap,
    target: &Arc<ConfigTarget>,
    user: &ProxyUserCredentials,
    connection_permission: UserConnectionPermission,
    connection_kind: crate::api::model::ConnectionKind,
    allow_exhausted_shared_reconnect: bool,
    grace_mode: Option<crate::api::model::GraceMode>,
    preacquired_provider_handle: Option<tuliprox_session::ManagedProviderHandle>,
    join_shared: bool,
    is_free_join: bool,
    dedicated: bool,
    is_head: bool,
) -> StreamPlaybackOutcome {
    if let PlaybackSource::Single { input, .. } = &source {
        if blocks_new_playback(app_state, input, user, preacquired_provider_handle.is_some()) {
            return StreamPlaybackOutcome::failure(
                maintenance_rejection_response(
                    app_state,
                    fingerprint,
                    user,
                    stream_channel,
                    input,
                    req_headers,
                    false,
                    is_head,
                )
                .await,
                FailureClass::Stream,
            );
        }
    }
    let _transition_guard = app_state.active_users.acquire_playback_transition(&user.username, session_token).await;

    if let PlaybackSource::Group { group, .. } = &source {
        stream_channel.group_virtual_id = Some(group.group_vid.get());
    }

    // A group stands in with its first resolvable member until the selection below picks one.
    let (initial_input, initial_stream_url): (Arc<ConfigInput>, Cow<'_, str>) = match &source {
        PlaybackSource::Single { input, stream_url } => (Arc::clone(input), Cow::Borrowed(*stream_url)),
        PlaybackSource::Group { group, .. } => {
            let Some((input, url)) = group_representative(app_state, group) else {
                app_state.event_manager.send_event(EventMessage::FailoverGroupExhausted {
                    target_id: target.id,
                    group_vid: group.group_vid.get(),
                });
                return StreamPlaybackOutcome::failure(
                    create_custom_video_stream_response(
                        &app_state.provider_stream_ctx(),
                        &fingerprint.addr,
                        CustomVideoStreamType::ChannelUnavailable,
                    )
                    .into_response(),
                    FailureClass::Capacity,
                );
            };
            (input, Cow::Borrowed(url))
        }
    };

    let request_log_stream_url = resolve_request_url_for_logging(&initial_input, &initial_stream_url);
    if log_enabled!(log::Level::Trace) {
        trace!("Try to open stream {}", sanitize_sensitive_info(request_log_stream_url.as_ref()));
    }

    let virtual_id = stream_channel.client_virtual_id();
    let item_type = stream_channel.item_type;
    let buffer_cluster = stream_channel.cluster;
    let playback_extension = extract_extension_from_url(&initial_stream_url);
    let socket_bound = is_socket_bound_playback_session(item_type, playback_extension);
    let playback_id = super::effective_playback_id_for_user(&app_state.app_config.config.load(), user, req_headers);
    let mut connection_permission = connection_permission;
    let mut connection_kind = connection_kind;
    let activation = activate_session_before_stream_open_with_playback_id(
        app_state,
        SessionActivationRequest {
            fingerprint,
            input: &initial_input,
            user,
            session_token,
            request_class,
            virtual_id: VirtualId::new(virtual_id),
            item_type,
            stream_url: &initial_stream_url,
            connection_permission,
            connection_kind,
            granted_grace_mode: grace_mode,
            socket_bound,
        },
        playback_id,
    )
    .await;
    // The version is no proof of ownership: an activation also bumps it on a session it only reuses.
    let keep_session = is_head && !activation.placeholder_created;
    let grace_mode = activation.grace_mode.or(grace_mode);
    connection_permission = activation.admission.permission();
    connection_kind = activation.admission.kind().unwrap_or(connection_kind);

    // A recording whose headers change the upstream request must neither join nor publish a share.
    let recording_request_differs = user.is_recording_proxy_user()
        && (crate::api::api_utils::auth::recording_headers_differ(&app_state.app_config, &initial_input)
            || crate::api::api_utils::auth::recording_headers_differ_for_source(&app_state.app_config, &source));
    let dedicated_active = dedicated && user.player_features.source_switch;
    let allow_shared_reuse = !dedicated_active
        && !recording_request_differs
        && (connection_permission != UserConnectionPermission::Exhausted
            || allow_exhausted_shared_reconnect
            || is_free_join);

    let shared_lookup_key = shared_lookup_key(target, &source);

    let mut share_stream =
        !dedicated_active && !recording_request_differs && is_stream_share_enabled(item_type, target);
    let mut shared_lock = if share_stream {
        let write_lock = app_state.app_config.file_locks.write_lock_str(shared_lookup_key.as_ref()).await;
        // Decided under the lock, so a stream of the group that starts right now is known.
        if !join_shared && shared_group_plays_other_member(app_state, target.id, &source).await {
            share_stream = false;
        }

        if allow_shared_reuse && share_stream {
            if let Some(value) = try_shared_stream_response_if_any(
                app_state,
                shared_lookup_key.as_ref(),
                fingerprint,
                user,
                connection_permission,
                connection_kind,
                stream_channel.clone(),
                session_token,
                req_headers,
                activation.placeholder_transition_version,
                activation.placeholder_identity,
                playback_id,
                is_free_join,
                keep_session,
            )
            .await
            {
                return StreamPlaybackOutcome::success(value.into_response());
            }
        }
        share_stream.then_some(write_lock)
    } else {
        // Opportunistic cross-target sharing: if another target already runs a shared stream
        // for the same provider URL, subscribe to it instead of opening a separate connection.
        if item_type == PlaylistItemType::Live && allow_shared_reuse {
            if let Some(value) = try_shared_stream_response_if_any(
                app_state,
                shared_lookup_key.as_ref(),
                fingerprint,
                user,
                connection_permission,
                connection_kind,
                stream_channel.clone(),
                session_token,
                req_headers,
                activation.placeholder_transition_version,
                activation.placeholder_identity,
                playback_id,
                is_free_join,
                keep_session,
            )
            .await
            {
                debug_if_enabled!(
                    "Opportunistic shared stream reuse for {}",
                    sanitize_sensitive_info(shared_lookup_key.as_ref())
                );
                return StreamPlaybackOutcome::success(value.into_response());
            }
        }
        None
    };

    if join_shared {
        release_unbound_unless_kept(
            app_state,
            &user.username,
            session_token,
            activation.placeholder_transition_version,
            keep_session,
        )
        .await;
        let response = crate::api::model::fallback_status_response(
            StatusCode::SERVICE_UNAVAILABLE,
            CustomVideoStreamType::ChannelUnavailable,
        );
        return StreamPlaybackOutcome::failure(response, FailureClass::Capacity);
    }

    if connection_permission == UserConnectionPermission::Exhausted {
        if !activation.admission.is_reentry_suppressed() {
            record_connect_failed_attempt(ConnectFailedAttempt {
                app_state,
                fingerprint,
                user,
                stream_channel: stream_channel.clone(),
                provider_name: initial_input.name.clone(),
                req_headers,
                reason: ConnectFailureReason::UserConnectionsExhausted,
                failure_stage: FailureStage::Admission,
            });
        }
        let response = release_reservation_and_exhausted_response(
            app_state,
            user,
            session_token,
            activation.placeholder_transition_version,
            activation.admission.is_reentry_suppressed(),
            fingerprint,
            keep_session,
        )
        .await;
        return StreamPlaybackOutcome::failure(response, FailureClass::Capacity);
    }

    if matches!(&source, PlaybackSource::Group { .. })
        && connection_permission == UserConnectionPermission::GracePeriod
        && matches!(grace_mode, Some(crate::api::model::GraceMode::Hold))
    {
        // A hold can last the whole grace period: viewers joining this group's shared stream
        // must not wait behind it, so the share lock is given up while holding.
        drop(shared_lock.take());
        let hold_duration = Duration::from_millis(app_state.get_grace_options().period_millis);
        let mut passed = wait_for_user_capacity(app_state, user, tokio::time::Instant::now() + hold_duration).await;

        if !passed {
            if let Some(ref ctx) = activation.grace_context {
                let eviction_guard = if socket_bound {
                    tuliprox_session::admission::EvictionReentryGuard::SocketPlayback {
                        virtual_id: shared::model::VirtualId(virtual_id),
                    }
                } else {
                    tuliprox_session::admission::EvictionReentryGuard::Session(session_token)
                };
                let remaining_result = tuliprox_session::admission::evaluate_remaining_strategies_after_grace(
                    &app_state.admission_ctx(),
                    tuliprox_session::admission::AdmissionRequest {
                        username: &user.username,
                        max_connections: user.max_connections,
                        soft_connections: user.soft_connections,
                        client_ip: &fingerprint.client_ip,
                        request_addr: &fingerprint.addr,
                        use_session_admission: true,
                        session_token: Some(session_token),
                        activate_unbound_session: true,
                        eviction_reentry_guard: eviction_guard,
                    },
                    ctx,
                    activation.admission.kind(),
                )
                .await;
                if matches!(
                    remaining_result.admission.permission(),
                    UserConnectionPermission::Allowed | UserConnectionPermission::GracePeriod
                ) {
                    passed = true;
                }
            }
        }

        if !passed {
            release_unbound_unless_kept(
                app_state,
                &user.username,
                session_token,
                activation.placeholder_transition_version,
                keep_session,
            )
            .await;
            record_connect_failed_attempt(ConnectFailedAttempt {
                app_state,
                fingerprint,
                user,
                stream_channel: stream_channel.clone(),
                provider_name: initial_input.name.clone(),
                req_headers,
                reason: ConnectFailureReason::UserConnectionsExhausted,
                failure_stage: FailureStage::Admission,
            });
            return StreamPlaybackOutcome::failure(
                create_custom_video_stream_response(
                    &app_state.provider_stream_ctx(),
                    &fingerprint.addr,
                    CustomVideoStreamType::UserConnectionsExhausted,
                )
                .into_response(),
                FailureClass::Capacity,
            );
        }
        connection_permission = UserConnectionPermission::Allowed;
        if share_stream {
            let write_lock = app_state.app_config.file_locks.write_lock_str(shared_lookup_key.as_ref()).await;
            if let Some(value) = try_shared_stream_response_if_any(
                app_state,
                shared_lookup_key.as_ref(),
                fingerprint,
                user,
                connection_permission,
                connection_kind,
                stream_channel.clone(),
                session_token,
                req_headers,
                activation.placeholder_transition_version,
                activation.placeholder_identity,
                playback_id,
                false,
                keep_session,
            )
            .await
            {
                return StreamPlaybackOutcome::success(value.into_response());
            }
            let _ = shared_lock.insert(write_lock);
        }
    }

    let stream_options = get_stream_options(&app_state.app_config, StreamResponseMode::Stream);

    let mut placeholder_identity = activation.placeholder_identity;
    let mut bound_member: Option<tuliprox_session::MemberBinding> = None;
    // Where the worker of a recording reads why its slot was closed.
    let mut recording_slot: Option<Arc<std::sync::atomic::AtomicU8>> = None;

    // A group started on an MPEG-TS member can fail over at runtime.
    let (mut stream_details, input, stream_url, mut stream_channel, group_runtime, group_burst_secs) = match &source {
        PlaybackSource::Single { input, stream_url } => {
            let session_state = app_state.active_users.get_and_update_user_session(&user.username, session_token).await;
            // A replayed session URL stays owned by the session account, even when the pin below is cleared.
            let stream_url_owner = session_state
                .as_ref()
                .filter(|session| !session.provider.is_empty() && session.stream_url.as_ref() == *stream_url)
                .map(|session| Arc::clone(&session.provider));
            let pinned_provider = pinned_provider.filter(|provider| {
                item_type.is_live()
                    || session_state
                        .as_ref()
                        .is_some_and(|session| session.media_started.load(std::sync::atomic::Ordering::Acquire))
                    || app_state.active_provider.should_reuse_playback_provider(session_token, provider)
            });
            let provider_session_headers =
                session_state.as_ref().and_then(|session| session.provider_session_headers_for(stream_url));
            let details = match create_stream_response_details(
                app_state,
                &stream_options,
                stream_url,
                &user.username,
                fingerprint,
                req_headers,
                input,
                &stream_channel,
                item_type,
                if item_type == PlaylistItemType::Catchup {
                    crate::api::model::ProviderContentRepresentationMode::Identity
                } else {
                    crate::api::model::ProviderContentRepresentationMode::PreserveOrigin
                },
                share_stream,
                connection_permission,
                pinned_provider,
                stream_url_owner.as_ref(),
                pinned_provider.is_none() || allows_provider_pool_failover(item_type),
                true,
                VirtualId::new(stream_channel.virtual_id),
                connection_priority_for_kind(user, connection_kind),
                connection_kind,
                false,
                Some(session_token),
                provider_session_headers.as_deref(),
                pinned_provider.is_some(),
                grace_mode.map(|m| matches!(m, crate::api::model::GraceMode::Hold)),
                activation.grace_context.clone(),
                None,
                preacquired_provider_handle,
            )
            .await
            {
                Ok(stream_details) => stream_details,
                Err(err) => {
                    release_unbound_unless_kept(
                        app_state,
                        &user.username,
                        session_token,
                        activation.placeholder_transition_version,
                        keep_session,
                    )
                    .await;
                    error!("Failed to stream: {err}");
                    return StreamPlaybackOutcome::failure(
                        crate::api::api_utils::stream_open_failure_status(&err).into_response(),
                        FailureClass::Stream,
                    );
                }
            };
            (details, Arc::clone(input), Arc::<str>::from(*stream_url), stream_channel, None, None)
        }
        PlaybackSource::Group { group, mode, prefer, .. } => {
            let playback = group_playback_settings(app_state, target);
            let priority = connection_priority_for_kind(user, connection_kind);
            // The start budget bounds selection, provider open and payload probe of all attempts.
            let budget_secs = if playback.start.timeout_secs == 0 { 86_400 } else { playback.start.timeout_secs };
            let start_deadline = tokio::time::Instant::now() + Duration::from_secs(budget_secs);
            let open_req = GroupOpenRequest {
                app_state,
                user,
                fingerprint,
                req_headers,
                group,
                base_channel: &stream_channel,
                stream_options: &stream_options,
                share_stream,
                connection_permission,
                connection_kind,
                priority,
                session_token,
                is_reopen: false,
                deadline: start_deadline,
            };
            let is_recording = user.is_recording_proxy_user();
            recording_slot = preacquired_provider_handle
                .as_ref()
                .and_then(|managed| managed.handle())
                .map(|handle| Arc::clone(&handle.close_reason));
            let mut reserved = preacquired_provider_handle
                .and_then(|handle| reserved_group_member(group, &stream_channel.input_name, *prefer, handle));
            let fixed_member = fixed_member_index_for(app_state, group, Some(fingerprint), Some(session_token));
            let mut exclude: Vec<usize> = Vec::new();
            let mut demoted_inputs: Vec<Arc<str>> = Vec::new();
            let mut opened: Option<OpenedGroupMember> = None;
            let mut maintenance_only = false;
            for attempt in 0..playback.start.max_attempts.max(1) {
                let remaining = start_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let excluded = excluded_members(app_state, group, user, priority, &exclude);
                let req = GroupSelectionRequest {
                    mode: mode.clone(),
                    allow_provider_grace: playback.allow_provider_grace && !is_recording,
                    allow_preempt: !is_recording,
                    exclude: &excluded,
                    demoted_inputs: &demoted_inputs,
                    prefer: if attempt == 0 { *prefer } else { None },
                    only: fixed_member,
                    ..GroupSelectionRequest::new(
                        target.name.as_str(),
                        group,
                        playback.start,
                        &fingerprint.addr,
                        &user.username,
                        priority,
                        connection_kind,
                    )
                };
                let selected = match reserved.take() {
                    Some(member) => Ok(Ok(member)),
                    None => tokio::time::timeout(remaining, acquire_group_member(app_state, req)).await,
                };
                let acquired = match selected {
                    Ok(Ok(acquired)) => acquired,
                    Ok(Err(GroupSelectionFailure::Maintenance)) => {
                        maintenance_only = exclude.is_empty();
                        break;
                    }
                    Ok(Err(GroupSelectionFailure::Exhausted | GroupSelectionFailure::NoCandidate)) | Err(_) => break,
                };
                match open_group_member(&open_req, acquired).await {
                    Ok(member) => {
                        let slot = member.details.provider_handle.as_ref().and_then(|managed| managed.handle());
                        if let (Some(reason), Some(slot)) = (&recording_slot, slot) {
                            app_state.active_provider.report_close_reason_to(slot, reason);
                        }
                        opened = Some(member);
                        break;
                    }
                    Err(failure) => {
                        if matches!(failure.class, FailureClass::Auth | FailureClass::Capacity) {
                            demoted_inputs.push(failure.input_name);
                        }
                        exclude.push(failure.index);
                        // A viewer took the reserved slot: the worker queues the recording again.
                        if recording_slot.as_ref().is_some_and(|reason| {
                            reason.load(std::sync::atomic::Ordering::Acquire)
                                == tuliprox_core::model::ProviderCloseReason::PriorityPreempted as u8
                        }) {
                            break;
                        }
                    }
                }
            }

            let Some(mut opened) = opened else {
                release_unbound_unless_kept(
                    app_state,
                    &user.username,
                    session_token,
                    activation.placeholder_transition_version,
                    keep_session,
                )
                .await;
                if maintenance_only && !is_recording {
                    return StreamPlaybackOutcome::failure(
                        maintenance_rejection_response(
                            app_state,
                            fingerprint,
                            user,
                            stream_channel,
                            &initial_input,
                            req_headers,
                            false,
                            is_head,
                        )
                        .await,
                        FailureClass::Stream,
                    );
                }
                app_state.event_manager.send_event(EventMessage::FailoverGroupExhausted {
                    target_id: target.id,
                    group_vid: group.group_vid.get(),
                });
                record_connect_failed_attempt(ConnectFailedAttempt {
                    app_state,
                    fingerprint,
                    user,
                    stream_channel: stream_channel.clone(),
                    provider_name: initial_input.name.clone(),
                    req_headers,
                    reason: ConnectFailureReason::ProviderConnectionsExhausted,
                    failure_stage: FailureStage::ProviderOpen,
                });
                // A recording must not capture the notice video, and a web player goes on with its next source.
                let response = if is_recording || fixed_member.is_some() {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                } else {
                    create_custom_video_stream_response(
                        &app_state.provider_stream_ctx(),
                        &fingerprint.addr,
                        CustomVideoStreamType::ProviderConnectionsExhausted,
                    )
                    .into_response()
                };
                return StreamPlaybackOutcome::failure(response, FailureClass::Capacity);
            };

            app_state.event_manager.send_event(EventMessage::FailoverGroupMemberSelected {
                target_id: target.id,
                group_vid: group.group_vid.get(),
                member_vid: opened.member.member_vid.get(),
                tier: opened.tier,
            });
            // The session plays the member's provider now, not the representative's.
            let member_provider =
                opened.details.provider_name.clone().unwrap_or_else(|| Arc::clone(&opened.member.input_name));
            let member_binding = tuliprox_session::MemberBinding {
                group_vid: group.group_vid.get(),
                member_vid: opened.member.member_vid.get(),
                member_index: opened.index,
                input_name: Arc::clone(&opened.member.input_name),
                member_title: Arc::clone(&opened.member.title),
                provider: Arc::clone(&member_provider),
            };
            if let Some(identity) = placeholder_identity {
                let Some(updated) = app_state
                    .active_users
                    .bind_member_and_provider_with_identity(
                        &user.username,
                        session_token,
                        member_binding.clone(),
                        member_provider,
                        Arc::clone(&opened.url),
                        identity,
                    )
                    .await
                else {
                    app_state.connection_manager.release_managed_provider_handle(opened.details.provider_handle.take());
                    return StreamPlaybackOutcome::failure(
                        stream_admission_rejected_response(StreamAdmissionError::RegistrationRejected, &user.username),
                        FailureClass::Capacity,
                    );
                };
                placeholder_identity = Some(updated);
            } else {
                app_state.active_users.bind_member(&user.username, session_token, member_binding.clone()).await;
                app_state
                    .active_users
                    .update_session_provider_binding(
                        &user.username,
                        session_token,
                        member_provider,
                        Arc::clone(&opened.url),
                    )
                    .await;
            }
            bound_member = Some(member_binding);
            let OpenedGroupMember { index, details, input, url, channel, payload, .. } = opened;
            let runtime =
                (playback.failover.enabled && payload == ProbedPayload::Ts && item_type == PlaylistItemType::Live)
                    .then(|| (Arc::clone(group), index, playback));
            (details, input, url, channel, runtime, playback.shared_burst_secs)
        }
    };

    if item_type == PlaylistItemType::Catchup {
        if let Some(provider_stream) = stream_details.stream.take() {
            let probe_deadline = Duration::from_millis(app_state.hls.proxy.origin_manifest_timeout_ms().max(1));
            match probe_catchup_payload(provider_stream, probe_deadline).await {
                Ok(CatchupPayload::Direct(provider_stream)) => stream_details.stream = Some(provider_stream),
                Ok(CatchupPayload::HlsManifest(manifest)) => {
                    return StreamPlaybackOutcome::success(
                        detected_catchup_hls_response(DetectedCatchupHlsResponseParams {
                            app_state,
                            stream_details,
                            manifest,
                            user,
                            target,
                            input: &input,
                            fingerprint,
                            session_token,
                            virtual_id: VirtualId::new(virtual_id),
                            connection_permission,
                            connection_kind,
                            fallback_stream_url: &stream_url,
                            playback_id,
                            placeholder_identity,
                            bound_member: bound_member.as_ref(),
                            keep_session,
                        })
                        .await,
                    );
                }
                Err(err) => {
                    error!("Failed to inspect catch-up payload: {err}");
                    cleanup_failed_detected_catchup_hls(
                        app_state,
                        &mut stream_details,
                        &user.username,
                        session_token,
                        keep_session,
                    )
                    .await;
                    return StreamPlaybackOutcome::failure(
                        StatusCode::BAD_GATEWAY.into_response(),
                        FailureClass::Transport,
                    );
                }
            }
        }
    }

    // When no provider stream is available, still create an ActiveClientStream if a grace period
    // needs to resolve (provider-grace with hold_stream, or user-grace). The grace task will
    // determine the correct mode (UserExhausted / ProviderExhausted / Inner) and serve the
    // appropriate custom video or terminate cleanly.
    let deferred_grace_hold_stream =
        stream_details.has_deferred_provider_open() || connection_permission == UserConnectionPermission::GracePeriod;

    if stream_details.has_stream() || deferred_grace_hold_stream {
        // let content_length = get_stream_content_length(provider_response.as_ref());
        let provider_response = stream_details
            .stream_info
            .as_ref()
            .map(|(h, sc, response_url, cvt)| (h.clone(), *sc, response_url.clone(), *cvt));
        let provider_name = stream_details.provider_name.clone();
        let actual_request_url =
            stream_details.request_url.clone().unwrap_or_else(|| Arc::<str>::from(stream_url.as_ref()));
        let log_actual_request_url = resolve_request_url_for_logging(&input, actual_request_url.as_ref());

        debug_if_enabled!(
            "Provider request mapping: allocated_provider={} actual_request_url={}",
            sanitize_sensitive_info(provider_name.as_deref().unwrap_or("?")),
            sanitize_sensitive_info(log_actual_request_url.as_ref())
        );

        if let Some((headers, status, _response_url, Some(CustomVideoStreamType::Provisioning))) =
            stream_details.stream_info.as_ref()
        {
            debug_if_enabled!("panel_api provisioning response to client: status={} headers={:?}", status, headers);
        }

        // Captured before `stream_details` is moved into `create_active_client_stream`.
        // The pinning rule is centralized in `should_pin_provider_for_session` so it stays
        // testable in isolation and in sync with the call site below.
        let should_pin_provider = should_pin_provider_for_session(&stream_details, app_state, item_type);
        let user_agent_stream_index = stream_details.user_agent_stream_index;
        // Persist this before response construction because some item types skip the later
        // create_user_session path, including placeholder sessions created by ensure_user_session_placeholder.
        if let Some(stream_index) = user_agent_stream_index {
            app_state
                .active_users
                .set_user_agent_stream_index_if_absent(&user.username, session_token, stream_index)
                .await;
        }

        let mut is_stream_shared = share_stream && !stream_details.has_deferred_provider_open();
        if let Some((_header, _status_code, _url, Some(_custom_video))) = stream_details.stream_info.as_ref() {
            if stream_details.stream.is_some() {
                is_stream_shared = false;
            }
        }
        let shared_subscriber_id = is_stream_shared.then(|| {
            tuliprox_core::model::SharedSubscriberId::from_stream_uid(app_state.connection_manager.next_stream_uid())
        });
        let mut pending_shared_cleanup = if let Some(shared_subscriber_id) = shared_subscriber_id {
            match SharedStreamManager::reserve_subscriber_cleanup(
                &app_state.connection_manager,
                shared_subscriber_id,
                fingerprint.addr,
            )
            .await
            {
                Ok(cleanup) => Some(cleanup),
                Err(reason) => {
                    release_unbound_unless_kept(
                        app_state,
                        &user.username,
                        session_token,
                        activation.placeholder_transition_version,
                        keep_session,
                    )
                    .await;
                    return StreamPlaybackOutcome::failure(
                        stream_admission_rejected_response(reason.into(), &user.username),
                        FailureClass::Capacity,
                    );
                }
            }
        } else {
            None
        };
        let mut metering = prepare_stream_metering(
            app_state,
            if is_stream_shared { shared_lookup_key.as_ref() } else { stream_url.as_ref() },
            is_stream_shared,
            stream_details.stream.is_some(),
            stream_details.has_deferred_provider_open(),
        );
        if let (Some(cleanup), Some(request_id)) = (
            pending_shared_cleanup.as_mut(),
            stream_details
                .provider_handle
                .as_ref()
                .and_then(|managed| managed.handle())
                .and_then(|handle| handle.playback_request_id),
        ) {
            cleanup.set_provider_request_identity(session_token, request_id);
        }
        let provider_handle = if is_stream_shared && !stream_details.has_deferred_provider_open() {
            // Transfer the ManagedProviderHandle to the shared-stream manager.
            // Ownership stays with the managed type across all awaits; the shared-stream
            // manager disarms it only once it holds the write lock and commits to a new
            // shared origin. If the future is cancelled before that point the Drop guard
            // releases the slot.
            stream_details.provider_handle.take()
        } else {
            None
        };

        stream_channel.shared = is_stream_shared;
        if is_stream_shared {
            stream_channel.shared_joined_existing = Some(false);
            stream_channel.shared_stream_id = Some(u64::from(metering.meter_uid));
        } else {
            stream_channel.shared_joined_existing = None;
            stream_channel.shared_stream_id = None;
        }
        if is_stream_shared {
            stream_details.shared_subscriber_id =
                pending_shared_cleanup.as_ref().map(tuliprox_session::PendingSharedSubscriberCleanup::capability);
        }
        // In the no-limits path there may be no placeholder yet. The body needs the
        // session's media flag before its first byte; create that session now.
        // Only the write-lock created bit decides ownership: a concurrent
        // request may have inserted the session after the checks above, and
        // an adopter must not terminate it on a later registration error.
        let mut created_media_session: Option<(tuliprox_session::SessionIdentity, u64)> = None;
        let mut adopted_media_version: Option<u64> = None;
        if !is_stream_shared
            && !item_type.is_live()
            && item_type.requires_provider_affinity()
            && placeholder_identity.is_none()
            && request_class != Some(PlaybackRequestClass::FollowUp)
            && app_state.active_users.media_started_flag(&user.username, session_token).await.is_none()
        {
            if let Some(provider) = provider_name.as_deref() {
                let (version, identity, created) = app_state
                    .active_users
                    .ensure_user_session_placeholder_with_identity(
                        crate::api::model::CreateUserSessionParams {
                            user,
                            session_token,
                            virtual_id,
                            provider,
                            stream_url: actual_request_url.as_ref(),
                            addr: &fingerprint.addr,
                            client_ip: &fingerprint.client_ip,
                            connection_permission,
                            connection_kind: Some(connection_kind),
                            socket_bound,
                        },
                        playback_id,
                        false,
                    )
                    .await;
                placeholder_identity = Some(identity);
                if created {
                    created_media_session = Some((identity, version));
                } else {
                    adopted_media_version = Some(version);
                }
            }
        }
        let has_group_runtime = group_runtime.is_some();
        // Resolved once, so the member switches and the shared stream use the same value.
        let burst_secs = app_state.app_config.config.load().resolve_shared_burst_secs(group_burst_secs, &input);
        let has_provider_stream = stream_details.stream.is_some() && stream_details.custom_reason.is_none();
        let group_driver = group_runtime.filter(|_| has_provider_stream).map(|(group, index, playback)| {
            GroupFailoverDriver::new(
                Arc::new(GroupFailoverContext {
                    app_state: Arc::clone(app_state),
                    target: Arc::clone(target),
                    target_name: target.name.as_str().into(),
                    group,
                    playback,
                    user: user.clone(),
                    fingerprint: fingerprint.clone(),
                    req_headers: req_headers.clone(),
                    session_token: Arc::from(session_token),
                    connection_kind,
                    connection_permission,
                    share_stream,
                    base_channel: stream_channel.clone(),
                    shared_key: is_stream_shared.then(|| Arc::from(shared_lookup_key.as_ref())),
                    recording_slot,
                }),
                index,
                burst_secs,
            )
        });
        // A shared producer fails over inside the stream it feeds; a direct response through its
        // client stream, which owns the provider slot.
        let group_failover = match group_driver {
            Some(driver) if is_stream_shared => {
                // The shared stream takes over this handle below.
                let slot = provider_handle.as_ref();
                stream_details.stream =
                    stream_details.stream.take().map(|stream| GroupFailoverStream::new(driver, stream, slot).boxed());
                None
            }
            driver => driver,
        };
        let has_custom_video = stream_details_has_custom_video(&stream_details);
        let config = app_state.app_config.config.load();

        if should_apply_first_rap_start(item_type, is_stream_shared, has_custom_video, has_group_runtime) {
            if let Some(stream) = stream_details.stream.take() {
                stream_details.stream = Some(crate::api::model::FirstRapStream::new(stream).boxed());
            }
        }
        let open_failure = open_failure_class(&stream_details);
        if let Some(identity) = placeholder_identity {
            let limits_enabled = config.user_access_control && (user.max_connections > 0 || user.soft_connections > 0);
            stream_details.session_registration = Some(tuliprox_session::PlaybackSessionRegistration {
                identity,
                enforce_limits: limits_enabled && !is_free_join,
                grace_admitted: connection_permission == UserConnectionPermission::GracePeriod,
            });
        }
        let outcome = match create_active_client_stream(crate::api::model::ActiveClientStreamParams {
            stream_details,
            app_state,
            user,
            connection_permission,
            connection_kind,
            fingerprint,
            stream_channel,
            socket_bound,
            session_token: Some(session_token),
            req_headers,
            meter_uid: metering.meter_uid,
            meter_stream: metering.meter_stream,
            group_failover,
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                cleanup_failed_media_session(
                    app_state,
                    &user.username,
                    session_token,
                    created_media_session,
                    adopted_media_version.or(activation.placeholder_transition_version),
                )
                .await;
                return StreamPlaybackOutcome::failure(
                    stream_admission_rejected_response(error, &user.username),
                    FailureClass::Capacity,
                );
            }
        };
        let stream_resp = if is_stream_shared {
            debug_if_enabled!(
                "Streaming shared stream request from {}",
                sanitize_sensitive_info(log_actual_request_url.as_ref())
            );
            let Some(pending_shared_cleanup) = pending_shared_cleanup else {
                return StreamPlaybackOutcome::failure(
                    stream_admission_rejected_response(StreamAdmissionError::RegistrationRejected, &user.username),
                    FailureClass::Capacity,
                );
            };
            // Shared Stream response
            let shared_headers = provider_response.as_ref().map_or_else(Vec::new, |(h, _, _, _)| h.clone());
            let shared_subscriber_id = pending_shared_cleanup.capability().subscriber_id();
            if let Some((broadcast_stream, _shared_provider, _cleanup_capability)) =
                SharedStreamManager::register_shared_stream(
                    SharedStreamCtx {
                        app_config: &app_state.app_config,
                        shared_stream_manager: &app_state.shared_stream_manager,
                        active_provider: &app_state.active_provider,
                        connection_manager: &app_state.connection_manager,
                    },
                    shared_lookup_key.as_ref(),
                    outcome.stream,
                    &fingerprint.addr,
                    shared_subscriber_id,
                    shared_headers,
                    stream_options.buffer_size_for_cluster(buffer_cluster),
                    burst_secs,
                    provider_handle,
                    pending_shared_cleanup,
                    connection_priority_for_kind(user, connection_kind),
                    connection_kind,
                    &user.username,
                    session_token,
                )
                .await
            {
                metering.commit_shared_registration();
                let (status_code, header_map) =
                    get_stream_response_with_headers(provider_response.map(|(h, s, _, _)| (h, s)));
                let mut response = axum::response::Response::builder().status(status_code);
                for (key, value) in &header_map {
                    response = response.header(key, value);
                }
                let mut response = try_unwrap_body!(response.body(axum::body::Body::from_stream(broadcast_stream)));
                mark_response_as_uncompressed(&mut response);
                super::attach_stream_uid_header_if_eligible(
                    &mut response,
                    app_state,
                    user,
                    item_type,
                    outcome.stream_uid,
                );
                response
            } else {
                StatusCode::BAD_REQUEST.into_response()
            }
        } else {
            // Previously, we always persisted the provider's final request URL into the session.
            // For VOD-like playback that can be the wrong thing to reuse later: a seek or reopen
            // should start from the canonical playback entrypoint, not from a provider-specific
            // redirected target that happened to be used for an earlier request.
            // For Movies/Series/Catchup we therefore keep the canonical request URL in the session.
            // That avoids "session poisoning" where later seeks/resumes inherit a non-canonical URL.
            // For live playback we still keep the redirected URL when available, because staying on
            // the chosen upstream edge/server is often desirable there.
            let session_url: Cow<'_, str> = if matches!(
                item_type,
                PlaylistItemType::Catchup
                    | PlaylistItemType::Video
                    | PlaylistItemType::LocalVideo
                    | PlaylistItemType::LocalAudio
                    | PlaylistItemType::Series
                    | PlaylistItemType::LocalSeries
                    | PlaylistItemType::SeriesInfo
                    | PlaylistItemType::LocalSeriesInfo
            ) {
                Cow::Owned(actual_request_url.to_string())
            } else {
                provider_response
                    .as_ref()
                    .and_then(|(_, _, u, _)| u.as_ref())
                    .map_or_else(|| Cow::Owned(actual_request_url.to_string()), |url| Cow::Owned(url.to_string()))
            };
            let log_session_url = resolve_request_url_for_logging(&input, session_url.as_ref());
            if log_enabled!(log::Level::Debug) {
                if log_session_url.eq(log_actual_request_url.as_ref()) {
                    debug!(
                        "Streaming stream request from {}",
                        sanitize_sensitive_info(log_actual_request_url.as_ref())
                    );
                } else {
                    debug!(
                        "Streaming stream request for {} from {}",
                        sanitize_sensitive_info(log_actual_request_url.as_ref()),
                        sanitize_sensitive_info(log_session_url.as_ref())
                    );
                }
            }
            let (status_code, header_map) =
                get_stream_response_with_headers(provider_response.map(|(h, s, _, _)| (h, s)));
            let mut response = axum::response::Response::builder().status(status_code);
            for (key, value) in &header_map {
                response = response.header(key, value);
            }

            if let Some(provider) = provider_name {
                if matches!(
                    item_type,
                    PlaylistItemType::LiveHls
                        | PlaylistItemType::LiveDash
                        | PlaylistItemType::Video
                        | PlaylistItemType::Series
                        | PlaylistItemType::SeriesInfo
                        | PlaylistItemType::LocalSeries
                        | PlaylistItemType::LocalSeriesInfo
                        | PlaylistItemType::Catchup
                ) {
                    if let Err(error) = finalize_direct_playback_session(DirectPlaybackSessionCommit {
                        app_state,
                        user,
                        session_token,
                        virtual_id,
                        provider: &provider,
                        session_url: &session_url,
                        addr: &fingerprint.addr,
                        client_ip: &fingerprint.client_ip,
                        connection_permission,
                        connection_kind,
                        socket_bound,
                        placeholder_identity,
                        bound_member: bound_member.as_ref(),
                        playback_id,
                        user_agent_stream_index,
                        should_pin_provider,
                        item_type,
                        playback_extension,
                    })
                    .await
                    {
                        return StreamPlaybackOutcome::failure(
                            stream_admission_rejected_response(error, &user.username),
                            FailureClass::Capacity,
                        );
                    }
                    if item_type == PlaylistItemType::Catchup {
                        app_state.active_users.mark_direct_archive(&user.username, session_token).await;
                    }
                }
            }

            let body_stream = prepare_body_stream(app_state, item_type, outcome.stream);
            let mut response = try_unwrap_body!(response.body(body_stream));
            mark_response_as_uncompressed(&mut response);
            super::attach_stream_uid_header_if_eligible(&mut response, app_state, user, item_type, outcome.stream_uid);
            response
        };

        let failure_class = open_failure
            .or_else(|| (!stream_resp.status().is_success()).then(|| FailureClass::from_status(stream_resp.status())));
        return match failure_class {
            Some(class) => StreamPlaybackOutcome::failure(stream_resp, class),
            None => StreamPlaybackOutcome::success(stream_resp),
        };
    }
    app_state.connection_manager.release_managed_provider_handle(stream_details.provider_handle);
    release_unbound_unless_kept(
        app_state,
        &user.username,
        session_token,
        activation.placeholder_transition_version,
        keep_session,
    )
    .await;
    if stream_details.custom_reason == Some(ProviderStreamCustomReason::ProviderExhausted) {
        record_connect_failed_attempt(ConnectFailedAttempt {
            app_state,
            fingerprint,
            user,
            stream_channel,
            provider_name: stream_details.provider_name.unwrap_or_else(|| input.name.clone()),
            req_headers,
            reason: ConnectFailureReason::ProviderConnectionsExhausted,
            failure_stage: FailureStage::Admission,
        });
        return StreamPlaybackOutcome::failure(
            create_custom_video_stream_response(
                &app_state.provider_stream_ctx(),
                &fingerprint.addr,
                CustomVideoStreamType::ProviderConnectionsExhausted,
            )
            .into_response(),
            FailureClass::Capacity,
        );
    }
    StreamPlaybackOutcome::failure(
        crate::api::model::fallback_status_response(
            no_custom_video_fallback_status(&app_state.app_config),
            CustomVideoStreamType::ChannelUnavailable,
        ),
        FailureClass::Stream,
    )
}

/// Cleans up after a failed stream registration. Only a call that
/// inserted the placeholder (`created_media_session`) may terminate
/// it, fenced by the identity and transition version from the
/// inserting write; an adopter releases only its own reservation,
/// fenced by the version its adopting write committed. Without
/// either fence this call owns nothing and must not mutate a
/// reservation another writer may have adopted in between.
async fn cleanup_failed_media_session(
    app_state: &Arc<AppState>,
    username: &str,
    session_token: &str,
    created_media_session: Option<(tuliprox_session::SessionIdentity, u64)>,
    fallback_transition_version: Option<u64>,
) {
    if let Some((identity, version)) = created_media_session {
        app_state
            .active_users
            .terminate_session_if_identity_and_version(username, session_token, identity, version)
            .await;
    } else if let Some(fallback_transition_version) = fallback_transition_version {
        app_state
            .active_users
            .release_unbound_session_reservation(username, session_token, Some(fallback_transition_version), true)
            .await;
    }
}

struct DirectPlaybackSessionCommit<'a> {
    app_state: &'a Arc<AppState>,
    user: &'a ProxyUserCredentials,
    session_token: &'a str,
    virtual_id: u32,
    provider: &'a Arc<str>,
    session_url: &'a str,
    addr: &'a std::net::SocketAddr,
    client_ip: &'a str,
    connection_permission: UserConnectionPermission,
    connection_kind: crate::api::model::ConnectionKind,
    socket_bound: bool,
    placeholder_identity: Option<tuliprox_session::SessionIdentity>,
    bound_member: Option<&'a tuliprox_session::MemberBinding>,
    playback_id: Option<&'a str>,
    user_agent_stream_index: Option<u64>,
    should_pin_provider: bool,
    item_type: PlaylistItemType,
    playback_extension: Option<&'a str>,
}

async fn finalize_direct_playback_session(params: DirectPlaybackSessionCommit<'_>) -> Result<(), StreamAdmissionError> {
    let DirectPlaybackSessionCommit {
        app_state,
        user,
        session_token,
        virtual_id,
        provider,
        session_url,
        addr,
        client_ip,
        connection_permission,
        connection_kind,
        socket_bound,
        placeholder_identity,
        bound_member,
        playback_id,
        user_agent_stream_index,
        should_pin_provider,
        item_type,
        playback_extension,
    } = params;
    let session_params = crate::api::model::CreateUserSessionParams {
        user,
        session_token,
        virtual_id,
        provider: provider.as_ref(),
        stream_url: session_url,
        addr,
        client_ip,
        connection_permission,
        connection_kind: Some(connection_kind),
        socket_bound,
    };
    if let Some(identity) = placeholder_identity {
        if app_state
            .active_users
            .create_user_session_checked_with_playback_id(session_params, Some((identity, bound_member)), playback_id)
            .await
            .is_none()
        {
            return Err(StreamAdmissionError::RegistrationRejected);
        }
    } else {
        let _ = app_state.active_users.create_user_session_with_playback_id(session_params, playback_id).await;
    }
    if let Some(stream_index) = user_agent_stream_index {
        app_state.active_users.set_user_agent_stream_index_if_absent(&user.username, session_token, stream_index).await;
    }
    if should_pin_provider {
        let reservation_ttl_secs = get_session_reservation_ttl_secs(app_state, item_type);
        if reservation_ttl_secs > 0 {
            app_state.active_provider.refresh_adaptive_playback_lease(
                provider,
                session_token,
                PlaybackKind::classify(item_type, playback_extension),
                reservation_ttl_secs,
            );
        }
    }
    Ok(())
}

/// Releases an unbound session reservation and produces the standard exhausted response,
/// either suppressing reentry or returning the user connections exhausted custom video.
pub(crate) async fn release_reservation_and_exhausted_response(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    session_token: &str,
    placeholder_version: Option<u64>,
    is_reentry_suppressed: bool,
    fingerprint: &Fingerprint,
    keep_session: bool,
) -> axum::response::Response {
    release_unbound_unless_kept(app_state, &user.username, session_token, placeholder_version, keep_session).await;
    if is_reentry_suppressed {
        reentry_suppressed_response()
    } else {
        create_custom_video_stream_response(
            &app_state.provider_stream_ctx(),
            &fingerprint.addr,
            CustomVideoStreamType::UserConnectionsExhausted,
        )
        .into_response()
    }
}

/// Determines whether stream details indicate a custom video substitution.
pub(crate) fn stream_details_has_custom_video(details: &crate::api::model::StreamDetails) -> bool {
    details.custom_reason.is_some() || details.stream_info.as_ref().is_some_and(|(_, _, _, cv)| cv.is_some())
}

/// Determines whether a fresh stream start begins at its first random access point.
///
/// First-RAP start applies only to shared raw live streams (not direct streams, adaptive HLS/DASH,
/// VOD, series or catch-up), without custom video substitution and without a failover group
/// runtime (group streams align their first member in the splice aligner instead).
pub(crate) fn should_apply_first_rap_start(
    item_type: PlaylistItemType,
    is_stream_shared: bool,
    has_custom_video: bool,
    has_group_runtime: bool,
) -> bool {
    item_type == PlaylistItemType::Live && is_stream_shared && !has_custom_video && !has_group_runtime
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::PlaylistItemType;

    #[tokio::test]
    async fn head_probe_without_placeholder_keeps_the_existing_session() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = crate::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            user_access_control: true,
            ..crate::model::Config::default()
        };
        let app_state = crate::api::model::create_test_app_state(config);
        let user = crate::api::api_utils::create_api_proxy_user(&app_state);
        let addr: std::net::SocketAddr = "127.0.0.1:55410".parse().expect("addr");
        let token = "tp:head-2|api_user|100";
        let create = |token: &'static str| crate::api::model::CreateUserSessionParams {
            user: &user,
            session_token: token,
            virtual_id: 100,
            provider: "provider_a",
            stream_url: "http://127.0.0.1:1/live/user/pass/100.ts",
            addr: &addr,
            client_ip: "127.0.0.1",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(crate::api::model::ConnectionKind::Normal),
            socket_bound: false,
        };
        app_state.active_users.create_user_session(create(token)).await;
        // An unfenced release bumps the transition version of the session it releases.
        let version = || async {
            app_state.active_users.get_user_session("api_user", token).await.map(|session| session.transition_version)
        };
        let before = version().await.expect("session");

        release_unbound_unless_kept(&app_state, "api_user", token, None, true).await;
        assert_eq!(version().await, Some(before));
        release_unbound_unless_kept(&app_state, "api_user", token, Some(before), true).await;
        assert_eq!(version().await, Some(before));

        release_unbound_unless_kept(&app_state, "api_user", token, None, false).await;
        assert_eq!(version().await, Some(before + 1));
    }

    #[test]
    fn test_should_apply_first_rap_start_matrix() {
        // Base accepting case: Live, shared, no custom video, no group runtime
        assert!(should_apply_first_rap_start(PlaylistItemType::Live, true, false, false));

        // Isolate is_stream_shared == false: direct streams must reject
        assert!(!should_apply_first_rap_start(PlaylistItemType::Live, false, false, false));

        // Isolate item_type: non-Live variants must reject
        assert!(!should_apply_first_rap_start(PlaylistItemType::LiveHls, true, false, false));
        assert!(!should_apply_first_rap_start(PlaylistItemType::LiveDash, true, false, false));
        assert!(!should_apply_first_rap_start(PlaylistItemType::LiveUnknown, true, false, false));
        assert!(!should_apply_first_rap_start(PlaylistItemType::Video, true, false, false));
        assert!(!should_apply_first_rap_start(PlaylistItemType::Series, true, false, false));
        assert!(!should_apply_first_rap_start(PlaylistItemType::Catchup, true, false, false));

        // Isolate custom video: must reject
        assert!(!should_apply_first_rap_start(PlaylistItemType::Live, true, true, false));

        // Isolate group runtime: must reject (group streams align by the splice aligner)
        assert!(!should_apply_first_rap_start(PlaylistItemType::Live, true, false, true));
    }

    fn pcr_burst(video_pid: u16) -> Vec<u8> {
        use crate::api::api_utils::tests::group_playback_support::member_pcr_gop;

        let mut burst = Vec::new();
        for pcr_secs in 0..=5 {
            burst.extend(member_pcr_gop(video_pid, pcr_secs, 2));
        }
        burst
    }

    async fn open_plain_live_ts_response(
        env: &crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv,
        session_token: &str,
        port: u16,
    ) -> axum::response::Response {
        let origin_url = format!("http://{}/live/viewer/secret/101.ts", env.origins["solis"].addr);
        let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
        let mut user = ProxyUserCredentials::default();
        user.username = "viewer".to_string();
        user.password = "secret".to_string();
        user.max_connections = 2;
        user.proxy = shared::model::ProxyType::Reverse(None);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let fingerprint = Fingerprint::new(format!("fp-{port}"), "127.0.0.1".to_string(), addr);
        env.app_state.active_users.add_connection(&addr).await;
        let stream_channel = StreamChannel {
            target_id: env.target.id,
            virtual_id: 9001,
            group_virtual_id: None,
            provider_id: 101,
            input_name: Arc::clone(&input.name),
            item_type: PlaylistItemType::Live,
            cluster: shared::model::XtreamCluster::Live,
            group: "General".intern(),
            title: "Live TS".intern(),
            url: origin_url.as_str().intern(),
            shared: false,
            shared_joined_existing: None,
            shared_stream_id: None,
            technical: None,
            epg_channel_id: None,
            epg_reference_ts: None,
            upstream_user_agent: None,
        };
        crate::api::api_utils::streaming::stream_response(
            &fingerprint,
            &env.app_state,
            session_token,
            None,
            stream_channel,
            PlaybackSource::Single { input: &input, stream_url: &origin_url },
            None,
            &HeaderMap::new(),
            &env.target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            false,
            None,
            false,
            false,
            false,
        )
        .await
        .into_response()
    }

    #[tokio::test]
    async fn test_direct_live_ts_stream_delivers_startup_burst_without_hold() {
        use crate::api::api_utils::tests::group_playback_support::{
            first_keyframe_pcr, has_pid, read_body_until, FakeOriginMode, GroupPlaybackEnv,
        };

        const VIDEO_PID: u16 = 0x200;
        let env = GroupPlaybackEnv::builder(&["solis"])
            .origin_mode("solis", FakeOriginMode::TsThenStall(pcr_burst(VIDEO_PID)))
            .build()
            .await;

        let started = tokio::time::Instant::now();
        let response = open_plain_live_ts_response(&env, "direct-live-burst", 55201).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let (body, ended) = read_body_until(response, Duration::from_secs(2), |read| has_pid(read, VIDEO_PID)).await;
        let elapsed = started.elapsed();

        assert!(has_pid(&body, VIDEO_PID), "direct live TS stream must deliver the startup burst without holding");
        assert!(!ended, "origin remains open while stalled after the burst");
        assert!(
            elapsed < Duration::from_millis(400),
            "direct live TS stream must deliver first bytes before the settle window (elapsed: {elapsed:?})"
        );
        assert_eq!(
            first_keyframe_pcr(&body, VIDEO_PID),
            Some(0),
            "direct live TS stream must keep the provider burst starting at GOP 0"
        );
    }

    #[tokio::test]
    async fn test_shared_live_ts_stream_starts_at_first_rap_without_hold() {
        use crate::api::api_utils::tests::group_playback_support::{
            first_keyframe_pcr, has_pid, read_body_until, FakeOriginMode, GroupPlaybackEnv,
        };

        const VIDEO_PID: u16 = 0x200;
        let env = GroupPlaybackEnv::builder(&["solis"])
            .share_ts()
            .origin_mode("solis", FakeOriginMode::TsThenStall(pcr_burst(VIDEO_PID)))
            .build()
            .await;

        let started = tokio::time::Instant::now();
        let response = open_plain_live_ts_response(&env, "shared-live-burst", 55202).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let (body, ended) = read_body_until(response, Duration::from_secs(2), |read| has_pid(read, VIDEO_PID)).await;
        let elapsed = started.elapsed();

        assert!(has_pid(&body, VIDEO_PID), "shared live TS stream must deliver the startup burst at once");
        assert!(!ended, "origin remains open while stalled after the burst");
        assert!(
            elapsed < Duration::from_millis(400),
            "shared fresh start must deliver first bytes before the settle window (elapsed: {elapsed:?})"
        );
        assert_eq!(first_keyframe_pcr(&body, VIDEO_PID), Some(0), "shared fresh start begins at the first RAP (GOP 0)");
    }

    #[tokio::test]
    async fn direct_vod_rejected_fence_skips_side_effects_and_leaves_winner_intact() {
        let app_state = crate::api::api_utils::tests::create_test_app_state();
        let provider_name: Arc<str> = "local_media".intern();
        let mut user = ProxyUserCredentials::default();
        user.username = "vod-fence-user".to_string();
        user.max_connections = 2;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 55_240));
        let session_token = "tok-vod-fence";
        let initial_url = "http://provider-1.example/movie/101.mp4";
        let winning_url = "http://provider-1.example/movie/winner.mp4";

        let (_, stale_identity, _) = app_state
            .active_users
            .ensure_user_session_placeholder_with_identity(
                crate::api::model::CreateUserSessionParams {
                    user: &user,
                    session_token,
                    virtual_id: 101,
                    provider: provider_name.as_ref(),
                    stream_url: initial_url,
                    addr: &addr,
                    client_ip: "",
                    connection_permission: UserConnectionPermission::Allowed,
                    connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                    socket_bound: false,
                },
                Some("pb-vod"),
                false,
            )
            .await;

        app_state
            .active_users
            .create_user_session_with_playback_id(
                crate::api::model::CreateUserSessionParams {
                    user: &user,
                    session_token,
                    virtual_id: 101,
                    provider: "provider_winner",
                    stream_url: winning_url,
                    addr: &addr,
                    client_ip: "",
                    connection_permission: UserConnectionPermission::Allowed,
                    connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                    socket_bound: false,
                },
                Some("pb-vod"),
            )
            .await;

        let result = finalize_direct_playback_session(DirectPlaybackSessionCommit {
            app_state: &app_state,
            user: &user,
            session_token,
            virtual_id: 101,
            provider: &provider_name,
            session_url: initial_url,
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: crate::api::model::ConnectionKind::Normal,
            socket_bound: false,
            placeholder_identity: Some(stale_identity),
            bound_member: None,
            playback_id: Some("pb-vod"),
            user_agent_stream_index: Some(3),
            should_pin_provider: true,
            item_type: PlaylistItemType::Video,
            playback_extension: Some("mp4"),
        })
        .await;

        assert!(
            matches!(result, Err(StreamAdmissionError::RegistrationRejected)),
            "stale VOD fence must reject with RegistrationRejected"
        );
        let winning_session = app_state
            .active_users
            .get_user_session(&user.username, session_token)
            .await
            .expect("winning session must remain alive");
        assert_eq!(winning_session.provider.as_ref(), "provider_winner");
        assert_eq!(winning_session.stream_url.as_ref(), winning_url);
        assert_eq!(winning_session.user_agent_stream_index, None);
        assert!(
            !app_state.active_provider.should_reuse_playback_provider(session_token, &provider_name),
            "rejected VOD fence must not refresh provider lease"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn direct_playback_commit_stores_forwarded_client_ip() {
        let app_state = crate::api::api_utils::tests::create_test_app_state();
        let provider_name: Arc<str> = "local_media".intern();
        let mut user = ProxyUserCredentials::default();
        user.username = "direct-ip-user".to_string();
        user.max_connections = 2;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 55_243));
        let result = finalize_direct_playback_session(DirectPlaybackSessionCommit {
            app_state: &app_state,
            user: &user,
            session_token: "tok-direct-ip",
            virtual_id: 101,
            provider: &provider_name,
            session_url: "http://provider-1.example/movie/101.mp4",
            addr: &addr,
            client_ip: "203.0.113.9",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: crate::api::model::ConnectionKind::Normal,
            socket_bound: false,
            placeholder_identity: None,
            bound_member: None,
            playback_id: None,
            user_agent_stream_index: None,
            should_pin_provider: false,
            item_type: PlaylistItemType::Video,
            playback_extension: Some("mp4"),
        })
        .await;
        assert!(matches!(result, Ok(())), "direct playback commit succeeds: {result:?}");
        let session = app_state
            .active_users
            .get_user_session(&user.username, "tok-direct-ip")
            .await
            .expect("committed session exists");
        assert_eq!(session.client_ip, "203.0.113.9");
    }

    #[tokio::test]
    async fn failed_media_session_cleanup_terminates_only_the_inserting_call() {
        let app_state = crate::api::api_utils::tests::create_test_app_state();
        let mut user = ProxyUserCredentials::default();
        user.username = "media-cleanup-user".to_string();
        user.max_connections = 2;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 55_241));
        let session_token = "tok-media-cleanup";
        let (first_version, first_identity, first_created) = app_state
            .active_users
            .ensure_user_session_placeholder_with_identity(
                crate::api::model::CreateUserSessionParams {
                    user: &user,
                    session_token,
                    virtual_id: 101,
                    provider: "local_media",
                    stream_url: "http://provider-1.example/movie/101.mp4",
                    addr: &addr,
                    client_ip: "",
                    connection_permission: UserConnectionPermission::Allowed,
                    connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                    socket_bound: false,
                },
                Some("pb-media"),
                false,
            )
            .await;
        assert_eq!((first_version, first_created), (1, true), "the inserting call reports created");
        let (second_version, second_identity, second_created) = app_state
            .active_users
            .ensure_user_session_placeholder_with_identity(
                crate::api::model::CreateUserSessionParams {
                    user: &user,
                    session_token,
                    virtual_id: 101,
                    provider: "local_media",
                    stream_url: "http://provider-1.example/movie/101.mp4",
                    addr: &addr,
                    client_ip: "",
                    connection_permission: UserConnectionPermission::Allowed,
                    connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                    socket_bound: false,
                },
                Some("pb-media"),
                false,
            )
            .await;
        assert_eq!((second_version, second_created), (2, false), "the adopting call reports not created");
        assert_eq!(second_identity, first_identity, "adoption keeps the same incarnation");

        // An adopter has no created session to terminate and no
        // fence version here: cleanup owns nothing and leaves the
        // adopted session exactly as the adopting write left it.
        cleanup_failed_media_session(&app_state, &user.username, session_token, None, None).await;
        let session =
            app_state.active_users.get_user_session(&user.username, session_token).await.expect("adopted session");
        assert_eq!(session.identity(), first_identity);
        assert_eq!(session.transition_version, second_version, "unfenced cleanup advanced no version");

        // A stale creator version must not end the adopted session either.
        cleanup_failed_media_session(
            &app_state,
            &user.username,
            session_token,
            Some((first_identity, first_version)),
            None,
        )
        .await;
        assert!(
            app_state.active_users.get_user_session(&user.username, session_token).await.is_some(),
            "stale creator cleanup leaves the adopted session"
        );

        // The current creator cleanup terminates exactly its placeholder.
        // Unfenced cleanup above changed nothing, so the creator
        // fence uses the version the adopting write committed.
        let current_version = app_state
            .active_users
            .get_user_session(&user.username, session_token)
            .await
            .expect("adopted session")
            .transition_version;
        assert_eq!(current_version, second_version, "unfenced cleanup left the adopting version standing");
        cleanup_failed_media_session(
            &app_state,
            &user.username,
            session_token,
            Some((first_identity, current_version)),
            None,
        )
        .await;
        assert!(
            app_state.active_users.get_user_session(&user.username, session_token).await.is_none(),
            "current creator cleanup ends the placeholder"
        );
    }

    #[tokio::test]
    async fn failed_media_cleanup_without_a_fence_version_leaves_the_session_untouched() {
        let app_state = crate::api::api_utils::tests::create_test_app_state();
        let mut user = ProxyUserCredentials::default();
        user.username = "media-cleanup-unfenced-user".to_string();
        user.max_connections = 2;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 55_242));
        let session_token = "tok-media-cleanup-unfenced";
        let (version, identity, created) = app_state
            .active_users
            .ensure_user_session_placeholder_with_identity(
                crate::api::model::CreateUserSessionParams {
                    user: &user,
                    session_token,
                    virtual_id: 101,
                    provider: "local_media",
                    stream_url: "http://provider-1.example/movie/101.mp4",
                    addr: &addr,
                    client_ip: "",
                    connection_permission: UserConnectionPermission::Allowed,
                    connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                    socket_bound: false,
                },
                Some("pb-media-unfenced"),
                false,
            )
            .await;
        assert_eq!((version, created), (1, true));
        assert!(identity.incarnation > 0);

        // No creator fence and no fallback version: cleanup owns
        // nothing and must not advance or expire the reservation.
        cleanup_failed_media_session(&app_state, &user.username, session_token, None, None).await;
        let session = app_state
            .active_users
            .get_user_session(&user.username, session_token)
            .await
            .expect("unfenced cleanup leaves the session standing");
        assert_eq!(session.transition_version, version, "unfenced cleanup advanced no version");
        assert_eq!(session.identity(), identity);
    }
}
