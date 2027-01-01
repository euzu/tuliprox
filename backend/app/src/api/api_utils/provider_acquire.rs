use super::{
    accepts_requested_stream_url, activate_session_before_stream_open_with_playback_id, blocks_new_playback,
    cleanup_failed_detected_catchup_hls, connection_priority_for_kind, create_stream_response_details,
    detected_catchup_hls_response,
    failover_group::{
        acquire_group_member, effective_client_ip, excluded_members, fixed_member_index_for, group_playback_settings,
        group_representative, group_shared_key, open_failure_class, open_group_member, reserved_group_member,
        shared_group_plays_other_member, wait_for_user_capacity, AcquiredMember, GroupOpenRequest,
        GroupSelectionFailure, GroupSelectionRequest, OpenedGroupMember, PlaybackSource, ProbedPayload,
    },
    failover_group_runtime::{GroupFailoverContext, GroupFailoverDriver, GroupFailoverStream},
    get_session_reservation_ttl_secs, get_stream_options, is_socket_bound_playback_session, is_stream_share_enabled,
    maintenance_rejection_response, mark_response_as_uncompressed, no_custom_video_fallback_status,
    prepare_body_stream, prepare_stream_metering, probe_catchup_payload, record_connect_failed_attempt,
    reentry_suppressed_response, resolve_request_url_for_logging, resolve_stalker_stream_for_account,
    resolve_xtream_vod_provider_url, select_provider_stream_url, should_pin_provider_for_session, stalker_stream_kind,
    stream_admission_rejected_response, try_shared_stream_response_if_any, try_unwrap_body, CatchupPayload,
    ConnectFailedAttempt, DetectedCatchupHlsResponseParams, ExactProviderAcquire, PlaybackRequestClass,
    SessionActivationRequest, SessionFence, StreamMeteringConfig, StreamOptions, StreamResponseMode,
    StreamingAcquireOptions, LEASE_EXPIRY_RECHECK_FLOOR,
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

pub(super) struct SplitProviderStreamOpen {
    pub stream: Option<BoxedProviderStream>,
    pub info: ProviderStreamInfo,
    pub provider_session_headers: ProviderSessionHeaders,
    pub raw_response_headers: Option<tuliprox_session::ProviderStreamHeader>,
}

/// Splits a provider open into stream, response info, session headers, and optional raw headers.
/// An upstream error of a finite HLS resource carries no stream, only its status and forwarded headers.
pub(super) fn split_provider_stream_open(open: crate::api::model::ProviderStreamOpen) -> SplitProviderStreamOpen {
    match open {
        crate::api::model::ProviderStreamOpen::Stream(response) => SplitProviderStreamOpen {
            stream: Some(response.stream),
            info: response.info,
            provider_session_headers: response.provider_session_headers,
            raw_response_headers: response.raw_response_headers,
        },
        crate::api::model::ProviderStreamOpen::UpstreamStatus { status, headers } => SplitProviderStreamOpen {
            stream: None,
            info: Some((headers, status, None, None)),
            provider_session_headers: ProviderSessionHeaders::default(),
            raw_response_headers: None,
        },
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

/// Borrowed arguments of one provider stream request.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ProviderStreamRequest<'a> {
    pub(crate) fingerprint: &'a Fingerprint,
    pub(crate) app_state: &'a Arc<AppState>,
    pub(crate) session_token: &'a str,
    pub(crate) request_class: Option<PlaybackRequestClass>,
    pub(crate) stream_channel: StreamChannel,
    pub(crate) source: PlaybackSource<'a>,
    pub(crate) pinned_provider: Option<&'a Arc<str>>,
    pub(crate) req_headers: &'a HeaderMap,
    pub(crate) target: &'a Arc<ConfigTarget>,
    pub(crate) user: &'a ProxyUserCredentials,
    pub(crate) connection_permission: UserConnectionPermission,
    pub(crate) connection_kind: crate::api::model::ConnectionKind,
    pub(crate) allow_exhausted_shared_reconnect: bool,
    pub(crate) grace_mode: Option<crate::api::model::GraceMode>,
    pub(crate) preacquired_provider_handle: Option<tuliprox_session::ManagedProviderHandle>,
    pub(crate) join_shared: bool,
    pub(crate) is_free_join: bool,
    pub(crate) dedicated: bool,
    pub(crate) is_head: bool,
}

/// Request facts derived once and then carried through the phases.
#[allow(clippy::struct_excessive_bools)]
struct ProviderStreamDerived<'a> {
    initial_input: Arc<ConfigInput>,
    shared_lookup_key: Cow<'a, str>,
    virtual_id: u32,
    item_type: PlaylistItemType,
    buffer_cluster: shared::model::XtreamCluster,
    playback_extension: Option<&'a str>,
    socket_bound: bool,
    playback_id: Option<&'a str>,
    activation: super::activation::PlaybackActivationResult,
    keep_session: bool,
    grace_mode: Option<crate::api::model::GraceMode>,
    connection_permission: UserConnectionPermission,
    connection_kind: crate::api::model::ConnectionKind,
    allow_shared_reuse: bool,
    share_stream: bool,
    shared_lock: Option<crate::utils::FileWriteGuard>,
    placeholder_identity: Option<tuliprox_session::SessionIdentity>,
    bound_member: Option<tuliprox_session::MemberBinding>,
    recording_slot: Option<Arc<std::sync::atomic::AtomicU8>>,
    reservation_guard: DerivedReservationGuard,
}

/// Releases an unbound session reservation if the stream open future is dropped before handoff.
/// The guard owns the playback transition guard: an armed drop carries it into the cleanup
/// task, so a same-token retry starts only after this session was released. A session this
/// request only adopted keeps its row; only its counted reservation is given back.
struct DerivedReservationGuard {
    active_users: Arc<tuliprox_session::ActiveUserManager>,
    username: String,
    session_token: String,
    session_fence: SessionFence,
    armed: bool,
    transition_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    runtime: Option<tokio::runtime::Handle>,
}

impl DerivedReservationGuard {
    fn new(
        app_state: &Arc<AppState>,
        username: &str,
        session_token: &str,
        activation: &super::activation::PlaybackActivationResult,
        keep_session: bool,
        transition_guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Self {
        let session_fence = SessionFence {
            identity: activation.placeholder_identity,
            version: activation.placeholder_transition_version,
            created: activation.placeholder_created,
        };
        let armed = !keep_session && session_fence.identity.is_some() && session_fence.version.is_some();
        Self {
            active_users: Arc::clone(&app_state.active_users),
            username: username.to_string(),
            session_token: session_token.to_string(),
            session_fence,
            armed,
            transition_guard: Some(transition_guard),
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    fn arm(&mut self, identity: tuliprox_session::SessionIdentity, version: u64) {
        self.session_fence.identity = Some(identity);
        self.session_fence.version = Some(version);
        self.armed = true;
        self.session_fence.created = true;
    }

    fn update_if_armed(&mut self, identity: tuliprox_session::SessionIdentity, version: u64) {
        if self.armed {
            self.session_fence.identity = Some(identity);
            self.session_fence.version = Some(version);
        }
    }

    fn disarm(&mut self) { self.armed = false; }

    fn session_fence_mut(&mut self) -> &mut SessionFence { &mut self.session_fence }
}

impl Drop for DerivedReservationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (Some(identity), Some(version)) = (self.session_fence.identity, self.session_fence.version) else {
            return;
        };
        let Some(handle) = self.runtime.clone().or_else(|| tokio::runtime::Handle::try_current().ok()) else {
            return;
        };
        let active_users = Arc::clone(&self.active_users);
        let username = std::mem::take(&mut self.username);
        let session_token = std::mem::take(&mut self.session_token);
        let remove_session_if_unbound = self.session_fence.created;
        let transition_guard = self.transition_guard.take();
        handle.spawn(async move {
            let _transition_guard = transition_guard;
            active_users
                .release_unbound_session_reservation_with_identity(
                    &username,
                    &session_token,
                    Some(identity),
                    Some(version),
                    remove_session_if_unbound,
                )
                .await;
        });
    }
}

impl ProviderStreamDerived<'_> {
    fn disarm_reservation_guard(&mut self) { self.reservation_guard.disarm(); }
}

/// The stream one provider open produced, before the response is built.
struct OpenedStream {
    stream_details: crate::api::model::StreamDetails,
    input: Arc<ConfigInput>,
    stream_url: Arc<str>,
    stream_channel: StreamChannel,
    group_runtime: Option<(Arc<tuliprox_repository::FailoverGroupRecord>, usize, shared::model::FailoverGroupPlayback)>,
    group_burst_secs: Option<u64>,
}

/// State the response build carries from the shared-stream reservation to the body.
struct PreparedStream {
    is_stream_shared: bool,
    pending_shared_cleanup: Option<tuliprox_session::PendingSharedSubscriberCleanup>,
    metering: StreamMeteringConfig,
    provider_handle: Option<tuliprox_session::ManagedProviderHandle>,
    burst_secs: u64,
    group_failover: Option<GroupFailoverDriver>,
    open_failure: Option<FailureClass>,
    should_pin_provider: bool,
    user_agent_stream_index: Option<u64>,
    created_media_session: Option<(tuliprox_session::SessionIdentity, u64)>,
    adopted_media_version: Option<u64>,
}

/// Response of a phase helper that stops the request early, with its failure class.
type EarlyStreamOutcome<T> = Result<T, Box<StreamPlaybackOutcome>>;

/// Admits the user session, allocates a provider connection and builds the client stream response.
pub(crate) async fn stream_response_with_provider_handle(
    mut request: ProviderStreamRequest<'_>,
) -> StreamPlaybackOutcome {
    if let PlaybackSource::Single { input, .. } = &request.source {
        if blocks_new_playback(request.app_state, input, request.user, request.preacquired_provider_handle.is_some()) {
            return StreamPlaybackOutcome::failure(
                maintenance_rejection_response(
                    request.app_state,
                    request.fingerprint,
                    request.user,
                    request.stream_channel,
                    input,
                    request.req_headers,
                    false,
                    request.is_head,
                )
                .await,
                FailureClass::Stream,
            );
        }
    }
    let mut preacquired_provider_handle = request.preacquired_provider_handle.take();

    if let PlaybackSource::Group { group, .. } = &request.source {
        request.stream_channel.group_virtual_id = Some(group.group_vid.get());
    }
    let mut derived = match derive_provider_stream_request(&request).await {
        Ok(derived) => derived,
        Err(outcome) => return *outcome,
    };
    if let Err(outcome) = join_existing_shared_stream(&request, &mut derived).await {
        return *outcome;
    }
    if let Err(outcome) = check_provider_stream_admission(&request, &mut derived).await {
        return *outcome;
    }
    if let Err(outcome) = resolve_group_grace_hold(&request, &mut derived).await {
        return *outcome;
    }
    let stream_options = get_stream_options(&request.app_state.app_config, StreamResponseMode::Stream);
    let mut opened =
        match open_provider_stream(&request, &mut preacquired_provider_handle, &mut derived, &stream_options).await {
            Ok(opened) => opened,
            Err(outcome) => return *outcome,
        };
    opened = match probe_catchup_stream(&request, &mut derived, opened).await {
        Ok(opened) => opened,
        Err(outcome) => return *outcome,
    };

    // When no provider stream is available, still create an ActiveClientStream if a grace period
    // needs to resolve (provider-grace with hold_stream, or user-grace). The grace task will
    // determine the correct mode (UserExhausted / ProviderExhausted / Inner) and serve the
    // appropriate custom video or terminate cleanly.
    let deferred_grace_hold_stream = opened.stream_details.has_deferred_provider_open()
        || derived.connection_permission == UserConnectionPermission::GracePeriod;
    if opened.stream_details.has_stream() || deferred_grace_hold_stream {
        build_open_stream_response(&request, &mut derived, &stream_options, opened).await
    } else {
        no_stream_outcome(&request, &mut derived, opened).await
    }
}

fn initial_source_endpoint<'a>(
    request: &'a ProviderStreamRequest<'a>,
) -> EarlyStreamOutcome<(Arc<ConfigInput>, Cow<'a, str>, &'a str)> {
    // A group stands in with its first resolvable member until the selection below picks one.
    match &request.source {
        PlaybackSource::Single { input, stream_url } => Ok((Arc::clone(input), Cow::Borrowed(*stream_url), stream_url)),
        PlaybackSource::Group { group, .. } => {
            let Some((input, url)) = group_representative(request.app_state, group) else {
                request.app_state.event_manager.send_event(EventMessage::FailoverGroupExhausted {
                    target_id: request.target.id,
                    group_vid: group.group_vid.get(),
                });
                return Err(Box::new(StreamPlaybackOutcome::failure(
                    create_custom_video_stream_response(
                        &request.app_state.provider_stream_ctx(),
                        &request.fingerprint.addr,
                        CustomVideoStreamType::ChannelUnavailable,
                    )
                    .into_response(),
                    FailureClass::Capacity,
                )));
            };
            Ok((input, Cow::Borrowed(url), url))
        }
    }
}

async fn derive_provider_stream_request<'a>(
    request: &'a ProviderStreamRequest<'a>,
) -> EarlyStreamOutcome<ProviderStreamDerived<'a>> {
    // Held from here until the reservation guard owns it. The early
    // returns below drop it with this function, as the caller did before.
    let transition_guard =
        request.app_state.active_users.acquire_playback_transition(&request.user.username, request.session_token).await;
    let (initial_input, initial_stream_url, initial_url) = initial_source_endpoint(request)?;

    let request_log_stream_url = resolve_request_url_for_logging(&initial_input, &initial_stream_url);
    if log_enabled!(log::Level::Trace) {
        trace!("Try to open stream {}", sanitize_sensitive_info(request_log_stream_url.as_ref()));
    }

    let virtual_id = request.stream_channel.client_virtual_id();
    let item_type = request.stream_channel.item_type;
    let buffer_cluster = request.stream_channel.cluster;
    let playback_extension = extract_extension_from_url(initial_url);
    let socket_bound = is_socket_bound_playback_session(item_type, playback_extension);
    let playback_id = super::effective_playback_id_for_user(
        &request.app_state.app_config.config.load(),
        request.user,
        request.req_headers,
    );
    let activation = activate_session_before_stream_open_with_playback_id(
        request.app_state,
        SessionActivationRequest {
            fingerprint: request.fingerprint,
            input: &initial_input,
            user: request.user,
            session_token: request.session_token,
            request_class: request.request_class,
            virtual_id: VirtualId::new(virtual_id),
            item_type,
            stream_url: &initial_stream_url,
            connection_permission: request.connection_permission,
            connection_kind: request.connection_kind,
            granted_grace_mode: request.grace_mode,
            socket_bound,
        },
        playback_id,
    )
    .await;
    // The version is no proof of ownership: an activation also bumps it on a session it only reuses.
    let keep_session = request.is_head && !activation.placeholder_created;
    let reservation_guard = DerivedReservationGuard::new(
        request.app_state,
        &request.user.username,
        request.session_token,
        &activation,
        keep_session,
        transition_guard,
    );
    let grace_mode = activation.grace_mode.or(request.grace_mode);
    let connection_permission = activation.admission.permission();
    let connection_kind = activation.admission.kind().unwrap_or(request.connection_kind);

    // A recording whose headers change the upstream request must neither join nor publish a share.
    let recording_request_differs = request.user.is_recording_proxy_user()
        && (crate::api::api_utils::auth::recording_headers_differ(&request.app_state.app_config, &initial_input)
            || crate::api::api_utils::auth::recording_headers_differ_for_source(
                &request.app_state.app_config,
                &request.source,
            ));
    let dedicated_active = request.dedicated && request.user.player_features.source_switch;
    let allow_shared_reuse = !dedicated_active
        && !recording_request_differs
        && (connection_permission != UserConnectionPermission::Exhausted
            || request.allow_exhausted_shared_reconnect
            || request.is_free_join);
    let share_stream =
        !dedicated_active && !recording_request_differs && is_stream_share_enabled(item_type, request.target);
    let placeholder_identity = activation.placeholder_identity;

    Ok(ProviderStreamDerived {
        initial_input,
        shared_lookup_key: shared_lookup_key(request.target, &request.source),
        virtual_id,
        item_type,
        buffer_cluster,
        playback_extension,
        socket_bound,
        playback_id,
        activation,
        keep_session,
        grace_mode,
        connection_permission,
        connection_kind,
        allow_shared_reuse,
        share_stream,
        shared_lock: None,
        placeholder_identity,
        bound_member: None,
        recording_slot: None,
        reservation_guard,
    })
}

async fn join_existing_shared_stream(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
) -> EarlyStreamOutcome<()> {
    derived.shared_lock = if derived.share_stream {
        let write_lock =
            request.app_state.app_config.file_locks.write_lock_str(derived.shared_lookup_key.as_ref()).await;
        // Decided under the lock, so a stream of the group that starts right now is known.
        if !request.join_shared
            && shared_group_plays_other_member(request.app_state, request.target.id, &request.source).await
        {
            derived.share_stream = false;
        }

        if derived.allow_shared_reuse && derived.share_stream {
            if let Some(value) = try_shared_stream_response_if_any(
                request.app_state,
                derived.shared_lookup_key.as_ref(),
                request.fingerprint,
                request.user,
                derived.connection_permission,
                derived.connection_kind,
                request.stream_channel.clone(),
                request.session_token,
                request.req_headers,
                derived.reservation_guard.session_fence_mut(),
                derived.playback_id,
                request.is_free_join,
                derived.keep_session,
            )
            .await
            {
                derived.disarm_reservation_guard();
                return Err(Box::new(StreamPlaybackOutcome::success(value.into_response())));
            }
        }
        derived.share_stream.then_some(write_lock)
    } else {
        // Opportunistic cross-target sharing: if another target already runs a shared stream
        // for the same provider URL, subscribe to it instead of opening a separate connection.
        if derived.item_type == PlaylistItemType::Live && derived.allow_shared_reuse {
            if let Some(value) = try_shared_stream_response_if_any(
                request.app_state,
                derived.shared_lookup_key.as_ref(),
                request.fingerprint,
                request.user,
                derived.connection_permission,
                derived.connection_kind,
                request.stream_channel.clone(),
                request.session_token,
                request.req_headers,
                derived.reservation_guard.session_fence_mut(),
                derived.playback_id,
                request.is_free_join,
                derived.keep_session,
            )
            .await
            {
                debug_if_enabled!(
                    "Opportunistic shared stream reuse for {}",
                    sanitize_sensitive_info(derived.shared_lookup_key.as_ref())
                );
                derived.disarm_reservation_guard();
                return Err(Box::new(StreamPlaybackOutcome::success(value.into_response())));
            }
        }
        None
    };
    Ok(())
}

async fn check_provider_stream_admission(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
) -> EarlyStreamOutcome<()> {
    if request.join_shared {
        release_unbound_unless_kept(
            request.app_state,
            &request.user.username,
            request.session_token,
            derived.activation.placeholder_transition_version,
            derived.keep_session,
        )
        .await;
        derived.disarm_reservation_guard();
        let response = crate::api::model::fallback_status_response(
            StatusCode::SERVICE_UNAVAILABLE,
            CustomVideoStreamType::ChannelUnavailable,
        );
        return Err(Box::new(StreamPlaybackOutcome::failure(response, FailureClass::Capacity)));
    }

    if derived.connection_permission == UserConnectionPermission::Exhausted {
        if !derived.activation.admission.is_reentry_suppressed() {
            record_connect_failed_attempt(ConnectFailedAttempt {
                app_state: request.app_state,
                fingerprint: request.fingerprint,
                user: request.user,
                stream_channel: request.stream_channel.clone(),
                provider_name: derived.initial_input.name.clone(),
                req_headers: request.req_headers,
                reason: ConnectFailureReason::UserConnectionsExhausted,
                failure_stage: FailureStage::Admission,
            });
        }
        let response = release_reservation_and_exhausted_response(
            request.app_state,
            request.user,
            request.session_token,
            derived.activation.placeholder_transition_version,
            derived.activation.admission.is_reentry_suppressed(),
            request.fingerprint,
            derived.keep_session,
        )
        .await;
        derived.disarm_reservation_guard();
        return Err(Box::new(StreamPlaybackOutcome::failure(response, FailureClass::Capacity)));
    }
    Ok(())
}

async fn resolve_group_grace_hold(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
) -> EarlyStreamOutcome<()> {
    if matches!(&request.source, PlaybackSource::Group { .. })
        && derived.connection_permission == UserConnectionPermission::GracePeriod
        && matches!(derived.grace_mode, Some(crate::api::model::GraceMode::Hold))
    {
        // A hold can last the whole grace period: viewers joining this group's shared stream
        // must not wait behind it, so the share lock is given up while holding.
        drop(derived.shared_lock.take());
        let hold_duration = Duration::from_millis(request.app_state.get_grace_options().period_millis);
        let mut passed =
            wait_for_user_capacity(request.app_state, request.user, tokio::time::Instant::now() + hold_duration).await;

        if !passed {
            passed = evaluate_remaining_after_grace_hold(request, derived).await;
        }

        if !passed {
            release_unbound_unless_kept(
                request.app_state,
                &request.user.username,
                request.session_token,
                derived.activation.placeholder_transition_version,
                derived.keep_session,
            )
            .await;
            derived.disarm_reservation_guard();
            record_connect_failed_attempt(ConnectFailedAttempt {
                app_state: request.app_state,
                fingerprint: request.fingerprint,
                user: request.user,
                stream_channel: request.stream_channel.clone(),
                provider_name: derived.initial_input.name.clone(),
                req_headers: request.req_headers,
                reason: ConnectFailureReason::UserConnectionsExhausted,
                failure_stage: FailureStage::Admission,
            });
            return Err(Box::new(StreamPlaybackOutcome::failure(
                create_custom_video_stream_response(
                    &request.app_state.provider_stream_ctx(),
                    &request.fingerprint.addr,
                    CustomVideoStreamType::UserConnectionsExhausted,
                )
                .into_response(),
                FailureClass::Capacity,
            )));
        }
        derived.connection_permission = UserConnectionPermission::Allowed;
        if derived.share_stream {
            let write_lock =
                request.app_state.app_config.file_locks.write_lock_str(derived.shared_lookup_key.as_ref()).await;
            if let Some(value) = try_shared_stream_response_if_any(
                request.app_state,
                derived.shared_lookup_key.as_ref(),
                request.fingerprint,
                request.user,
                derived.connection_permission,
                derived.connection_kind,
                request.stream_channel.clone(),
                request.session_token,
                request.req_headers,
                derived.reservation_guard.session_fence_mut(),
                derived.playback_id,
                false,
                derived.keep_session,
            )
            .await
            {
                derived.disarm_reservation_guard();
                return Err(Box::new(StreamPlaybackOutcome::success(value.into_response())));
            }
            let _ = derived.shared_lock.insert(write_lock);
        }
    }
    Ok(())
}

async fn evaluate_remaining_after_grace_hold(
    request: &ProviderStreamRequest<'_>,
    derived: &ProviderStreamDerived<'_>,
) -> bool {
    if let Some(ref ctx) = derived.activation.grace_context {
        let eviction_guard = if derived.socket_bound {
            tuliprox_session::admission::EvictionReentryGuard::SocketPlayback {
                virtual_id: shared::model::VirtualId(derived.virtual_id),
            }
        } else {
            tuliprox_session::admission::EvictionReentryGuard::Session(request.session_token)
        };
        let remaining_result = tuliprox_session::admission::evaluate_remaining_strategies_after_grace(
            &request.app_state.admission_ctx(),
            tuliprox_session::admission::AdmissionRequest {
                username: &request.user.username,
                max_connections: request.user.max_connections,
                soft_connections: request.user.soft_connections,
                client_ip: &request.fingerprint.client_ip,
                request_addr: &request.fingerprint.addr,
                use_session_admission: true,
                session_token: Some(request.session_token),
                activate_unbound_session: true,
                eviction_reentry_guard: eviction_guard,
            },
            ctx,
            derived.activation.admission.kind(),
        )
        .await;
        return matches!(
            remaining_result.admission.permission(),
            UserConnectionPermission::Allowed | UserConnectionPermission::GracePeriod
        );
    }
    false
}

async fn open_provider_stream(
    request: &ProviderStreamRequest<'_>,
    preacquired_provider_handle: &mut Option<tuliprox_session::ManagedProviderHandle>,
    derived: &mut ProviderStreamDerived<'_>,
    stream_options: &StreamOptions,
) -> EarlyStreamOutcome<OpenedStream> {
    match &request.source {
        PlaybackSource::Single { input, stream_url } => {
            let input = Arc::clone(input);
            let stream_url = *stream_url;
            open_single_stream(request, preacquired_provider_handle, derived, stream_options, &input, stream_url).await
        }
        PlaybackSource::Group { group, mode, prefer, .. } => {
            open_group_stream(
                request,
                preacquired_provider_handle,
                derived,
                stream_options,
                group,
                mode.clone(),
                *prefer,
            )
            .await
        }
    }
}

async fn open_single_stream(
    request: &ProviderStreamRequest<'_>,
    preacquired_provider_handle: &mut Option<tuliprox_session::ManagedProviderHandle>,
    derived: &mut ProviderStreamDerived<'_>,
    stream_options: &StreamOptions,
    input: &Arc<ConfigInput>,
    stream_url: &str,
) -> EarlyStreamOutcome<OpenedStream> {
    let item_type = derived.item_type;
    let session_state =
        request.app_state.active_users.get_and_update_user_session(&request.user.username, request.session_token).await;
    // A replayed session URL stays owned by the session account, even when the pin below is cleared.
    let stream_url_owner = session_state
        .as_ref()
        .filter(|session| !session.provider.is_empty() && session.stream_url.as_ref() == stream_url)
        .map(|session| Arc::clone(&session.provider));
    let pinned_provider = request.pinned_provider.filter(|provider| {
        item_type.is_live()
            || session_state
                .as_ref()
                .is_some_and(|session| session.media_started.load(std::sync::atomic::Ordering::Acquire))
            || request.app_state.active_provider.should_reuse_playback_provider(request.session_token, provider)
    });
    let provider_session_headers =
        session_state.as_ref().and_then(|session| session.provider_session_headers_for(stream_url));
    let details = match create_stream_response_details(
        request.app_state,
        stream_options,
        stream_url,
        &request.user.username,
        request.fingerprint,
        request.req_headers,
        input,
        &request.stream_channel,
        item_type,
        if item_type == PlaylistItemType::Catchup {
            crate::api::model::ProviderContentRepresentationMode::Identity
        } else {
            crate::api::model::ProviderContentRepresentationMode::PreserveOrigin
        },
        derived.share_stream,
        derived.connection_permission,
        pinned_provider,
        stream_url_owner.as_ref(),
        pinned_provider.is_none() || allows_provider_pool_failover(item_type),
        true,
        VirtualId::new(request.stream_channel.virtual_id),
        connection_priority_for_kind(request.user, derived.connection_kind),
        derived.connection_kind,
        false,
        Some(request.session_token),
        provider_session_headers.as_deref(),
        pinned_provider.is_some(),
        derived.grace_mode.map(|m| matches!(m, crate::api::model::GraceMode::Hold)),
        derived.activation.grace_context.clone(),
        None,
        preacquired_provider_handle.take(),
    )
    .await
    {
        Ok(stream_details) => stream_details,
        Err(err) => {
            release_unbound_unless_kept(
                request.app_state,
                &request.user.username,
                request.session_token,
                derived.activation.placeholder_transition_version,
                derived.keep_session,
            )
            .await;
            derived.disarm_reservation_guard();
            error!("Failed to stream: {err}");
            return Err(Box::new(StreamPlaybackOutcome::failure(
                crate::api::api_utils::stream_open_failure_status(&err).into_response(),
                FailureClass::Stream,
            )));
        }
    };
    Ok(OpenedStream {
        stream_details: details,
        input: Arc::clone(input),
        stream_url: Arc::<str>::from(stream_url),
        stream_channel: request.stream_channel.clone(),
        group_runtime: None,
        group_burst_secs: None,
    })
}

struct GroupAttemptState {
    target_name: String,
    allow_provider_grace: bool,
    start: shared::model::FailoverGroupStartConfig,
    mode: tuliprox_session::failover_group::SelectionMode,
    prefer: Option<usize>,
    fixed_member: Option<usize>,
    reserved: Option<AcquiredMember>,
    exclude: Vec<usize>,
    demoted_inputs: Vec<Arc<str>>,
    is_recording: bool,
    maintenance_only: bool,
}

enum GroupAttemptOutcome {
    Opened(Box<OpenedGroupMember>),
    MemberFailed,
    Stop,
}

async fn attempt_group_member_open(
    request: &ProviderStreamRequest<'_>,
    derived: &ProviderStreamDerived<'_>,
    open_req: &GroupOpenRequest<'_>,
    state: &mut GroupAttemptState,
    attempt: u8,
    remaining: Duration,
) -> GroupAttemptOutcome {
    let excluded = excluded_members(request.app_state, open_req.group, request.user, open_req.priority, &state.exclude);
    let req = GroupSelectionRequest {
        mode: state.mode.clone(),
        allow_provider_grace: state.allow_provider_grace,
        allow_preempt: !state.is_recording,
        exclude: &excluded,
        demoted_inputs: &state.demoted_inputs,
        prefer: if attempt == 0 { state.prefer } else { None },
        only: state.fixed_member,
        ..GroupSelectionRequest::new(
            &state.target_name,
            open_req.group,
            state.start,
            &request.fingerprint.addr,
            &request.user.username,
            open_req.priority,
            derived.connection_kind,
        )
    };
    let selected = match state.reserved.take() {
        Some(member) => Ok(Ok(member)),
        None => tokio::time::timeout(remaining, acquire_group_member(request.app_state, req)).await,
    };
    let acquired = match selected {
        Ok(Ok(acquired)) => acquired,
        Ok(Err(GroupSelectionFailure::Maintenance)) => {
            state.maintenance_only = state.exclude.is_empty();
            return GroupAttemptOutcome::Stop;
        }
        Ok(Err(GroupSelectionFailure::Exhausted | GroupSelectionFailure::NoCandidate)) | Err(_) => {
            return GroupAttemptOutcome::Stop;
        }
    };
    match open_group_member(open_req, acquired).await {
        Ok(member) => {
            let slot = member.details.provider_handle.as_ref().and_then(|managed| managed.handle());
            if let (Some(reason), Some(slot)) = (&derived.recording_slot, slot) {
                request.app_state.active_provider.report_close_reason_to(slot, reason);
            }
            GroupAttemptOutcome::Opened(Box::new(member))
        }
        Err(failure) => {
            if matches!(failure.class, FailureClass::Auth | FailureClass::Capacity) {
                state.demoted_inputs.push(failure.input_name);
            }
            state.exclude.push(failure.index);
            // A viewer took the reserved slot: the worker queues the recording again.
            if derived.recording_slot.as_ref().is_some_and(|reason| {
                reason.load(std::sync::atomic::Ordering::Acquire)
                    == tuliprox_core::model::ProviderCloseReason::PriorityPreempted as u8
            }) {
                return GroupAttemptOutcome::Stop;
            }
            GroupAttemptOutcome::MemberFailed
        }
    }
}

async fn open_group_stream(
    request: &ProviderStreamRequest<'_>,
    preacquired_provider_handle: &mut Option<tuliprox_session::ManagedProviderHandle>,
    derived: &mut ProviderStreamDerived<'_>,
    stream_options: &StreamOptions,
    group: &Arc<tuliprox_repository::FailoverGroupRecord>,
    mode: tuliprox_session::failover_group::SelectionMode,
    prefer: Option<usize>,
) -> EarlyStreamOutcome<OpenedStream> {
    let playback = group_playback_settings(request.app_state, request.target);
    let priority = connection_priority_for_kind(request.user, derived.connection_kind);
    // The start budget bounds selection, provider open and payload probe of all attempts.
    let budget_secs = if playback.start.timeout_secs == 0 { 86_400 } else { playback.start.timeout_secs };
    let start_deadline = tokio::time::Instant::now() + Duration::from_secs(budget_secs);
    let is_recording = request.user.is_recording_proxy_user();
    derived.recording_slot = preacquired_provider_handle
        .as_ref()
        .and_then(|managed| managed.handle())
        .map(|handle| Arc::clone(&handle.close_reason));
    let reserved = preacquired_provider_handle
        .take()
        .and_then(|handle| reserved_group_member(group, &request.stream_channel.input_name, prefer, handle));
    let fixed_member =
        fixed_member_index_for(request.app_state, group, Some(request.fingerprint), Some(request.session_token));
    let mut state = GroupAttemptState {
        target_name: request.target.name.clone(),
        allow_provider_grace: playback.allow_provider_grace && !is_recording,
        start: playback.start,
        mode,
        prefer,
        fixed_member,
        reserved,
        exclude: Vec::new(),
        demoted_inputs: Vec::new(),
        is_recording,
        maintenance_only: false,
    };
    let open_req = GroupOpenRequest {
        app_state: request.app_state,
        user: request.user,
        fingerprint: request.fingerprint,
        req_headers: request.req_headers,
        group,
        base_channel: &request.stream_channel,
        stream_options,
        share_stream: derived.share_stream,
        connection_permission: derived.connection_permission,
        connection_kind: derived.connection_kind,
        priority,
        session_token: request.session_token,
        is_reopen: false,
        deadline: start_deadline,
    };
    let mut opened: Option<OpenedGroupMember> = None;
    for attempt in 0..playback.start.max_attempts.max(1) {
        let remaining = start_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match attempt_group_member_open(request, derived, &open_req, &mut state, attempt, remaining).await {
            GroupAttemptOutcome::Opened(member) => {
                opened = Some(*member);
                break;
            }
            GroupAttemptOutcome::MemberFailed => {}
            GroupAttemptOutcome::Stop => break,
        }
    }

    let Some(opened) = opened else {
        return Err(Box::new(group_no_member_outcome(request, derived, group, &state).await));
    };
    bind_group_member(request, derived, opened, Arc::clone(group), playback).await
}

async fn group_no_member_outcome(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
    group: &tuliprox_repository::FailoverGroupRecord,
    state: &GroupAttemptState,
) -> StreamPlaybackOutcome {
    release_unbound_unless_kept(
        request.app_state,
        &request.user.username,
        request.session_token,
        derived.activation.placeholder_transition_version,
        derived.keep_session,
    )
    .await;
    derived.disarm_reservation_guard();
    if state.maintenance_only && !state.is_recording {
        return StreamPlaybackOutcome::failure(
            maintenance_rejection_response(
                request.app_state,
                request.fingerprint,
                request.user,
                request.stream_channel.clone(),
                &derived.initial_input,
                request.req_headers,
                false,
                request.is_head,
            )
            .await,
            FailureClass::Stream,
        );
    }
    request.app_state.event_manager.send_event(EventMessage::FailoverGroupExhausted {
        target_id: request.target.id,
        group_vid: group.group_vid.get(),
    });
    record_connect_failed_attempt(ConnectFailedAttempt {
        app_state: request.app_state,
        fingerprint: request.fingerprint,
        user: request.user,
        stream_channel: request.stream_channel.clone(),
        provider_name: derived.initial_input.name.clone(),
        req_headers: request.req_headers,
        reason: ConnectFailureReason::ProviderConnectionsExhausted,
        failure_stage: FailureStage::ProviderOpen,
    });
    // A recording must not capture the notice video, and a web player goes on with its next source.
    let response = if state.is_recording || state.fixed_member.is_some() {
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    } else {
        create_custom_video_stream_response(
            &request.app_state.provider_stream_ctx(),
            &request.fingerprint.addr,
            CustomVideoStreamType::ProviderConnectionsExhausted,
        )
        .into_response()
    };
    StreamPlaybackOutcome::failure(response, FailureClass::Capacity)
}

async fn bind_group_member(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
    opened: OpenedGroupMember,
    group: Arc<tuliprox_repository::FailoverGroupRecord>,
    playback: shared::model::FailoverGroupPlayback,
) -> EarlyStreamOutcome<OpenedStream> {
    request.app_state.event_manager.send_event(EventMessage::FailoverGroupMemberSelected {
        target_id: request.target.id,
        group_vid: group.group_vid.get(),
        member_vid: opened.member.member_vid.get(),
        tier: opened.tier,
    });
    // The session plays the member's provider now, not the representative's.
    let member_provider = opened.details.provider_name.clone().unwrap_or_else(|| Arc::clone(&opened.member.input_name));
    let member_binding = tuliprox_session::MemberBinding {
        group_vid: group.group_vid.get(),
        member_vid: opened.member.member_vid.get(),
        member_index: opened.index,
        input_name: Arc::clone(&opened.member.input_name),
        member_title: Arc::clone(&opened.member.title),
        provider: Arc::clone(&member_provider),
    };
    if let Some(identity) = derived.placeholder_identity {
        let Some((updated_identity, updated_version)) = request
            .app_state
            .active_users
            .bind_member_and_provider_with_identity(
                &request.user.username,
                request.session_token,
                member_binding.clone(),
                member_provider,
                Arc::clone(&opened.url),
                identity,
            )
            .await
        else {
            let mut opened = opened;
            request.app_state.connection_manager.release_managed_provider_handle(opened.details.provider_handle.take());
            derived.disarm_reservation_guard();
            return Err(Box::new(StreamPlaybackOutcome::failure(
                stream_admission_rejected_response(StreamAdmissionError::RegistrationRejected, &request.user.username),
                FailureClass::Capacity,
            )));
        };
        derived.placeholder_identity = Some(updated_identity);
        derived.activation.placeholder_transition_version = Some(updated_version);
        derived.reservation_guard.update_if_armed(updated_identity, updated_version);
    } else {
        request
            .app_state
            .active_users
            .bind_member(&request.user.username, request.session_token, member_binding.clone())
            .await;
        request
            .app_state
            .active_users
            .update_session_provider_binding(
                &request.user.username,
                request.session_token,
                member_provider,
                Arc::clone(&opened.url),
            )
            .await;
    }
    // A group open that fell back from its preferred member ends that stale manual switch preference.
    if !request.is_head && derived.item_type == PlaylistItemType::Live {
        if let PlaybackSource::Group { prefer: Some(preferred_idx), member_requested: false, .. } = request.source {
            if let Some(preferred_vid) = group.members.get(preferred_idx).map(|m| m.member_vid.get()) {
                if preferred_vid != member_binding.member_vid {
                    let client_ip = effective_client_ip(&request.fingerprint.client_ip, &request.fingerprint.addr);
                    request
                        .app_state
                        .active_users
                        .clear_manual_switch_preference_if_member(
                            &request.user.username,
                            &client_ip,
                            request.target.id,
                            group.group_vid.get(),
                            preferred_vid,
                        )
                        .await;
                }
            }
        }
    }
    derived.bound_member = Some(member_binding);
    let OpenedGroupMember { index, details, input, url, channel, payload, .. } = opened;
    // A group started on an MPEG-TS member can fail over at runtime.
    let runtime =
        (playback.failover.enabled && payload == ProbedPayload::Ts && derived.item_type == PlaylistItemType::Live)
            .then(|| (Arc::clone(&group), index, playback));
    Ok(OpenedStream {
        stream_details: details,
        input,
        stream_url: url,
        stream_channel: channel,
        group_runtime: runtime,
        group_burst_secs: playback.shared_burst_secs,
    })
}

async fn probe_catchup_stream(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
    mut opened: OpenedStream,
) -> EarlyStreamOutcome<OpenedStream> {
    if derived.item_type == PlaylistItemType::Catchup {
        if let Some(provider_stream) = opened.stream_details.stream.take() {
            let probe_deadline = Duration::from_millis(request.app_state.hls.proxy.origin_manifest_timeout_ms().max(1));
            match probe_catchup_payload(provider_stream, probe_deadline).await {
                Ok(CatchupPayload::Direct(provider_stream)) => opened.stream_details.stream = Some(provider_stream),
                Ok(CatchupPayload::HlsManifest(manifest)) => {
                    let OpenedStream { stream_details, input, stream_url, .. } = opened;
                    let response = detected_catchup_hls_response(DetectedCatchupHlsResponseParams {
                        app_state: request.app_state,
                        stream_details,
                        manifest,
                        user: request.user,
                        target: request.target,
                        input: &input,
                        fingerprint: request.fingerprint,
                        session_token: request.session_token,
                        virtual_id: VirtualId::new(derived.virtual_id),
                        connection_permission: derived.connection_permission,
                        connection_kind: derived.connection_kind,
                        fallback_stream_url: &stream_url,
                        playback_id: derived.playback_id,
                        placeholder_identity: derived.placeholder_identity,
                        bound_member: derived.bound_member.as_ref(),
                        keep_session: derived.keep_session,
                        session_fence: derived.reservation_guard.session_fence_mut(),
                    })
                    .await;
                    derived.disarm_reservation_guard();
                    return Err(Box::new(StreamPlaybackOutcome::success(response)));
                }
                Err(err) => {
                    error!("Failed to inspect catch-up payload: {err}");
                    cleanup_failed_detected_catchup_hls(
                        request.app_state,
                        &mut opened.stream_details,
                        &request.user.username,
                        request.session_token,
                        derived.keep_session,
                    )
                    .await;
                    derived.disarm_reservation_guard();
                    return Err(Box::new(StreamPlaybackOutcome::failure(
                        StatusCode::BAD_GATEWAY.into_response(),
                        FailureClass::Transport,
                    )));
                }
            }
        }
    }
    Ok(opened)
}

struct StreamResponseContext<'a> {
    request: &'a ProviderStreamRequest<'a>,
    derived: &'a ProviderStreamDerived<'a>,
    prepared: &'a mut PreparedStream,
    stream_options: &'a StreamOptions,
    stream: BoxedProviderStream,
    stream_uid: u32,
    input: &'a Arc<ConfigInput>,
    actual_request_url: &'a Arc<str>,
    log_actual_request_url: &'a str,
    provider_response: ProviderStreamInfo,
    provider_name: &'a Option<Arc<str>>,
}

async fn build_open_stream_response<'a>(
    request: &'a ProviderStreamRequest<'a>,
    derived: &'a mut ProviderStreamDerived<'a>,
    stream_options: &'a StreamOptions,
    mut opened: OpenedStream,
) -> StreamPlaybackOutcome {
    // let content_length = get_stream_content_length(provider_response.as_ref());
    let mut provider_response = opened
        .stream_details
        .stream_info
        .as_ref()
        .map(|(h, sc, response_url, cvt)| (h.clone(), *sc, response_url.clone(), *cvt));
    let provider_name = opened.stream_details.provider_name.clone();
    let actual_request_url =
        opened.stream_details.request_url.clone().unwrap_or_else(|| Arc::<str>::from(opened.stream_url.as_ref()));
    let log_actual_request_url = resolve_request_url_for_logging(&opened.input, actual_request_url.as_ref());

    debug_if_enabled!(
        "Provider request mapping: allocated_provider={} actual_request_url={}",
        sanitize_sensitive_info(provider_name.as_deref().unwrap_or("?")),
        sanitize_sensitive_info(log_actual_request_url.as_ref())
    );

    if let Some((headers, status, _response_url, Some(CustomVideoStreamType::Provisioning))) =
        opened.stream_details.stream_info.as_ref()
    {
        debug_if_enabled!("panel_api provisioning response to client: status={} headers={:?}", status, headers);
    }

    // Captured before `stream_details` is moved into `create_active_client_stream`.
    // The pinning rule is centralized in `should_pin_provider_for_session` so it stays
    // testable in isolation and in sync with the call site below.
    let should_pin_provider =
        should_pin_provider_for_session(&opened.stream_details, request.app_state, derived.item_type);
    let user_agent_stream_index = opened.stream_details.user_agent_stream_index;
    // Persist this before response construction because some item types skip the later
    // create_user_session path, including placeholder sessions created by ensure_user_session_placeholder.
    if let Some(stream_index) = user_agent_stream_index {
        request
            .app_state
            .active_users
            .set_user_agent_stream_index_if_absent(&request.user.username, request.session_token, stream_index)
            .await;
    }

    let mut prepared = match reserve_shared_stream(request, derived, &mut opened).await {
        Ok(prepared) => prepared,
        Err(outcome) => return *outcome,
    };
    prepared.should_pin_provider = should_pin_provider;
    prepared.user_agent_stream_index = user_agent_stream_index;
    ensure_media_session(request, derived, &mut prepared, provider_name.as_deref(), &actual_request_url).await;
    let has_group_runtime = opened.group_runtime.is_some();
    if prepared.is_stream_shared || has_group_runtime {
        if let Some((headers, ..)) = provider_response.as_mut() {
            tuliprox_session::response_headers::remove_fixed_body_headers(headers);
        }
    }
    build_group_failover(request, derived, &mut prepared, &mut opened);

    let OpenedStream { stream_details, input, stream_channel, .. } = opened;
    let (stream, stream_uid) = match create_registered_client_stream(
        request,
        derived,
        &mut prepared,
        stream_details,
        stream_channel,
        has_group_runtime,
    )
    .await
    {
        Ok(registered) => registered,
        Err(outcome) => return *outcome,
    };

    let ctx = StreamResponseContext {
        request,
        derived,
        prepared: &mut prepared,
        stream_options,
        stream,
        stream_uid,
        input: &input,
        actual_request_url: &actual_request_url,
        log_actual_request_url: &log_actual_request_url,
        provider_response,
        provider_name: &provider_name,
    };
    let stream_resp = if ctx.prepared.is_stream_shared {
        match build_shared_stream_response(ctx).await {
            Ok(response) => response,
            Err(outcome) => return *outcome,
        }
    } else {
        match build_direct_stream_response(ctx).await {
            Ok(response) => response,
            Err(outcome) => return *outcome,
        }
    };

    let failure_class = prepared
        .open_failure
        .or_else(|| (!stream_resp.status().is_success()).then(|| FailureClass::from_status(stream_resp.status())));
    match failure_class {
        Some(class) => StreamPlaybackOutcome::failure(stream_resp, class),
        None => StreamPlaybackOutcome::success(stream_resp),
    }
}

async fn create_registered_client_stream(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
    prepared: &mut PreparedStream,
    mut stream_details: crate::api::model::StreamDetails,
    stream_channel: StreamChannel,
    has_group_runtime: bool,
) -> EarlyStreamOutcome<(BoxedProviderStream, u32)> {
    let has_custom_video = stream_details_has_custom_video(&stream_details);
    let config = request.app_state.app_config.config.load();
    if should_apply_first_rap_start(derived.item_type, prepared.is_stream_shared, has_custom_video, has_group_runtime) {
        if let Some(stream) = stream_details.stream.take() {
            stream_details.stream = Some(crate::api::model::FirstRapStream::new(stream).boxed());
        }
    }
    prepared.open_failure = open_failure_class(&stream_details);
    if let Some(identity) = derived.placeholder_identity {
        let limits_enabled =
            config.user_access_control && (request.user.max_connections > 0 || request.user.soft_connections > 0);
        stream_details.session_registration = Some(tuliprox_session::PlaybackSessionRegistration {
            identity,
            enforce_limits: limits_enabled && !request.is_free_join,
            grace_admitted: derived.connection_permission == UserConnectionPermission::GracePeriod,
        });
    }
    let outcome = match create_active_client_stream(crate::api::model::ActiveClientStreamParams {
        stream_details,
        app_state: request.app_state,
        user: request.user,
        connection_permission: derived.connection_permission,
        connection_kind: derived.connection_kind,
        fingerprint: request.fingerprint,
        stream_channel,
        socket_bound: derived.socket_bound,
        session_token: Some(request.session_token),
        req_headers: request.req_headers,
        meter_uid: prepared.metering.meter_uid,
        meter_stream: prepared.metering.meter_stream,
        group_failover: prepared.group_failover.take(),
    })
    .await
    {
        Ok(outcome) => {
            derived.disarm_reservation_guard();
            outcome
        }
        Err(error) => {
            cleanup_failed_media_session(
                request.app_state,
                &request.user.username,
                request.session_token,
                prepared.created_media_session,
                prepared.adopted_media_version.or(derived.activation.placeholder_transition_version),
            )
            .await;
            derived.disarm_reservation_guard();
            return Err(Box::new(StreamPlaybackOutcome::failure(
                stream_admission_rejected_response(error, &request.user.username),
                FailureClass::Capacity,
            )));
        }
    };
    Ok((outcome.stream, outcome.stream_uid))
}

async fn reserve_shared_stream(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
    opened: &mut OpenedStream,
) -> EarlyStreamOutcome<PreparedStream> {
    let stream_details = &mut opened.stream_details;
    let mut is_stream_shared = derived.share_stream && !stream_details.has_deferred_provider_open();
    if let Some((_header, _status_code, _url, Some(_custom_video))) = stream_details.stream_info.as_ref() {
        if stream_details.stream.is_some() {
            is_stream_shared = false;
        }
    }
    let shared_subscriber_id = is_stream_shared.then(|| {
        tuliprox_core::model::SharedSubscriberId::from_stream_uid(
            request.app_state.connection_manager.next_stream_uid(),
        )
    });
    let mut pending_shared_cleanup = if let Some(shared_subscriber_id) = shared_subscriber_id {
        match SharedStreamManager::reserve_subscriber_cleanup(
            &request.app_state.connection_manager,
            shared_subscriber_id,
            request.fingerprint.addr,
        )
        .await
        {
            Ok(cleanup) => Some(cleanup),
            Err(reason) => {
                request
                    .app_state
                    .connection_manager
                    .release_managed_provider_handle(opened.stream_details.provider_handle.take());
                release_unbound_unless_kept(
                    request.app_state,
                    &request.user.username,
                    request.session_token,
                    derived.activation.placeholder_transition_version,
                    derived.keep_session,
                )
                .await;
                derived.disarm_reservation_guard();
                return Err(Box::new(StreamPlaybackOutcome::failure(
                    stream_admission_rejected_response(reason.into(), &request.user.username),
                    FailureClass::Capacity,
                )));
            }
        }
    } else {
        None
    };
    let metering = prepare_stream_metering(
        request.app_state,
        if is_stream_shared { derived.shared_lookup_key.as_ref() } else { opened.stream_url.as_ref() },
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
        cleanup.set_provider_request_identity(request.session_token, request_id);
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

    opened.stream_channel.shared = is_stream_shared;
    if is_stream_shared {
        opened.stream_channel.shared_joined_existing = Some(false);
        opened.stream_channel.shared_stream_id = Some(u64::from(metering.meter_uid));
    } else {
        opened.stream_channel.shared_joined_existing = None;
        opened.stream_channel.shared_stream_id = None;
    }
    if is_stream_shared {
        stream_details.shared_subscriber_id =
            pending_shared_cleanup.as_ref().map(tuliprox_session::PendingSharedSubscriberCleanup::capability);
    }
    Ok(PreparedStream {
        is_stream_shared,
        pending_shared_cleanup,
        metering,
        provider_handle,
        burst_secs: 0,
        group_failover: None,
        open_failure: None,
        should_pin_provider: false,
        user_agent_stream_index: None,
        created_media_session: None,
        adopted_media_version: None,
    })
}

async fn ensure_media_session(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
    prepared: &mut PreparedStream,
    provider_name: Option<&str>,
    actual_request_url: &Arc<str>,
) {
    // In the no-limits path there may be no placeholder yet. The body needs the
    // session's media flag before its first byte; create that session now.
    // Only the write-lock created bit decides ownership: a concurrent
    // request may have inserted the session after the checks above, and
    // an adopter must not terminate it on a later registration error.
    if !prepared.is_stream_shared
        && !derived.item_type.is_live()
        && derived.item_type.requires_provider_affinity()
        && derived.placeholder_identity.is_none()
        && request.request_class != Some(PlaybackRequestClass::FollowUp)
        && request
            .app_state
            .active_users
            .media_started_flag(&request.user.username, request.session_token)
            .await
            .is_none()
    {
        if let Some(provider) = provider_name {
            let (version, identity, created) = request
                .app_state
                .active_users
                .ensure_user_session_placeholder_with_identity(
                    crate::api::model::CreateUserSessionParams {
                        user: request.user,
                        session_token: request.session_token,
                        virtual_id: derived.virtual_id,
                        provider,
                        stream_url: actual_request_url.as_ref(),
                        addr: &request.fingerprint.addr,
                        client_ip: &request.fingerprint.client_ip,
                        connection_permission: derived.connection_permission,
                        connection_kind: Some(derived.connection_kind),
                        socket_bound: derived.socket_bound,
                    },
                    derived.playback_id,
                    false,
                )
                .await;
            derived.placeholder_identity = Some(identity);
            derived.activation.placeholder_transition_version = Some(version);
            if created {
                derived.reservation_guard.arm(identity, version);
            }
            if created {
                prepared.created_media_session = Some((identity, version));
            } else {
                prepared.adopted_media_version = Some(version);
            }
        }
    }
}

fn build_group_failover(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
    prepared: &mut PreparedStream,
    opened: &mut OpenedStream,
) {
    // Resolved once, so the member switches and the shared stream use the same value.
    let burst_secs =
        request.app_state.app_config.config.load().resolve_shared_burst_secs(opened.group_burst_secs, &opened.input);
    prepared.burst_secs = burst_secs;
    let has_provider_stream = opened.stream_details.stream.is_some() && opened.stream_details.custom_reason.is_none();
    let group_driver = opened.group_runtime.take().filter(|_| has_provider_stream).map(|(group, index, playback)| {
        GroupFailoverDriver::new(
            Arc::new(GroupFailoverContext {
                app_state: Arc::clone(request.app_state),
                target: Arc::clone(request.target),
                target_name: request.target.name.as_str().into(),
                group,
                playback,
                user: request.user.clone(),
                fingerprint: request.fingerprint.clone(),
                req_headers: request.req_headers.clone(),
                session_token: Arc::from(request.session_token),
                connection_kind: derived.connection_kind,
                connection_permission: derived.connection_permission,
                share_stream: derived.share_stream,
                base_channel: opened.stream_channel.clone(),
                shared_key: prepared.is_stream_shared.then(|| Arc::from(derived.shared_lookup_key.as_ref())),
                recording_slot: derived.recording_slot.take(),
            }),
            index,
            burst_secs,
        )
    });
    // A shared producer fails over inside the stream it feeds; a direct response through its
    // client stream, which owns the provider slot.
    prepared.group_failover = match group_driver {
        Some(driver) if prepared.is_stream_shared => {
            // The shared stream takes over this handle below.
            let slot = prepared.provider_handle.as_ref();
            opened.stream_details.stream = opened
                .stream_details
                .stream
                .take()
                .map(|stream| GroupFailoverStream::new(driver, stream, slot).boxed());
            None
        }
        driver => driver,
    };
}

async fn build_shared_stream_response(ctx: StreamResponseContext<'_>) -> EarlyStreamOutcome<axum::response::Response> {
    let StreamResponseContext {
        request,
        derived,
        prepared,
        stream_options,
        stream,
        stream_uid,
        log_actual_request_url,
        provider_response,
        ..
    } = ctx;
    debug_if_enabled!("Streaming shared stream request from {}", sanitize_sensitive_info(log_actual_request_url));
    let Some(pending_shared_cleanup) = prepared.pending_shared_cleanup.take() else {
        return Err(Box::new(StreamPlaybackOutcome::failure(
            stream_admission_rejected_response(StreamAdmissionError::RegistrationRejected, &request.user.username),
            FailureClass::Capacity,
        )));
    };
    // Shared Stream response
    let shared_headers = provider_response.as_ref().map_or_else(Vec::new, |(h, _, _, _)| h.clone());
    let shared_subscriber_id = pending_shared_cleanup.capability().subscriber_id();
    if let Some((broadcast_stream, _shared_provider, _cleanup_capability)) =
        SharedStreamManager::register_shared_stream(
            SharedStreamCtx {
                app_config: &request.app_state.app_config,
                shared_stream_manager: &request.app_state.shared_stream_manager,
                active_provider: &request.app_state.active_provider,
                connection_manager: &request.app_state.connection_manager,
            },
            derived.shared_lookup_key.as_ref(),
            stream,
            &request.fingerprint.addr,
            shared_subscriber_id,
            shared_headers,
            stream_options.buffer_size_for_cluster(derived.buffer_cluster),
            prepared.burst_secs,
            prepared.provider_handle.take(),
            pending_shared_cleanup,
            connection_priority_for_kind(request.user, derived.connection_kind),
            derived.connection_kind,
            &request.user.username,
            request.session_token,
        )
        .await
    {
        prepared.metering.commit_shared_registration();
        let (status_code, header_map) = get_stream_response_with_headers(provider_response.map(|(h, s, _, _)| (h, s)));
        let mut response = axum::response::Response::builder().status(status_code);
        for (key, value) in &header_map {
            response = response.header(key, value);
        }
        let mut response = try_unwrap_body!(response.body(axum::body::Body::from_stream(broadcast_stream)));
        mark_response_as_uncompressed(&mut response);
        super::attach_stream_uid_header_if_eligible(
            &mut response,
            request.app_state,
            request.user,
            derived.item_type,
            stream_uid,
        );
        return Ok(response);
    }
    Err(Box::new(StreamPlaybackOutcome::failure(
        stream_admission_rejected_response(StreamAdmissionError::RegistrationRejected, &request.user.username),
        FailureClass::Capacity,
    )))
}

async fn build_direct_stream_response(ctx: StreamResponseContext<'_>) -> EarlyStreamOutcome<axum::response::Response> {
    let StreamResponseContext {
        request,
        derived,
        prepared,
        stream,
        stream_uid,
        input,
        actual_request_url,
        log_actual_request_url,
        provider_response,
        provider_name,
        ..
    } = ctx;
    // Previously, we always persisted the provider's final request URL into the session.
    // For VOD-like playback that can be the wrong thing to reuse later: a seek or reopen
    // should start from the canonical playback entrypoint, not from a provider-specific
    // redirected target that happened to be used for an earlier request.
    // For Movies/Series/Catchup we therefore keep the canonical request URL in the session.
    // That avoids "session poisoning" where later seeks/resumes inherit a non-canonical URL.
    // For live playback we still keep the redirected URL when available, because staying on
    // the chosen upstream edge/server is often desirable there.
    let session_url: Cow<'_, str> = if matches!(
        derived.item_type,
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
    let log_session_url = resolve_request_url_for_logging(input, session_url.as_ref());
    if log_enabled!(log::Level::Debug) {
        if log_session_url.eq(log_actual_request_url) {
            debug!("Streaming stream request from {}", sanitize_sensitive_info(log_actual_request_url));
        } else {
            debug!(
                "Streaming stream request for {} from {}",
                sanitize_sensitive_info(log_actual_request_url),
                sanitize_sensitive_info(log_session_url.as_ref())
            );
        }
    }
    let (status_code, header_map) = get_stream_response_with_headers(provider_response.map(|(h, s, _, _)| (h, s)));
    let mut response = axum::response::Response::builder().status(status_code);
    for (key, value) in &header_map {
        response = response.header(key, value);
    }

    finalize_direct_session(request, derived, prepared, provider_name.as_ref(), &session_url).await?;

    let body_stream = prepare_body_stream(request.app_state, derived.item_type, stream);
    let mut response = try_unwrap_body!(response.body(body_stream));
    mark_response_as_uncompressed(&mut response);
    super::attach_stream_uid_header_if_eligible(
        &mut response,
        request.app_state,
        request.user,
        derived.item_type,
        stream_uid,
    );
    Ok(response)
}

async fn finalize_direct_session(
    request: &ProviderStreamRequest<'_>,
    derived: &ProviderStreamDerived<'_>,
    prepared: &PreparedStream,
    provider_name: Option<&Arc<str>>,
    session_url: &str,
) -> EarlyStreamOutcome<()> {
    if let Some(provider) = provider_name {
        if matches!(
            derived.item_type,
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
                app_state: request.app_state,
                user: request.user,
                session_token: request.session_token,
                virtual_id: derived.virtual_id,
                provider,
                session_url,
                addr: &request.fingerprint.addr,
                client_ip: &request.fingerprint.client_ip,
                connection_permission: derived.connection_permission,
                connection_kind: derived.connection_kind,
                socket_bound: derived.socket_bound,
                placeholder_identity: derived.placeholder_identity,
                bound_member: derived.bound_member.as_ref(),
                playback_id: derived.playback_id,
                user_agent_stream_index: prepared.user_agent_stream_index,
                should_pin_provider: prepared.should_pin_provider,
                item_type: derived.item_type,
                playback_extension: derived.playback_extension,
            })
            .await
            {
                return Err(Box::new(StreamPlaybackOutcome::failure(
                    stream_admission_rejected_response(error, &request.user.username),
                    FailureClass::Capacity,
                )));
            }
            if derived.item_type == PlaylistItemType::Catchup {
                request.app_state.active_users.mark_direct_archive(&request.user.username, request.session_token).await;
            }
        }
    }
    Ok(())
}

async fn no_stream_outcome(
    request: &ProviderStreamRequest<'_>,
    derived: &mut ProviderStreamDerived<'_>,
    mut opened: OpenedStream,
) -> StreamPlaybackOutcome {
    request.app_state.connection_manager.release_managed_provider_handle(opened.stream_details.provider_handle.take());
    release_unbound_unless_kept(
        request.app_state,
        &request.user.username,
        request.session_token,
        derived.activation.placeholder_transition_version,
        derived.keep_session,
    )
    .await;
    derived.disarm_reservation_guard();
    if opened.stream_details.custom_reason == Some(ProviderStreamCustomReason::ProviderExhausted) {
        record_connect_failed_attempt(ConnectFailedAttempt {
            app_state: request.app_state,
            fingerprint: request.fingerprint,
            user: request.user,
            stream_channel: opened.stream_channel,
            provider_name: opened.stream_details.provider_name.take().unwrap_or_else(|| opened.input.name.clone()),
            req_headers: request.req_headers,
            reason: ConnectFailureReason::ProviderConnectionsExhausted,
            failure_stage: FailureStage::Admission,
        });
        return StreamPlaybackOutcome::failure(
            create_custom_video_stream_response(
                &request.app_state.provider_stream_ctx(),
                &request.fingerprint.addr,
                CustomVideoStreamType::ProviderConnectionsExhausted,
            )
            .into_response(),
            FailureClass::Capacity,
        );
    }
    StreamPlaybackOutcome::failure(
        crate::api::model::fallback_status_response(
            no_custom_video_fallback_status(&request.app_state.app_config),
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

    fn test_live_channel(url: &str, input_name: Arc<str>, target_id: u16) -> StreamChannel {
        StreamChannel {
            target_id,
            virtual_id: 9001,
            group_virtual_id: None,
            provider_id: 101,
            input_name,
            item_type: PlaylistItemType::Live,
            cluster: shared::model::XtreamCluster::Live,
            group: "General".intern(),
            title: "Live TS".intern(),
            url: url.intern(),
            shared: false,
            shared_joined_existing: None,
            shared_stream_id: None,
            technical: None,
            epg_channel_id: None,
            epg_reference_ts: None,
            upstream_user_agent: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn test_provider_request<'a>(
        fingerprint: &'a Fingerprint,
        app_state: &'a Arc<AppState>,
        session_token: &'a str,
        stream_channel: StreamChannel,
        source: PlaybackSource<'a>,
        req_headers: &'a HeaderMap,
        target: &'a Arc<ConfigTarget>,
        user: &'a ProxyUserCredentials,
    ) -> ProviderStreamRequest<'a> {
        ProviderStreamRequest {
            fingerprint,
            app_state,
            session_token,
            request_class: None,
            stream_channel,
            source,
            pinned_provider: None,
            req_headers,
            target,
            user,
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: crate::api::model::ConnectionKind::Normal,
            allow_exhausted_shared_reconnect: false,
            grace_mode: None,
            preacquired_provider_handle: None,
            join_shared: false,
            is_free_join: false,
            dedicated: false,
            is_head: false,
        }
    }

    #[tokio::test]
    async fn bind_group_member_rejection_keeps_winning_session_and_releases_slot() {
        let env = crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv::builder(&["solis", "korath"])
            .build()
            .await;
        let mut cfg = (*env.app_state.app_config.config.load_full()).clone();
        cfg.user_access_control = true;
        env.app_state.app_config.config.store(Arc::new(cfg));
        let mut user = (*env.app_state.app_config.get_user_credentials("viewer").expect("viewer user")).clone();
        user.max_connections = 2;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 55_243));
        let fingerprint = Fingerprint::new("fp-bind".to_string(), "127.0.0.1".to_string(), addr);
        let token = "tok-bind-reject";
        env.app_state.active_users.add_connection(&addr).await;

        let mut channel = test_live_channel(
            "http://127.0.0.1/live/viewer/secret/101.ts",
            Arc::clone(&env.group_record.members[0].input_name),
            env.target.id,
        );
        channel.virtual_id = env.group_vid;
        channel.group_virtual_id = Some(env.group_vid);
        let source = PlaybackSource::Group {
            group: Arc::clone(&env.group_record),
            mode: tuliprox_session::failover_group::SelectionMode::Live,
            prefer: None,
            member_requested: false,
        };
        let req_headers = HeaderMap::default();
        let request = test_provider_request(
            &fingerprint,
            &env.app_state,
            token,
            channel.clone(),
            source,
            &req_headers,
            &env.target,
            &user,
        );
        let mut derived = derive_provider_stream_request(&request).await.expect("derived");
        let stale_identity = derived.placeholder_identity.expect("placeholder identity");

        // Another request updates the member binding on the same session before bind_group_member runs.
        let winning_binding = tuliprox_session::MemberBinding {
            group_vid: env.group_record.group_vid.get(),
            member_vid: env.group_record.members[1].member_vid.get(),
            member_index: 1,
            input_name: Arc::clone(&env.group_record.members[1].input_name),
            member_title: Arc::clone(&env.group_record.members[1].title),
            provider: Arc::from("korath"),
        };
        let (winning_identity, _) = env
            .app_state
            .active_users
            .bind_member_and_provider_with_identity(
                &user.username,
                token,
                winning_binding,
                Arc::from("korath"),
                Arc::from("http://korath.example/101.ts"),
                stale_identity,
            )
            .await
            .expect("winning request binds");
        assert_ne!(winning_identity, stale_identity);

        let solis_input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
        let slot = env
            .app_state
            .active_provider
            .acquire_connection(&solis_input.name, &addr, 0, crate::api::model::ConnectionKind::Normal)
            .expect("slot");
        let mut details = crate::api::model::StreamDetails::from_stream(
            futures::stream::empty().boxed(),
            env.app_state.get_grace_options(),
        );
        details.provider_handle =
            Some(tuliprox_session::ManagedProviderHandle::new(Arc::clone(&env.app_state.active_provider), slot));
        let opened = OpenedGroupMember {
            index: 0,
            member: env.group_record.members[0].clone(),
            tier: shared::model::CapacityTier::Free,
            input: solis_input,
            url: Arc::from("http://solis.example/101.ts"),
            channel,
            payload: ProbedPayload::Ts,
            details,
        };
        let playback = group_playback_settings(&env.app_state, &env.target);
        let outcome = bind_group_member(&request, &mut derived, opened, Arc::clone(&env.group_record), playback)
            .await
            .err()
            .expect("stale identity binding must be rejected");
        assert_eq!(outcome.response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(outcome.failure_class, Some(FailureClass::Capacity));
        assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0, "rejected slot is released");
        assert_eq!(
            env.app_state.active_users.playback_resource_counts().await,
            (0, 1),
            "winning request keeps its session reservation"
        );
        let session = env.app_state.active_users.get_user_session(&user.username, token).await.expect("session");
        assert_eq!(session.identity(), winning_identity);
        assert_eq!(session.provider.as_ref(), "korath");
    }

    #[tokio::test]
    async fn reserve_shared_stream_notifies_capacity_waiters_when_subscriber_cleanup_fails() {
        let env =
            crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv::builder(&["solis"]).build().await;
        let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 55_244));
        let fingerprint = Fingerprint::new("fp-reserve".to_string(), "127.0.0.1".to_string(), addr);
        let stream_url = "http://127.0.0.1:1/live/user/pass/100.ts";
        let channel = test_live_channel(stream_url, Arc::clone(&input.name), env.target.id);
        let req_headers = HeaderMap::default();
        let request = test_provider_request(
            &fingerprint,
            &env.app_state,
            "tok-reserve-fail",
            channel.clone(),
            PlaybackSource::Single { input: &input, stream_url },
            &req_headers,
            &env.target,
            &user,
        );
        let mut derived = derive_provider_stream_request(&request).await.expect("derived");
        derived.share_stream = true;

        let slot = env
            .app_state
            .active_provider
            .acquire_connection(&input.name, &addr, 0, crate::api::model::ConnectionKind::Normal)
            .expect("slot");
        let mut details = crate::api::model::StreamDetails::from_stream(
            futures::stream::empty().boxed(),
            env.app_state.get_grace_options(),
        );
        details.provider_handle =
            Some(tuliprox_session::ManagedProviderHandle::new(Arc::clone(&env.app_state.active_provider), slot));
        let mut opened = OpenedStream {
            stream_details: details,
            input: Arc::clone(&input),
            stream_url: Arc::from(stream_url),
            stream_channel: channel,
            group_runtime: None,
            group_burst_secs: None,
        };

        let capacity_notify = env.app_state.connection_manager.capacity_notified();
        let notified = capacity_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        env.app_state.connection_manager.shutdown().await;

        let outcome = reserve_shared_stream(&request, &mut derived, &mut opened)
            .await
            .err()
            .expect("shutdown rejects subscriber cleanup reservation");
        assert_eq!(outcome.response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(outcome.failure_class, Some(FailureClass::Capacity));
        assert!(
            tokio::time::timeout(Duration::from_millis(200), notified).await.is_ok(),
            "capacity waiters must be notified when the provider slot is released"
        );
    }

    #[tokio::test]
    async fn failed_shared_stream_registration_answers_service_unavailable() {
        let env =
            crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv::builder(&["solis"]).build().await;
        let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 55_245));
        let fingerprint = Fingerprint::new("fp-reg".to_string(), "127.0.0.1".to_string(), addr);
        let stream_url = "http://127.0.0.1:1/live/user/pass/100.ts";
        let channel = test_live_channel(stream_url, Arc::clone(&input.name), env.target.id);
        let req_headers = HeaderMap::default();
        let request = test_provider_request(
            &fingerprint,
            &env.app_state,
            "tok-reg-fail",
            channel,
            PlaybackSource::Single { input: &input, stream_url },
            &req_headers,
            &env.target,
            &user,
        );
        let derived = derive_provider_stream_request(&request).await.expect("derived");
        let subscriber_id = tuliprox_core::model::SharedSubscriberId::from_stream_uid(
            env.app_state.connection_manager.next_stream_uid(),
        );
        let pending_cleanup =
            SharedStreamManager::reserve_subscriber_cleanup(&env.app_state.connection_manager, subscriber_id, addr)
                .await
                .expect("cleanup permit");
        let mut prepared = PreparedStream {
            is_stream_shared: true,
            pending_shared_cleanup: Some(pending_cleanup),
            metering: prepare_stream_metering(&env.app_state, stream_url, true, true, false),
            provider_handle: None,
            burst_secs: 0,
            group_failover: None,
            open_failure: None,
            should_pin_provider: false,
            user_agent_stream_index: None,
            created_media_session: None,
            adopted_media_version: None,
        };
        let stream_options = get_stream_options(&env.app_state.app_config, StreamResponseMode::Stream);
        let empty_stream = futures::stream::empty::<Result<bytes::Bytes, crate::api::model::StreamError>>().boxed();
        let provider_name: Option<Arc<str>> = Some(Arc::clone(&input.name));
        let actual_url = Arc::from(stream_url);
        let ctx = StreamResponseContext {
            request: &request,
            derived: &derived,
            prepared: &mut prepared,
            stream_options: &stream_options,
            stream: empty_stream,
            stream_uid: 1,
            input: &input,
            actual_request_url: &actual_url,
            log_actual_request_url: &actual_url,
            provider_response: None,
            provider_name: &provider_name,
        };

        let outcome = build_shared_stream_response(ctx)
            .await
            .expect_err("failed shared stream registration must fail as capacity");
        assert_eq!(outcome.response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(outcome.failure_class, Some(FailureClass::Capacity));
    }
}
