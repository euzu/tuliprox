use super::{
    super::{
        origin_account_runtime::route_for_binding,
        origin_refresh_request::{try_hls_origin_refresh_request, HlsOriginRefreshOptions},
    },
    access::hls_cache_session_key_for_origin,
    clear_hls_provisioning_handoff_consumer, duration_to_millis_saturating,
    effective_hls_url_failover_provider_for_fetch_url, hls_access_lease_timing_for_session, hls_access_lease_ttl_ms,
    hls_availability_reevaluation_registration_failure_response, hls_cache_configured,
    hls_canonical_owner_registration, hls_canonical_owner_request_deadline_ms, hls_canonical_retry_after_response,
    hls_canonical_status_response, hls_effective_origin_acquire_policy, hls_pending_bootstrap_window_ms,
    hls_provider_connections_exhausted_manifest_resolution, hls_runtime_or_standalone_custom_tail_response,
    hls_unpublished_lease_channel_unavailable_response, join_hls_canonical_manifest_owner,
    latest_shared_hls_manifest_rendered_at_ms, mark_hls_authorized_manifest_access,
    maybe_mark_hls_provisioning_handoff_for_canonical_manifest, prepare_hls_origin_runtime,
    trigger_hls_canonical_manifest_refresh, try_hls_cached_manifest_response, HlsCacheManifestOrigin,
    HlsCanonicalOwnerHandoffContext, HlsCanonicalOwnerRegistration, HlsManifestRefreshOrdering,
    HlsOriginRuntimeAcquireError, HlsOriginRuntimeNoAccountReason, HlsOriginWorkKind, HlsProviderExhaustedResolution,
    HlsRuntimeBandwidthLearningContext, PreparedHlsOriginRuntime,
};
use crate::{api::model::AppState, auth::Fingerprint, model::ConfigInputFlags, utils::request};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use log::debug;
use shared::utils::sanitize_sensitive_info;
use std::{sync::Arc, time::Duration};
use tuliprox_hls::api::{
    build_proxy_session_id, hls_cached_manifest_options_for_requirement, hls_manifest_acceptance_directive_for_session,
    hls_manifest_commit_requirement, register_hls_availability_reevaluation, safe_hls_access_lease_id,
    safe_proxy_session_id, safe_session_key, HlsAccessContext, HlsAccessLeaseId, HlsAccessLeasePendingDeadline,
    HlsAccessLeaseState, HlsAccessLeaseTouch, HlsAccountBindingProtection, HlsManifestAcceptanceDirective,
    HlsManifestAcceptanceEvaluationOutcome, HlsManifestCommitRequirement, HlsOriginIoContext, HlsOriginWorkClass,
    HlsRuntimeCustomTailReason, HlsSessionHandle, HlsSessionStoreOutcome, LiveHlsOriginEntry, ProxySessionId,
};

#[allow(clippy::too_many_arguments)]
#[expect(clippy::too_many_lines, reason = "Keep admission, final failure retention and its response in one lifecycle.")]
pub(in crate::api::endpoints::hls_api) async fn prepare_hls_canonical_manifest_origin_runtime(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
    context: &HlsAccessContext,
    origin: &HlsCacheManifestOrigin<'_>,
    path_proxy_session_id: &ProxySessionId,
    access_lease_id: &HlsAccessLeaseId,
    access_lease_state: HlsAccessLeaseState,
    fingerprint: &Fingerprint,
    server_path: Option<&str>,
    now_ms: u64,
) -> Result<PreparedHlsOriginRuntime, Box<axum::response::Response>> {
    let expected_account = tuliprox_hls::api::HlsOriginAccountSnapshot::from_session(&*session.read().await);
    let mut allow_grace_hold = true;
    loop {
        let origin_policy = hls_effective_origin_acquire_policy(session).await;
        match prepare_hls_origin_runtime(
            app_state,
            session,
            origin.input,
            origin.raw_request_url,
            origin.session_entry_url.as_str(),
            path_proxy_session_id,
            fingerprint,
            origin_policy.connection_kind,
            origin_policy.priority,
            HlsOriginWorkKind::Manifest,
            HlsOriginWorkClass::ManifestInteractive,
            now_ms,
        )
        .await
        {
            Ok(prepared) => return Ok(prepared),
            Err(HlsOriginRuntimeAcquireError::NoAccountAvailable {
                reason: HlsOriginRuntimeNoAccountReason::OriginBindingPreempted,
            }) => {
                return Err(Box::new(
                    hls_runtime_or_standalone_custom_tail_response(
                        app_state,
                        session,
                        path_proxy_session_id,
                        access_lease_id,
                        HlsRuntimeCustomTailReason::LowPriorityPreempted,
                        StatusCode::SERVICE_UNAVAILABLE,
                    )
                    .await,
                ));
            }
            Err(HlsOriginRuntimeAcquireError::NoAccountAvailable {
                reason: HlsOriginRuntimeNoAccountReason::ProviderConnectionsExhausted,
            }) => {
                let strip = app_state.hls.proxy.strip();
                match hls_provider_connections_exhausted_manifest_resolution(
                    app_state,
                    Some(fingerprint),
                    session,
                    &context.username,
                    origin.input,
                    context.virtual_id,
                    access_lease_id,
                    access_lease_state,
                    &strip,
                    server_path,
                    allow_grace_hold,
                )
                .await
                {
                    HlsProviderExhaustedResolution::RetryAcquire => {
                        allow_grace_hold = false;
                    }
                    HlsProviderExhaustedResolution::Provisioning(response) => return Err(Box::new(response)),
                    HlsProviderExhaustedResolution::Exhausted(response) => {
                        // Read the playback kind in its own statement: a guard temporary in the
                        // condition would stay alive while the lease store lock is awaited below.
                        let live_hls =
                            session.read().await.origin_playback_kind() == tuliprox_core::model::PlaybackKind::LiveHls;
                        if matches!(access_lease_state, HlsAccessLeaseState::Pending | HlsAccessLeaseState::Idle)
                            && live_hls
                            && app_state
                                .hls
                                .proxy
                                .access_lease_response_snapshot(
                                    access_lease_id,
                                    path_proxy_session_id,
                                    app_state.hls.proxy.now_ms(),
                                )
                                .await
                                .is_some()
                        {
                            app_state
                                .hls
                                .proxy
                                .fail_access_lease_start_admission(
                                    &app_state.hls_ctx(),
                                    session,
                                    access_lease_id,
                                    tuliprox_hls::api::HlsBoundAccountAcquireErrorKind::Exhausted,
                                    now_ms,
                                    &expected_account,
                                )
                                .await;
                            return Err(Box::new(
                                hls_unpublished_lease_channel_unavailable_response(
                                    app_state,
                                    path_proxy_session_id,
                                    access_lease_id,
                                )
                                .await,
                            ));
                        }
                        return Err(Box::new(response));
                    }
                }
            }
            Err(HlsOriginRuntimeAcquireError::Fatal(status)) => {
                return Err(Box::new(hls_canonical_status_response(status)))
            }
        }
    }
}

pub(in crate::api::endpoints::hls_api) async fn apply_hls_user_agent_stream_index(
    session: &HlsSessionHandle,
    headers: &mut HeaderMap,
    enabled: bool,
    active_users: &crate::api::model::ActiveUserManager,
) {
    if !enabled {
        return;
    }
    let stream_index = {
        let mut session = session.write().await;
        if session.user_agent_stream_index.is_none() {
            session.user_agent_stream_index = Some(active_users.next_user_agent_stream_index());
        }
        session.user_agent_stream_index
    };
    if let Some(stream_index) = stream_index {
        request::append_user_agent_stream_index(headers, stream_index);
    }
}

struct ResolvedCanonicalManifestSession {
    session: HlsSessionHandle,
    session_outcome: HlsSessionStoreOutcome,
    now_ms: u64,
    rewrite_secret: Vec<u8>,
}

struct PreparedCanonicalRefresh<'a> {
    refresh_request: tuliprox_hls::api::OriginRefreshRequest,
    refresh_ordering: HlsManifestRefreshOrdering,
    wait_timeout: Duration,
    cached_manifest_options: tuliprox_hls::api::HlsCachedManifestOptions,
    manifest_commit_requirement: HlsManifestCommitRequirement,
    manifest_boundary_rendered_at_ms: u64,
    entry_origin_manifest_commits: u64,
    bandwidth_learning: HlsRuntimeBandwidthLearningContext<'a>,
    handoff_previous_rendered_at_ms: Option<u64>,
}

struct CanonicalManifestServeContext<'a> {
    app_state: &'a Arc<AppState>,
    fingerprint: &'a Fingerprint,
    context: &'a HlsAccessContext,
    origin: &'a HlsCacheManifestOrigin<'a>,
    session: &'a HlsSessionHandle,
    path_proxy_session_id: &'a ProxySessionId,
    access_lease_id: &'a HlsAccessLeaseId,
    access_lease_state: HlsAccessLeaseState,
    server_path: Option<&'a str>,
    now_ms: u64,
}

#[allow(clippy::too_many_arguments)]
pub(in crate::api::endpoints::hls_api) async fn try_hls_cache_canonical_manifest_response(
    app_state: &Arc<AppState>,
    fingerprint: &Fingerprint,
    context: &HlsAccessContext,
    path_proxy_session_id: &ProxySessionId,
    access_lease_id: &HlsAccessLeaseId,
    access_lease_state: HlsAccessLeaseState,
    origin: HlsCacheManifestOrigin<'_>,
    mut headers: HeaderMap,
    server_path: Option<&str>,
    _original_hls_entry_path: &str,
    refresh_ordering: HlsManifestRefreshOrdering,
) -> Option<axum::response::Response> {
    let resolved = match resolve_canonical_manifest_session(
        app_state,
        context,
        path_proxy_session_id,
        access_lease_id,
        access_lease_state,
        &origin,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(response) => return response.map(|response| *response),
    };
    let (origin_entry, prepared_origin) = match prepare_canonical_origin_entry(
        app_state,
        &resolved.session,
        context,
        &origin,
        path_proxy_session_id,
        access_lease_id,
        access_lease_state,
        fingerprint,
        &mut headers,
        server_path,
        resolved.now_ms,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(response) => return response.map(|response| *response),
    };
    let serve_ctx = CanonicalManifestServeContext {
        app_state,
        fingerprint,
        context,
        origin: &origin,
        session: &resolved.session,
        path_proxy_session_id,
        access_lease_id,
        access_lease_state,
        server_path,
        now_ms: resolved.now_ms,
    };
    let plan = match build_canonical_refresh_plan(
        &serve_ctx,
        &resolved,
        headers,
        origin_entry,
        prepared_origin,
        refresh_ordering,
    )
    .await
    {
        Ok(plan) => plan,
        Err(response) => return response.map(|response| *response),
    };
    if plan.handoff_previous_rendered_at_ms.is_some() {
        return Some(serve_canonical_provisioning_handoff(&serve_ctx, plan).await);
    }
    Some(serve_canonical_session_manifest(&serve_ctx, resolved.session_outcome, plan).await)
}

async fn resolve_canonical_manifest_session(
    app_state: &Arc<AppState>,
    context: &HlsAccessContext,
    path_proxy_session_id: &ProxySessionId,
    access_lease_id: &HlsAccessLeaseId,
    access_lease_state: HlsAccessLeaseState,
    origin: &HlsCacheManifestOrigin<'_>,
) -> Result<ResolvedCanonicalManifestSession, Option<Box<axum::response::Response>>> {
    if !hls_cache_configured(app_state) {
        return Err(None);
    }
    let session_key = hls_cache_session_key_for_origin(app_state, context, &origin.origin_source).await;
    let expected_proxy_session_id = build_proxy_session_id(&session_key, &app_state.get_encrypt_secret());
    if &expected_proxy_session_id != path_proxy_session_id {
        return Err(Some(Box::new(StatusCode::NOT_FOUND.into_response())));
    }

    // For group sessions the bound member is `HlsSession.origin_source`; the sealed access context
    // member may go stale after a handoff (R2), so validate against the live session state. Before
    // the session exists the sealed member is the only authority and must match the origin source.
    let live_group_session = if session_key.is_group_key() {
        app_state.hls.proxy.sessions().get_by_proxy_session_id(path_proxy_session_id).await
    } else {
        None
    };
    if let Some(session) = live_group_session {
        if session.read().await.origin_source != origin.origin_source {
            return Err(Some(Box::new(hls_canonical_retry_after_response())));
        }
    } else if origin.origin_source.input_id != context.input_id || origin.origin_source.stream_ref != context.stream_ref
    {
        return Err(Some(Box::new(StatusCode::NOT_FOUND.into_response())));
    }

    let now_ms = app_state.hls.proxy.now_ms();
    let rewrite_secret = app_state.get_encrypt_secret();
    let (session, session_outcome) = app_state
        .hls
        .proxy
        .get_or_create_session_with_source_and_outcome(
            session_key,
            origin.origin_source.clone(),
            &rewrite_secret,
            now_ms,
        )
        .await;
    if session.read().await.origin_playback_kind() == tuliprox_core::model::PlaybackKind::LiveHls {
        touch_initial_manifest_access_lease_window(
            app_state,
            access_lease_id,
            path_proxy_session_id,
            access_lease_state,
            hls_initial_manifest_decision_wait_timeout(app_state),
            now_ms,
        )
        .await;
    }
    if matches!(access_lease_state, HlsAccessLeaseState::Pending | HlsAccessLeaseState::Idle)
        && app_state
            .hls
            .proxy
            .access_lease_response_snapshot(access_lease_id, path_proxy_session_id, now_ms)
            .await
            .is_some_and(|lease| lease.manifest_start_attempt.as_ref().is_some_and(|attempt| attempt.failed()))
    {
        return Err(Some(Box::new(
            hls_unpublished_lease_channel_unavailable_response(app_state, path_proxy_session_id, access_lease_id).await,
        )));
    }
    if access_lease_state == HlsAccessLeaseState::Activated {
        touch_activated_manifest_lease(app_state, &session, path_proxy_session_id, access_lease_id, now_ms).await?;
    }
    app_state
        .hls
        .proxy
        .sync_session_access_lease_count_and_detach_if_needed(
            &app_state.active_users,
            &app_state.active_provider,
            &session,
            path_proxy_session_id,
            now_ms,
        )
        .await;

    Ok(ResolvedCanonicalManifestSession { session, session_outcome, now_ms, rewrite_secret: rewrite_secret.to_vec() })
}

async fn touch_activated_manifest_lease(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
    path_proxy_session_id: &ProxySessionId,
    access_lease_id: &HlsAccessLeaseId,
    now_ms: u64,
) -> Result<(), Option<Box<axum::response::Response>>> {
    let timing = hls_access_lease_timing_for_session(app_state, session).await;
    match app_state
        .hls
        .proxy
        .touch_manifest_access_lease(
            access_lease_id,
            path_proxy_session_id,
            now_ms,
            Some(timing),
            None,
            hls_access_lease_ttl_ms(app_state),
        )
        .await
    {
        HlsAccessLeaseTouch::Touched { .. } => Ok(()),
        HlsAccessLeaseTouch::Denied => Err(Some(Box::new(
            hls_runtime_or_standalone_custom_tail_response(
                app_state,
                session,
                path_proxy_session_id,
                access_lease_id,
                HlsRuntimeCustomTailReason::UserConnectionsExhausted,
                StatusCode::FORBIDDEN,
            )
            .await,
        ))),
        HlsAccessLeaseTouch::Expired | HlsAccessLeaseTouch::UnknownLease | HlsAccessLeaseTouch::SessionMismatch => {
            Err(Some(Box::new(StatusCode::NOT_FOUND.into_response())))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_canonical_origin_entry(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
    context: &HlsAccessContext,
    origin: &HlsCacheManifestOrigin<'_>,
    path_proxy_session_id: &ProxySessionId,
    access_lease_id: &HlsAccessLeaseId,
    access_lease_state: HlsAccessLeaseState,
    fingerprint: &Fingerprint,
    headers: &mut HeaderMap,
    server_path: Option<&str>,
    now_ms: u64,
) -> Result<(LiveHlsOriginEntry, PreparedHlsOriginRuntime), Option<Box<axum::response::Response>>> {
    let prepared_origin = match prepare_hls_canonical_manifest_origin_runtime(
        app_state,
        session,
        context,
        origin,
        path_proxy_session_id,
        access_lease_id,
        access_lease_state,
        fingerprint,
        server_path,
        now_ms,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(response) => return Err(Some(response)),
    };
    apply_hls_user_agent_stream_index(
        session,
        headers,
        origin.input.has_flag(ConfigInputFlags::UserAgentStreamIndex),
        &app_state.active_users,
    )
    .await;
    let url_failover_provider = effective_hls_url_failover_provider_for_fetch_url(
        &prepared_origin.fetch_url,
        prepared_origin.url_failover_provider.clone(),
        origin.session_entry_url.url_failover_provider(),
    );
    let Some(origin_entry) = LiveHlsOriginEntry::parse_with_provider_configs(
        &prepared_origin.fetch_url,
        url_failover_provider,
        prepared_origin.runtime_provider_config.clone(),
    ) else {
        return Err(None);
    };
    let profile_recovery_failover =
        origin.input.playback_provider.as_deref().is_some_and(|name| {
            origin_entry.url_failover_provider().is_some_and(|profile| profile.name.as_ref() == name)
        });
    let Ok(route) = route_for_binding(
        app_state,
        prepared_origin.snapshot.binding.as_ref(),
        origin.input.id,
        Some(origin.raw_request_url),
    ) else {
        return Err(Some(Box::new(StatusCode::BAD_GATEWAY.into_response())));
    };
    let origin_entry =
        origin_entry.with_profile_recovery_failover(profile_recovery_failover).with_proxy_route(Arc::new(route));
    {
        let session_guard = session.read().await;
        if session_guard.is_gc_marked_for_removal() {
            return Err(Some(Box::new(hls_canonical_retry_after_response())));
        }
    }
    mark_hls_authorized_manifest_access(app_state, session, now_ms).await;
    let selected_account = session.read().await.origin_account_binding.as_ref().map_or_else(
        || "<none>".to_string(),
        |binding| sanitize_sensitive_info(binding.account_name.as_ref()).to_string(),
    );
    debug!(
        "HLS origin account selected: proxy_session={} account={}",
        safe_proxy_session_id(path_proxy_session_id),
        selected_account
    );
    Ok((origin_entry, prepared_origin))
}

async fn build_canonical_origin_io(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
    fingerprint: &Fingerprint,
) -> HlsOriginIoContext {
    let (origin_policy, reservation_ttl_secs, playback_kind, account_runtime) = {
        let session = session.read().await;
        (
            session.effective_origin_acquire_policy_or_default(),
            session.account_overlap_timing().reservation_ttl_secs(),
            session.origin_playback_kind(),
            session.origin_account_runtime.clone(),
        )
    };
    HlsOriginIoContext {
        ctx: app_state.hls_ctx(),
        client_addr: fingerprint.addr,
        allow_grace: HlsOriginWorkClass::ManifestInteractive.allows_grace(),
        priority: origin_policy.priority,
        connection_kind: origin_policy.connection_kind,
        reservation_ttl_secs,
        preacquired_provider_handle: None,
        started_generation: None,
        prepared_account: None,
        playback_kind,
        account_runtime,
    }
}

struct CanonicalRefreshPolicy<'a> {
    manifest_commit_requirement: HlsManifestCommitRequirement,
    manifest_boundary_rendered_at_ms: u64,
    entry_origin_manifest_commits: u64,
    wait_timeout: Duration,
    cached_manifest_options: tuliprox_hls::api::HlsCachedManifestOptions,
    bandwidth_learning: HlsRuntimeBandwidthLearningContext<'a>,
    handoff_previous_rendered_at_ms: Option<u64>,
    acceptance_evaluation: HlsManifestAcceptanceEvaluationOutcome,
}

async fn evaluate_canonical_refresh_policy<'a>(
    ctx: &CanonicalManifestServeContext<'a>,
    session_outcome: HlsSessionStoreOutcome,
) -> Option<CanonicalRefreshPolicy<'a>> {
    let session = ctx.session;
    let now_ms = ctx.now_ms;
    let previous_manifest_rendered_at_ms = latest_shared_hls_manifest_rendered_at_ms(session).await;
    let entry_origin_manifest_commits = session.read().await.origin_manifest_commits();
    let handoff_previous_rendered_at_ms = maybe_mark_hls_provisioning_handoff_for_canonical_manifest(
        ctx.app_state,
        session,
        ctx.origin.input,
        ctx.context.virtual_id,
        ctx.access_lease_id,
        now_ms,
    )
    .await;
    let manifest_commit_requirement = hls_manifest_commit_requirement(
        session,
        session_outcome,
        handoff_previous_rendered_at_ms,
        matches!(ctx.access_lease_state, HlsAccessLeaseState::Pending | HlsAccessLeaseState::Idle),
        now_ms,
    )
    .await;
    let hls_ctx = ctx.app_state.hls_ctx();
    let acceptance_evaluation =
        hls_manifest_acceptance_directive_for_session(&hls_ctx, session, ctx.path_proxy_session_id).await;
    if matches!(acceptance_evaluation, HlsManifestAcceptanceEvaluationOutcome::SessionSuperseded) {
        return None;
    }
    let manifest_boundary_rendered_at_ms = handoff_previous_rendered_at_ms.unwrap_or(previous_manifest_rendered_at_ms);
    let wait_timeout =
        hls_manifest_wait_timeout_for_requirement(ctx.app_state, session, manifest_commit_requirement).await;
    let cached_manifest_options = hls_cached_manifest_options_for_requirement(
        wait_timeout,
        manifest_commit_requirement,
        manifest_boundary_rendered_at_ms,
        entry_origin_manifest_commits,
    );
    let bandwidth_learning = match ctx.context.known_bitrate_bps {
        Some(_) => HlsRuntimeBandwidthLearningContext::Disabled,
        None => HlsRuntimeBandwidthLearningContext::Eligible(ctx.origin.input),
    };
    Some(CanonicalRefreshPolicy {
        manifest_commit_requirement,
        manifest_boundary_rendered_at_ms,
        entry_origin_manifest_commits,
        wait_timeout,
        cached_manifest_options,
        bandwidth_learning,
        handoff_previous_rendered_at_ms,
        acceptance_evaluation,
    })
}

async fn build_canonical_refresh_plan<'a>(
    ctx: &CanonicalManifestServeContext<'a>,
    resolved: &ResolvedCanonicalManifestSession,
    headers: HeaderMap,
    origin_entry: LiveHlsOriginEntry,
    prepared_origin: PreparedHlsOriginRuntime,
    refresh_ordering: HlsManifestRefreshOrdering,
) -> Result<PreparedCanonicalRefresh<'a>, Option<Box<axum::response::Response>>> {
    let Some(policy) = evaluate_canonical_refresh_policy(ctx, resolved.session_outcome).await else {
        drop(prepared_origin.preacquired_origin_account_handle);
        return Err(Some(Box::new(hls_canonical_retry_after_response())));
    };
    let (acceptance_directive, availability_reevaluation_owner_key) = match policy.acceptance_evaluation {
        HlsManifestAcceptanceEvaluationOutcome::Evaluated(directive) => (directive, None),
        HlsManifestAcceptanceEvaluationOutcome::StateContention { owner_key } => {
            (HlsManifestAcceptanceDirective::none(), Some(owner_key))
        }
        HlsManifestAcceptanceEvaluationOutcome::SessionSuperseded => {
            drop(prepared_origin.preacquired_origin_account_handle);
            return Err(Some(Box::new(hls_canonical_retry_after_response())));
        }
    };

    let mut preacquired_provider_handle = prepared_origin.preacquired_origin_account_handle;
    let mut origin_io = build_canonical_origin_io(ctx.app_state, ctx.session, ctx.fingerprint).await;
    if availability_reevaluation_owner_key.is_none() {
        if let Some(provider_handle) = preacquired_provider_handle.take() {
            origin_io = origin_io.with_managed_provider_handle(provider_handle);
        }
    }

    let Ok(refresh_request) = try_hls_origin_refresh_request(
        ctx.app_state,
        ctx.session,
        tuliprox_hls::api::HlsPreparedOriginAccount { entry: origin_entry, snapshot: prepared_origin.snapshot },
        HlsOriginRefreshOptions {
            headers,
            origin_io,
            manifest_commit_requirement: policy.manifest_commit_requirement,
            acceptance_directive,
            access_lease_id: Some(ctx.access_lease_id.clone()),
            rewrite_secret: resolved.rewrite_secret.clone(),
            now_ms: ctx.now_ms,
        },
    ) else {
        return Err(Some(Box::new(StatusCode::BAD_GATEWAY.into_response())));
    };
    if let Some(owner_key) = availability_reevaluation_owner_key {
        drop(preacquired_provider_handle);
        let (expected_lease_issued_at_ms, request_deadline_ms, safe_session) =
            prepare_canonical_owner_join_inputs(ctx, policy.wait_timeout).await;
        let registration = register_hls_availability_reevaluation(
            ctx.app_state.hls_ctx(),
            Arc::clone(ctx.session),
            owner_key,
            refresh_request,
        );
        return Err(Some(Box::new(
            join_canonical_availability_reevaluation(
                ctx,
                registration,
                expected_lease_issued_at_ms,
                request_deadline_ms,
                safe_session,
                policy.manifest_commit_requirement,
                policy.manifest_boundary_rendered_at_ms,
                policy.entry_origin_manifest_commits,
                policy.bandwidth_learning,
            )
            .await,
        )));
    }
    let refresh_ordering = if resolved.session_outcome == HlsSessionStoreOutcome::Reused {
        refresh_ordering
    } else {
        HlsManifestRefreshOrdering::Background
    };
    Ok(PreparedCanonicalRefresh {
        refresh_request,
        refresh_ordering,
        wait_timeout: policy.wait_timeout,
        cached_manifest_options: policy.cached_manifest_options,
        manifest_commit_requirement: policy.manifest_commit_requirement,
        manifest_boundary_rendered_at_ms: policy.manifest_boundary_rendered_at_ms,
        entry_origin_manifest_commits: policy.entry_origin_manifest_commits,
        bandwidth_learning: policy.bandwidth_learning,
        handoff_previous_rendered_at_ms: policy.handoff_previous_rendered_at_ms,
    })
}

async fn prepare_canonical_owner_join_inputs(
    ctx: &CanonicalManifestServeContext<'_>,
    wait_timeout: Duration,
) -> (Option<u64>, u64, String) {
    touch_initial_manifest_access_lease_window(
        ctx.app_state,
        ctx.access_lease_id,
        ctx.path_proxy_session_id,
        ctx.access_lease_state,
        wait_timeout,
        ctx.now_ms,
    )
    .await;
    let owner_wait_lease = ctx
        .app_state
        .hls
        .proxy
        .access_lease_response_snapshot(
            ctx.access_lease_id,
            ctx.path_proxy_session_id,
            ctx.app_state.hls.proxy.now_ms(),
        )
        .await;
    let expected_lease_issued_at_ms = owner_wait_lease.as_ref().map(|lease| lease.issued_at_ms);
    let request_deadline_ms = owner_wait_lease
        .as_ref()
        .map_or(ctx.now_ms, |lease| hls_canonical_owner_request_deadline_ms(lease, wait_timeout, ctx.now_ms));
    let safe_session = {
        let session = ctx.session.read().await;
        safe_session_key(&session.key)
    };
    (expected_lease_issued_at_ms, request_deadline_ms, safe_session)
}

#[allow(clippy::too_many_arguments)]
async fn join_canonical_availability_reevaluation(
    ctx: &CanonicalManifestServeContext<'_>,
    registration: tuliprox_hls::api::HlsAvailabilityReevaluationRegistration,
    expected_lease_issued_at_ms: Option<u64>,
    request_deadline_ms: u64,
    safe_session: String,
    manifest_commit_requirement: HlsManifestCommitRequirement,
    manifest_boundary_rendered_at_ms: u64,
    entry_origin_manifest_commits: u64,
    bandwidth_learning: HlsRuntimeBandwidthLearningContext<'_>,
) -> axum::response::Response {
    match hls_canonical_owner_registration(registration) {
        HlsCanonicalOwnerRegistration::Join(registration) => {
            let strip = ctx.app_state.hls.proxy.strip();
            join_hls_canonical_manifest_owner(
                HlsCanonicalOwnerHandoffContext {
                    app_state: ctx.app_state,
                    fingerprint: Some(ctx.fingerprint),
                    proxy_session_id: ctx.path_proxy_session_id,
                    access_lease_id: ctx.access_lease_id,
                    expected_lease_issued_at_ms,
                    strip: &strip,
                    server_path: ctx.server_path,
                    manifest_commit_requirement,
                    manifest_boundary_rendered_at_ms,
                    entry_origin_manifest_commits,
                    bandwidth_learning,
                    request_deadline_ms,
                    safe_session,
                },
                registration,
            )
            .await
        }
        HlsCanonicalOwnerRegistration::FailClosed(failure) => {
            hls_availability_reevaluation_registration_failure_response(failure)
        }
    }
}

async fn serve_canonical_provisioning_handoff(
    ctx: &CanonicalManifestServeContext<'_>,
    plan: PreparedCanonicalRefresh<'_>,
) -> axum::response::Response {
    touch_initial_manifest_access_lease_window(
        ctx.app_state,
        ctx.access_lease_id,
        ctx.path_proxy_session_id,
        ctx.access_lease_state,
        plan.wait_timeout,
        ctx.now_ms,
    )
    .await;
    if let Some(response) = trigger_hls_canonical_manifest_refresh(
        ctx.app_state,
        ctx.session,
        ctx.path_proxy_session_id,
        ctx.access_lease_id,
        ctx.access_lease_state,
        plan.refresh_request,
        plan.refresh_ordering,
    )
    .await
    {
        return response;
    }
    let strip = ctx.app_state.hls.proxy.strip();
    if let Some(response) = try_hls_cached_manifest_response(
        ctx.app_state,
        Some(ctx.fingerprint),
        ctx.session,
        ctx.access_lease_id,
        ctx.access_lease_state,
        &strip,
        ctx.server_path,
        plan.cached_manifest_options,
        plan.bandwidth_learning,
    )
    .await
    {
        clear_hls_provisioning_handoff_consumer(
            ctx.app_state,
            ctx.origin.input,
            ctx.context.virtual_id,
            ctx.app_state.hls.proxy.now_ms(),
        );
        return response;
    }
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

async fn serve_canonical_session_manifest(
    ctx: &CanonicalManifestServeContext<'_>,
    session_outcome: HlsSessionStoreOutcome,
    plan: PreparedCanonicalRefresh<'_>,
) -> axum::response::Response {
    let response = match session_outcome {
        HlsSessionStoreOutcome::Created => serve_created_canonical_session(ctx, plan).await,
        HlsSessionStoreOutcome::Reused => serve_reused_canonical_session(ctx, plan).await,
    };
    match response {
        Some(response) => response,
        None => {
            hls_unpublished_lease_channel_unavailable_response(
                ctx.app_state,
                ctx.path_proxy_session_id,
                ctx.access_lease_id,
            )
            .await
        }
    }
}

async fn serve_created_canonical_session(
    ctx: &CanonicalManifestServeContext<'_>,
    plan: PreparedCanonicalRefresh<'_>,
) -> Option<axum::response::Response> {
    touch_initial_manifest_access_lease_window(
        ctx.app_state,
        ctx.access_lease_id,
        ctx.path_proxy_session_id,
        ctx.access_lease_state,
        plan.wait_timeout,
        ctx.now_ms,
    )
    .await;
    if let Some(response) = trigger_hls_canonical_manifest_refresh(
        ctx.app_state,
        ctx.session,
        ctx.path_proxy_session_id,
        ctx.access_lease_id,
        ctx.access_lease_state,
        plan.refresh_request,
        plan.refresh_ordering,
    )
    .await
    {
        return Some(response);
    }
    let strip = ctx.app_state.hls.proxy.strip();
    try_hls_cached_manifest_response(
        ctx.app_state,
        Some(ctx.fingerprint),
        ctx.session,
        ctx.access_lease_id,
        ctx.access_lease_state,
        &strip,
        ctx.server_path,
        plan.cached_manifest_options,
        plan.bandwidth_learning,
    )
    .await
}

async fn serve_reused_canonical_session(
    ctx: &CanonicalManifestServeContext<'_>,
    plan: PreparedCanonicalRefresh<'_>,
) -> Option<axum::response::Response> {
    if let Some(response) = trigger_hls_canonical_manifest_refresh(
        ctx.app_state,
        ctx.session,
        ctx.path_proxy_session_id,
        ctx.access_lease_id,
        ctx.access_lease_state,
        plan.refresh_request,
        plan.refresh_ordering,
    )
    .await
    {
        if plan.refresh_ordering == HlsManifestRefreshOrdering::AwaitBeforeTerminalEvaluation
            && response.status() == StatusCode::SERVICE_UNAVAILABLE
        {
            let strip = ctx.app_state.hls.proxy.strip();
            if let Some(live_response) = try_hls_cached_manifest_response(
                ctx.app_state,
                Some(ctx.fingerprint),
                ctx.session,
                ctx.access_lease_id,
                ctx.access_lease_state,
                &strip,
                ctx.server_path,
                hls_cached_manifest_options_for_requirement(
                    Duration::ZERO,
                    plan.manifest_commit_requirement,
                    plan.manifest_boundary_rendered_at_ms,
                    plan.entry_origin_manifest_commits,
                ),
                plan.bandwidth_learning,
            )
            .await
            .filter(|candidate| candidate.status() == StatusCode::OK)
            {
                return Some(live_response);
            }
        }
        return Some(response);
    }
    touch_initial_manifest_access_lease_window(
        ctx.app_state,
        ctx.access_lease_id,
        ctx.path_proxy_session_id,
        ctx.access_lease_state,
        plan.wait_timeout,
        ctx.now_ms,
    )
    .await;
    let strip = ctx.app_state.hls.proxy.strip();
    try_hls_cached_manifest_response(
        ctx.app_state,
        Some(ctx.fingerprint),
        ctx.session,
        ctx.access_lease_id,
        ctx.access_lease_state,
        &strip,
        ctx.server_path,
        plan.cached_manifest_options,
        plan.bandwidth_learning,
    )
    .await
}

pub(in crate::api::endpoints::hls_api) fn hls_initial_manifest_decision_wait_timeout(
    app_state: &Arc<AppState>,
) -> Duration {
    Duration::from_secs(app_state.hls.proxy.initial_manifest_wait_timeout_secs())
}

pub(in crate::api::endpoints::hls_api) async fn hls_manifest_wait_timeout_for_requirement(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
    requirement: HlsManifestCommitRequirement,
) -> Duration {
    match requirement {
        HlsManifestCommitRequirement::FreshCommitRequired { .. } => {
            hls_initial_manifest_decision_wait_timeout(app_state)
        }
        HlsManifestCommitRequirement::CommittedManifestAllowed => {
            hls_initial_manifest_wait_timeout(app_state, session).await
        }
    }
}

pub(in crate::api::endpoints::hls_api) async fn touch_initial_manifest_access_lease_window(
    app_state: &Arc<AppState>,
    access_lease_id: &HlsAccessLeaseId,
    proxy_session_id: &ProxySessionId,
    access_lease_state: HlsAccessLeaseState,
    wait_timeout: Duration,
    now_ms: u64,
) {
    if wait_timeout.is_zero() || access_lease_state != HlsAccessLeaseState::Pending {
        return;
    }
    let wait_timeout_ms = duration_to_millis_saturating(wait_timeout);
    let deadline_ms = now_ms.saturating_add(wait_timeout_ms.max(hls_pending_bootstrap_window_ms(app_state)));
    let live = if let Some(session) = app_state.hls.proxy.sessions().get_by_proxy_session_id(proxy_session_id).await {
        session.read().await.origin_playback_kind() == tuliprox_core::model::PlaybackKind::LiveHls
    } else {
        false
    };
    let pending_deadline = if live {
        HlsAccessLeasePendingDeadline::Processing { deadline_ms }
    } else {
        HlsAccessLeasePendingDeadline::Bootstrap { deadline_ms }
    };
    let touch = app_state
        .hls
        .proxy
        .touch_manifest_access_lease(
            access_lease_id,
            proxy_session_id,
            now_ms,
            None,
            Some(pending_deadline),
            hls_access_lease_ttl_ms(app_state),
        )
        .await;
    let failure = match touch {
        HlsAccessLeaseTouch::Touched { .. } => return,
        HlsAccessLeaseTouch::Expired => "expired",
        HlsAccessLeaseTouch::Denied => "denied",
        HlsAccessLeaseTouch::UnknownLease => "unknown-lease",
        HlsAccessLeaseTouch::SessionMismatch => "session-mismatch",
    };
    debug!(
        "HLS initial manifest lease window not extended: lease={} proxy_session={} outcome={failure}",
        safe_hls_access_lease_id(access_lease_id),
        safe_proxy_session_id(proxy_session_id)
    );
}

pub(in crate::api::endpoints::hls_api) async fn hls_initial_manifest_wait_timeout(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
) -> Duration {
    let session = session.read().await;
    if matches!(
        session.account_binding_protection(app_state.hls.proxy.now_ms()),
        HlsAccountBindingProtection::NoMediaYet | HlsAccountBindingProtection::Expired
    ) {
        hls_initial_manifest_decision_wait_timeout(app_state)
    } else {
        Duration::ZERO
    }
}
