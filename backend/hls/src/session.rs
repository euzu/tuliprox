use super::{
    build_proxy_session_id, classify_account_binding_protection,
    manifest_acceptance::{
        HlsManifestAcceptanceEpisode, HlsManifestAcceptanceGeneration, HlsManifestAcceptanceState,
        HlsManifestAcceptanceTrigger,
    },
    manifest_origin_binding::HlsManifestOriginBinding,
    master_playlist::{
        estimate_hls_peak_bandwidth_bps, HlsBandwidthPersistenceOutcome, HlsBandwidthPersistenceState,
        HlsBandwidthSample, HLS_BANDWIDTH_PERSISTENCE_RETRY_MS,
    },
    media_reserve::HlsManifestCommitIdentity,
    origin_progress::{HlsBoundedRecoverySamples, HlsOriginPathCondition, HlsOriginProgressPhase},
    recovery_timing::HlsAcceptanceEpisodeTiming,
    resource_identity::HlsPublishedResourceHistory,
    terminal_tail::{HlsTerminalKeyBinding, HlsTerminalTailGeneration},
    HlsAccessLeaseId, HlsAccountBindingProtection, HlsAccountOverlapTiming, HlsEffectiveOriginAcquirePolicy,
    HlsEffectiveOriginAcquirePolicyState, HlsFreshManifestRequiredReason, HlsOriginAccountBinding,
    HlsOriginAccountIoLease, HlsOriginAccountRebindState, HlsOriginSource, HlsSessionKey, MapCacheStatus, MapEntry,
    OriginMapKey, OriginRefreshState, OriginSegmentKey, ProxyMapId, ProxySessionId, RenderPolicy, RenderedManifest,
    SegmentCacheStatus, SegmentEntry, SegmentFetchPriority, SegmentPrefetchQueue, TransientPassthroughState,
};
use axum::http::HeaderMap;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fmt,
    sync::Arc,
};
use tokio::sync::{watch, Notify};

/// Session mode selected for a shared HLS content session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsSessionMode {
    NormalCacheTimeline,
    TransientPassthrough { reason: TransientPassthroughReason },
}

/// Reason why a session cannot use the normal cache timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransientPassthroughReason {
    ExtXKey,
    UnsupportedTag { tag: String },
    ParserUnsupportedFeature { feature: String },
}

pub const HLS_TERMINAL_TAIL_PROTECTION_CAPACITY: usize = 1_024;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HlsTerminalTailProtection {
    pub generation: HlsTerminalTailGeneration,
    pub base_proxy_seqs: Arc<[u64]>,
    pub key_bindings: Arc<[HlsTerminalKeyBinding]>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum HlsTerminalTailProtectionInstall {
    Installed,
    CapacityExceeded,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum HlsTerminalTailProtectionRemoval {
    Removed,
    Missing,
    RemovedStaleGeneration { actual: HlsTerminalTailGeneration },
}

/// Objects whose own failure run is remembered at once; the oldest run is dropped beyond this.
const MAX_TRACKED_FAILING_OBJECTS: usize = 32;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HlsSegmentFailureTracker {
    pub consecutive_temporary_failures: u32,
    pub last_failure_at_ms: Option<u64>,
    pub last_failed_object: Option<HlsSegmentFailureObject>,
    /// Failures per object since the object last succeeded. A success of another object leaves a run
    /// untouched, so concurrent healthy segments cannot hide a failing one from the member-health check.
    object_failures: VecDeque<(HlsSegmentFailureObject, u32)>,
}

impl HlsSegmentFailureTracker {
    pub fn object_failures(&self, object: &HlsSegmentFailureObject) -> u32 {
        self.object_failures.iter().find(|(tracked, _)| tracked == object).map_or(0, |(_, failures)| *failures)
    }

    fn record_object_failure(&mut self, object: &HlsSegmentFailureObject) {
        if let Some((_, failures)) = self.object_failures.iter_mut().find(|(tracked, _)| tracked == object) {
            *failures = failures.saturating_add(1);
            return;
        }
        if self.object_failures.len() >= MAX_TRACKED_FAILING_OBJECTS {
            self.object_failures.pop_front();
        }
        self.object_failures.push_back((object.clone(), 1));
    }

    fn forget_object(&mut self, object: &HlsSegmentFailureObject) {
        self.object_failures.retain(|(tracked, _)| tracked != object);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsSegmentFailureObject {
    Normal { proxy_seq: u64, origin_seq: u64 },
    Transient { resource_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsSegmentFailureTransition {
    StillRetryable { failures: u32, threshold: u32 },
    BecamePermanentlyFailed { failures: u32, threshold: u32 },
}

#[derive(Debug, Clone, Default)]
pub struct HlsSessionActivity {
    pub last_authorized_manifest_at_ms: Option<u64>,
    pub last_authorized_media_at_ms: Option<u64>,
    /// Client media responses, excluding manifests and origin prefetches.
    pub last_delivered_media_at_ms: Option<u64>,
    pub active_access_lease_count: usize,
    pub active_origin_work_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub origin_work_generation: u64,
    pub media_readiness_generation: u64,
}

/// Historical proof that a stored client-visible manifest exposed real origin media.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HlsPublishedLiveOriginBaseline {
    pub evidence_proxy_seq: u64,
    pub origin_epoch: u64,
    pub rendered_at_ms: u64,
}

/// Entry-only barrier. Existing live leases retain their own media reserve.
#[derive(Debug, Clone, Default)]
pub struct HlsLiveEntryRevalidation {
    pub generation: u64,
    pub required: bool,
    pub origin_highwater: Option<u64>,
    pub origin_epoch: u64,
    pub recovered_progress_generation: Option<u64>,
    /// First source commit allowed for entries after the qualified recovery.
    /// Retained snapshots below this floor remain invalid after the barrier is lifted.
    pub qualified_commit_generation: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct HlsSessionOriginControl {
    pub progress_phase: HlsOriginProgressPhase,
    pub path_condition: HlsOriginPathCondition,
    pub acceptance_generation: HlsManifestAcceptanceGeneration,
    pub progress_generation: u64,
    pub last_origin_response_at_ms: Option<u64>,
    pub last_media_progress_at_ms: Option<u64>,
    pub target_duration_snapshot_ms: Option<u64>,
    pub pinned_host: Option<String>,
    pub manifest_origin_binding: Option<HlsManifestOriginBinding>,
    pub origin_epoch: u64,
    host_local_highwaters: HashMap<(u64, String), HlsHostLocalHighwaterEntry>,
    host_local_highwater_observation_order: u64,
    pub acceptance_episode: Option<HlsManifestAcceptanceEpisode>,
    pub recovery_samples: HlsBoundedRecoverySamples,
    pub(crate) qualification: crate::short_manifest::HlsOriginQualification,
    pub(crate) target_duration_qualification: Option<crate::short_manifest::HlsTargetDurationQualification>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HlsHostLocalHighwaterEntry {
    highwater: u64,
    last_observed_at_ms: u64,
    last_observed_order: u64,
}

impl Default for HlsSessionOriginControl {
    fn default() -> Self {
        Self {
            progress_phase: HlsOriginProgressPhase::Cold,
            path_condition: HlsOriginPathCondition::ProgressExpected,
            acceptance_generation: HlsManifestAcceptanceGeneration(0),
            progress_generation: 0,
            last_origin_response_at_ms: None,
            last_media_progress_at_ms: None,
            target_duration_snapshot_ms: None,
            pinned_host: None,
            manifest_origin_binding: None,
            origin_epoch: 0,
            host_local_highwaters: HashMap::new(),
            host_local_highwater_observation_order: 0,
            acceptance_episode: None,
            recovery_samples: HlsBoundedRecoverySamples::default(),
            qualification: crate::short_manifest::HlsOriginQualification::default(),
            target_duration_qualification: None,
        }
    }
}

impl HlsSessionOriginControl {
    const MAX_HOST_LOCAL_HIGHWATERS: usize = 32;

    pub fn record_origin_response(&mut self, now_ms: u64) { self.last_origin_response_at_ms = Some(now_ms); }

    /// Includes publication lateness even when the most recent HTTP request has not failed yet.
    pub(crate) fn path_is_degraded_at(&self, now_ms: u64) -> bool {
        self.path_condition.is_degraded()
            || self.last_media_progress_at_ms.zip(self.target_duration_snapshot_ms).is_some_and(
                |(last_progress_ms, target_duration_ms)| {
                    target_duration_ms > 0
                        && now_ms.saturating_sub(last_progress_ms)
                            >= crate::origin_progress::publication_late_after_ms(target_duration_ms)
                },
            )
    }

    pub fn record_media_progress(&mut self, now_ms: u64, target_duration_ms: u64) {
        self.last_origin_response_at_ms = Some(now_ms);
        self.last_media_progress_at_ms = Some(now_ms);
        self.target_duration_snapshot_ms = Some(target_duration_ms);
        self.path_condition = HlsOriginPathCondition::ProgressExpected;
        self.progress_phase = HlsOriginProgressPhase::Fresh;
        self.progress_generation = self.progress_generation.saturating_add(1);
    }

    pub fn begin_acceptance_episode(
        &mut self,
        now_ms: u64,
        plan: shared::model::HlsManifestRecoveryBurstPlan,
        trigger: HlsManifestAcceptanceTrigger,
        timing: &HlsAcceptanceEpisodeTiming,
    ) -> HlsManifestAcceptanceGeneration {
        let previous_held_alternative = self
            .acceptance_episode
            .as_ref()
            .filter(|episode| episode.state == super::manifest_acceptance::HlsManifestAcceptanceState::Holding)
            .and_then(|episode| episode.held_alternative.clone());
        self.acceptance_generation = HlsManifestAcceptanceGeneration(self.acceptance_generation.0.saturating_add(1));
        let generation = self.acceptance_generation;
        let mut episode = HlsManifestAcceptanceEpisode::new(generation, now_ms, plan, trigger, timing);
        episode.held_alternative = previous_held_alternative;
        self.acceptance_episode = Some(episode);
        self.progress_phase = HlsOriginProgressPhase::Recovering;
        generation
    }

    pub fn record_host_local_highwater(
        &mut self,
        origin_epoch: u64,
        effective_host: String,
        highwater: u64,
        observed_at_ms: u64,
    ) {
        self.host_local_highwater_observation_order = self.host_local_highwater_observation_order.saturating_add(1);
        let observation_order = self.host_local_highwater_observation_order;
        self.host_local_highwaters
            .entry((origin_epoch, effective_host))
            .and_modify(|current| {
                current.highwater = current.highwater.max(highwater);
                current.last_observed_at_ms = current.last_observed_at_ms.max(observed_at_ms);
                current.last_observed_order = observation_order;
            })
            .or_insert(HlsHostLocalHighwaterEntry {
                highwater,
                last_observed_at_ms: observed_at_ms,
                last_observed_order: observation_order,
            });
        while self.host_local_highwaters.len() > Self::MAX_HOST_LOCAL_HIGHWATERS {
            let Some(eviction) = self
                .host_local_highwaters
                .iter()
                .min_by(|(left_key, left_entry), (right_key, right_entry)| {
                    self.highwater_protection_rank(left_key)
                        .cmp(&self.highwater_protection_rank(right_key))
                        .then_with(|| left_entry.last_observed_order.cmp(&right_entry.last_observed_order))
                        .then_with(|| left_entry.last_observed_at_ms.cmp(&right_entry.last_observed_at_ms))
                        .then_with(|| left_key.0.cmp(&right_key.0))
                        .then_with(|| {
                            let left_hash = blake3::hash(left_key.1.as_bytes());
                            let right_hash = blake3::hash(right_key.1.as_bytes());
                            left_hash.as_bytes().cmp(right_hash.as_bytes())
                        })
                })
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.host_local_highwaters.remove(&eviction);
        }
    }

    fn highwater_protection_rank(&self, key: &(u64, String)) -> u8 {
        if key.0 == self.origin_epoch && self.pinned_host.as_deref() == Some(key.1.as_str()) {
            return 2;
        }
        let episode_host_is_relevant = self.acceptance_episode.as_ref().is_some_and(|episode| {
            episode.state != HlsManifestAcceptanceState::Completed
                && (episode.held_alternative.as_ref().is_some_and(|cohort| cohort.identity.effective_host == key.1)
                    || episode.observed_landscape.as_ref().is_some_and(|landscape| {
                        landscape.alternatives.iter().any(|(identity, _)| identity.effective_host == key.1)
                    }))
        });
        u8::from(key.0 == self.origin_epoch && episode_host_is_relevant)
    }
}

/// Wait bound for the first window of a member handoff. Set only by the handoff write and
/// cleared when the new member window renders, on a transient commit, or when the binding changes.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HlsHandoffFirstWindow {
    pub binding_generation: u64,
    pub input_name: Arc<str>,
    pub account_name: Arc<str>,
    pub session_owner: String,
    pub handoff_at_ms: u64,
    pub deadline_ms: u64,
    /// First proxy sequence allocated to the new member; lower sequences are retained media.
    pub first_new_proxy_seq: u64,
}

/// Shared runtime state for one stable HLS origin entry.
pub struct HlsSession {
    pub key: HlsSessionKey,
    pub proxy_session_id: ProxySessionId,
    pub origin_source: HlsOriginSource,
    pub origin_account_binding: Option<HlsOriginAccountBinding>,
    pub origin_account_io_lease: Option<Arc<HlsOriginAccountIoLease>>,
    pub(crate) binding_inactivity: crate::availability::binding_protection::HlsBindingInactivity,
    pub(crate) origin_work_cancellation: tokio_util::sync::CancellationToken,
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) origin_retry_barrier: Option<Arc<crate::resource_fetch::HlsResourceRetryBarrier>>,
    pub origin_account_rebind: HlsOriginAccountRebindState,
    pub origin_account_prepare_lock: Arc<tokio::sync::Mutex<()>>,
    pub origin_account_runtime: Option<Arc<dyn crate::origin_account_runtime::HlsOriginAccountRuntime>>,
    pub origin_account_manifest_pending: Option<u64>,
    pub(crate) handoff_first_window: Option<HlsHandoffFirstWindow>,
    pub(crate) member_health: crate::member_health::HlsMemberHealth,
    pub effective_origin_acquire_policy: Option<HlsEffectiveOriginAcquirePolicyState>,
    pub mode: HlsSessionMode,
    pub transient: TransientPassthroughState,
    pub last_client_access_at_ms: u64,
    pub last_effective_manifest_host: Option<String>,
    pub origin_refresh: OriginRefreshState,
    pub live_entry_revalidation: HlsLiveEntryRevalidation,
    pub origin_control: HlsSessionOriginControl,
    pub render_policy: RenderPolicy,
    pub startup: Option<super::HlsSessionStartup>,
    /// None before an origin commit; Some(empty) is an explicitly empty origin window.
    pub(crate) origin_window_proxy_seqs: Option<Vec<u64>>,
    pub(crate) origin_window_durations_ms: Vec<u64>,
    pub(crate) live_window_origin_commit_identity: Option<HlsManifestCommitIdentity>,
    pub(crate) live_window_origin_work_generation: Option<u64>,
    pub live_window_strip: tuliprox_core::model::StripConfig,
    pub(crate) live_window_demands: HashMap<super::HlsAccessLeaseId, super::live_window::HlsLiveWindowDemand>,
    pub(crate) last_warned_short_startup_window: Option<Vec<u64>>,
    pub last_rendered_manifest: Option<RenderedManifest>,
    manifest_commit_generation: u64,
    /// Origin manifests committed into this session.
    origin_manifest_commits: u64,
    /// `origin_manifest_commits` when the current committed manifest was stored.
    committed_manifest_origin_commits: u64,
    last_normal_manifest_commit_identity: Option<HlsManifestCommitIdentity>,
    pub(crate) published_live_origin_baseline: Option<HlsPublishedLiveOriginBaseline>,
    pub(crate) missing_head_limit: Option<u64>,
    pub longest_rendered_playlist_duration_ms: u64,
    pub initial_prefetch_gap_segments: usize,
    pub segment_prefetch_queue: SegmentPrefetchQueue,
    pub active_segment_fetches: usize,
    pub segment_fetch_notifiers: HashMap<u64, Arc<Notify>>,
    pub origin_request_headers: HeaderMap,
    /// Stable playback-session suffix used by all origin requests in this session.
    pub user_agent_stream_index: Option<u64>,
    pub origin_provider_session_headers: HeaderMap,
    pub activity: HlsSessionActivity,
    pub origin_epoch: u64,
    pub origin_epoch_effective_host_id: Option<u64>,
    pub origin_epoch_sequence_base: Option<u64>,
    pub origin_seq_highwater: Option<u64>,
    pub proxy_next_seq: Option<u64>,
    /// End of all appended media, retained even when every old cache entry is collected.
    pub next_media_start_ms: u64,
    pub origin_to_proxy: HashMap<OriginSegmentKey, u64>,
    pub published_resource_history: HlsPublishedResourceHistory,
    pub(crate) origin_content: crate::refresh::origin_probe::HlsOriginContentEvidence,
    pub discontinuity_sequence: u64,
    pub transient_discontinuity_sequence: Option<u64>,
    pub pending_handoff_discontinuity_sequence: Option<u64>,
    pub pending_origin_epoch_handoff: bool,
    pub segments: BTreeMap<u64, SegmentEntry>,
    pub active_map_fetches: usize,
    pub maps: BTreeMap<ProxyMapId, MapEntry>,
    pub origin_map_to_proxy: HashMap<OriginMapKey, ProxyMapId>,
    pub next_proxy_map_id: u64,
    pub publishable_origin_head_proxy_seq: Option<u64>,
    pub publishable_origin_tail_proxy_seq: Option<u64>,
    pub origin_version: Option<u16>,
    pub target_duration: Option<u32>,
    pub bandwidth_persistence: HlsBandwidthPersistenceState,
    pub independent_segments: bool,
    pub fresh_manifest_commit_required: Option<HlsFreshManifestRequiredReason>,
    fresh_manifest_commit_requirement_generation: u64,
    pub segment_failure_tracker: HlsSegmentFailureTracker,
    terminal_tail_protections: HashMap<HlsAccessLeaseId, HlsTerminalTailProtection>,
    terminal_commit_tx: watch::Sender<()>,
    gc_marked_for_removal: bool,
}

impl HlsSession {
    #[cfg(any(test, feature = "test-support"))]
    pub fn pause_next_origin_retry_for_test(&mut self) -> Arc<crate::resource_fetch::HlsResourceRetryBarrier> {
        let barrier = Arc::new(crate::resource_fetch::HlsResourceRetryBarrier::default());
        self.origin_retry_barrier = Some(Arc::clone(&barrier));
        barrier
    }
    pub fn new(key: HlsSessionKey, reverse_proxy_rewrite_secret: &[u8], now_ms: u64) -> Self {
        let origin_source = HlsOriginSource::from_session_key(&key);
        Self::new_with_origin_source(key, origin_source, reverse_proxy_rewrite_secret, now_ms)
    }

    pub fn new_with_origin_source(
        key: HlsSessionKey,
        origin_source: HlsOriginSource,
        reverse_proxy_rewrite_secret: &[u8],
        now_ms: u64,
    ) -> Self {
        let proxy_session_id = build_proxy_session_id(&key, reverse_proxy_rewrite_secret);
        Self {
            key,
            proxy_session_id,
            origin_source,
            origin_account_binding: None,
            origin_account_io_lease: None,
            binding_inactivity: crate::availability::binding_protection::HlsBindingInactivity::default(),
            origin_work_cancellation: tokio_util::sync::CancellationToken::new(),
            #[cfg(any(test, feature = "test-support"))]
            origin_retry_barrier: None,
            origin_account_rebind: HlsOriginAccountRebindState::default(),
            origin_account_prepare_lock: Arc::new(tokio::sync::Mutex::new(())),
            origin_account_runtime: None,
            origin_account_manifest_pending: None,
            handoff_first_window: None,
            member_health: crate::member_health::HlsMemberHealth::default(),
            effective_origin_acquire_policy: None,
            mode: HlsSessionMode::NormalCacheTimeline,
            transient: TransientPassthroughState::default(),
            last_client_access_at_ms: now_ms,
            last_effective_manifest_host: None,
            origin_refresh: OriginRefreshState::default(),
            live_entry_revalidation: HlsLiveEntryRevalidation::default(),
            origin_control: HlsSessionOriginControl::default(),
            origin_window_proxy_seqs: None,
            origin_window_durations_ms: Vec::new(),
            live_window_origin_commit_identity: None,
            live_window_origin_work_generation: None,
            live_window_strip: tuliprox_core::model::StripConfig {
                mode: shared::model::HlsStripMode::Segments,
                value: 0,
            },
            live_window_demands: HashMap::new(),
            last_warned_short_startup_window: None,
            render_policy: RenderPolicy::default(),
            startup: None,
            last_rendered_manifest: None,
            manifest_commit_generation: 0,
            origin_manifest_commits: 0,
            committed_manifest_origin_commits: 0,
            last_normal_manifest_commit_identity: None,
            published_live_origin_baseline: None,
            missing_head_limit: None,
            longest_rendered_playlist_duration_ms: 0,
            initial_prefetch_gap_segments: 0,
            segment_prefetch_queue: SegmentPrefetchQueue::default(),
            active_segment_fetches: 0,
            segment_fetch_notifiers: HashMap::new(),
            origin_request_headers: HeaderMap::new(),
            user_agent_stream_index: None,
            origin_provider_session_headers: HeaderMap::new(),
            activity: HlsSessionActivity::default(),
            origin_epoch: 0,
            origin_epoch_effective_host_id: None,
            origin_epoch_sequence_base: None,
            origin_seq_highwater: None,
            proxy_next_seq: None,
            next_media_start_ms: 0,
            origin_to_proxy: HashMap::new(),
            published_resource_history: HlsPublishedResourceHistory::default(),
            origin_content: crate::refresh::origin_probe::HlsOriginContentEvidence::default(),
            discontinuity_sequence: 0,
            transient_discontinuity_sequence: None,
            pending_handoff_discontinuity_sequence: None,
            pending_origin_epoch_handoff: false,
            active_map_fetches: 0,
            segments: BTreeMap::new(),
            maps: BTreeMap::new(),
            origin_map_to_proxy: HashMap::new(),
            next_proxy_map_id: 0,
            publishable_origin_head_proxy_seq: None,
            publishable_origin_tail_proxy_seq: None,
            origin_version: None,
            target_duration: None,
            bandwidth_persistence: HlsBandwidthPersistenceState::default(),
            independent_segments: false,
            fresh_manifest_commit_required: None,
            fresh_manifest_commit_requirement_generation: 0,
            segment_failure_tracker: HlsSegmentFailureTracker::default(),
            terminal_tail_protections: HashMap::new(),
            terminal_commit_tx: watch::channel(()).0,
            gc_marked_for_removal: false,
        }
    }

    /// Observes successful terminal commits; callers must revalidate their own lease.
    pub fn subscribe_terminal_commits(&self) -> watch::Receiver<()> { self.terminal_commit_tx.subscribe() }

    #[cfg(any(test, feature = "test-support"))]
    pub fn terminal_commit_observer_count_for_test(&self) -> usize { self.terminal_commit_tx.receiver_count() }

    pub(crate) fn notify_terminal_commit(&self) { self.terminal_commit_tx.send_replace(()); }

    pub fn next_manifest_commit_identity(&self, rendered_at_ms: u64) -> Option<HlsManifestCommitIdentity> {
        self.manifest_commit_generation
            .checked_add(1)
            .map(|generation| HlsManifestCommitIdentity::committed(generation, rendered_at_ms))
    }

    pub fn record_manifest_commit_identity(&mut self, identity: HlsManifestCommitIdentity) {
        // Invariant: identities recorded here are allocated exclusively by
        // `next_manifest_commit_identity` and only after a successful manifest commit.
        debug_assert_eq!(identity.commit_generation(), self.manifest_commit_generation.saturating_add(1));
        self.manifest_commit_generation = identity.commit_generation();
        self.committed_manifest_origin_commits = self.origin_manifest_commits;
    }

    pub const fn origin_manifest_commits(&self) -> u64 { self.origin_manifest_commits }

    /// Whether this session has committed at least one origin manifest and its origin
    /// path and refresh cycle are currently healthy at `now_ms`.
    pub fn origin_reusable_at(&self, now_ms: u64) -> bool {
        self.origin_manifest_commits > 0
            && self.origin_refresh.consecutive_failures == 0
            && !self.origin_control.path_is_degraded_at(now_ms)
    }

    pub(crate) fn record_origin_manifest_commit(&mut self) {
        self.origin_manifest_commits = self.origin_manifest_commits.saturating_add(1);
    }

    pub(crate) fn record_live_window_origin_commit(&mut self, now_ms: u64) {
        if self.uses_fast_start_live_window() {
            if let Some(identity) = self.next_manifest_commit_identity(now_ms) {
                self.manifest_commit_generation = identity.commit_generation();
                self.live_window_origin_commit_identity = Some(identity);
                self.live_window_origin_work_generation = Some(self.activity.origin_work_generation);
            }
        }
    }

    /// Whether the committed manifest was stored after an origin commit newer
    /// than `origin_manifest_commits`. Render time alone cannot prove this:
    /// a segment completion may still re-render the previous origin window.
    pub const fn committed_manifest_follows_origin_commit(&self, origin_manifest_commits: u64) -> bool {
        self.committed_manifest_origin_commits > origin_manifest_commits
    }

    #[cfg(test)]
    pub(crate) fn set_manifest_commit_generation_for_test(&mut self, generation: u64) {
        self.manifest_commit_generation = generation;
    }

    pub const fn last_normal_manifest_commit_identity(&self) -> Option<HlsManifestCommitIdentity> {
        self.last_normal_manifest_commit_identity
    }

    pub fn record_normal_manifest_commit_identity(&mut self, identity: HlsManifestCommitIdentity) {
        self.record_manifest_commit_identity(identity);
        self.last_normal_manifest_commit_identity = Some(identity);
    }

    pub fn established_manifest_recovery_binding(&self) -> Option<HlsManifestOriginBinding> {
        if !matches!(self.mode, HlsSessionMode::NormalCacheTimeline)
            || self.origin_control.manifest_origin_binding.is_none()
            || self.origin_control.pinned_host.is_none()
            || self.origin_seq_highwater.is_none()
            || self.last_rendered_manifest.is_none()
            || self.published_live_origin_baseline.is_none()
            || matches!(
                self.origin_control.progress_phase,
                HlsOriginProgressPhase::Cold
                    | HlsOriginProgressPhase::TerminalPartial
                    | HlsOriginProgressPhase::Terminal
            )
        {
            return None;
        }
        self.origin_control.manifest_origin_binding.clone()
    }

    pub fn mark_pending_handoff_discontinuity(&mut self, discontinuity_sequence: u64) {
        self.pending_handoff_discontinuity_sequence = Some(discontinuity_sequence);
    }

    pub fn mark_pending_origin_epoch_handoff_discontinuity(&mut self, discontinuity_sequence: u64) {
        if self.pending_handoff_discontinuity_sequence.is_none() {
            self.pending_handoff_discontinuity_sequence = Some(discontinuity_sequence);
        }
        self.pending_origin_epoch_handoff = true;
    }

    pub fn take_pending_handoff_discontinuity_sequence(&mut self) -> Option<u64> {
        self.pending_handoff_discontinuity_sequence.take()
    }

    pub fn mark_for_gc_removal(&mut self) {
        self.gc_marked_for_removal = true;
        self.binding_inactivity.reset();
        self.handoff_first_window = None;
    }

    pub fn clear_gc_removal_mark(&mut self) { self.gc_marked_for_removal = false; }

    pub fn is_gc_marked_for_removal(&self) -> bool { self.gc_marked_for_removal }

    /// Invalidates account-dependent work while preserving published media and host/content anchors.
    pub fn handoff_origin_account(&mut self, binding: HlsOriginAccountBinding, now_ms: u64) {
        self.handoff_origin_member(self.origin_source.clone(), binding, now_ms);
    }

    /// Invalidates account-dependent work and swaps the bound origin source (member) under the
    /// same generation fence as an account handoff. Timeline, epoch, discontinuity, key namespace
    /// and init-map guarantees are identical to [`HlsSession::handoff_origin_account`]; only the
    /// member identity carried by `origin_source` changes.
    pub fn handoff_origin_member(&mut self, source: HlsOriginSource, binding: HlsOriginAccountBinding, now_ms: u64) {
        self.invalidate_queued_origin_work();
        self.origin_account_io_lease = None;
        self.origin_provider_session_headers.clear();
        self.origin_control.manifest_origin_binding = None;
        self.origin_control.acceptance_episode = None;
        self.origin_control.acceptance_generation.0 = self.origin_control.acceptance_generation.0.saturating_add(1);
        self.origin_control.qualification = crate::short_manifest::HlsOriginQualification::default();
        self.origin_refresh = OriginRefreshState::default();
        self.member_health.reset_for_handoff(now_ms);
        self.origin_account_manifest_pending = Some(binding.generation);
        self.transient.invalidate_origin_resources();
        for segment in self.segments.values_mut() {
            if !matches!(segment.status, SegmentCacheStatus::Ready { .. }) {
                segment.retained_resource_identity = segment.media_resource_identity();
                segment.replace_origin_fetch_ref(None);
                if !matches!(segment.status, SegmentCacheStatus::Fetching { .. }) {
                    segment.status = SegmentCacheStatus::Discovered;
                }
            }
        }
        for map in self.maps.values_mut() {
            if !matches!(map.status, MapCacheStatus::Ready { .. }) {
                map.origin_fetch_ref = None;
                if !matches!(map.status, MapCacheStatus::Fetching { .. }) {
                    map.status = MapCacheStatus::Discovered;
                }
            }
        }
        if self.origin_source != source {
            // Member inputs and stream references differ; drop the old member's user agent so
            // the next manifest request rebuilds origin headers for the new bound member.
            self.origin_request_headers.clear();
            // The failure counts belong to the old member's objects; the new member starts clean.
            self.segment_failure_tracker = HlsSegmentFailureTracker::default();
            // A different member publishes unrelated media by design, so it can neither continue the
            // old member's media sequence nor prove content-anchor equality. Admit its first manifest
            // as a fresh baseline (the provisioning-handoff acceptance mode) and cut over to a new
            // origin epoch with an EXT-X-DISCONTINUITY; key namespace and init maps follow the epoch.
            self.require_fresh_manifest_commit(HlsFreshManifestRequiredReason::ProvisioningHandoff);
            self.mark_pending_origin_epoch_handoff_discontinuity(0);
        }
        self.origin_source = source;
        let binding_generation = binding.generation;
        let first_new_proxy_seq = self.proxy_next_seq.unwrap_or_default();
        let marker_identity = (binding.input_name.clone(), binding.account_name.clone(), binding.session_owner.clone());
        self.replace_origin_account_binding(Some(binding));
        self.handoff_first_window = Some(HlsHandoffFirstWindow {
            binding_generation,
            input_name: marker_identity.0,
            account_name: marker_identity.1,
            session_owner: marker_identity.2,
            handoff_at_ms: now_ms,
            deadline_ms: now_ms.saturating_add(crate::availability::HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS),
            first_new_proxy_seq,
        });
    }

    pub(crate) fn origin_handoff_ready_after(&self, generation: u64) -> bool {
        self.activity.origin_work_generation != generation
            && self.origin_account_manifest_pending.is_none()
            && !self.is_gc_marked_for_removal()
    }

    /// The handoff marker while it still belongs to the active binding. The binding
    /// generation alone is not the identity: an ordinary publish of the same account
    /// raises it, so the marker matches on input, account and session owner.
    pub(crate) fn handoff_first_window_marker(&self) -> Option<HlsHandoffFirstWindow> {
        let marker = self.handoff_first_window.clone()?;
        let binding = self.origin_account_binding.as_ref()?;
        (binding.is_active()
            && binding.input_name == marker.input_name
            && binding.account_name == marker.account_name
            && binding.session_owner == marker.session_owner)
            .then_some(marker)
    }

    pub(crate) fn clear_handoff_first_window(&mut self) { self.handoff_first_window = None; }

    /// Whether media of the new member already renders, so a finished handoff no longer
    /// defers the terminal or blocks a later member switch.
    pub(crate) fn handoff_first_window_recovered(&self) -> bool {
        self.handoff_first_window_marker().is_some_and(|marker| self.handoff_new_window_renderable(&marker))
    }

    /// Whether the first window of the new member is still being filled: the marker is
    /// present for the current binding, the deadline has not passed, no renderable media
    /// of the new member exists yet, and work of the new member is on the way. The pending
    /// manifest marker covers the gaps before the refresh starts and between its retries;
    /// discovered or queued segments of the committed window cover the gap before the
    /// first fetch starts. Work that is gone for good is not on the way.
    pub(crate) fn handoff_first_window_filling(&self, now_ms: u64) -> bool {
        let Some(marker) = self.handoff_first_window_marker() else { return false };
        now_ms < marker.deadline_ms && !self.handoff_new_window_renderable(&marker) && self.handoff_work_on_way(&marker)
    }

    fn handoff_new_window_renderable(&self, marker: &HlsHandoffFirstWindow) -> bool {
        // A publishable optimistic startup head is not ready media: only a READY segment
        // of the new member that reached a rendered window ends the wait.
        self.last_rendered_manifest.as_ref().is_some_and(|rendered| {
            rendered.segment_proxy_seqs.iter().any(|seq| {
                *seq >= marker.first_new_proxy_seq
                    && self
                        .segments
                        .get(seq)
                        .is_some_and(|entry| matches!(entry.status, SegmentCacheStatus::Ready { .. }))
            })
        })
    }

    fn handoff_work_on_way(&self, marker: &HlsHandoffFirstWindow) -> bool {
        if self.origin_refresh.in_flight || self.origin_account_manifest_pending == Some(marker.binding_generation) {
            return true;
        }
        let in_window =
            |proxy_seq: u64| self.origin_window_proxy_seqs.as_ref().is_some_and(|window| window.contains(&proxy_seq));
        let segment_on_way = self.segments.values().any(|entry| {
            if entry.proxy_seq < marker.first_new_proxy_seq {
                return false;
            }
            match entry.status {
                SegmentCacheStatus::Fetching { .. } => true,
                SegmentCacheStatus::Queued { .. }
                | SegmentCacheStatus::Discovered
                | SegmentCacheStatus::FailedRetryable { .. }
                | SegmentCacheStatus::CapacityDeferred { .. } => in_window(entry.proxy_seq),
                _ => false,
            }
        });
        if segment_on_way {
            return true;
        }
        let map_on_way = self.maps.values().any(|map| {
            matches!(map.status, MapCacheStatus::Queued { .. })
                || (matches!(map.status, MapCacheStatus::Fetching { .. }) && map.origin_fetch_ref.is_some())
        });
        if map_on_way {
            return true;
        }
        self.startup.as_ref().is_some_and(|startup| {
            startup.revisions.iter().any(|(proxy_seq, guard)| {
                *proxy_seq >= marker.first_new_proxy_seq
                    && matches!(guard.revision().state(), super::SegmentRevisionState::Pending)
            })
        })
    }

    /// Begins a new logical start only after the caller has admitted its account.
    /// Ordinary binding replacement and manifest polling retain the old anchor.
    pub fn restart_admitted_origin_account(&mut self, binding: HlsOriginAccountBinding, now_ms: u64) {
        if let Some(previous) = self.origin_account_binding.as_mut() {
            previous.startup_protection = None;
        }
        self.handoff_origin_account(binding, now_ms);
    }

    pub fn replace_origin_account_binding(&mut self, mut binding: Option<HlsOriginAccountBinding>) {
        if self.origin_playback_kind() == tuliprox_core::model::PlaybackKind::LiveHls {
            if let (Some(current), Some(next)) = (&self.origin_account_binding, &mut binding) {
                if current.session_owner == next.session_owner && next.startup_protection.is_none() {
                    // Only an explicitly admitted restart consumes this anchor.
                    // In particular, polling cannot revive TTL.
                    next.startup_protection = current.startup_protection;
                }
            }
        }
        let binding_changed = match (&self.origin_account_binding, &binding) {
            (Some(current), Some(next)) => {
                current.input_name != next.input_name
                    || current.account_name != next.account_name
                    || current.session_owner != next.session_owner
                    || current.generation != next.generation
            }
            (None, None) => false,
            _ => true,
        };
        if binding_changed {
            self.origin_provider_session_headers.clear();
            let marker_still_bound = matches!((&self.handoff_first_window, &binding), (Some(marker), Some(next))
                if next.input_name == marker.input_name
                    && next.account_name == marker.account_name
                    && next.session_owner == marker.session_owner);
            if !marker_still_bound {
                self.handoff_first_window = None;
            }
        }
        self.origin_account_binding = binding;
    }

    pub fn record_successful_segment_fetch(&mut self) -> Option<u32> {
        if self.segment_failure_tracker.consecutive_temporary_failures == 0 {
            return None;
        }
        let previous = self.segment_failure_tracker.consecutive_temporary_failures;
        let tracker = &mut self.segment_failure_tracker;
        tracker.consecutive_temporary_failures = 0;
        tracker.last_failure_at_ms = None;
        tracker.last_failed_object = None;
        Some(previous)
    }

    /// The object delivered: its own failure run ends.
    pub fn forget_segment_object_failures(&mut self, object: &HlsSegmentFailureObject) {
        self.segment_failure_tracker.forget_object(object);
    }

    /// True once `object` failed `threshold` times since it last succeeded. Reporting consumes the run,
    /// so the next report needs `threshold` fresh failures.
    pub fn take_exhausted_segment_object(&mut self, object: &HlsSegmentFailureObject, threshold: u32) -> bool {
        let exhausted = self.segment_failure_tracker.object_failures(object) >= threshold;
        if exhausted {
            self.segment_failure_tracker.forget_object(object);
        }
        exhausted
    }

    pub fn record_temporary_segment_fetch_failure(
        &mut self,
        now_ms: u64,
        object: HlsSegmentFailureObject,
        threshold: u32,
    ) -> HlsSegmentFailureTransition {
        let failures = self.segment_failure_tracker.consecutive_temporary_failures.saturating_add(1);
        self.segment_failure_tracker.consecutive_temporary_failures = failures;
        self.segment_failure_tracker.last_failure_at_ms = Some(now_ms);
        self.segment_failure_tracker.record_object_failure(&object);
        self.segment_failure_tracker.last_failed_object = Some(object);

        if failures >= threshold {
            HlsSegmentFailureTransition::BecamePermanentlyFailed { failures, threshold }
        } else {
            HlsSegmentFailureTransition::StillRetryable { failures, threshold }
        }
    }

    pub fn require_fresh_manifest_commit(&mut self, reason: HlsFreshManifestRequiredReason) {
        self.fresh_manifest_commit_requirement_generation =
            self.fresh_manifest_commit_requirement_generation.saturating_add(1);
        self.fresh_manifest_commit_required = Some(reason);
    }

    pub fn live_entry_revalidation_generation(&self) -> Option<u64> {
        self.live_entry_revalidation.required.then_some(self.live_entry_revalidation.generation)
    }

    pub(crate) fn require_live_entry_revalidation(&mut self, failed_progress_generation: u64) {
        let barrier = &mut self.live_entry_revalidation;
        if barrier.required
            || barrier.recovered_progress_generation.is_some_and(|generation| failed_progress_generation < generation)
        {
            return;
        }
        barrier.generation = barrier.generation.saturating_add(1);
        barrier.required = true;
        barrier.origin_highwater = self.origin_seq_highwater;
        barrier.origin_epoch = self.origin_epoch;
        barrier.qualified_commit_generation = None;
    }

    pub fn live_entry_allowed_for_lease(&self, lease: &crate::HlsAccessLease) -> bool {
        let active_live = lease.state == crate::HlsAccessLeaseState::Activated
            && lease.playback_mode == crate::terminal_tail::HlsLeasePlaybackMode::Live
            && lease.last_manifest_snapshot.is_some();
        active_live
            || (!self.live_entry_revalidation.required
                && !lease.manifest_start_attempt.as_ref().is_some_and(|attempt| attempt.failed()))
    }

    pub(crate) fn live_entry_snapshot_allowed_for_lease(
        &self,
        lease: &crate::HlsAccessLease,
        snapshot: Option<&crate::media_reserve::HlsLeaseManifestSnapshot>,
    ) -> bool {
        self.live_entry_allowed_for_lease(lease)
            && ((lease.state == crate::HlsAccessLeaseState::Activated && lease.last_manifest_snapshot.is_some())
                || self.live_entry_revalidation.qualified_commit_generation.is_none_or(|generation| {
                    snapshot.is_some_and(|snapshot| snapshot.source_commit_identity.commit_generation() >= generation)
                }))
    }

    pub fn fresh_manifest_commit_requirement_generation(&self, reason: HlsFreshManifestRequiredReason) -> Option<u64> {
        (self.fresh_manifest_commit_required == Some(reason))
            .then_some(self.fresh_manifest_commit_requirement_generation)
    }

    pub fn clear_fresh_manifest_commit_requirement_if_current(
        &mut self,
        reason: HlsFreshManifestRequiredReason,
        generation: u64,
    ) {
        if self.fresh_manifest_commit_required != Some(reason)
            || self.fresh_manifest_commit_requirement_generation != generation
        {
            return;
        }
        self.fresh_manifest_commit_required = None;
    }

    pub fn account_overlap_timing(&self) -> HlsAccountOverlapTiming {
        HlsAccountOverlapTiming::from_target_duration_secs(self.target_duration.map(u64::from))
    }

    pub fn account_binding_protection(&self, now_ms: u64) -> HlsAccountBindingProtection {
        let activity = self.effective_account_binding_activity(now_ms);
        classify_account_binding_protection(
            activity.map(|(at, _)| at),
            now_ms,
            &activity.map_or_else(|| self.account_overlap_timing(), |(_, timing)| timing),
        )
    }

    /// The initial accepted window is frozen until authorized media supersedes it.
    pub fn account_binding_activity(&self) -> Option<(u64, HlsAccountOverlapTiming)> {
        if let Some(start) = self.origin_account_binding.as_ref().and_then(|binding| binding.startup_protection) {
            if self.activity.last_authorized_media_at_ms.is_none_or(|media| media <= start.anchored_at_ms) {
                return Some((start.anchored_at_ms, start.timing));
            }
        }
        self.activity.last_authorized_media_at_ms.map(|at| (at, self.account_overlap_timing()))
    }

    pub fn account_reservation_remaining_ms(&self, now_ms: u64) -> Option<u64> {
        self.effective_account_binding_activity(now_ms).map(|(at, timing)| {
            at.saturating_add(timing.reservation_ttl_secs().saturating_mul(1_000)).saturating_sub(now_ms)
        })
    }

    pub fn effective_account_binding_activity(&self, now_ms: u64) -> Option<(u64, HlsAccountOverlapTiming)> {
        self.account_binding_activity()
            .map(|(at, timing)| (at.saturating_add(self.binding_inactivity.excluded_ms(self, at, now_ms)), timing))
    }

    pub fn origin_binding_recovery_protected(&self, now_ms: u64) -> bool {
        self.binding_inactivity.is_paused(self, now_ms)
    }

    pub(crate) fn has_usable_start_window(&self, now_ms: u64) -> bool {
        crate::HlsManifestRenderer::render(self, now_ms).is_ok_and(|manifest| {
            self.live_origin_sequences()
                .first()
                .copied()
                .or(self.publishable_origin_head_proxy_seq)
                .is_none_or(|head| manifest.first_proxy_seq >= head)
        })
    }

    /// Whether every candidate in the current startup window has failed.
    pub fn start_segments_exhausted(&self) -> bool {
        let origin = self.live_origin_sequences();
        if !origin.is_empty() {
            // Missing-head recovery may already have advanced the conservative
            // head past the tail. The accepted origin window still proves exhaustion.
            return origin.iter().all(|seq| self.live_startup_segment_failed(*seq));
        }
        self.publishable_origin_head_proxy_seq.zip(self.publishable_origin_tail_proxy_seq).is_some_and(
            |(head, tail)| {
                head <= tail
                    && self.segments.range(head..=tail).next().is_some()
                    && self.segments.range(head..=tail).all(|(seq, _)| self.live_startup_segment_failed(*seq))
            },
        )
    }

    pub(crate) fn record_start_provider_failure(&self, error: &crate::HlsOriginResourceFetchError) {
        if self.origin_playback_kind() == tuliprox_core::model::PlaybackKind::LiveHls {
            if let crate::HlsOriginResourceFetchError::ProviderUnavailable(kind) = error {
                if let Some(attempt) = self.origin_refresh.attempt.as_ref() {
                    attempt.record_provider_failure(*kind);
                }
            }
        }
    }

    pub fn should_refresh_origin_reservation(&self, now_ms: u64) -> bool {
        !matches!(self.account_binding_protection(now_ms), HlsAccountBindingProtection::Expired)
            || self.activity.active_origin_work_count.load(std::sync::atomic::Ordering::Acquire) > 0
    }

    pub fn reconcile_effective_origin_acquire_policy(
        &mut self,
        candidate: Option<HlsEffectiveOriginAcquirePolicy>,
        now_ms: u64,
    ) {
        let Some(candidate) = candidate.map(|policy| policy.with_updated_at(now_ms)) else {
            if self.effective_origin_policy_downgrade_allowed(now_ms) {
                self.effective_origin_acquire_policy = None;
            }
            return;
        };

        let Some(state) = self.effective_origin_acquire_policy else {
            self.effective_origin_acquire_policy = Some(HlsEffectiveOriginAcquirePolicyState::new(candidate, now_ms));
            return;
        };

        if candidate.has_same_rank_as(state.current_policy) {
            self.effective_origin_acquire_policy = Some(HlsEffectiveOriginAcquirePolicyState {
                current_policy: state.current_policy,
                last_supported_at_ms: now_ms,
            });
        } else if candidate.is_better_than(state.current_policy)
            || self.effective_origin_policy_downgrade_allowed(now_ms)
        {
            self.effective_origin_acquire_policy = Some(HlsEffectiveOriginAcquirePolicyState::new(candidate, now_ms));
        }
    }

    fn effective_origin_policy_downgrade_allowed(&self, now_ms: u64) -> bool {
        let Some(state) = self.effective_origin_acquire_policy else {
            return true;
        };
        self.target_duration.is_none_or(|target_duration| {
            let guard_ms = u64::from(target_duration).saturating_mul(1_000);
            now_ms.saturating_sub(state.last_supported_at_ms) >= guard_ms
        })
    }

    pub fn effective_origin_acquire_policy_or_default(&self) -> HlsEffectiveOriginAcquirePolicy {
        self.effective_origin_acquire_policy
            .map_or_else(HlsEffectiveOriginAcquirePolicy::fallback, |state| state.current_policy)
    }

    pub fn mark_authorized_manifest_access(&mut self, now_ms: u64) {
        self.activity.last_authorized_manifest_at_ms = Some(now_ms);
        self.last_client_access_at_ms = now_ms;
    }

    pub fn mark_authorized_media_access(&mut self, now_ms: u64) {
        self.activity.last_authorized_media_at_ms = Some(now_ms);
        self.last_client_access_at_ms = now_ms;
    }

    pub fn idle_expiry_due_at_ms(&self, session_idle_timeout_ms: u64) -> u64 {
        self.last_client_access_at_ms.saturating_add(session_idle_timeout_ms)
    }

    pub fn can_expire_idle_session(&self, now_ms: u64, session_idle_timeout_ms: u64) -> bool {
        if self.idle_expiry_due_at_ms(session_idle_timeout_ms) > now_ms {
            return false;
        }
        self.activity.active_origin_work_count.load(std::sync::atomic::Ordering::Acquire) == 0
            && self.active_segment_fetches == 0
            && self.active_map_fetches == 0
            && !self.origin_refresh.in_flight
            && self.terminal_tail_protections.is_empty()
            && self.segment_prefetch_queue.is_empty()
            && !self.segments.values().any(|segment| {
                segment.access.active_readers() > 0 || matches!(segment.status, SegmentCacheStatus::Fetching { .. })
            })
            && !self.maps.values().any(|map| {
                map.access.active_readers() > 0
                    || matches!(map.status, MapCacheStatus::Queued { .. } | MapCacheStatus::Fetching { .. })
            })
            && !self.transient.has_active_resource_readers()
    }

    pub fn install_terminal_tail_protection(
        &mut self,
        lease_id: HlsAccessLeaseId,
        protection: HlsTerminalTailProtection,
    ) -> HlsTerminalTailProtectionInstall {
        if !self.terminal_tail_protections.contains_key(&lease_id)
            && self.terminal_tail_protections.len() >= HLS_TERMINAL_TAIL_PROTECTION_CAPACITY
        {
            return HlsTerminalTailProtectionInstall::CapacityExceeded;
        }
        self.terminal_tail_protections.insert(lease_id, protection);
        HlsTerminalTailProtectionInstall::Installed
    }

    pub fn can_install_terminal_tail_protection(&self, lease_id: &HlsAccessLeaseId) -> bool {
        self.terminal_tail_protections.contains_key(lease_id)
            || self.terminal_tail_protections.len() < HLS_TERMINAL_TAIL_PROTECTION_CAPACITY
    }

    pub fn remove_terminal_tail_protection(
        &mut self,
        lease_id: &HlsAccessLeaseId,
    ) -> Option<HlsTerminalTailProtection> {
        self.terminal_tail_protections.remove(lease_id)
    }

    /// Removes the protection after the lease has atomically entered `Ended`.
    /// A different generation is stale because ended leases cannot reactivate.
    pub fn remove_terminal_tail_protection_after_lease_end(
        &mut self,
        lease_id: &HlsAccessLeaseId,
        expected_generation: HlsTerminalTailGeneration,
    ) -> HlsTerminalTailProtectionRemoval {
        match self.terminal_tail_protections.remove(lease_id) {
            Some(protection) if protection.generation == expected_generation => {
                HlsTerminalTailProtectionRemoval::Removed
            }
            Some(protection) => {
                HlsTerminalTailProtectionRemoval::RemovedStaleGeneration { actual: protection.generation }
            }
            None => HlsTerminalTailProtectionRemoval::Missing,
        }
    }

    /// Restores the exact pre-CAS protection state after a lease commit loses
    /// its generation race. Removing the speculative entry first makes this
    /// rollback capacity-neutral and therefore infallible.
    pub fn rollback_terminal_tail_protection(
        &mut self,
        lease_id: HlsAccessLeaseId,
        previous: Option<HlsTerminalTailProtection>,
    ) {
        self.terminal_tail_protections.remove(&lease_id);
        if let Some(previous) = previous {
            self.terminal_tail_protections.insert(lease_id, previous);
        }
    }

    pub fn clear_terminal_tail_protections(&mut self) { self.terminal_tail_protections.clear(); }

    #[cfg(any(test, feature = "test-support"))]
    pub fn terminal_tail_protection(&self, lease_id: &HlsAccessLeaseId) -> Option<&HlsTerminalTailProtection> {
        self.terminal_tail_protections.get(lease_id)
    }

    pub fn terminal_tail_protections(&self) -> impl Iterator<Item = (&HlsAccessLeaseId, &HlsTerminalTailProtection)> {
        self.terminal_tail_protections.iter()
    }

    pub fn terminal_key_binding_is_current(
        &self,
        lease_id: &HlsAccessLeaseId,
        generation: HlsTerminalTailGeneration,
        binding: &HlsTerminalKeyBinding,
    ) -> bool {
        self.terminal_tail_protections.get(lease_id).is_some_and(|protection| {
            protection.generation == generation && protection.key_bindings.iter().any(|current| current == binding)
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn terminal_tail_protection_count(&self) -> usize { self.terminal_tail_protections.len() }

    #[cfg(any(test, feature = "test-support"))]
    pub fn has_terminal_tail_protections(&self) -> bool { !self.terminal_tail_protections.is_empty() }

    pub fn initial_manifest_commit_work_pending(&self) -> bool {
        self.origin_refresh.in_flight
            || self.active_segment_fetches > 0
            || self.active_map_fetches > 0
            || self.segments.values().any(|segment| {
                matches!(
                    segment.status,
                    SegmentCacheStatus::Queued {
                        priority: SegmentFetchPriority::Demand | SegmentFetchPriority::RenderWindow,
                        ..
                    } | SegmentCacheStatus::Fetching {
                        priority: SegmentFetchPriority::Demand | SegmentFetchPriority::RenderWindow,
                        ..
                    }
                )
            })
            || self
                .maps
                .values()
                .any(|map| matches!(map.status, MapCacheStatus::Queued { .. } | MapCacheStatus::Fetching { .. }))
    }

    pub fn begin_bandwidth_persistence(&mut self, now_ms: u64) -> Option<u32> {
        if self.mode != HlsSessionMode::NormalCacheTimeline {
            return None;
        }
        match self.bandwidth_persistence {
            HlsBandwidthPersistenceState::InFlight { .. }
            | HlsBandwidthPersistenceState::Persisted { .. }
            | HlsBandwidthPersistenceState::PermanentlyInapplicable { .. } => {
                return None;
            }
            HlsBandwidthPersistenceState::RetryAfter { retry_at_ms } if now_ms < retry_at_ms => return None,
            HlsBandwidthPersistenceState::Idle | HlsBandwidthPersistenceState::RetryAfter { .. } => {}
        }

        let target_duration_ms = u64::from(self.target_duration?).saturating_mul(1_000);
        let samples = self.segments.values().filter_map(HlsBandwidthSample::from_segment).collect::<Vec<_>>();
        let bitrate_bps = estimate_hls_peak_bandwidth_bps(&samples, target_duration_ms)?;
        self.bandwidth_persistence = HlsBandwidthPersistenceState::InFlight { bitrate_bps };
        Some(bitrate_bps)
    }

    pub fn finish_bandwidth_persistence(
        &mut self,
        bitrate_bps: u32,
        outcome: HlsBandwidthPersistenceOutcome,
        now_ms: u64,
    ) {
        if self.bandwidth_persistence != (HlsBandwidthPersistenceState::InFlight { bitrate_bps }) {
            return;
        }
        self.bandwidth_persistence = match outcome {
            HlsBandwidthPersistenceOutcome::Persisted => HlsBandwidthPersistenceState::Persisted { bitrate_bps },
            HlsBandwidthPersistenceOutcome::RetryAfter => HlsBandwidthPersistenceState::RetryAfter {
                retry_at_ms: now_ms.saturating_add(HLS_BANDWIDTH_PERSISTENCE_RETRY_MS),
            },
            HlsBandwidthPersistenceOutcome::PermanentlyInapplicable => {
                HlsBandwidthPersistenceState::PermanentlyInapplicable { bitrate_bps }
            }
        };
    }

    /// Provider lease kind retained across account replacement and subsequent origin I/O.
    pub const fn origin_playback_kind(&self) -> tuliprox_core::model::PlaybackKind {
        if self.key.archive_reference.is_some() {
            tuliprox_core::model::PlaybackKind::Catchup
        } else {
            tuliprox_core::model::PlaybackKind::LiveHls
        }
    }

    pub fn start_origin_work(&mut self) -> u64 {
        self.activity.active_origin_work_count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.activity.origin_work_generation
    }

    pub fn finish_origin_work(&mut self, started_generation: u64) -> bool {
        self.activity.active_origin_work_count.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        started_generation == self.activity.origin_work_generation
    }

    pub fn invalidate_queued_origin_work(&mut self) {
        self.origin_work_cancellation = tokio_util::sync::CancellationToken::new();
        self.binding_inactivity.reset();
        self.activity.origin_work_generation = self.activity.origin_work_generation.saturating_add(1);
        let queued_segment_seqs = self.segment_prefetch_queue.proxy_seqs();
        for proxy_seq in queued_segment_seqs {
            self.segment_prefetch_queue.remove(proxy_seq);
            if let Some(segment) = self.segments.get_mut(&proxy_seq) {
                if matches!(segment.status, SegmentCacheStatus::Queued { .. }) {
                    segment.status = SegmentCacheStatus::Discovered;
                }
            }
        }
        for map in self.maps.values_mut() {
            if matches!(map.status, MapCacheStatus::Queued { .. }) {
                map.status = MapCacheStatus::Discovered;
            }
        }
    }

    /// Invalidates reserve/terminal decisions that observed an older READY set.
    pub fn advance_media_readiness_generation(&mut self) {
        self.activity.media_readiness_generation = self.activity.media_readiness_generation.saturating_add(1);
    }

    pub fn referenced_map_ids(&self) -> Vec<ProxyMapId> {
        let mut map_ids = self.segments.values().filter_map(|segment| segment.map_ref).collect::<Vec<_>>();
        map_ids.sort_unstable();
        map_ids.dedup();
        map_ids
    }
}

impl fmt::Debug for HlsSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("HlsSession");
        #[cfg(any(test, feature = "test-support"))]
        debug.field("origin_retry_barrier", &self.origin_retry_barrier);
        debug
            .field("key", &self.key)
            .field("proxy_session_id", &self.proxy_session_id)
            .field("origin_source", &self.origin_source)
            .field("origin_account_binding", &self.origin_account_binding)
            .field("origin_account_io_lease", &self.origin_account_io_lease)
            .field("binding_inactivity", &self.binding_inactivity)
            .field("origin_work_cancellation", &self.origin_work_cancellation)
            .field("origin_account_rebind", &self.origin_account_rebind)
            .field("origin_account_prepare_lock", &self.origin_account_prepare_lock)
            .field("member_health", &self.member_health)
            .field("origin_account_runtime", &self.origin_account_runtime)
            .field("origin_account_manifest_pending", &self.origin_account_manifest_pending)
            .field("handoff_first_window", &self.handoff_first_window)
            .field("effective_origin_acquire_policy", &self.effective_origin_acquire_policy)
            .field("mode", &self.mode)
            .field("transient", &self.transient)
            .field("last_client_access_at_ms", &self.last_client_access_at_ms)
            .field("last_effective_manifest_host", &self.last_effective_manifest_host)
            .field("origin_refresh", &self.origin_refresh)
            .field("live_entry_revalidation", &self.live_entry_revalidation)
            .field("render_policy", &self.render_policy)
            .field("startup", &self.startup)
            .field("missing_head_limit", &self.missing_head_limit)
            .field("last_rendered_manifest", &self.last_rendered_manifest)
            .field("manifest_commit_generation", &self.manifest_commit_generation)
            .field("origin_manifest_commits", &self.origin_manifest_commits)
            .field("committed_manifest_origin_commits", &self.committed_manifest_origin_commits)
            .field("last_normal_manifest_commit_identity", &self.last_normal_manifest_commit_identity)
            .field("published_live_origin_baseline", &self.published_live_origin_baseline)
            .field("longest_rendered_playlist_duration_ms", &self.longest_rendered_playlist_duration_ms)
            .field("origin_window_proxy_seqs", &self.origin_window_proxy_seqs)
            .field("origin_window_durations_ms", &self.origin_window_durations_ms)
            .field("live_window_origin_commit_identity", &self.live_window_origin_commit_identity)
            .field("live_window_origin_work_generation", &self.live_window_origin_work_generation)
            .field("live_window_strip", &self.live_window_strip)
            .field("live_window_demands", &self.live_window_demands)
            .field("last_warned_short_startup_window", &self.last_warned_short_startup_window)
            .field("initial_prefetch_gap_segments", &self.initial_prefetch_gap_segments)
            .field("segment_prefetch_queue_len", &self.segment_prefetch_queue.len())
            .field("active_segment_fetches", &self.active_segment_fetches)
            .field("segment_fetch_notifiers_len", &self.segment_fetch_notifiers.len())
            .field("origin_request_headers_len", &self.origin_request_headers.len())
            .field("user_agent_stream_index", &self.user_agent_stream_index)
            .field("origin_provider_session_headers_len", &self.origin_provider_session_headers.len())
            .field("activity", &self.activity)
            .field("origin_control", &self.origin_control)
            .field("origin_epoch", &self.origin_epoch)
            .field("origin_content", &self.origin_content)
            .field("origin_epoch_host_bound", &self.origin_epoch_effective_host_id.is_some())
            .field("origin_epoch_sequence_base", &self.origin_epoch_sequence_base)
            .field("origin_seq_highwater", &self.origin_seq_highwater)
            .field("proxy_next_seq", &self.proxy_next_seq)
            .field("next_media_start_ms", &self.next_media_start_ms)
            .field("origin_to_proxy_len", &self.origin_to_proxy.len())
            .field("published_resource_history", &self.published_resource_history.generation())
            .field("discontinuity_sequence", &self.discontinuity_sequence)
            .field("transient_discontinuity_sequence", &self.transient_discontinuity_sequence)
            .field("pending_handoff_discontinuity_sequence", &self.pending_handoff_discontinuity_sequence)
            .field("pending_origin_epoch_handoff", &self.pending_origin_epoch_handoff)
            .field("active_map_fetches", &self.active_map_fetches)
            .field("segments_len", &self.segments.len())
            .field("maps_len", &self.maps.len())
            .field("origin_map_to_proxy_len", &self.origin_map_to_proxy.len())
            .field("next_proxy_map_id", &self.next_proxy_map_id)
            .field("publishable_origin_head_proxy_seq", &self.publishable_origin_head_proxy_seq)
            .field("publishable_origin_tail_proxy_seq", &self.publishable_origin_tail_proxy_seq)
            .field("origin_version", &self.origin_version)
            .field("target_duration", &self.target_duration)
            .field("bandwidth_persistence", &self.bandwidth_persistence)
            .field("independent_segments", &self.independent_segments)
            .field("fresh_manifest_commit_required", &self.fresh_manifest_commit_required)
            .field("fresh_manifest_commit_requirement_generation", &self.fresh_manifest_commit_requirement_generation)
            .field("segment_failure_tracker", &self.segment_failure_tracker)
            .field("terminal_tail_protections_len", &self.terminal_tail_protections.len())
            .field("terminal_commit_tx", &self.terminal_commit_tx)
            .field("gc_marked_for_removal", &self.gc_marked_for_removal)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::master_playlist::{HlsBandwidthPersistenceOutcome, HlsBandwidthPersistenceState},
        HlsSession, HlsSessionMode, HlsTerminalTailProtection, HlsTerminalTailProtectionInstall,
        HlsTerminalTailProtectionRemoval, TransientPassthroughReason, HLS_TERMINAL_TAIL_PROTECTION_CAPACITY,
    };
    use crate::{
        manifest_acceptance::{
            HlsAlternativeOriginCohort, HlsAlternativeOriginCohortIdentity, HlsAlternativeOriginWindow,
            HlsCrossHostAcceptanceEvidence, HlsManifestAcceptanceLandscape, HlsManifestTechnicalSignature,
            HlsManifestTimelineFingerprint, HlsPinnedOriginObservationState,
        },
        manifest_origin_binding::HlsManifestOriginBinding,
        origin_progress::HlsOriginProgressPhase,
        recovery_timing::{
            HlsAcceptanceEpisodeTiming, HlsAcceptanceEpisodeTimingInput, HlsObservedRecoveryLatency,
            HlsOperationTimeoutMs, HlsRecoveryEtaMs, HlsRecoveryTimingPolicy, HlsRecoveryWorkload,
            HlsTerminalMediaPreparationState, HlsTransitionMarginMs,
        },
        timeline::{HLS_PROVISIONING_GAP_ORIGIN_EPOCH, HLS_PROVISIONING_ORIGIN_EPOCH},
        CacheAccessState, HlsAccessLeaseId, HlsAccountBindingProtection, HlsEffectiveOriginAcquirePolicy,
        HlsSegmentFailureObject, HlsSegmentFailureTransition, HlsSessionKey, HlsTerminalTailGeneration,
        OriginSegmentKey, RenderedManifest, RenderedManifestStoreOutcome, SegmentCacheKey, SegmentCacheStatus,
        SegmentEntry,
    };
    use shared::model::HlsManifestRecoveryBurstPlan;
    use std::sync::Arc;
    use tuliprox_session::ConnectionKind;
    use url::Url;

    fn origin_policy(connection_kind: ConnectionKind, priority: i8) -> HlsEffectiveOriginAcquirePolicy {
        HlsEffectiveOriginAcquirePolicy::new(connection_kind, priority, 0)
    }

    fn ready_segment(
        session: &HlsSession,
        proxy_seq: u64,
        origin_epoch: u64,
        duration_ms: u64,
        content_length: u64,
    ) -> SegmentEntry {
        SegmentEntry {
            origin_key: OriginSegmentKey {
                origin_epoch,
                effective_host_id: 1,
                host_local_sequence: proxy_seq,
                host_local_index: u32::try_from(proxy_seq).unwrap_or(u32::MAX),
            },
            proxy_seq,
            media_start_ms: proxy_seq * duration_ms,
            duration_ms,
            proxy_file_ext: "ts".to_string(),
            content_type: "video/mp2t".to_string(),
            cache_key: SegmentCacheKey::new(session.proxy_session_id.clone(), proxy_seq, "ts"),
            discontinuity_before: false,
            program_date_time: None,
            daterange_tags_before: Vec::new(),
            origin_byte_range: None,
            map_ref: None,
            encryption: None,
            retained_resource_identity: None,
            origin_fetch_ref: None,
            status: SegmentCacheStatus::Ready { content_length, ready_at_ms: 1 },
            last_rendered_at_ms: Some(1),
            access: Arc::new(CacheAccessState::new()),
        }
    }

    fn recovery_gate_session() -> HlsSession {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "recovery-binding"), b"secret", 0);
        session.origin_control.manifest_origin_binding = Some(
            HlsManifestOriginBinding::new(
                Url::parse("https://origin.example/live/index.m3u8?token=test").expect("binding URL"),
                Some(1),
            )
            .expect("binding"),
        );
        session.origin_control.pinned_host = Some("origin.example".to_string());
        session.origin_seq_highwater = Some(10);
        session.origin_control.record_media_progress(1, 4_000);
        session
    }

    fn single_segment_manifest(proxy_seq: u64, rendered_at_ms: u64) -> RenderedManifest {
        RenderedManifest {
            body: "#EXTM3U\n".to_string(),
            first_proxy_seq: proxy_seq,
            last_proxy_seq: proxy_seq,
            discontinuity_sequence: 0,
            target_duration_ms: 4_000,
            playlist_duration_ms: 4_000,
            valid_until_ms: 10_000,
            render_gap_segments: 0,
            rendered_at_ms,
            segment_proxy_seqs: vec![proxy_seq],
        }
    }

    fn recovery_eligible_session() -> HlsSession {
        let mut session = recovery_gate_session();
        session.segments.insert(0, ready_segment(&session, 0, 1, 4_000, 100));
        assert_eq!(
            session.store_rendered_manifest(single_segment_manifest(0, 1)),
            RenderedManifestStoreOutcome::Stored
        );
        session
    }

    #[test]
    fn established_manifest_recovery_binding_requires_complete_live_baseline() {
        let eligible = recovery_eligible_session();
        let binding = eligible.established_manifest_recovery_binding().expect("complete live baseline is eligible");
        assert_eq!(binding.provider_url_index(), Some(1));

        let mut missing_binding = recovery_eligible_session();
        missing_binding.origin_control.manifest_origin_binding = None;
        assert!(missing_binding.established_manifest_recovery_binding().is_none());

        let mut missing_pin = recovery_eligible_session();
        missing_pin.origin_control.pinned_host = None;
        assert!(missing_pin.established_manifest_recovery_binding().is_none());

        let mut missing_highwater = recovery_eligible_session();
        missing_highwater.origin_seq_highwater = None;
        assert!(missing_highwater.established_manifest_recovery_binding().is_none());

        let mut unpublished = recovery_eligible_session();
        unpublished.last_rendered_manifest = None;
        assert!(unpublished.established_manifest_recovery_binding().is_none());

        let mut missing_published_live_origin = recovery_eligible_session();
        missing_published_live_origin.published_live_origin_baseline = None;
        assert!(missing_published_live_origin.established_manifest_recovery_binding().is_none());
    }

    #[test]
    fn provisioning_render_plus_origin_commit_is_not_recovery_eligible() {
        let mut session = recovery_gate_session();
        session.segments.insert(0, ready_segment(&session, 0, HLS_PROVISIONING_ORIGIN_EPOCH, 4_000, 100));

        assert_eq!(
            session.store_rendered_manifest(single_segment_manifest(0, 1)),
            RenderedManifestStoreOutcome::Stored
        );
        assert!(session.last_rendered_manifest.is_some());
        assert!(session.origin_control.manifest_origin_binding.is_some());
        assert!(session.origin_control.pinned_host.is_some());
        assert!(session.origin_seq_highwater.is_some());
        assert_eq!(session.origin_control.progress_phase, HlsOriginProgressPhase::Fresh);
        assert!(session.published_live_origin_baseline.is_none());
        assert!(session.established_manifest_recovery_binding().is_none());
    }

    #[test]
    fn new_session_starts_without_published_live_evidence() {
        let session = HlsSession::new(HlsSessionKey::new(1, "new-session"), b"secret", 0);

        assert!(session.published_live_origin_baseline.is_none());
        assert!(session.established_manifest_recovery_binding().is_none());
    }

    #[test]
    fn transient_cold_and_terminal_sessions_are_not_manifest_recovery_eligible() {
        let mut cold = recovery_eligible_session();
        cold.origin_control.progress_phase = HlsOriginProgressPhase::Cold;
        assert!(cold.established_manifest_recovery_binding().is_none());

        let mut transient = recovery_eligible_session();
        transient.mode = HlsSessionMode::TransientPassthrough { reason: TransientPassthroughReason::ExtXKey };
        assert!(transient.established_manifest_recovery_binding().is_none());

        let mut terminal_partial = recovery_eligible_session();
        terminal_partial.origin_control.progress_phase = HlsOriginProgressPhase::TerminalPartial;
        assert!(terminal_partial.established_manifest_recovery_binding().is_none());

        let mut channel_unavailable = recovery_eligible_session();
        channel_unavailable.origin_control.progress_phase = HlsOriginProgressPhase::Terminal;
        assert!(channel_unavailable.established_manifest_recovery_binding().is_none());
    }

    #[test]
    fn hls_bandwidth_persistence_uses_only_three_real_ready_segments() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "runtime-bandwidth"), b"secret", 0);
        session.target_duration = Some(4);
        for (proxy_seq, origin_epoch) in
            [(1, HLS_PROVISIONING_ORIGIN_EPOCH), (2, HLS_PROVISIONING_GAP_ORIGIN_EPOCH), (10, 1), (11, 1)]
        {
            session.segments.insert(proxy_seq, ready_segment(&session, proxy_seq, origin_epoch, 2_000, 250_000));
        }

        assert_eq!(session.begin_bandwidth_persistence(1_000), None);

        let mut third_origin_segment = ready_segment(&session, 12, 1, 2_000, 250_000);
        third_origin_segment.status = SegmentCacheStatus::Discovered;
        session.segments.insert(12, third_origin_segment);
        assert_eq!(session.begin_bandwidth_persistence(1_001), None);

        session.segments.get_mut(&12).expect("third origin segment").status =
            SegmentCacheStatus::Ready { content_length: 250_000, ready_at_ms: 2 };
        assert_eq!(session.begin_bandwidth_persistence(1_002), Some(1_000_000));
        assert_eq!(session.bandwidth_persistence, HlsBandwidthPersistenceState::InFlight { bitrate_bps: 1_000_000 });
    }

    #[test]
    fn hls_bandwidth_persistence_deduplicates_and_retries_only_after_deadline() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "runtime-bandwidth-retry"), b"secret", 0);
        session.target_duration = Some(4);
        for proxy_seq in 1..=3 {
            session.segments.insert(proxy_seq, ready_segment(&session, proxy_seq, 1, 2_000, 250_000));
        }

        let bitrate_bps = session.begin_bandwidth_persistence(1_000).expect("persistence candidate");
        assert_eq!(session.begin_bandwidth_persistence(1_001), None);
        session.finish_bandwidth_persistence(
            bitrate_bps.saturating_add(1),
            HlsBandwidthPersistenceOutcome::Persisted,
            1_002,
        );
        assert_eq!(session.bandwidth_persistence, HlsBandwidthPersistenceState::InFlight { bitrate_bps });

        session.finish_bandwidth_persistence(bitrate_bps, HlsBandwidthPersistenceOutcome::RetryAfter, 2_000);
        assert_eq!(session.bandwidth_persistence, HlsBandwidthPersistenceState::RetryAfter { retry_at_ms: 32_000 });
        assert_eq!(session.begin_bandwidth_persistence(31_999), None);
        assert_eq!(session.begin_bandwidth_persistence(32_000), Some(bitrate_bps));

        session.finish_bandwidth_persistence(bitrate_bps, HlsBandwidthPersistenceOutcome::Persisted, 32_001);
        assert_eq!(session.bandwidth_persistence, HlsBandwidthPersistenceState::Persisted { bitrate_bps });
        assert_eq!(session.begin_bandwidth_persistence(u64::MAX), None);
    }

    #[test]
    fn hls_bandwidth_persistence_permanently_inapplicable_is_terminal_without_being_persisted() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "runtime-bandwidth-inapplicable"), b"secret", 0);
        session.target_duration = Some(4);
        for proxy_seq in 1..=3 {
            session.segments.insert(proxy_seq, ready_segment(&session, proxy_seq, 1, 2_000, 250_000));
        }

        let bitrate_bps = session.begin_bandwidth_persistence(1_000).expect("persistence candidate");
        session.finish_bandwidth_persistence(
            bitrate_bps,
            HlsBandwidthPersistenceOutcome::PermanentlyInapplicable,
            1_001,
        );

        assert_eq!(
            session.bandwidth_persistence,
            HlsBandwidthPersistenceState::PermanentlyInapplicable { bitrate_bps }
        );
        assert_eq!(session.begin_bandwidth_persistence(u64::MAX), None);
    }

    fn episode_timing(started_at_ms: u64, burst_plan: HlsManifestRecoveryBurstPlan) -> HlsAcceptanceEpisodeTiming {
        HlsAcceptanceEpisodeTiming::from_input(&HlsAcceptanceEpisodeTimingInput {
            started_at_ms,
            burst_plan,
            target_duration_ms: 4_000,
            transition_margin: HlsTransitionMarginMs::from_millis(1_000),
            workload: HlsRecoveryWorkload::clear_fetch(),
            observed_latency: HlsObservedRecoveryLatency::default(),
            required_terminal_media_key: None,
            terminal_media_preparation: HlsTerminalMediaPreparationState::Failed { key: None },
            policy: HlsRecoveryTimingPolicy::new(
                HlsOperationTimeoutMs::from_millis(1_000),
                HlsOperationTimeoutMs::from_millis(2_000),
                HlsRecoveryEtaMs::from_millis(300),
                HlsRecoveryEtaMs::from_millis(400),
            ),
        })
    }

    #[test]
    fn hls_recovery_timing_session_begin_stores_exact_episode_snapshot() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        let plan = HlsManifestRecoveryBurstPlan { slots: 6, lanes_per_slot: 2 };
        let frozen_timing = episode_timing(1_000, plan);

        let generation = session.origin_control.begin_acceptance_episode(
            1_000,
            plan,
            super::HlsManifestAcceptanceTrigger::Critical,
            &frozen_timing,
        );
        let later_timing = episode_timing(10_000, plan);

        assert_ne!(later_timing.acceptance_deadline, frozen_timing.acceptance_deadline);
        assert_eq!(
            session
                .origin_control
                .acceptance_episode
                .as_ref()
                .map(super::super::manifest_acceptance::HlsManifestAcceptanceEpisode::timing),
            Some(frozen_timing)
        );
        assert_eq!(
            session.origin_control.acceptance_episode.as_ref().map(|episode| episode.generation),
            Some(generation)
        );
    }

    #[test]
    fn hls_cutover_policy_acceptance_lifecycle_does_not_advance_media_progress_generation() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        let plan = HlsManifestRecoveryBurstPlan { slots: 6, lanes_per_slot: 2 };
        let initial_progress_generation = session.origin_control.progress_generation;

        let first = session.origin_control.begin_acceptance_episode(
            1_000,
            plan,
            super::HlsManifestAcceptanceTrigger::RecoveryRequired,
            &episode_timing(1_000, plan),
        );
        session.origin_control.acceptance_episode.as_mut().expect("acceptance episode").complete();
        let second = session.origin_control.begin_acceptance_episode(
            2_000,
            plan,
            super::HlsManifestAcceptanceTrigger::RecoveryRequired,
            &episode_timing(2_000, plan),
        );

        assert_eq!(first.0, 1);
        assert_eq!(second.0, 2);
        assert_eq!(session.origin_control.acceptance_generation, second);
        assert_eq!(session.origin_control.progress_generation, initial_progress_generation);
    }

    #[test]
    fn hls_recovery_timing_later_samples_affect_only_a_following_episode_snapshot() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        let plan = HlsManifestRecoveryBurstPlan { slots: 6, lanes_per_slot: 2 };
        let frozen_timing = episode_timing(1_000, plan);
        session.origin_control.begin_acceptance_episode(
            1_000,
            plan,
            super::HlsManifestAcceptanceTrigger::RecoveryRequired,
            &frozen_timing,
        );

        session.origin_control.recovery_samples.record(60_000);
        let next_timing = HlsAcceptanceEpisodeTiming::from_input(&HlsAcceptanceEpisodeTimingInput {
            started_at_ms: 2_000,
            burst_plan: plan,
            target_duration_ms: frozen_timing.target_duration_ms,
            transition_margin: frozen_timing.transition_margin,
            workload: frozen_timing.initial_workload,
            observed_latency: session.origin_control.recovery_samples.latency_snapshot(),
            required_terminal_media_key: frozen_timing.required_terminal_media_key,
            terminal_media_preparation: frozen_timing.terminal_media_preparation,
            policy: HlsRecoveryTimingPolicy::new(
                frozen_timing.manifest_operation_timeout,
                frozen_timing.media_operation_timeout,
                HlsRecoveryEtaMs::from_millis(300),
                frozen_timing.media_object_eta,
            ),
        });

        assert_eq!(
            session
                .origin_control
                .acceptance_episode
                .as_ref()
                .map(super::super::manifest_acceptance::HlsManifestAcceptanceEpisode::timing),
            Some(frozen_timing)
        );
        assert!(next_timing.trigger_budget > frozen_timing.trigger_budget);
        assert!(next_timing.acceptance_deadline > frozen_timing.acceptance_deadline);
    }

    #[test]
    fn manifest_access_updates_only_manifest_activity() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);

        session.mark_authorized_manifest_access(1_000);

        assert_eq!(session.activity.last_authorized_manifest_at_ms, Some(1_000));
        assert_eq!(session.activity.last_authorized_media_at_ms, None);
    }

    #[test]
    fn media_access_updates_media_activity_and_protection() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.target_duration = Some(12);

        session.mark_authorized_media_access(1_000);

        assert_eq!(session.activity.last_authorized_media_at_ms, Some(1_000));
        assert_eq!(
            session.account_binding_protection(5_000),
            HlsAccountBindingProtection::HardActive { until_ms: 13_000 }
        );
        assert_eq!(session.account_overlap_timing().target_duration_ms, 12_000);
        assert_eq!(session.account_overlap_timing().hard_active_window_ms, 12_000);
        assert_eq!(session.account_overlap_timing().soft_active_window_ms, 24_000);
    }

    #[test]
    fn missing_target_duration_uses_account_overlap_fallback_windows() {
        let session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);

        assert_eq!(session.account_overlap_timing().target_duration_ms, 15_000);
        assert_eq!(session.account_overlap_timing().hard_active_window_ms, 15_000);
        assert_eq!(session.account_overlap_timing().soft_active_window_ms, 30_000);
    }

    #[test]
    fn no_media_activity_is_not_expired_protection() {
        let session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);

        assert_eq!(session.account_binding_protection(1_000), HlsAccountBindingProtection::NoMediaYet);
        assert!(session.should_refresh_origin_reservation(1_000));
    }

    #[test]
    fn idle_session_can_expire_at_exact_idle_boundary() {
        let session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);

        assert!(session.can_expire_idle_session(1_000, 1_000));
    }

    #[test]
    fn active_origin_work_blocks_idle_session_expiry() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.start_origin_work();

        assert!(!session.can_expire_idle_session(1_000, 1_000));
    }

    #[test]
    fn terminal_tail_protection_blocks_idle_session_expiry() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.install_terminal_tail_protection(
            HlsAccessLeaseId("terminal-lease".to_string()),
            HlsTerminalTailProtection {
                generation: HlsTerminalTailGeneration(1),
                base_proxy_seqs: Arc::from([41_u64, 42]),
                key_bindings: Arc::from([]),
            },
        );

        assert!(!session.can_expire_idle_session(1_000, 1_000));

        session.clear_terminal_tail_protections();
        assert!(session.can_expire_idle_session(1_000, 1_000));
    }

    #[test]
    fn terminal_tail_protection_capacity_is_exact_and_existing_lease_is_replaceable() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        for index in 0..HLS_TERMINAL_TAIL_PROTECTION_CAPACITY {
            assert_eq!(
                session.install_terminal_tail_protection(
                    HlsAccessLeaseId(format!("lease-{index}")),
                    HlsTerminalTailProtection {
                        generation: HlsTerminalTailGeneration(1),
                        base_proxy_seqs: Arc::from([u64::try_from(index).unwrap_or(u64::MAX)]),
                        key_bindings: Arc::from([]),
                    },
                ),
                HlsTerminalTailProtectionInstall::Installed
            );
        }
        assert_eq!(session.terminal_tail_protection_count(), HLS_TERMINAL_TAIL_PROTECTION_CAPACITY);
        assert_eq!(
            session.install_terminal_tail_protection(
                HlsAccessLeaseId("overflow".to_string()),
                HlsTerminalTailProtection {
                    generation: HlsTerminalTailGeneration(1),
                    base_proxy_seqs: Arc::from([9_999]),
                    key_bindings: Arc::from([]),
                },
            ),
            HlsTerminalTailProtectionInstall::CapacityExceeded
        );
        assert_eq!(
            session.install_terminal_tail_protection(
                HlsAccessLeaseId("lease-0".to_string()),
                HlsTerminalTailProtection {
                    generation: HlsTerminalTailGeneration(2),
                    base_proxy_seqs: Arc::from([42]),
                    key_bindings: Arc::from([]),
                },
            ),
            HlsTerminalTailProtectionInstall::Installed
        );
        assert_eq!(
            session
                .terminal_tail_protection(&HlsAccessLeaseId("lease-0".to_string()))
                .map(|protection| protection.base_proxy_seqs.as_ref()),
            Some([42_u64].as_slice())
        );
    }

    #[test]
    fn terminal_tail_protection_release_removes_stale_generation_after_lease_end() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        let lease_id = HlsAccessLeaseId("terminal-lease".to_string());
        let current_generation = HlsTerminalTailGeneration(2);
        assert_eq!(
            session.install_terminal_tail_protection(
                lease_id.clone(),
                HlsTerminalTailProtection {
                    generation: current_generation,
                    base_proxy_seqs: Arc::from([41_u64, 42]),
                    key_bindings: Arc::from([]),
                },
            ),
            HlsTerminalTailProtectionInstall::Installed
        );

        assert_eq!(
            session.remove_terminal_tail_protection_after_lease_end(&lease_id, HlsTerminalTailGeneration(1)),
            HlsTerminalTailProtectionRemoval::RemovedStaleGeneration { actual: current_generation }
        );
        assert!(session.terminal_tail_protection(&lease_id).is_none());

        assert_eq!(
            session.install_terminal_tail_protection(
                lease_id.clone(),
                HlsTerminalTailProtection {
                    generation: current_generation,
                    base_proxy_seqs: Arc::from([41_u64, 42]),
                    key_bindings: Arc::from([]),
                },
            ),
            HlsTerminalTailProtectionInstall::Installed
        );
        assert_eq!(
            session.remove_terminal_tail_protection_after_lease_end(&lease_id, current_generation),
            HlsTerminalTailProtectionRemoval::Removed
        );
        assert!(session.terminal_tail_protection(&lease_id).is_none());
    }

    #[test]
    fn origin_work_generation_invalidates_queued_work() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        let started_generation = session.start_origin_work();

        session.invalidate_queued_origin_work();

        assert!(!session.finish_origin_work(started_generation));
        assert_eq!(session.activity.active_origin_work_count.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!(session.activity.origin_work_generation, 1);
    }

    #[test]
    fn temporary_segment_failures_reach_threshold() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);

        assert_eq!(
            session.record_temporary_segment_fetch_failure(
                1_000,
                HlsSegmentFailureObject::Normal { proxy_seq: 1, origin_seq: 10 },
                2,
            ),
            HlsSegmentFailureTransition::StillRetryable { failures: 1, threshold: 2 }
        );
        assert_eq!(
            session.record_temporary_segment_fetch_failure(
                2_000,
                HlsSegmentFailureObject::Normal { proxy_seq: 2, origin_seq: 11 },
                2,
            ),
            HlsSegmentFailureTransition::BecamePermanentlyFailed { failures: 2, threshold: 2 }
        );
        assert_eq!(session.segment_failure_tracker.consecutive_temporary_failures, 2);
        assert_eq!(session.segment_failure_tracker.last_failure_at_ms, Some(2_000));
        assert_eq!(
            session.segment_failure_tracker.last_failed_object,
            Some(HlsSegmentFailureObject::Normal { proxy_seq: 2, origin_seq: 11 })
        );
    }

    #[test]
    fn successful_segment_fetch_resets_temporary_failure_counter() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        let transition = session.record_temporary_segment_fetch_failure(
            1_000,
            HlsSegmentFailureObject::Transient { resource_id: "abc".to_string() },
            3,
        );

        assert_eq!(transition, HlsSegmentFailureTransition::StillRetryable { failures: 1, threshold: 3 });
        assert_eq!(session.record_successful_segment_fetch(), Some(1));
        assert_eq!(session.segment_failure_tracker.consecutive_temporary_failures, 0);
        assert!(session.segment_failure_tracker.last_failure_at_ms.is_none());
        assert!(session.segment_failure_tracker.last_failed_object.is_none());
    }

    #[test]
    fn host_local_highwater_eviction_uses_observation_recency_not_key_order() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.origin_control.record_host_local_highwater(1, "zz-old".to_string(), 90, 1);
        for index in 0..31_u64 {
            session.origin_control.record_host_local_highwater(
                1,
                format!("host-{index:02}"),
                index,
                index.saturating_add(2),
            );
        }
        session.origin_control.record_host_local_highwater(1, "00-new".to_string(), 100, 100);

        assert_eq!(session.origin_control.host_local_highwaters.len(), 32);
        assert!(!session.origin_control.host_local_highwaters.contains_key(&(1, "zz-old".to_string())));
        assert!(session.origin_control.host_local_highwaters.contains_key(&(1, "00-new".to_string())));
    }

    #[test]
    fn host_local_highwater_refreshes_recency_without_lowering_value() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.origin_control.record_host_local_highwater(1, "refreshed".to_string(), 100, 1);
        for index in 0..31_u64 {
            session.origin_control.record_host_local_highwater(
                1,
                format!("host-{index:02}"),
                index,
                index.saturating_add(2),
            );
        }
        session.origin_control.record_host_local_highwater(1, "refreshed".to_string(), 50, 100);
        session.origin_control.record_host_local_highwater(1, "new".to_string(), 200, 101);

        let refreshed = session.origin_control.host_local_highwaters.get(&(1, "refreshed".to_string()));
        assert_eq!(refreshed.map(|entry| entry.highwater), Some(100));
        assert_eq!(refreshed.map(|entry| entry.last_observed_at_ms), Some(100));
        assert!(!session.origin_control.host_local_highwaters.contains_key(&(1, "host-00".to_string())));
    }

    #[test]
    fn host_local_highwater_clock_rollback_keeps_later_observation_recent() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.origin_control.record_host_local_highwater(1, "host-a".to_string(), 100, 10_000);
        for index in 0..31_u64 {
            session.origin_control.record_host_local_highwater(
                1,
                format!("host-{index:02}"),
                index,
                10_001_u64.saturating_add(index),
            );
        }

        session.origin_control.record_host_local_highwater(1, "host-a".to_string(), 50, 1);
        session.origin_control.record_host_local_highwater(1, "new".to_string(), 200, 2);

        let host_a = session.origin_control.host_local_highwaters.get(&(1, "host-a".to_string()));
        assert_eq!(host_a.map(|entry| entry.highwater), Some(100));
        assert_eq!(host_a.map(|entry| entry.last_observed_at_ms), Some(10_000));
        assert!(session.origin_control.host_local_highwaters.contains_key(&(1, "host-a".to_string())));
        assert!(!session.origin_control.host_local_highwaters.contains_key(&(1, "host-00".to_string())));
    }

    #[test]
    fn host_local_highwater_same_timestamp_evicts_oldest_observation_not_host_name() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.origin_control.record_host_local_highwater(1, "zz-old".to_string(), 90, 10);
        for index in 0..31_u64 {
            session.origin_control.record_host_local_highwater(1, format!("host-{index:02}"), index, 10);
        }
        session.origin_control.record_host_local_highwater(1, "00-new".to_string(), 100, 10);

        assert_eq!(session.origin_control.host_local_highwaters.len(), 32);
        assert!(!session.origin_control.host_local_highwaters.contains_key(&(1, "zz-old".to_string())));
        assert!(session.origin_control.host_local_highwaters.contains_key(&(1, "00-new".to_string())));
    }

    fn alternative_cohort(effective_host: &str) -> HlsAlternativeOriginCohort {
        HlsAlternativeOriginCohort {
            identity: HlsAlternativeOriginCohortIdentity {
                effective_host: effective_host.to_string(),
                technical_signature: HlsManifestTechnicalSignature {
                    map_and_encryption_hash: [0; 32],
                    container_signature_hash: [0; 32],
                },
            },
            window: HlsAlternativeOriginWindow {
                host_local_media_sequence: 1,
                host_local_highwater: Some(1),
                fingerprint: HlsManifestTimelineFingerprint {
                    segment_count: 1,
                    first_program_date_time_ms: None,
                    last_program_date_time_ms: None,
                    duration_pattern_hash: [0; 32],
                    discontinuity_pattern_hash: [0; 32],
                    normalized_resource_pattern_hash: None,
                    map_and_encryption_hash: [0; 32],
                    container_signature_hash: [0; 32],
                    segment_samples: Vec::new(),
                },
            },
            successful_samples: 1,
            total_samples: 1,
            consecutive_confirmed_full_bursts: 1,
            evidence: HlsCrossHostAcceptanceEvidence::Insufficient,
            best_candidate_index: 0,
        }
    }

    #[test]
    fn host_local_highwater_eviction_protects_pinned_and_current_cohort_hosts() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.origin_control.origin_epoch = 7;
        session.origin_control.pinned_host = Some("pinned".to_string());
        let plan = HlsManifestRecoveryBurstPlan { slots: 6, lanes_per_slot: 2 };
        let generation = session.origin_control.begin_acceptance_episode(
            1,
            plan,
            super::HlsManifestAcceptanceTrigger::Critical,
            &episode_timing(1, plan),
        );
        let episode = session.origin_control.acceptance_episode.as_mut().expect("acceptance episode");
        assert_eq!(episode.generation, generation);
        episode.held_alternative = Some(alternative_cohort("candidate"));
        session.origin_control.record_host_local_highwater(7, "pinned".to_string(), 1, 0);
        session.origin_control.record_host_local_highwater(7, "candidate".to_string(), 1, 1);
        for index in 0..30_u64 {
            session.origin_control.record_host_local_highwater(
                7,
                format!("unprotected-{index:02}"),
                index,
                index.saturating_add(2),
            );
        }
        session.origin_control.record_host_local_highwater(7, "new".to_string(), 100, 100);

        assert_eq!(session.origin_control.host_local_highwaters.len(), 32);
        assert!(session.origin_control.host_local_highwaters.contains_key(&(7, "pinned".to_string())));
        assert!(session.origin_control.host_local_highwaters.contains_key(&(7, "candidate".to_string())));
        assert!(!session.origin_control.host_local_highwaters.contains_key(&(7, "unprotected-00".to_string())));
    }

    #[test]
    fn host_local_highwater_eviction_does_not_protect_completed_episode_landscape() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.origin_control.origin_epoch = 7;
        session.origin_control.pinned_host = Some("pinned".to_string());
        let plan = HlsManifestRecoveryBurstPlan { slots: 6, lanes_per_slot: 2 };
        session.origin_control.begin_acceptance_episode(
            1,
            plan,
            super::HlsManifestAcceptanceTrigger::Critical,
            &episode_timing(1, plan),
        );
        let stale = alternative_cohort("stale-candidate");
        let episode = session.origin_control.acceptance_episode.as_mut().expect("acceptance episode");
        episode.observed_landscape = Some(HlsManifestAcceptanceLandscape {
            pinned_state: HlsPinnedOriginObservationState::Missing,
            alternatives: vec![(stale.identity, stale.window)],
        });
        episode.complete();
        session.origin_control.record_host_local_highwater(7, "pinned".to_string(), 1, 0);
        session.origin_control.record_host_local_highwater(7, "stale-candidate".to_string(), 1, 1);
        for index in 0..30_u64 {
            session.origin_control.record_host_local_highwater(
                7,
                format!("current-{index:02}"),
                index,
                index.saturating_add(2),
            );
        }
        session.origin_control.record_host_local_highwater(7, "new".to_string(), 100, 100);

        assert_eq!(session.origin_control.host_local_highwaters.len(), 32);
        assert!(session.origin_control.host_local_highwaters.contains_key(&(7, "pinned".to_string())));
        assert!(!session.origin_control.host_local_highwaters.contains_key(&(7, "stale-candidate".to_string())));
    }

    #[test]
    fn effective_origin_policy_upgrade_is_applied_immediately() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.target_duration = Some(12);

        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Soft, -20)), 1_000);
        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Normal, 50)), 1_001);
        let normal_policy = session.effective_origin_acquire_policy_or_default();
        assert_eq!(normal_policy.connection_kind, ConnectionKind::Normal);
        assert_eq!(normal_policy.priority, 50);

        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Normal, -5)), 1_002);
        let upgraded_priority = session.effective_origin_acquire_policy_or_default();
        assert_eq!(upgraded_priority.connection_kind, ConnectionKind::Normal);
        assert_eq!(upgraded_priority.priority, -5);
    }

    #[test]
    fn effective_origin_policy_downgrade_waits_for_session_target_duration() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.target_duration = Some(12);
        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Normal, -5)), 1_000);

        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Soft, -20)), 5_000);
        let protected_policy = session.effective_origin_acquire_policy_or_default();
        assert_eq!(protected_policy.connection_kind, ConnectionKind::Normal);
        assert_eq!(protected_policy.priority, -5);

        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Soft, -20)), 13_000);
        let downgraded_policy = session.effective_origin_acquire_policy_or_default();
        assert_eq!(downgraded_policy.connection_kind, ConnectionKind::Soft);
        assert_eq!(downgraded_policy.priority, -20);
    }

    #[test]
    fn effective_origin_policy_downgrades_without_delay_when_target_duration_is_unknown() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Normal, -5)), 1_000);

        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Soft, -20)), 1_001);

        let policy = session.effective_origin_acquire_policy_or_default();
        assert_eq!(policy.connection_kind, ConnectionKind::Soft);
        assert_eq!(policy.priority, -20);
    }

    #[test]
    fn effective_origin_policy_clear_waits_for_session_target_duration() {
        let mut session = HlsSession::new(HlsSessionKey::new(1, "12345"), b"secret", 0);
        session.target_duration = Some(10);
        session.reconcile_effective_origin_acquire_policy(Some(origin_policy(ConnectionKind::Normal, -5)), 1_000);

        session.reconcile_effective_origin_acquire_policy(None, 5_000);
        assert!(session.effective_origin_acquire_policy.is_some());
        let protected_policy = session.effective_origin_acquire_policy_or_default();
        assert_eq!(protected_policy.priority, -5);

        session.reconcile_effective_origin_acquire_policy(None, 11_000);
        assert!(session.effective_origin_acquire_policy.is_none());
        let fallback = session.effective_origin_acquire_policy_or_default();
        assert_eq!(fallback.connection_kind, ConnectionKind::Normal);
        assert_eq!(fallback.priority, 0);
    }
    fn member_handoff_binding(session: &HlsSession) -> crate::origin::HlsOriginAccountBinding {
        crate::origin::HlsOriginAccountBinding::rebound(
            Arc::from("member-b"),
            Arc::from("account-b"),
            crate::origin::build_hls_origin_session_owner(&session.proxy_session_id),
            1,
            10,
        )
    }

    #[test]
    fn member_handoff_to_a_different_source_starts_a_fresh_baseline_epoch_with_discontinuity() {
        let mut session = recovery_eligible_session();
        let mut source = session.origin_source.clone();
        source.input_name = Arc::from("member-b");
        source.stream_ref = "member-b-stream".to_string();
        let binding = member_handoff_binding(&session);
        session.handoff_origin_member(source.clone(), binding, 10);
        assert_eq!(session.origin_source, source);
        assert_eq!(
            session.fresh_manifest_commit_required,
            Some(crate::HlsFreshManifestRequiredReason::ProvisioningHandoff)
        );
        assert!(session.pending_origin_epoch_handoff);
        assert_eq!(session.pending_handoff_discontinuity_sequence, Some(0));
        assert_eq!(session.origin_account_manifest_pending, Some(1));
    }

    fn exhaust_failure_tracker(session: &mut HlsSession) {
        for at in [1_000, 2_000] {
            let _ = session.record_temporary_segment_fetch_failure(
                at,
                HlsSegmentFailureObject::Normal { proxy_seq: 1, origin_seq: 10 },
                3,
            );
        }
    }

    #[test]
    fn member_handoff_to_a_different_source_resets_the_segment_failure_tracker() {
        let mut session = recovery_eligible_session();
        exhaust_failure_tracker(&mut session);
        let mut source = session.origin_source.clone();
        source.input_name = Arc::from("member-b");
        source.stream_ref = "member-b-stream".to_string();
        let binding = member_handoff_binding(&session);
        session.handoff_origin_member(source, binding, 10);
        assert_eq!(
            session.record_temporary_segment_fetch_failure(
                3_000,
                HlsSegmentFailureObject::Normal { proxy_seq: 2, origin_seq: 20 },
                3,
            ),
            HlsSegmentFailureTransition::StillRetryable { failures: 1, threshold: 3 },
            "the first retryable failure of the new member must not inherit the old member's exhaustion"
        );
    }

    #[test]
    fn account_handoff_within_one_source_keeps_the_segment_failure_tracker() {
        let mut session = recovery_eligible_session();
        exhaust_failure_tracker(&mut session);
        let binding = member_handoff_binding(&session);
        session.handoff_origin_account(binding, 10);
        assert_eq!(session.segment_failure_tracker.consecutive_temporary_failures, 2);
    }

    #[test]
    fn account_handoff_within_one_source_keeps_the_timeline_continuous() {
        let mut session = recovery_eligible_session();
        let binding = member_handoff_binding(&session);
        session.handoff_origin_account(binding, 10);
        assert_eq!(session.fresh_manifest_commit_required, None);
        assert!(!session.pending_origin_epoch_handoff);
        assert_eq!(session.pending_handoff_discontinuity_sequence, None);
    }

    #[test]
    fn account_handoff_invalidates_work_and_recovery_but_preserves_timeline_and_archive() {
        let mut session = recovery_eligible_session();
        session.key = session.key.with_archive_reference(123).with_archive_identity("archive-identity");
        session.origin_source = crate::HlsOriginSource::from_session_key(&session.key);
        let source = session.origin_source.clone();
        let entry = ready_segment(&session, 10, 0, 4_000, 32);
        session.segments.insert(10, entry);
        session.activity.active_access_lease_count = 2;
        let key = session.key.clone();
        let proxy_id = session.proxy_session_id.clone();
        let rendered = session.last_rendered_manifest.clone();
        let pinned_host = session.origin_control.pinned_host.clone();
        session
            .origin_provider_session_headers
            .insert(axum::http::header::COOKIE, axum::http::HeaderValue::from_static("old=secret"));
        let old_work = session.start_origin_work();
        let binding = crate::origin::HlsOriginAccountBinding::rebound(
            Arc::from("input"),
            Arc::from("replacement"),
            "owner".to_string(),
            3,
            10,
        );
        session.handoff_origin_account(binding, 10);
        assert!(!session.finish_origin_work(old_work));
        assert_eq!(session.activity.active_origin_work_count.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!((&session.key, &session.proxy_session_id), (&key, &proxy_id));
        assert_eq!(session.last_rendered_manifest, rendered);
        assert_eq!(session.origin_control.pinned_host, pinned_host);
        assert_eq!(session.origin_seq_highwater, Some(10));
        assert_eq!(session.activity.active_access_lease_count, 2);
        assert_eq!(session.origin_source, source);
        assert_eq!(session.origin_playback_kind(), tuliprox_core::model::PlaybackKind::Catchup);
        assert_eq!(session.origin_account_manifest_pending, Some(3));
        assert!(session.origin_control.manifest_origin_binding.is_none());
        assert!(session.origin_control.acceptance_episode.is_none());
        assert!(session.origin_provider_session_headers.is_empty());
        assert!(matches!(session.segments[&10].status, SegmentCacheStatus::Ready { content_length: 32, .. }));
    }

    #[test]
    fn origin_reusable_at_checks_commits_refresh_failures_and_path_condition() {
        use crate::origin_progress::{publication_late_after_ms, HlsOriginPathCondition};

        let now_ms = 100_000;
        let mut session = HlsSession::new(HlsSessionKey::new(1, "reusable-test"), b"secret", now_ms);

        // 1. No commits: not reusable
        assert_eq!(session.origin_manifest_commits(), 0);
        assert!(!session.origin_reusable_at(now_ms));

        // 2. Commit + healthy: reusable
        session.record_origin_manifest_commit();
        assert_eq!(session.origin_manifest_commits(), 1);
        assert_eq!(session.origin_refresh.consecutive_failures, 0);
        assert!(!session.origin_control.path_is_degraded_at(now_ms));
        assert!(session.origin_reusable_at(now_ms));

        // 3. Commit + consecutive refresh failures: not reusable
        session.origin_refresh.consecutive_failures = 1;
        assert!(!session.origin_reusable_at(now_ms));
        session.origin_refresh.consecutive_failures = 0;
        assert!(session.origin_reusable_at(now_ms));

        // 4. Commit + degraded path condition: not reusable
        session.origin_control.path_condition = HlsOriginPathCondition::HardFetchFailure;
        assert!(!session.origin_reusable_at(now_ms));
        session.origin_control.path_condition = HlsOriginPathCondition::RetryableFetchFailure;
        assert!(!session.origin_reusable_at(now_ms));
        session.origin_control.path_condition = HlsOriginPathCondition::ProgressExpected;
        assert!(session.origin_reusable_at(now_ms));

        // 5. Commit + publication late: not reusable
        let target_duration_ms = 2_000;
        let late_after_ms = publication_late_after_ms(target_duration_ms);
        session.origin_control.target_duration_snapshot_ms = Some(target_duration_ms);
        session.origin_control.last_media_progress_at_ms = Some(now_ms);

        // At now_ms, elapsed is 0, so not late
        assert!(session.origin_reusable_at(now_ms));
        // Just before late threshold: still reusable
        assert!(session.origin_reusable_at(now_ms + late_after_ms - 1));
        // At or after late threshold: publication is late, path is degraded, not reusable
        assert!(!session.origin_reusable_at(now_ms + late_after_ms));
        assert!(!session.origin_reusable_at(now_ms + late_after_ms + 1_000));
    }
}
