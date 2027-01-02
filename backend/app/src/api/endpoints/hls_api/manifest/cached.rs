use super::{
    hls_access_manifest_uses_startup_view, hls_initial_strip_publication_diagnostic, hls_response,
    hls_temporary_resource_unavailable_response, log_hls_initial_strip_publication,
    mark_successful_canonical_manifest_activity, materialize_shared_hls_access_manifest,
    normalize_hls_proxy_public_path_prefix, stripped_tail_segments, touch_pending_manifest_follow_up_window,
    HlsCachedTransientManifestRead, HlsInitialStripPublicationDiagnostic, HlsInitialStripPublicationStatus,
    HlsMaterializedSharedManifest, HLS_MANIFEST_WAIT_POLL_INTERVAL, HLS_TEMPORARY_RESOURCE_RETRY_AFTER_MS,
};
use crate::{
    api::model::{get_custom_stream_response_error_status, AppState},
    model::ConfigInput,
    processing::parser::hls::origin_manifest::HlsManifestWindowPolicy,
    repository::{persist_input_live_bitrate_bps, LiveBitratePersistenceOutcome},
};
use axum::response::IntoResponse;
use log::{debug, error, trace, warn};
use shared::utils::sanitize_sensitive_info;
use std::{sync::Arc, time::Duration};
use tuliprox_hls::api::{
    derive_hls_lease_manifest_snapshot, hls_committed_manifest_body_for_request,
    hls_should_wait_for_initial_manifest_commit, hls_startup_admission_allows_snapshot, safe_hls_access_lease_id,
    safe_proxy_session_id, HlsAccessLeaseId, HlsAccessLeaseState, HlsBandwidthPersistenceOutcome,
    HlsCachedManifestOptions, HlsCommittedManifestBody, HlsLeaseManifestSnapshot, HlsLeaseManifestSnapshotInput,
    HlsLeaseManifestUriMaterialization, HlsManifestLimitViolation, HlsPublishedTransientResourceIds, HlsSessionHandle,
    ProxySessionId,
};

type HlsPreparedManifest =
    (HlsMaterializedSharedManifest, HlsLeaseManifestSnapshot, HlsPublishedTransientResourceIds, u64);

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::api::endpoints::hls_api) enum HlsManifestPublicationStage {
    Guard,
    EntryWait,
    #[default]
    Commit,
}

#[cfg(test)]
#[derive(Default)]
pub(in crate::api::endpoints::hls_api) struct HlsManifestPublicationBarrier {
    pub stage: HlsManifestPublicationStage,
    pub prepared: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}

#[cfg(test)]
tokio::task_local! {
    pub(in crate::api::endpoints::hls_api) static HLS_MANIFEST_PUBLICATION_BARRIER:
        std::cell::RefCell<Option<Arc<HlsManifestPublicationBarrier>>>;
}

#[cfg(test)]
async fn hls_manifest_publication_checkpoint(stage: HlsManifestPublicationStage) {
    if let Ok(Some(barrier)) = HLS_MANIFEST_PUBLICATION_BARRIER.try_with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|barrier| barrier.stage == stage) {
            slot.take()
        } else {
            None
        }
    }) {
        barrier.prepared.notify_one();
        barrier.resume.notified().await;
    }
}

pub(in crate::api::endpoints::hls_api) async fn hls_exhausted_startup_response(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
    lease: &tuliprox_hls::api::HlsAccessLease,
) -> Option<axum::response::Response> {
    if lease
        .manifest_start_attempt
        .as_ref()
        .is_some_and(|attempt| attempt.failed() && attempt.provider_failure().is_some())
    {
        return None;
    }
    let reason = tuliprox_hls::api::HlsRuntimeCustomTailReason::ChannelUnavailable;
    // Idle re-entry may have published media from its previous playback. The
    // standalone response must leave those snapshots and revision bindings intact.
    let idle_reentry = lease.state == HlsAccessLeaseState::Idle
        && lease.playback_mode == tuliprox_hls::api::HlsLeasePlaybackMode::Live
        && lease.runtime_policy_revocation.is_none();
    // Retained entries can have been evicted before this new start has even
    // refreshed the origin. Only its settled failure makes exhaustion terminal.
    if idle_reentry && !lease.manifest_start_attempt.as_ref().is_some_and(|attempt| attempt.failed()) {
        return None;
    }
    if !(lease.permits_unpublished_standalone_tail(reason) || idle_reentry) {
        return None;
    }
    let exhausted = {
        let state = session.read().await;
        // A fresh manifest or media preparation may still replace an exhausted
        // retained window. End the start only after that work has settled.
        !state.initial_manifest_commit_work_pending()
            && state.activity.active_origin_work_count.load(std::sync::atomic::Ordering::Acquire) == 0
            && state.start_segments_exhausted()
    };
    if !exhausted {
        return None;
    }
    // An exhausted start is a failed start: without a usable custom video it answers the
    // configured error status like every other failed start.
    let fallback_status = get_custom_stream_response_error_status(&app_state.app_config);
    Some(
        super::hls_custom_video_manifest_response_for_lease(app_state, lease, reason.video_type(), fallback_status)
            .await,
    )
}

enum HlsLiveWindowPreparation {
    Prepared(HlsPreparedManifest),
    RetainedOriginGeneration { lease: Box<tuliprox_hls::api::HlsAccessLease> },
    NoRenderableWindow { lease: Box<tuliprox_hls::api::HlsAccessLease>, plan: tuliprox_hls::api::HlsLiveWindowPlan },
    Unavailable(&'static str),
}

/// Retained bytes are never reconstructed from the successor's metadata. The
/// publication transaction revalidates this selection, including all bindings.
fn retained_live_window_response(
    lease: &tuliprox_hls::api::HlsAccessLease,
    options: HlsCachedManifestOptions,
    now_ms: u64,
) -> Result<HlsPreparedManifest, &'static str> {
    if lease.state != HlsAccessLeaseState::Activated
        || lease.playback_mode != tuliprox_hls::api::HlsLeasePlaybackMode::Live
    {
        return Err("lease_not_active_live");
    }
    if options.requires_newer_manifest() {
        return Err("fresh_commit_required");
    }
    let previous = lease.last_manifest_snapshot.as_ref().ok_or("no_previous_snapshot")?;
    published_live_window_response(previous, now_ms)
}

fn published_live_window_response(
    previous: &HlsLeaseManifestSnapshot,
    now_ms: u64,
) -> Result<HlsPreparedManifest, &'static str> {
    if now_ms > previous.delivered_at_ms.saturating_add(previous.playlist_duration_ms) {
        return Err("previous_window_expired");
    }
    let published = previous
        .startup_revisions
        .as_ref()
        .and_then(|publication| publication.window_plan.as_ref())
        .ok_or("previous_window_unavailable")?;
    Ok((
        HlsMaterializedSharedManifest {
            body: published.body.to_string(),
            mode: "normal",
            initial_strip_outcome: None,
            initial_strip_exception: None,
        },
        previous.clone(),
        HlsPublishedTransientResourceIds::default(),
        now_ms,
    ))
}

#[allow(clippy::too_many_arguments)]
#[allow(
    clippy::too_many_lines,
    reason = "Keep the typed retained selection before the ordinary origin and render checks."
)]
async fn prepare_live_window_response(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
    view: &HlsCachedManifestViewContext<'_>,
    fingerprint: Option<&crate::model::Fingerprint>,
    options: HlsCachedManifestOptions,
    started_at_ms: u64,
    lease: tuliprox_hls::api::HlsAccessLease,
) -> HlsLiveWindowPreparation {
    use tuliprox_hls::api::{HlsManifestRenderer, RenderError};

    let now_ms = app_state.hls.proxy.now_ms();
    if let Some(lease) = app_state
        .hls
        .proxy
        .retained_live_window_after_origin_change(session, view.access_lease_id, options, started_at_ms, now_ms)
        .await
    {
        return HlsLiveWindowPreparation::RetainedOriginGeneration { lease: Box::new(lease) };
    }
    let (prepared, queued) = {
        let mut state = session.write().await;
        state.live_window_strip.clone_from(view.strip);
        if !tuliprox_hls::api::hls_live_window_origin_allowed_for_request(&state, options, started_at_ms, now_ms) {
            return HlsLiveWindowPreparation::Unavailable("origin_freshness_or_identity");
        }
        // Keep ordinary forward session commits current when their own window
        // is ready. A lease's independent entry never depends on this attempt.
        let _ = state.render_and_store_manifest(now_ms);
        let Some(desired) = state.plan_live_window(tuliprox_hls::api::HlsLiveWindowView::for_lease(&lease)) else {
            return HlsLiveWindowPreparation::Unavailable("no_window_plan");
        };
        if let Some(previous) = lease
            .last_manifest_snapshot
            .as_ref()
            .filter(|previous| desired.visible.first().is_some_and(|first| *first < previous.first_proxy_seq))
        {
            if lease.uses_entry_view() {
                return HlsLiveWindowPreparation::Unavailable("regressive_entry_window");
            }
            return match published_live_window_response(previous, now_ms) {
                Ok(prepared) => HlsLiveWindowPreparation::Prepared(prepared),
                Err(reason) => HlsLiveWindowPreparation::Unavailable(reason),
            };
        }
        let Some(plan) = state.plan_live_window_for_lease(&lease) else {
            return HlsLiveWindowPreparation::Unavailable("no_lease_window_plan");
        };
        let backpressure = app_state.hls.proxy.segment_worker_pool().classify_backpressure_for_session(&state);
        let report = state.queue_manifest_fetch_candidates(now_ms, backpressure.allows_prefetch());
        let queued = report.render_window_queued + report.prefetch_queued > 0;
        let prepared = match HlsManifestRenderer::render_live_window(&state, &plan, now_ms) {
            Err(RenderError::NoRenderableWindow) => {
                HlsLiveWindowPreparation::NoRenderableWindow { lease: Box::new(lease), plan }
            }
            Err(_) => HlsLiveWindowPreparation::Unavailable("render_invalid_state"),
            Ok(rendered) => {
                let materialized = HlsMaterializedSharedManifest {
                    initial_strip_exception: plan.is_startup_recovery().then_some("startup-recovery"),
                    body: super::materialize_hls_access_manifest(
                        &rendered.body,
                        view.access_lease_id,
                        view.server_path,
                    ),
                    mode: "normal",
                    initial_strip_outcome: lease.uses_entry_view().then_some(if view.strip.value == 0 {
                        tuliprox_hls::initial_strip::HlsInitialStripOutcome::Skipped {
                            reason: tuliprox_hls::initial_strip::HlsInitialStripSkipReason::StripDisabled,
                            visible_segments: plan.visible.len(),
                        }
                    } else if plan.effective_strip_segments == 0 && !plan.is_startup_recovery() {
                        tuliprox_hls::initial_strip::HlsInitialStripOutcome::Skipped {
                            reason: tuliprox_hls::initial_strip::HlsInitialStripSkipReason::NotEnoughSegments,
                            visible_segments: plan.visible.len(),
                        }
                    } else {
                        tuliprox_hls::initial_strip::HlsInitialStripOutcome::Applied {
                            mode: match view.strip.mode {
                                shared::model::HlsStripMode::Segments => "segments",
                                shared::model::HlsStripMode::Seconds => "seconds",
                            },
                            configured: view.strip.value,
                            effective: plan.effective_strip_segments,
                            visible_segments: plan.visible.len(),
                        }
                    }),
                };
                match observe_hls_lease_manifest_snapshot_derivation(
                    app_state,
                    view.proxy_session_id,
                    view.access_lease_id,
                    derive_hls_lease_manifest_snapshot(
                        &HlsLeaseManifestSnapshotInput::FastStartWindow {
                            session: &state,
                            plan: &plan,
                            rendered: &rendered,
                            materialized_body: &materialized.body,
                        },
                        now_ms,
                    ),
                ) {
                    Ok(Some(snapshot)) => HlsLiveWindowPreparation::Prepared((
                        materialized,
                        snapshot,
                        HlsPublishedTransientResourceIds::default(),
                        now_ms,
                    )),
                    _ => HlsLiveWindowPreparation::Unavailable("snapshot_derivation_failed"),
                }
            }
        };
        (prepared, queued)
    };
    if queued {
        if let Some(fingerprint) = fingerprint {
            if let Ok(context) =
                super::super::try_build_hls_segment_fetch_context(app_state, session, None, fingerprint, None).await
            {
                let worker = Arc::clone(app_state.hls.proxy.segment_worker_pool());
                let hls_proxy = Arc::clone(&app_state.hls.proxy);
                tokio::spawn(async move {
                    worker.wake_scheduler(context, hls_proxy.now_ms()).await;
                });
            }
        }
    }
    prepared
}

pub(in crate::api::endpoints::hls_api) struct HlsCachedManifestRead {
    pub(in crate::api::endpoints::hls_api) transient_body: Option<HlsCachedTransientManifestRead>,
    pub(in crate::api::endpoints::hls_api) rendered_body: Option<String>,
    pub(in crate::api::endpoints::hls_api) should_wait: bool,
    pub(in crate::api::endpoints::hls_api) wait_for_initial_commit: bool,
}

pub(in crate::api::endpoints::hls_api) async fn read_hls_cached_manifest(
    session: &HlsSessionHandle,
    options: HlsCachedManifestOptions,
    started_at_ms: u64,
    now_ms: u64,
) -> HlsCachedManifestRead {
    let session = session.read().await;
    let should_wait = session.initial_manifest_commit_work_pending();
    let committed_body = hls_committed_manifest_body_for_request(&session, options, started_at_ms, now_ms);
    let (transient_body, rendered_body) = match committed_body {
        Some(HlsCommittedManifestBody::Transient(body)) => (
            session.transient.last_manifest_template().zip(session.transient.last_manifest_commit_identity()).map(
                |(template, source_commit_identity)| HlsCachedTransientManifestRead {
                    body,
                    template,
                    source_commit_identity,
                    window_policy: session.transient.last_manifest_window_policy(),
                    finalized_manifest_generation: session.transient.current_finalized_manifest_generation(),
                    published_resource_ids: session.transient.last_manifest_published_resource_ids(),
                },
            ),
            None,
        ),
        Some(HlsCommittedManifestBody::Normal(body)) => (None, Some(body)),
        None => (None, None),
    };
    let wait_for_initial_commit = hls_should_wait_for_initial_manifest_commit(
        &session,
        transient_body.is_some() || rendered_body.is_some(),
        should_wait,
        options,
        now_ms,
    );
    HlsCachedManifestRead { transient_body, rendered_body, should_wait, wait_for_initial_commit }
}

pub(in crate::api::endpoints::hls_api) struct HlsCachedManifestViewContext<'a> {
    pub(in crate::api::endpoints::hls_api) proxy_session_id: &'a ProxySessionId,
    pub(in crate::api::endpoints::hls_api) access_lease_id: &'a HlsAccessLeaseId,
    pub(in crate::api::endpoints::hls_api) access_lease_state: HlsAccessLeaseState,
    pub(in crate::api::endpoints::hls_api) strip: &'a crate::model::StripConfig,
    pub(in crate::api::endpoints::hls_api) server_path: Option<&'a str>,
    pub(in crate::api::endpoints::hls_api) bandwidth_learning: HlsRuntimeBandwidthLearningContext<'a>,
}

#[derive(Clone, Copy)]
pub(in crate::api::endpoints::hls_api) enum HlsRuntimeBandwidthLearningContext<'a> {
    Disabled,
    Eligible(&'a ConfigInput),
}

impl HlsCachedManifestViewContext<'_> {
    pub(in crate::api::endpoints::hls_api) fn new<'a>(
        proxy_session_id: &'a ProxySessionId,
        access_lease_id: &'a HlsAccessLeaseId,
        access_lease_state: HlsAccessLeaseState,
        strip: &'a crate::model::StripConfig,
        server_path: Option<&'a str>,
        bandwidth_learning: HlsRuntimeBandwidthLearningContext<'a>,
    ) -> HlsCachedManifestViewContext<'a> {
        HlsCachedManifestViewContext {
            proxy_session_id,
            access_lease_id,
            access_lease_state,
            strip,
            server_path,
            bandwidth_learning,
        }
    }

    pub(in crate::api::endpoints::hls_api) fn materialize(
        &self,
        body: &str,
        mode: &'static str,
        window_policy: HlsManifestWindowPolicy,
    ) -> HlsMaterializedSharedManifest {
        materialize_shared_hls_access_manifest(
            body,
            self.access_lease_id,
            self.access_lease_state,
            self.strip,
            window_policy,
            mode,
            self.server_path,
        )
    }

    pub(in crate::api::endpoints::hls_api) async fn finish(
        &self,
        app_state: &Arc<AppState>,
        session: &HlsSessionHandle,
        materialized: HlsMaterializedSharedManifest,
        strip_diagnostic: HlsInitialStripPublicationDiagnostic,
        snapshot: &HlsLeaseManifestSnapshot,
        entry_generation: u64,
    ) -> axum::response::Response {
        touch_pending_manifest_follow_up_window(app_state, session, self.access_lease_id, self.access_lease_state)
            .await;
        drop(spawn_hls_runtime_bandwidth_persistence(app_state, session, self.bandwidth_learning));
        mark_successful_canonical_manifest_activity(app_state, session, app_state.hls.proxy.now_ms()).await;
        log_hls_initial_strip_publication(
            self.proxy_session_id,
            self.access_lease_id,
            strip_diagnostic,
            entry_generation,
            self.strip,
            snapshot,
            materialized.initial_strip_exception,
        );
        hls_response(materialized.body).into_response()
    }
}

pub(in crate::api::endpoints::hls_api) fn spawn_hls_runtime_bandwidth_persistence(
    app_state: &Arc<AppState>,
    session: &HlsSessionHandle,
    context: HlsRuntimeBandwidthLearningContext<'_>,
) -> Option<tokio::task::JoinHandle<()>> {
    let input = match context {
        HlsRuntimeBandwidthLearningContext::Disabled => return None,
        HlsRuntimeBandwidthLearningContext::Eligible(input) => input.clone(),
    };
    let (bitrate_bps, proxy_session_id, stream_ref) = {
        let Ok(mut session_guard) = session.try_write() else {
            return None;
        };
        let bitrate_bps = session_guard.begin_bandwidth_persistence(app_state.hls.proxy.now_ms())?;
        (bitrate_bps, session_guard.proxy_session_id.clone(), session_guard.origin_source.stream_ref.clone())
    };
    let app_config = Arc::clone(&app_state.app_config);
    let hls_proxy = Arc::clone(&app_state.hls.proxy);
    let session = Arc::clone(session);
    let member_health = Arc::clone(&app_state.member_health);

    Some(tokio::spawn(async move {
        let outcome = match persist_input_live_bitrate_bps(&app_config, &input, &stream_ref, bitrate_bps).await {
            Ok(repository_outcome) => {
                let kbps = bitrate_bps / 1000;
                let key = (Arc::clone(&input.name), Arc::from(stream_ref.as_ref()));
                member_health.patch_probe(&key, None, kbps);
                hls_bandwidth_persistence_outcome(repository_outcome, &proxy_session_id)
            }
            Err(err) => {
                error!(
                    "HLS runtime bandwidth persistence failed: proxy_session={} error={}",
                    safe_proxy_session_id(&proxy_session_id),
                    sanitize_sensitive_info(&err.to_string())
                );
                HlsBandwidthPersistenceOutcome::RetryAfter
            }
        };
        let Some(current_session) = hls_proxy.sessions().get_by_proxy_session_id(&proxy_session_id).await else {
            return;
        };
        if !Arc::ptr_eq(&current_session, &session) {
            return;
        }
        current_session.write().await.finish_bandwidth_persistence(bitrate_bps, outcome, hls_proxy.now_ms());
    }))
}

pub(in crate::api::endpoints::hls_api) fn hls_bandwidth_persistence_outcome(
    repository_outcome: LiveBitratePersistenceOutcome,
    proxy_session_id: &ProxySessionId,
) -> HlsBandwidthPersistenceOutcome {
    match repository_outcome {
        LiveBitratePersistenceOutcome::Updated | LiveBitratePersistenceOutcome::AlreadyEqualOrHigher => {
            HlsBandwidthPersistenceOutcome::Persisted
        }
        LiveBitratePersistenceOutcome::MissingDatabase => {
            debug!(
                "HLS runtime bandwidth persistence deferred: proxy_session={} reason=missing_database",
                safe_proxy_session_id(proxy_session_id)
            );
            HlsBandwidthPersistenceOutcome::RetryAfter
        }
        LiveBitratePersistenceOutcome::MissingStreamItem => {
            debug!(
                "HLS runtime bandwidth persistence deferred: proxy_session={} reason=missing_stream_item",
                safe_proxy_session_id(proxy_session_id)
            );
            HlsBandwidthPersistenceOutcome::RetryAfter
        }
        LiveBitratePersistenceOutcome::PermanentlyInapplicable(reason) => {
            debug!(
                "HLS runtime bandwidth persistence skipped: proxy_session={} reason={}",
                safe_proxy_session_id(proxy_session_id),
                reason.log_label()
            );
            HlsBandwidthPersistenceOutcome::PermanentlyInapplicable
        }
    }
}

pub(in crate::api::endpoints::hls_api) fn hls_cached_manifest_temporarily_unavailable() -> axum::response::Response {
    hls_temporary_resource_unavailable_response(HLS_TEMPORARY_RESOURCE_RETRY_AFTER_MS)
}

pub(in crate::api::endpoints::hls_api) fn observe_hls_lease_manifest_snapshot_derivation(
    app_state: &AppState,
    proxy_session_id: &ProxySessionId,
    access_lease_id: &HlsAccessLeaseId,
    derivation: Result<Option<HlsLeaseManifestSnapshot>, HlsManifestLimitViolation>,
) -> Result<Option<HlsLeaseManifestSnapshot>, ()> {
    match derivation {
        Ok(snapshot) => {
            if let Some(snapshot) = snapshot.as_ref() {
                app_state.hls.proxy.metrics().record_lease_snapshot_segments(snapshot.visible_segments.len());
            }
            Ok(snapshot)
        }
        Err(violation) => {
            app_state.hls.proxy.metrics().record_manifest_limit_rejection();
            warn!(
                "HLS lease manifest snapshot rejected: proxy_session={} lease={} reason=manifest-representation-limit kind={} actual={} limit={}",
                safe_proxy_session_id(proxy_session_id),
                safe_hls_access_lease_id(access_lease_id),
                violation.kind.as_log_value(),
                violation.actual,
                violation.limit
            );
            Err(())
        }
    }
}

struct HlsPreparedManifestCandidate {
    materialized: HlsMaterializedSharedManifest,
    snapshot: HlsLeaseManifestSnapshot,
    published_resource_ids: HlsPublishedTransientResourceIds,
    delivered_at_ms: u64,
    retained_plan: Option<tuliprox_hls::api::HlsLiveWindowPlan>,
    retained_origin_generation: bool,
}

struct HlsManifestCommitPayload {
    snapshot: HlsLeaseManifestSnapshot,
    published_resource_ids: HlsPublishedTransientResourceIds,
    retained_plan: Option<tuliprox_hls::api::HlsLiveWindowPlan>,
    retained_origin_generation: bool,
}

struct HlsCommittedPublicationMeta {
    materialized: HlsMaterializedSharedManifest,
    startup_snapshot: HlsLeaseManifestSnapshot,
    retained_plan: Option<tuliprox_hls::api::HlsLiveWindowPlan>,
    retained_origin_generation: bool,
    strip: crate::model::StripConfig,
    strip_state: HlsAccessLeaseState,
    entry_generation: u64,
    fast_start: bool,
}

enum HlsLeaseCheckStep {
    Continue(Box<tuliprox_hls::api::HlsAccessLease>),
    Return(Option<axum::response::Response>),
}

enum HlsCandidateOutcome {
    Prepared(Box<HlsPreparedManifestCandidate>),
    None,
    Retry,
    Return(Option<axum::response::Response>),
}

enum HlsAdmittedManifestStep {
    Ready { payload: Box<HlsManifestCommitPayload>, meta: Box<HlsCommittedPublicationMeta> },
    Retry,
    Return(Option<axum::response::Response>),
}

enum HlsCommitPublicationStep {
    Retry,
    Return(Option<axum::response::Response>),
}

struct HlsCachedManifestLoopContext<'a> {
    app_state: &'a Arc<AppState>,
    fingerprint: Option<&'a crate::model::Fingerprint>,
    session: &'a HlsSessionHandle,
    proxy_session_id: &'a ProxySessionId,
    access_lease_id: &'a HlsAccessLeaseId,
    server_path: Option<&'a str>,
    bandwidth_learning: HlsRuntimeBandwidthLearningContext<'a>,
    started_at: tokio::time::Instant,
    started_at_ms: u64,
}

impl<'a> HlsCachedManifestLoopContext<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        app_state: &'a Arc<AppState>,
        fingerprint: Option<&'a crate::model::Fingerprint>,
        session: &'a HlsSessionHandle,
        proxy_session_id: &'a ProxySessionId,
        access_lease_id: &'a HlsAccessLeaseId,
        server_path: Option<&'a str>,
        bandwidth_learning: HlsRuntimeBandwidthLearningContext<'a>,
        started_at: tokio::time::Instant,
        started_at_ms: u64,
    ) -> Self {
        Self {
            app_state,
            fingerprint,
            session,
            proxy_session_id,
            access_lease_id,
            server_path,
            bandwidth_learning,
            started_at,
            started_at_ms,
        }
    }
}

struct HlsCachedManifestLoopState {
    options: HlsCachedManifestOptions,
    last_wait_reason: Option<(&'static str, bool, bool)>,
    publication_retries: u8,
}

#[allow(clippy::too_many_arguments)]
pub(in crate::api::endpoints::hls_api) async fn try_hls_cached_manifest_response(
    app_state: &Arc<AppState>,
    fingerprint: Option<&crate::model::Fingerprint>,
    session: &HlsSessionHandle,
    access_lease_id: &HlsAccessLeaseId,
    _access_lease_state: HlsAccessLeaseState,
    _strip: &crate::model::StripConfig,
    server_path: Option<&str>,
    options: HlsCachedManifestOptions,
    bandwidth_learning: HlsRuntimeBandwidthLearningContext<'_>,
) -> Option<axum::response::Response> {
    let started_at = tokio::time::Instant::now();
    let started_at_ms = app_state.hls.proxy.now_ms();
    let proxy_session_id = session.read().await.proxy_session_id.clone();
    let proxy = &app_state.hls.proxy;
    let Some(initial_guard) =
        proxy.prepare_access_lease_manifest_publication(access_lease_id, &proxy_session_id, started_at_ms).await
    else {
        return resolve_unavailable_initial_guard(app_state, &proxy_session_id, access_lease_id).await;
    };
    let ctx = HlsCachedManifestLoopContext::new(
        app_state,
        fingerprint,
        session,
        &proxy_session_id,
        access_lease_id,
        server_path,
        bandwidth_learning,
        started_at,
        started_at_ms,
    );
    let mut state = HlsCachedManifestLoopState { options, last_wait_reason: None, publication_retries: 0 };
    loop {
        let lease = match validate_cached_manifest_lease(&ctx, initial_guard.lease_issued_at_ms()).await {
            HlsLeaseCheckStep::Continue(lease) => lease,
            HlsLeaseCheckStep::Return(response) => return response,
        };
        #[cfg(test)]
        hls_manifest_publication_checkpoint(HlsManifestPublicationStage::Guard).await;
        let Some(guard) =
            proxy.prepare_access_lease_manifest_publication(access_lease_id, &proxy_session_id, proxy.now_ms()).await
        else {
            if retry_hls_manifest_publication(&mut state.publication_retries, started_at, state.options.wait_timeout)
                .await
            {
                continue;
            }
            return Some(hls_cached_manifest_temporarily_unavailable());
        };
        let (guard_gen, guard_strip) = (guard.entry_generation(), guard.entry_strip_policy());
        if !guard.same_lease_authorization(initial_guard) || !guard.is_for_session(session) {
            return Some(hls_cached_manifest_temporarily_unavailable());
        }
        let state_ok = guard.lease_state() == lease.state
            && Some(guard_gen) == lease.entry_generation()
            && guard_strip.is_some() == lease.uses_entry_view();
        if let Some(retry) =
            validate_guard_state_and_entry_wait(&ctx, state_ok, guard_gen, guard_strip.is_some(), &mut state).await
        {
            if retry {
                continue;
            }
            return Some(hls_cached_manifest_temporarily_unavailable());
        }
        let (payload, mut meta) = match prepare_and_admit_cached_manifest(&ctx, &lease, guard_strip, &mut state).await {
            HlsAdmittedManifestStep::Ready { payload, meta } => (payload, meta),
            HlsAdmittedManifestStep::Retry => continue,
            HlsAdmittedManifestStep::Return(response) => return response,
        };
        meta.entry_generation = guard_gen;
        #[cfg(test)]
        hls_manifest_publication_checkpoint(HlsManifestPublicationStage::Commit).await;
        let admission_at_ms = proxy.now_ms();
        let outcome = if payload.retained_plan.is_some() || payload.retained_origin_generation {
            proxy
                .republish_access_lease_live_window(
                    session,
                    access_lease_id,
                    &proxy_session_id,
                    guard,
                    payload.snapshot,
                    state.options,
                    started_at_ms,
                    admission_at_ms,
                )
                .await
        } else {
            proxy
                .commit_access_lease_manifest_publication_with_resources(
                    access_lease_id,
                    &proxy_session_id,
                    guard,
                    payload.snapshot,
                    payload.published_resource_ids,
                    admission_at_ms,
                )
                .await
        };
        if let HlsCommitPublicationStep::Return(response) =
            finish_committed_hls_manifest_publication(&ctx, &lease, *meta, admission_at_ms, outcome, &mut state).await
        {
            return response;
        }
    }
}

async fn validate_guard_state_and_entry_wait(
    ctx: &HlsCachedManifestLoopContext<'_>,
    state_ok: bool,
    entry_generation: u64,
    has_strip_policy: bool,
    state: &mut HlsCachedManifestLoopState,
) -> Option<bool> {
    if !state_ok {
        return Some(
            retry_hls_manifest_publication(&mut state.publication_retries, ctx.started_at, state.options.wait_timeout)
                .await,
        );
    }
    if has_strip_policy && !state.options.wait_timeout.is_zero() {
        return resolve_entry_wait_timeout(
            ctx,
            entry_generation,
            &mut state.options.wait_timeout,
            &mut state.publication_retries,
        )
        .await;
    }
    None
}

async fn prepare_and_admit_cached_manifest(
    ctx: &HlsCachedManifestLoopContext<'_>,
    lease: &tuliprox_hls::api::HlsAccessLease,
    entry_strip_policy: Option<crate::model::StripConfig>,
    state: &mut HlsCachedManifestLoopState,
) -> HlsAdmittedManifestStep {
    let options = state.options;
    let last_wait_reason = &mut state.last_wait_reason;
    let strip = entry_strip_policy.unwrap_or_else(|| ctx.app_state.hls.proxy.strip());
    let strip_state = if lease.uses_entry_view() && lease.state == HlsAccessLeaseState::Activated {
        HlsAccessLeaseState::Pending
    } else {
        lease.state
    };
    let view = HlsCachedManifestViewContext::new(
        ctx.proxy_session_id,
        ctx.access_lease_id,
        strip_state,
        &strip,
        ctx.server_path,
        ctx.bandwidth_learning,
    );
    let (entry_allowed, refresh_in_flight) = {
        let state = ctx.session.read().await;
        (state.live_entry_allowed_for_lease(lease), state.origin_refresh.in_flight)
    };
    if !entry_allowed {
        if refresh_in_flight && wait_for_hls_startup_evidence(ctx.started_at, options.wait_timeout).await {
            return HlsAdmittedManifestStep::Retry;
        }
        return HlsAdmittedManifestStep::Return(None);
    }
    let cached =
        read_hls_cached_manifest(ctx.session, options, ctx.started_at_ms, ctx.app_state.hls.proxy.now_ms()).await;
    let should_wait = cached.should_wait;
    let fast_start = ctx.session.read().await.uses_fast_start_live_window();
    if fast_start || !cached.wait_for_initial_commit {
        let candidate =
            match prepare_cached_manifest_candidate(ctx, &view, lease, cached, fast_start, options, last_wait_reason)
                .await
            {
                HlsCandidateOutcome::Prepared(candidate) => Some(candidate),
                HlsCandidateOutcome::None => None,
                HlsCandidateOutcome::Retry => return HlsAdmittedManifestStep::Retry,
                HlsCandidateOutcome::Return(response) => return HlsAdmittedManifestStep::Return(response),
            };
        if let Some(candidate) = candidate {
            if !check_hls_startup_admission(
                ctx,
                lease,
                &candidate.snapshot,
                candidate.delivered_at_ms,
                options.wait_timeout,
                last_wait_reason,
            )
            .await
            {
                if wait_for_hls_startup_evidence(ctx.started_at, options.wait_timeout).await {
                    return HlsAdmittedManifestStep::Retry;
                }
                return HlsAdmittedManifestStep::Return(Some(hls_cached_manifest_temporarily_unavailable()));
            }
            let startup_snapshot = candidate.snapshot.clone();
            let payload = Box::new(HlsManifestCommitPayload {
                snapshot: candidate.snapshot,
                published_resource_ids: candidate.published_resource_ids,
                retained_plan: candidate.retained_plan.clone(),
                retained_origin_generation: candidate.retained_origin_generation,
            });
            let meta = Box::new(HlsCommittedPublicationMeta {
                materialized: candidate.materialized,
                startup_snapshot,
                retained_plan: candidate.retained_plan,
                retained_origin_generation: candidate.retained_origin_generation,
                strip,
                strip_state,
                entry_generation: 0,
                fast_start,
            });
            return HlsAdmittedManifestStep::Ready { payload, meta };
        }
    }
    if wait_for_fresh_hls_manifest_render(ctx, options.wait_timeout, should_wait, last_wait_reason).await {
        HlsAdmittedManifestStep::Retry
    } else {
        HlsAdmittedManifestStep::Return(None)
    }
}

async fn wait_for_fresh_hls_manifest_render(
    ctx: &HlsCachedManifestLoopContext<'_>,
    wait_timeout: Duration,
    should_wait: bool,
    last_wait_reason: &mut Option<(&'static str, bool, bool)>,
) -> bool {
    if wait_timeout.is_zero() || !should_wait || ctx.started_at.elapsed() >= wait_timeout {
        return false;
    }
    // Only the fallback wait uses this reason. Fast start logs its own blocker.
    log_hls_manifest_wait_transition(
        last_wait_reason,
        "fresh_render_required",
        ctx.session,
        ctx.access_lease_id,
        ctx.started_at,
        wait_timeout,
    )
    .await;
    let remaining = wait_timeout.saturating_sub(ctx.started_at.elapsed());
    tokio::time::sleep(remaining.min(HLS_MANIFEST_WAIT_POLL_INTERVAL)).await;
    true
}

async fn resolve_unavailable_initial_guard(
    app_state: &Arc<AppState>,
    proxy_session_id: &ProxySessionId,
    access_lease_id: &HlsAccessLeaseId,
) -> Option<axum::response::Response> {
    // A terminal commit or start failure can close live publication before
    // preparation. Resolve the current lease as in the publication loop.
    let lease = app_state
        .hls
        .proxy
        .access_lease_response_snapshot(access_lease_id, proxy_session_id, app_state.hls.proxy.now_ms())
        .await;
    if let Some(response) = lease
        .as_ref()
        .and_then(|lease| super::hls_terminal_playback_response(app_state, lease, proxy_session_id, access_lease_id))
    {
        return Some(response);
    }
    if lease.as_ref().is_some_and(|lease| {
        lease.state == HlsAccessLeaseState::Pending
            && lease.last_manifest_snapshot.is_none()
            && lease.manifest_start_attempt.as_ref().is_some_and(|attempt| attempt.failed())
    }) {
        return None;
    }
    debug!(
        "HLS live window unavailable: proxy_session={} lease={} status=503 reason=publication_guard_unavailable",
        safe_proxy_session_id(proxy_session_id),
        safe_hls_access_lease_id(access_lease_id),
    );
    Some(hls_cached_manifest_temporarily_unavailable())
}

async fn validate_cached_manifest_lease(
    ctx: &HlsCachedManifestLoopContext<'_>,
    initial_lease_issued_at_ms: u64,
) -> HlsLeaseCheckStep {
    let Some(lease) = ctx
        .app_state
        .hls
        .proxy
        .access_lease_response_snapshot(ctx.access_lease_id, ctx.proxy_session_id, ctx.app_state.hls.proxy.now_ms())
        .await
    else {
        return HlsLeaseCheckStep::Return(None);
    };
    if lease.issued_at_ms != initial_lease_issued_at_ms {
        return HlsLeaseCheckStep::Return(Some(hls_cached_manifest_temporarily_unavailable()));
    }
    if let Some(response) =
        super::hls_terminal_playback_response(ctx.app_state, &lease, ctx.proxy_session_id, ctx.access_lease_id)
    {
        return HlsLeaseCheckStep::Return(Some(response));
    }
    if let Some(response) = hls_exhausted_startup_response(ctx.app_state, ctx.session, &lease).await {
        return HlsLeaseCheckStep::Return(Some(response));
    }
    if lease.manifest_start_attempt.as_ref().is_some_and(|attempt| attempt.failed())
        || !matches!(
            lease.state,
            HlsAccessLeaseState::Pending | HlsAccessLeaseState::Activated | HlsAccessLeaseState::Idle
        )
        || !matches!(lease.playback_mode, tuliprox_hls::api::HlsLeasePlaybackMode::Live)
    {
        return HlsLeaseCheckStep::Return(None);
    }
    HlsLeaseCheckStep::Continue(Box::new(lease))
}

async fn resolve_entry_wait_timeout(
    ctx: &HlsCachedManifestLoopContext<'_>,
    entry_generation: u64,
    wait_timeout: &mut Duration,
    publication_retries: &mut u8,
) -> Option<bool> {
    let requested = u64::try_from(wait_timeout.as_millis())
        .unwrap_or(u64::MAX)
        .min(ctx.app_state.hls.proxy.initial_manifest_wait_timeout_secs().saturating_mul(1_000));
    #[cfg(test)]
    hls_manifest_publication_checkpoint(HlsManifestPublicationStage::EntryWait).await;
    let Some(deadline) = ctx
        .app_state
        .hls
        .proxy
        .bound_access_lease_entry_wait(
            ctx.access_lease_id,
            ctx.proxy_session_id,
            entry_generation,
            ctx.started_at_ms.saturating_add(requested),
        )
        .await
    else {
        return Some(retry_hls_manifest_publication(publication_retries, ctx.started_at, *wait_timeout).await);
    };
    *wait_timeout = (*wait_timeout).min(Duration::from_millis(deadline.saturating_sub(ctx.started_at_ms)));
    None
}

async fn check_hls_startup_admission(
    ctx: &HlsCachedManifestLoopContext<'_>,
    lease: &tuliprox_hls::api::HlsAccessLease,
    snapshot: &HlsLeaseManifestSnapshot,
    delivered_at_ms: u64,
    wait_timeout: Duration,
    last_wait_reason: &mut Option<(&'static str, bool, bool)>,
) -> bool {
    if lease.uses_entry_view()
        && !hls_startup_admission_allows_snapshot(
            &ctx.app_state.hls_ctx(),
            ctx.session,
            snapshot,
            &lease.playback_cursor,
            delivered_at_ms,
        )
        .await
    {
        log_hls_manifest_wait_transition(
            last_wait_reason,
            "admission_rejected",
            ctx.session,
            ctx.access_lease_id,
            ctx.started_at,
            wait_timeout,
        )
        .await;
        return false;
    }
    true
}

async fn prepare_cached_manifest_candidate(
    ctx: &HlsCachedManifestLoopContext<'_>,
    view: &HlsCachedManifestViewContext<'_>,
    lease: &tuliprox_hls::api::HlsAccessLease,
    cached: HlsCachedManifestRead,
    fast_start: bool,
    options: HlsCachedManifestOptions,
    last_wait_reason: &mut Option<(&'static str, bool, bool)>,
) -> HlsCandidateOutcome {
    if fast_start {
        prepare_fast_start_manifest_candidate(ctx, view, lease, options, last_wait_reason).await
    } else if let Some(ref transient) = cached.transient_body {
        prepare_transient_manifest_candidate(ctx, view, transient)
    } else if let Some(body) = cached.rendered_body {
        prepare_normal_manifest_candidate(ctx, view, lease, body, options, last_wait_reason).await
    } else {
        HlsCandidateOutcome::None
    }
}

async fn prepare_fast_start_manifest_candidate(
    ctx: &HlsCachedManifestLoopContext<'_>,
    view: &HlsCachedManifestViewContext<'_>,
    lease: &tuliprox_hls::api::HlsAccessLease,
    options: HlsCachedManifestOptions,
    last_wait_reason: &mut Option<(&'static str, bool, bool)>,
) -> HlsCandidateOutcome {
    let mut retained_plan = None;
    let mut retained_origin_generation = false;
    let preparation = prepare_live_window_response(
        ctx.app_state,
        ctx.session,
        view,
        ctx.fingerprint,
        options,
        ctx.started_at_ms,
        lease.clone(),
    )
    .await;
    let selection = match preparation {
        HlsLiveWindowPreparation::Prepared(prepared) => Ok(prepared),
        HlsLiveWindowPreparation::RetainedOriginGeneration { lease } => {
            retained_origin_generation = true;
            retained_live_window_response(&lease, options, ctx.app_state.hls.proxy.now_ms())
        }
        HlsLiveWindowPreparation::NoRenderableWindow { lease, plan } => {
            retained_plan = Some(plan);
            retained_live_window_response(&lease, options, ctx.app_state.hls.proxy.now_ms())
        }
        HlsLiveWindowPreparation::Unavailable(reason) => Err(reason),
    };
    match selection {
        Ok((materialized, snapshot, published_resource_ids, delivered_at_ms)) => {
            HlsCandidateOutcome::Prepared(Box::new(HlsPreparedManifestCandidate {
                materialized,
                snapshot,
                published_resource_ids,
                delivered_at_ms,
                retained_plan,
                retained_origin_generation,
            }))
        }
        Err(reason) => {
            log_hls_manifest_wait_transition(
                last_wait_reason,
                reason,
                ctx.session,
                ctx.access_lease_id,
                ctx.started_at,
                options.wait_timeout,
            )
            .await;
            if wait_for_hls_startup_evidence(ctx.started_at, options.wait_timeout).await {
                return HlsCandidateOutcome::Retry;
            }
            if lease.state == HlsAccessLeaseState::Pending && lease.last_manifest_snapshot.is_none() {
                return HlsCandidateOutcome::Return(None);
            }
            debug!(
                "HLS live window unavailable: proxy_session={} lease={} status=503 reason={reason}",
                safe_proxy_session_id(ctx.proxy_session_id),
                safe_hls_access_lease_id(ctx.access_lease_id),
            );
            HlsCandidateOutcome::Return(Some(hls_cached_manifest_temporarily_unavailable()))
        }
    }
}

fn prepare_transient_manifest_candidate(
    ctx: &HlsCachedManifestLoopContext<'_>,
    view: &HlsCachedManifestViewContext<'_>,
    transient: &HlsCachedTransientManifestRead,
) -> HlsCandidateOutcome {
    let materialized = view.materialize(&transient.body, "transient", transient.window_policy);
    let published_resource_ids = if transient.window_policy.preserves_full_manifest() {
        transient.published_resource_ids.clone()
    } else {
        HlsPublishedTransientResourceIds::from_manifest_body(&materialized.body)
    };
    let delivered_at_ms = ctx.app_state.hls.proxy.now_ms();
    let snapshot_input = if transient.window_policy.preserves_full_manifest() {
        HlsLeaseManifestSnapshotInput::TransientPassthroughTemplate {
            template: &transient.template,
            source_commit_identity: transient.source_commit_identity,
            uri_materialization: HlsLeaseManifestUriMaterialization::new(
                ctx.access_lease_id,
                normalize_hls_proxy_public_path_prefix(ctx.server_path).map(Arc::from),
            ),
            finalized_manifest_generation: transient.finalized_manifest_generation,
        }
    } else {
        HlsLeaseManifestSnapshotInput::TransientPassthrough {
            materialized_body: &materialized.body,
            source_commit_identity: transient.source_commit_identity,
            finalized_manifest_generation: transient.finalized_manifest_generation,
        }
    };
    let snapshot = observe_hls_lease_manifest_snapshot_derivation(
        ctx.app_state,
        ctx.proxy_session_id,
        ctx.access_lease_id,
        derive_hls_lease_manifest_snapshot(&snapshot_input, delivered_at_ms),
    );
    let Ok(Some(snapshot)) = snapshot else {
        return HlsCandidateOutcome::Return(Some(hls_cached_manifest_temporarily_unavailable()));
    };
    HlsCandidateOutcome::Prepared(Box::new(HlsPreparedManifestCandidate {
        materialized,
        snapshot,
        published_resource_ids,
        delivered_at_ms,
        retained_plan: None,
        retained_origin_generation: false,
    }))
}

async fn prepare_normal_manifest_candidate(
    ctx: &HlsCachedManifestLoopContext<'_>,
    view: &HlsCachedManifestViewContext<'_>,
    lease: &tuliprox_hls::api::HlsAccessLease,
    body: String,
    options: HlsCachedManifestOptions,
    last_wait_reason: &mut Option<(&'static str, bool, bool)>,
) -> HlsCandidateOutcome {
    let (preserve, provisioning) = {
        let state = ctx.session.read().await;
        let provisioning = state.last_rendered_manifest.as_ref().is_some_and(|rendered| {
            !rendered.segment_proxy_seqs.is_empty()
                && rendered
                    .segment_proxy_seqs
                    .iter()
                    .all(|seq| state.segments.get(seq).is_some_and(tuliprox_hls::api::is_hls_provisioning_segment))
        });
        (
            provisioning
                || state.key.archive_reference.is_some()
                || body.lines().any(|line| line.starts_with("#EXT-X-PLAYLIST-TYPE:") || line == "#EXT-X-ENDLIST"),
            provisioning,
        )
    };
    let mut materialized = view.materialize(
        &body,
        "normal",
        if preserve { HlsManifestWindowPolicy::PreserveFullManifest } else { HlsManifestWindowPolicy::ApplyLiveWindow },
    );
    materialized.initial_strip_exception = provisioning.then_some("provisioning");
    let published_resource_ids = HlsPublishedTransientResourceIds::from_manifest_body(&materialized.body);
    let delivered_at_ms = ctx.app_state.hls.proxy.now_ms();
    let snapshot = {
        let session = ctx.session.read().await;
        observe_hls_lease_manifest_snapshot_derivation(
            ctx.app_state,
            ctx.proxy_session_id,
            ctx.access_lease_id,
            derive_hls_lease_manifest_snapshot(
                &HlsLeaseManifestSnapshotInput::NormalCacheTimeline {
                    session: &session,
                    committed_body: &body,
                    materialized_body: &materialized.body,
                    stripped_tail_segments: stripped_tail_segments(&materialized),
                },
                delivered_at_ms,
            ),
        )
    };
    let Ok(snapshot) = snapshot else {
        return HlsCandidateOutcome::Return(Some(hls_cached_manifest_temporarily_unavailable()));
    };
    let Some(snapshot) = snapshot else {
        if !lease.uses_entry_view() {
            return HlsCandidateOutcome::Return(None);
        }
        log_hls_manifest_wait_transition(
            last_wait_reason,
            "missing_revision_or_head_readiness",
            ctx.session,
            ctx.access_lease_id,
            ctx.started_at,
            options.wait_timeout,
        )
        .await;
        if wait_for_hls_startup_evidence(ctx.started_at, options.wait_timeout).await {
            return HlsCandidateOutcome::Retry;
        }
        return HlsCandidateOutcome::Return(Some(hls_cached_manifest_temporarily_unavailable()));
    };
    HlsCandidateOutcome::Prepared(Box::new(HlsPreparedManifestCandidate {
        materialized,
        snapshot,
        published_resource_ids,
        delivered_at_ms,
        retained_plan: None,
        retained_origin_generation: false,
    }))
}

async fn finish_committed_hls_manifest_publication(
    ctx: &HlsCachedManifestLoopContext<'_>,
    lease: &tuliprox_hls::api::HlsAccessLease,
    meta: HlsCommittedPublicationMeta,
    admission_at_ms: u64,
    outcome: tuliprox_hls::api::HlsLeaseManifestPublicationOutcome,
    state: &mut HlsCachedManifestLoopState,
) -> HlsCommitPublicationStep {
    let wait_timeout = state.options.wait_timeout;
    let publication_retries = &mut state.publication_retries;
    let HlsCommittedPublicationMeta {
        materialized,
        startup_snapshot,
        retained_plan,
        retained_origin_generation,
        strip,
        strip_state,
        entry_generation,
        fast_start,
    } = meta;
    if !outcome.is_committed() {
        return handle_rejected_hls_manifest_publication(ctx, outcome, wait_timeout, publication_retries).await;
    }
    if let Some(plan) = retained_plan {
        debug!(
            "HLS live window retained: proxy_session={} lease={} reason=no_renderable_window status=200 previous_first={} previous_last={} desired_first={:?} desired_last={:?} remaining_validity_ms={}",
            safe_proxy_session_id(ctx.proxy_session_id),
            safe_hls_access_lease_id(ctx.access_lease_id),
            startup_snapshot.first_proxy_seq,
            startup_snapshot.last_proxy_seq,
            plan.visible.first(),
            plan.visible.last(),
            startup_snapshot
                .delivered_at_ms
                .saturating_add(startup_snapshot.playlist_duration_ms)
                .saturating_sub(ctx.app_state.hls.proxy.now_ms()),
        );
    }
    if retained_origin_generation {
        debug!(
            "HLS live window retained: proxy_session={} lease={} reason=origin_generation status=200",
            safe_proxy_session_id(ctx.proxy_session_id),
            safe_hls_access_lease_id(ctx.access_lease_id),
        );
    }
    if let Some(snapshot_generation) = outcome.snapshot_generation() {
        let published_at_ms = ctx.app_state.hls.proxy.now_ms();
        let first_startup_publication = ctx.app_state.hls.proxy.startup_observability().record_manifest_publication(
            ctx.access_lease_id,
            snapshot_generation,
            admission_at_ms,
            published_at_ms,
            Arc::from(startup_snapshot.visible_proxy_seqs().collect::<Vec<_>>()),
        );
        if first_startup_publication && hls_access_manifest_uses_startup_view(lease.state) {
            ctx.app_state.hls.proxy.spawn_access_lease_repair_prewarm(
                Arc::clone(ctx.session),
                ctx.access_lease_id.clone(),
                startup_snapshot.clone(),
                snapshot_generation,
            );
        }
    }
    let publication_status = if outcome.is_committed() {
        HlsInitialStripPublicationStatus::Committed
    } else {
        HlsInitialStripPublicationStatus::NotCommitted
    };
    let Some(strip_diagnostic) =
        hls_initial_strip_publication_diagnostic(publication_status, lease.state, &materialized)
    else {
        return HlsCommitPublicationStep::Return(Some(hls_cached_manifest_temporarily_unavailable()));
    };
    let Some(committed_generation) = outcome.snapshot_generation() else {
        return HlsCommitPublicationStep::Return(None);
    };
    let mut committed_snapshot = startup_snapshot.clone();
    committed_snapshot.snapshot_generation = committed_generation;
    let view = HlsCachedManifestViewContext::new(
        ctx.proxy_session_id,
        ctx.access_lease_id,
        strip_state,
        &strip,
        ctx.server_path,
        ctx.bandwidth_learning,
    );
    let response = view
        .finish(ctx.app_state, ctx.session, materialized, strip_diagnostic, &committed_snapshot, entry_generation)
        .await;
    if fast_start {
        return revalidate_fast_start_post_finish(
            ctx,
            lease.issued_at_ms,
            committed_generation,
            startup_snapshot,
            response,
        )
        .await;
    }
    HlsCommitPublicationStep::Return(Some(response))
}

async fn handle_rejected_hls_manifest_publication(
    ctx: &HlsCachedManifestLoopContext<'_>,
    outcome: tuliprox_hls::api::HlsLeaseManifestPublicationOutcome,
    wait_timeout: Duration,
    publication_retries: &mut u8,
) -> HlsCommitPublicationStep {
    let current = ctx
        .app_state
        .hls
        .proxy
        .access_lease_response_snapshot(ctx.access_lease_id, ctx.proxy_session_id, ctx.app_state.hls.proxy.now_ms())
        .await;
    if let Some(current) = current.as_ref() {
        if let Some(response) =
            super::hls_terminal_playback_response(ctx.app_state, current, ctx.proxy_session_id, ctx.access_lease_id)
        {
            return HlsCommitPublicationStep::Return(Some(response));
        }
    }
    if matches!(
        outcome,
        tuliprox_hls::api::HlsLeaseManifestPublicationOutcome::Rejected(
            tuliprox_hls::api::HlsLeaseManifestPublicationRejectReason::SnapshotChanged
                | tuliprox_hls::api::HlsLeaseManifestPublicationRejectReason::EntryChanged
                | tuliprox_hls::api::HlsLeaseManifestPublicationRejectReason::StripPolicyChanged
        )
    ) && *publication_retries < 8
    {
        *publication_retries += 1;
        return HlsCommitPublicationStep::Retry;
    }
    if wait_for_hls_startup_evidence(ctx.started_at, wait_timeout).await {
        return HlsCommitPublicationStep::Retry;
    }
    debug!(
        "HLS live window unavailable: proxy_session={} lease={} status=503 reason=publication_rejected outcome={outcome:?}",
        safe_proxy_session_id(ctx.proxy_session_id),
        safe_hls_access_lease_id(ctx.access_lease_id),
    );
    HlsCommitPublicationStep::Return(Some(hls_cached_manifest_temporarily_unavailable()))
}

async fn revalidate_fast_start_post_finish(
    ctx: &HlsCachedManifestLoopContext<'_>,
    expected_lease_issued_at_ms: u64,
    committed_generation: u64,
    startup_snapshot: HlsLeaseManifestSnapshot,
    response: axum::response::Response,
) -> HlsCommitPublicationStep {
    let Some(current_session) = ctx.app_state.hls.proxy.sessions().get_by_proxy_session_id(ctx.proxy_session_id).await
    else {
        return HlsCommitPublicationStep::Return(None);
    };
    if !Arc::ptr_eq(&current_session, ctx.session) {
        return HlsCommitPublicationStep::Return(Some(hls_cached_manifest_temporarily_unavailable()));
    }
    let Some(current) = ctx
        .app_state
        .hls
        .proxy
        .access_lease_response_snapshot(ctx.access_lease_id, ctx.proxy_session_id, ctx.app_state.hls.proxy.now_ms())
        .await
    else {
        return HlsCommitPublicationStep::Return(None);
    };
    if let Some(terminal) =
        super::hls_terminal_playback_response(ctx.app_state, &current, ctx.proxy_session_id, ctx.access_lease_id)
    {
        return HlsCommitPublicationStep::Return(Some(terminal));
    }
    if current.issued_at_ms != expected_lease_issued_at_ms {
        return HlsCommitPublicationStep::Return(Some(hls_cached_manifest_temporarily_unavailable()));
    }
    let Some(current_generation) = current.last_manifest_snapshot.as_ref().map(|snap| snap.snapshot_generation) else {
        return HlsCommitPublicationStep::Return(None);
    };
    if current_generation != committed_generation {
        let mut expected = startup_snapshot;
        expected.snapshot_generation = current_generation;
        if current.last_manifest_snapshot.as_ref() != Some(&expected) {
            // Another view won while activity was recorded.
            return HlsCommitPublicationStep::Retry;
        }
    }
    HlsCommitPublicationStep::Return(Some(response))
}

async fn retry_hls_manifest_publication(
    retries: &mut u8,
    started_at: tokio::time::Instant,
    wait_timeout: Duration,
) -> bool {
    if *retries < 8 {
        *retries += 1;
        return true;
    }
    wait_for_hls_startup_evidence(started_at, wait_timeout).await
}

pub(in crate::api::endpoints::hls_api) async fn wait_for_hls_startup_evidence(
    started_at: tokio::time::Instant,
    wait_timeout: Duration,
) -> bool {
    let elapsed = started_at.elapsed();
    if wait_timeout.is_zero() || elapsed >= wait_timeout {
        return false;
    }
    tokio::time::sleep(wait_timeout.saturating_sub(elapsed).min(Duration::from_millis(25))).await;
    true
}

/// Per-request state prevents a 25-ms polling loop from repeating diagnostics.
async fn log_hls_manifest_wait_transition(
    previous: &mut Option<(&'static str, bool, bool)>,
    reason: &'static str,
    session: &HlsSessionHandle,
    lease_id: &HlsAccessLeaseId,
    started_at: tokio::time::Instant,
    wait_timeout: Duration,
) {
    if !log::log_enabled!(log::Level::Trace) || started_at.elapsed() >= wait_timeout {
        return;
    }
    let session = session.read().await;
    let degraded = session.origin_control.path_condition.is_degraded();
    let head = session.publishable_origin_head_proxy_seq.and_then(|seq| session.startup.as_ref()?.revisions.get(&seq));
    let head_ready = head.is_some_and(|head| head.revision().is_startup_head_ready(session.startup_mode()));
    let state = (reason, degraded, head_ready);
    if *previous == Some(state) {
        return;
    }
    *previous = Some(state);
    trace!(
        "HLS playlist wait: lease={} proxy_session={} reason={reason} degraded={degraded} head_ready={head_ready} origin_generation={} readiness_generation={} head_revision={:?} head_prefix={}",
        safe_hls_access_lease_id(lease_id), safe_proxy_session_id(&session.proxy_session_id),
        session.activity.origin_work_generation, session.activity.media_readiness_generation,
        head.map(|head| head.revision().id()),
        head.map_or(0, |head| head.revision().prefix_available.load(std::sync::atomic::Ordering::Acquire)),
    );
}
