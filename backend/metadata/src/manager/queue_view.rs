//! Queue view core: runtime pauses, queue statistics, listing and bulk actions.
//!
//! Everything here is manager state. Per-input workers clone the pause,
//! statistics and change-signal handles at spawn, so the view never locks a
//! worker to read it.

use super::{
    persist_queue_ignores_to_disk, spawn_blocking_limited, DbHandle, MetadataUpdateManager,
    MetadataUpdateRuntimeSettings, RetryDomain, ScopedTaskKey, TaskKey, TaskRetryState, METADATA_RETRY_STATE_FILE,
};
use dashmap::{mapref::entry::Entry, DashMap};
use log::warn;
use parking_lot::Mutex as ParkingMutex;
use regex::Regex;
use shared::model::{PlaylistItemType, XtreamCluster, XtreamPlaylistItem};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
#[cfg(test)]
use std::{io, path::Path};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tuliprox_core::model::{ProviderIdType, ResolveReasonSet, UpdateTask};
use tuliprox_repository::{get_input_storage_path, xtream_get_file_path, BPlusTreeQuery};

/// Display and pause category of one queue entry.
///
/// `ProbeStream` work splits by item type: video items are probe VOD, series
/// items are probe series and every other item type is probe live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QueueTaskKind {
    ResolveVod,
    ResolveSeries,
    ProbeLive,
    ProbeVod,
    ProbeSeries,
    Sampling,
}

impl QueueTaskKind {
    /// Category of one queued task.
    #[must_use]
    pub fn for_task(task: &UpdateTask) -> Self {
        match task {
            UpdateTask::ResolveVod { .. } => Self::ResolveVod,
            UpdateTask::ResolveSeries { .. } => Self::ResolveSeries,
            UpdateTask::ProbeLive { .. } => Self::ProbeLive,
            UpdateTask::ProbeStream { item_type, .. } => match item_type.cluster() {
                XtreamCluster::Video => Self::ProbeVod,
                XtreamCluster::Series => Self::ProbeSeries,
                XtreamCluster::Live => Self::ProbeLive,
            },
        }
    }
}

/// Field the listing regex runs against. The stream URL is never a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueRegexTarget {
    #[default]
    Title,
    Input,
    Group,
}

/// Filters for listing and for filter-based actions.
///
/// A regex on `Title` or `Group` forces one B+Tree point lookup per candidate
/// that passes the input, kind and TMDB filters. A regex on `Input` never
/// touches storage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueFilter {
    pub input_name: Option<String>,
    pub kind: Option<QueueTaskKind>,
    pub tmdb_only: bool,
    pub regex_pattern: Option<String>,
    pub regex_target: QueueRegexTarget,
}

/// One page of the queue listing. Pages are 1-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuePageRequest {
    pub page: u32,
    pub page_size: u16,
}

impl Default for QueuePageRequest {
    fn default() -> Self { Self { page: 1, page_size: 50 } }
}

/// Key carrier of one queue entry id. Stream keys travel as a digest
/// only; the concrete stream key stays on the server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum QueueEntryKey {
    Key(TaskKey),
    StreamDigest(String),
}

/// Hex digest of one stream key. Scope and id are length-prefixed, so
/// different splits of the same concatenated text digest differently.
#[must_use]
pub fn stream_key_digest(scope: &str, id: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(scope.len() as u64).to_le_bytes());
    hasher.update(scope.as_bytes());
    hasher.update(&(id.len() as u64).to_le_bytes());
    hasher.update(id.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Identity of one queue entry. A stale generation counts as skipped.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QueueEntryId {
    pub input_name: Arc<str>,
    pub key: QueueEntryKey,
    pub generation: u64,
}

/// One row of the queue listing. Sampling rows carry no task key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntryView {
    pub input_name: Arc<str>,
    pub task_key: Option<TaskKey>,
    pub generation: u64,
    pub kind: QueueTaskKind,
    pub enqueued_at: i64,
    pub reason: ResolveReasonSet,
    pub item_type: Option<PlaylistItemType>,
    pub title: Option<String>,
    pub group: Option<String>,
}

/// Result of one listing call: the requested page plus the full match count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueListResult {
    pub entries: Vec<QueueEntryView>,
    pub total: u64,
    pub page: u32,
    pub page_size: u16,
}

/// Outcome of a delete or ignore action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QueueActionResult {
    pub matched: usize,
    pub skipped: usize,
}

/// Live pause sets, returned for display.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueuePauseView {
    pub global_paused: bool,
    pub paused_kinds: Vec<QueueTaskKind>,
    pub paused_inputs: Vec<String>,
}

/// Queue counters and rates for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueStatsView {
    pub processed_total: u64,
    pub failed_total: u64,
    /// Tasks processed in the current minute bucket.
    pub rate_per_minute: u64,
    /// Tasks exhausted in the last 60 minute buckets.
    pub errors_last_hour: u64,
    pub pending_total: usize,
    pub pending_by_kind: Vec<(QueueTaskKind, usize)>,
    /// Distinct sorted input names of the pending entries.
    pub pending_inputs: Vec<String>,
    pub oldest_pending_age_secs: Option<i64>,
    pub pause: QueuePauseView,
}

/// Listing and filter-action failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueViewError {
    InvalidRegex(String),
}

impl std::fmt::Display for QueueViewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRegex(message) => write!(f, "invalid queue regex: {message}"),
        }
    }
}

impl std::error::Error for QueueViewError {}

/// Runtime pause sets. RAM bound: one entry per paused kind (at most 6) and
/// one per paused input name; held for the process lifetime, cleared on
/// shutdown. Restarting the process clears every pause.
#[derive(Debug, Default)]
pub(super) struct QueuePauseState {
    global_paused: AtomicBool,
    paused_kinds: DashMap<QueueTaskKind, ()>,
    paused_inputs: DashMap<Arc<str>, ()>,
    resume_notify: Notify,
}

impl QueuePauseState {
    pub(super) fn new() -> Self { Self::default() }

    pub(super) fn set_global(&self, paused: bool) {
        self.global_paused.store(paused, Ordering::Release);
        if !paused {
            self.resume_notify.notify_waiters();
        }
    }

    pub(super) fn set_kind(&self, kind: QueueTaskKind, paused: bool) {
        if paused {
            self.paused_kinds.insert(kind, ());
        } else {
            self.paused_kinds.remove(&kind);
            self.resume_notify.notify_waiters();
        }
    }

    pub(super) fn set_input(&self, input_name: &str, paused: bool) {
        if paused {
            self.paused_inputs.insert(Arc::from(input_name), ());
        } else {
            self.paused_inputs.remove(input_name);
            self.resume_notify.notify_waiters();
        }
    }

    pub(super) fn clear_all(&self) {
        self.global_paused.store(false, Ordering::Release);
        self.paused_kinds.clear();
        self.paused_inputs.clear();
        self.resume_notify.notify_waiters();
    }

    pub(super) fn is_paused_for(&self, input_name: &str, kind: QueueTaskKind) -> bool {
        self.global_paused.load(Ordering::Acquire)
            || self.paused_kinds.contains_key(&kind)
            || self.paused_inputs.contains_key(input_name)
    }

    pub(super) fn snapshot(&self) -> QueuePauseView {
        let mut paused_kinds: Vec<QueueTaskKind> = self.paused_kinds.iter().map(|entry| *entry.key()).collect();
        paused_kinds.sort();
        let mut paused_inputs: Vec<String> = self.paused_inputs.iter().map(|entry| entry.key().to_string()).collect();
        paused_inputs.sort();
        QueuePauseView { global_paused: self.global_paused.load(Ordering::Acquire), paused_kinds, paused_inputs }
    }

    /// Waits until `paused` reports false. Notified on resume; the bounded
    /// poll fallback covers a missed notification. Returns false on cancel.
    pub(super) async fn wait_until_unpaused(
        &self,
        paused: &(dyn Fn() -> bool + Sync),
        cancel_token: &CancellationToken,
    ) -> bool {
        loop {
            if !paused() {
                return true;
            }
            if cancel_token.is_cancelled() {
                return false;
            }
            let notified = self.resume_notify.notified();
            tokio::pin!(notified);
            if notified.as_mut().enable() {
                continue;
            }
            tokio::select! {
                () = cancel_token.cancelled() => return false,
                () = notified => {},
                () = tokio::time::sleep(Duration::from_millis(500)) => {},
            }
        }
    }

    /// One pending resume notification, registered eagerly. Callers create
    /// it before re-checking their pause condition, so a resume landing
    /// between the check and the wait still wakes them.
    pub(super) fn resume_notified(&self) -> impl std::future::Future<Output = ()> + '_ {
        let mut notified = Box::pin(self.resume_notify.notified());
        let _ = notified.as_mut().enable();
        notified
    }
}

const QUEUE_RING_BUCKETS: usize = 60;

/// One minute of queue counters. RAM bound: the ring holds exactly 60
/// buckets for the process lifetime.
#[derive(Debug, Clone, Copy)]
struct MinuteBucket {
    minute: i64,
    processed: u64,
    failed: u64,
}

impl MinuteBucket {
    const EMPTY: Self = Self { minute: -1, processed: 0, failed: 0 };
}

/// Processed and failed counters plus the per-minute ring. Updated at the
/// worker success and exhaustion points.
#[derive(Debug)]
pub(super) struct QueueStatsState {
    processed_total: AtomicU64,
    failed_total: AtomicU64,
    ring: ParkingMutex<[MinuteBucket; QUEUE_RING_BUCKETS]>,
}

impl Default for QueueStatsState {
    fn default() -> Self {
        Self {
            processed_total: AtomicU64::new(0),
            failed_total: AtomicU64::new(0),
            ring: ParkingMutex::new([MinuteBucket::EMPTY; QUEUE_RING_BUCKETS]),
        }
    }
}

impl QueueStatsState {
    pub(super) fn new() -> Self { Self::default() }

    pub(super) fn record_processed(&self) { self.record_at(chrono::Utc::now().timestamp(), 1, 0) }

    pub(super) fn record_failed(&self) { self.record_at(chrono::Utc::now().timestamp(), 0, 1) }

    pub(super) fn record_at(&self, now_ts: i64, processed: u64, failed: u64) {
        self.processed_total.fetch_add(processed, Ordering::Relaxed);
        self.failed_total.fetch_add(failed, Ordering::Relaxed);
        self.record(now_ts, processed, failed);
    }

    fn record(&self, now_ts: i64, processed: u64, failed: u64) {
        let minute = now_ts.div_euclid(60);
        let index = usize::try_from(minute.rem_euclid(60)).unwrap_or(0);
        let mut ring = self.ring.lock();
        let bucket = &mut ring[index];
        if bucket.minute != minute {
            *bucket = MinuteBucket { minute, processed: 0, failed: 0 };
        }
        bucket.processed = bucket.processed.saturating_add(processed);
        bucket.failed = bucket.failed.saturating_add(failed);
    }

    pub(super) fn totals(&self) -> (u64, u64) {
        (self.processed_total.load(Ordering::Relaxed), self.failed_total.load(Ordering::Relaxed))
    }

    pub(super) fn rate_per_minute(&self, now_ts: i64) -> u64 {
        let minute = now_ts.div_euclid(60);
        let index = usize::try_from(minute.rem_euclid(60)).unwrap_or(0);
        let ring = self.ring.lock();
        let bucket = &ring[index];
        if bucket.minute == minute {
            bucket.processed
        } else {
            0
        }
    }

    pub(super) fn errors_last_hour(&self, now_ts: i64) -> u64 {
        let minute = now_ts.div_euclid(60);
        let ring = self.ring.lock();
        ring.iter()
            .filter(|bucket| bucket.minute >= 0 && bucket.minute <= minute && minute.saturating_sub(bucket.minute) < 60)
            .map(|bucket| bucket.failed)
            .sum()
    }
}

/// Cheap queue-change signal for the API layer to coalesce into events.
/// RAM bound: one version counter and the registered waiters.
#[derive(Debug, Default)]
pub(super) struct QueueChangeSignal {
    version: AtomicU64,
    notify: Notify,
}

impl QueueChangeSignal {
    pub(super) fn new() -> Self { Self::default() }

    pub(super) fn bump(&self) {
        self.version.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }

    pub(super) fn version(&self) -> u64 { self.version.load(Ordering::Acquire) }

    /// Returns once the version differs from `seen`.
    pub(super) async fn wait_for_change_since(&self, seen: u64) {
        loop {
            if self.version() != seen {
                return;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            if self.version() != seen {
                return;
            }
            notified.await;
        }
    }
}

/// One matched task before the title stage. RAM bound: one record per entry
/// that passes the cheap filters, released at the end of the call.
struct QueueCandidate {
    input_name: Arc<str>,
    task_key: TaskKey,
    generation: u64,
    kind: QueueTaskKind,
    enqueued_at: i64,
    insert_seq: u64,
}

fn compile_queue_regex(filter: &QueueFilter) -> Result<Option<Regex>, QueueViewError> {
    match filter.regex_pattern.as_deref() {
        None => Ok(None),
        // The error text is static. It never echoes the pattern, so it
        // cannot carry a stream URL supplied as a pattern.
        Some(pattern) => Regex::new(pattern)
            .map(Some)
            .map_err(|_| QueueViewError::InvalidRegex("pattern does not compile".to_string())),
    }
}

/// Numeric provider id and cluster for the B+Tree lookup. Text ids and
/// stream tasks yield none.
fn lookup_target(task: &UpdateTask) -> Option<(u32, XtreamCluster)> {
    match task {
        UpdateTask::ResolveVod { id: ProviderIdType::Id(id), .. } => Some((*id, XtreamCluster::Video)),
        UpdateTask::ResolveSeries { id: ProviderIdType::Id(id), .. } => Some((*id, XtreamCluster::Series)),
        UpdateTask::ProbeLive { id: ProviderIdType::Id(id), .. } => Some((*id, XtreamCluster::Live)),
        _ => None,
    }
}

/// Per-call B+Tree query cache. RAM bound: one open query per input and
/// cluster touched by the call, released when the call returns.
type TitleQueryCache = HashMap<(Arc<str>, XtreamCluster), Option<DbHandle>>;

impl MetadataUpdateManager {
    async fn title_group_for(
        &self,
        input_name: &Arc<str>,
        cluster: XtreamCluster,
        provider_id: u32,
        cache: &mut TitleQueryCache,
    ) -> Option<(String, String)> {
        let cache_key = (Arc::clone(input_name), cluster);
        if !cache.contains_key(&cache_key) {
            let opened = self.open_title_query(input_name, cluster).await;
            cache.insert(cache_key.clone(), opened);
        }
        let handle = cache.get(&cache_key).and_then(Option::as_ref)?;
        let query = Arc::clone(&handle.query);
        let item = spawn_blocking_limited(move || {
            let mut guard = query.lock();
            guard.query_zero_copy(&provider_id).ok().flatten()
        })
        .await
        .ok()??;
        let title = if item.title.is_empty() { item.name.to_string() } else { item.title.to_string() };
        Some((title, item.group.to_string()))
    }

    async fn open_title_query(&self, input_name: &str, cluster: XtreamCluster) -> Option<DbHandle> {
        let bound_ctx = {
            let guard = self.ctx.lock().await;
            guard.clone()
        }?;
        let storage_dir = bound_ctx.app_config.config.load().storage_dir.clone();
        let storage_path = get_input_storage_path(input_name, &storage_dir).await.ok()?;
        let file_path = xtream_get_file_path(&storage_path, cluster);
        if !file_path.exists() {
            return None;
        }
        let lock = bound_ctx.app_config.file_locks.read_lock(&file_path).await;
        let query = spawn_blocking_limited(move || BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&file_path))
            .await
            .ok()?
            .ok()?;
        Some(DbHandle { _guard: lock, query: Arc::new(ParkingMutex::new(query)) })
    }
}

impl MetadataUpdateManager {
    /// Pauses every worker. A running entry finishes; enqueueing continues.
    /// The pause is runtime state and ends on restart.
    pub fn pause_queue_global(&self) {
        self.queue_pause.set_global(true);
        self.queue_changed.bump();
    }

    /// Resumes every worker after a global pause.
    pub fn resume_queue_global(&self) {
        self.queue_pause.set_global(false);
        self.queue_changed.bump();
    }

    /// Pauses one task kind across all inputs.
    pub fn pause_queue_type(&self, kind: QueueTaskKind) {
        self.queue_pause.set_kind(kind, true);
        self.queue_changed.bump();
    }

    /// Resumes one task kind.
    pub fn resume_queue_type(&self, kind: QueueTaskKind) {
        self.queue_pause.set_kind(kind, false);
        self.queue_changed.bump();
    }

    /// Pauses one input. Its sampling run waits as well.
    pub fn pause_queue_input(&self, input_name: &str) {
        self.queue_pause.set_input(input_name, true);
        self.queue_changed.bump();
    }

    /// Resumes one input.
    pub fn resume_queue_input(&self, input_name: &str) {
        self.queue_pause.set_input(input_name, false);
        self.queue_changed.bump();
    }

    /// Clears every pause set.
    pub fn resume_all_queue_pauses(&self) {
        self.queue_pause.clear_all();
        self.queue_changed.bump();
    }

    /// True when work for this input and kind is paused.
    #[must_use]
    pub fn is_queue_paused_for(&self, input_name: &str, kind: QueueTaskKind) -> bool {
        self.queue_pause.is_paused_for(input_name, kind)
    }

    /// Current pause sets for display.
    #[must_use]
    pub fn queue_pause_state(&self) -> QueuePauseView { self.queue_pause.snapshot() }

    /// Monotonic queue version. It changes on enqueue, completion, delete,
    /// ignore and pause changes.
    #[must_use]
    pub fn queue_change_version(&self) -> u64 { self.queue_changed.version() }

    /// Returns once the queue version differs from `seen_version`.
    pub async fn wait_queue_changed_since(&self, seen_version: u64) {
        self.queue_changed.wait_for_change_since(seen_version).await;
    }

    /// Queue counters, pending counts per kind, oldest entry age and pause
    /// state. The pending scan visits every pending key once.
    #[must_use]
    pub fn queue_stats(&self) -> QueueStatsView {
        let now_ts = chrono::Utc::now().timestamp();
        let (processed_total, failed_total) = self.queue_stats.totals();
        let mut by_kind: HashMap<QueueTaskKind, usize> = HashMap::new();
        let mut pending_inputs: BTreeSet<Arc<str>> = BTreeSet::new();
        let mut pending_total = 0_usize;
        let mut oldest_enqueued_at: Option<i64> = None;
        for worker_ref in self.workers.iter() {
            let mut named = false;
            for entry in worker_ref.pending_tasks.iter() {
                if !named {
                    pending_inputs.insert(Arc::clone(worker_ref.key()));
                    named = true;
                }
                let kind = {
                    let task = entry.task.lock();
                    QueueTaskKind::for_task(&task)
                };
                *by_kind.entry(kind).or_insert(0) += 1;
                pending_total += 1;
                let enqueued_at = entry.enqueued_at.load(Ordering::Relaxed);
                oldest_enqueued_at = Some(oldest_enqueued_at.map_or(enqueued_at, |oldest| oldest.min(enqueued_at)));
            }
        }
        let sampling_count = self.sampling_inputs.len();
        if sampling_count > 0 {
            *by_kind.entry(QueueTaskKind::Sampling).or_insert(0) += sampling_count;
            pending_total += sampling_count;
            pending_inputs.extend(self.sampling_inputs.iter().map(|entry| Arc::clone(entry.key())));
        }
        let mut pending_by_kind: Vec<(QueueTaskKind, usize)> = by_kind.into_iter().collect();
        pending_by_kind.sort_by_key(|(kind, _)| *kind);
        QueueStatsView {
            processed_total,
            failed_total,
            rate_per_minute: self.queue_stats.rate_per_minute(now_ts),
            errors_last_hour: self.queue_stats.errors_last_hour(now_ts),
            pending_total,
            pending_by_kind,
            pending_inputs: pending_inputs.into_iter().map(|name| name.to_string()).collect(),
            oldest_pending_age_secs: oldest_enqueued_at.map(|ts| now_ts.saturating_sub(ts).max(0)),
            pause: self.queue_pause.snapshot(),
        }
    }
}

impl MetadataUpdateManager {
    /// Collects entries passing the input, kind, TMDB and input-regex filters.
    /// Task payloads stay under their entry locks; only the cheap fields the
    /// filters need are read. The title/group regex stage runs afterwards,
    /// because it needs async storage lookups.
    fn collect_queue_candidates(&self, filter: &QueueFilter, regex: Option<&Regex>) -> Vec<QueueCandidate> {
        let mut candidates = Vec::new();
        for worker_ref in self.workers.iter() {
            let input_name = worker_ref.key();
            if filter.input_name.as_deref().is_some_and(|wanted| wanted != input_name.as_ref()) {
                continue;
            }
            if filter.regex_target == QueueRegexTarget::Input
                && regex.is_some_and(|regex| !regex.is_match(input_name.as_ref()))
            {
                continue;
            }
            for entry in worker_ref.pending_tasks.iter() {
                let (kind, has_tmdb) = {
                    let task = entry.task.lock();
                    (QueueTaskKind::for_task(&task), task_has_tmdb_reason(&task))
                };
                if filter.kind.is_some_and(|wanted| wanted != kind) {
                    continue;
                }
                if filter.tmdb_only && !has_tmdb {
                    continue;
                }
                candidates.push(QueueCandidate {
                    input_name: Arc::clone(input_name),
                    task_key: entry.key().clone(),
                    generation: entry.generation.load(Ordering::Relaxed),
                    kind,
                    enqueued_at: entry.enqueued_at.load(Ordering::Relaxed),
                    insert_seq: entry.insert_seq,
                });
            }
        }
        candidates
    }

    /// Applies the title/group regex stage. Each surviving candidate costs
    /// one cached B+Tree point lookup; candidates without a numeric id, or
    /// without a stored item, never match.
    async fn filter_candidates_by_title_group(
        &self,
        candidates: Vec<QueueCandidate>,
        filter: &QueueFilter,
        regex: Option<&Regex>,
    ) -> Vec<QueueCandidate> {
        let Some(regex) = regex else {
            return candidates;
        };
        if filter.regex_target == QueueRegexTarget::Input {
            return candidates;
        }
        let mut cache: TitleQueryCache = HashMap::new();
        let mut matched = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let Some(value) = self.candidate_title_group(&candidate, &mut cache).await else {
                continue;
            };
            let haystack = match filter.regex_target {
                QueueRegexTarget::Title => value.0,
                QueueRegexTarget::Group => value.1,
                QueueRegexTarget::Input => continue,
            };
            if regex.is_match(&haystack) {
                matched.push(candidate);
            }
        }
        matched
    }

    async fn candidate_title_group(
        &self,
        candidate: &QueueCandidate,
        cache: &mut TitleQueryCache,
    ) -> Option<(String, String)> {
        // Copy the lookup target and drop both map guards before awaiting.
        let target = {
            let worker_ref = self.workers.get(candidate.input_name.as_ref())?;
            let entry = worker_ref.pending_tasks.get(&candidate.task_key)?;
            let task = entry.task.lock();
            lookup_target(&task)
        };
        let (provider_id, cluster) = target?;
        self.title_group_for(&candidate.input_name, cluster, provider_id, cache).await
    }

    async fn collect_matching_candidates(&self, filter: &QueueFilter, regex: Option<&Regex>) -> Vec<QueueCandidate> {
        let candidates = self.collect_queue_candidates(filter, regex);
        self.filter_candidates_by_title_group(candidates, filter, regex).await
    }

    fn sampling_candidate_inputs(&self, filter: &QueueFilter, regex: Option<&Regex>) -> Vec<Arc<str>> {
        if filter.tmdb_only || filter.kind.is_some_and(|kind| kind != QueueTaskKind::Sampling) {
            return Vec::new();
        }
        let mut inputs: Vec<Arc<str>> = Vec::new();
        for entry in self.sampling_inputs.iter() {
            let input_name = entry.key();
            if filter.input_name.as_deref().is_some_and(|wanted| wanted != input_name.as_ref()) {
                continue;
            }
            if filter.regex_target == QueueRegexTarget::Input
                && regex.is_some_and(|regex| !regex.is_match(input_name.as_ref()))
            {
                continue;
            }
            if filter.regex_target != QueueRegexTarget::Input && regex.is_some() {
                continue;
            }
            inputs.push(Arc::clone(input_name));
        }
        inputs
    }

    async fn queue_entry_view(
        &self,
        candidate: &QueueCandidate,
        cache: &mut TitleQueryCache,
    ) -> Option<QueueEntryView> {
        let worker_ref = self.workers.get(candidate.input_name.as_ref())?;
        let entry = worker_ref.pending_tasks.get(&candidate.task_key)?;
        let (reason, item_type, target) = {
            let task = entry.task.lock();
            let item_type = match &*task {
                UpdateTask::ProbeStream { item_type, .. } => Some(*item_type),
                _ => None,
            };
            (task_reason_set(&task), item_type, lookup_target(&task))
        };
        let generation = entry.generation.load(Ordering::Relaxed);
        drop(entry);
        drop(worker_ref);
        if generation != candidate.generation {
            return None;
        }
        let (title, group) = match target {
            Some((provider_id, cluster)) => {
                match self.title_group_for(&candidate.input_name, cluster, provider_id, cache).await {
                    Some((title, group)) => (Some(title), Some(group)),
                    None => (None, None),
                }
            }
            None => (None, None),
        };
        Some(QueueEntryView {
            input_name: Arc::clone(&candidate.input_name),
            task_key: Some(candidate.task_key.clone()),
            generation,
            kind: candidate.kind,
            enqueued_at: candidate.enqueued_at,
            reason,
            item_type,
            title,
            group,
        })
    }
}

fn task_has_tmdb_reason(task: &UpdateTask) -> bool {
    match task {
        UpdateTask::ResolveVod { reason, .. } | UpdateTask::ResolveSeries { reason, .. } => reason.has_tmdb_reason(),
        _ => false,
    }
}

fn task_reason_set(task: &UpdateTask) -> ResolveReasonSet {
    match task {
        UpdateTask::ResolveVod { reason, .. }
        | UpdateTask::ResolveSeries { reason, .. }
        | UpdateTask::ProbeLive { reason, .. }
        | UpdateTask::ProbeStream { reason, .. } => *reason,
    }
}

impl MetadataUpdateManager {
    /// Lists one page of queue entries plus the full match count.
    ///
    /// Order is `enqueued_at` ascending, then insertion sequence, then input
    /// name, then task key.
    /// Sampling rows follow all task rows, ordered by input name. A later
    /// enqueue lands after every earlier page, so entries do not move
    /// between pages while the caller pages through.
    ///
    /// Work bound: one visit per pending key for the cheap filters, one
    /// cached B+Tree point lookup per candidate when the regex targets
    /// title or group, and title/group lookups for the page entries only.
    /// Task payloads are read under their entry locks; the queue itself is
    /// never cloned.
    ///
    /// RAM bound: one lightweight sort key per matching candidate (enqueue
    /// time, input name, task key, generation, kind) lives during this call
    /// only. Task payloads are cloned for the returned page only.
    pub async fn list_queue(
        &self,
        filter: &QueueFilter,
        page: &QueuePageRequest,
    ) -> Result<QueueListResult, QueueViewError> {
        let regex = compile_queue_regex(filter)?;
        let clamped_page_size = page.page_size.clamp(1, 200);
        let page_size = usize::from(clamped_page_size);
        let page_number = u64::from(page.page.max(1));
        let start = usize::try_from(page_number.saturating_sub(1).saturating_mul(u64::from(clamped_page_size)))
            .unwrap_or(usize::MAX);

        let mut candidates = self.collect_matching_candidates(filter, regex.as_ref()).await;
        candidates.sort_by(|left, right| {
            left.enqueued_at
                .cmp(&right.enqueued_at)
                .then_with(|| left.insert_seq.cmp(&right.insert_seq))
                .then_with(|| left.input_name.cmp(&right.input_name))
                .then_with(|| left.task_key.cmp(&right.task_key))
        });
        let mut sampling_inputs = self.sampling_candidate_inputs(filter, regex.as_ref());
        sampling_inputs.sort();
        let total = candidates.len().saturating_add(sampling_inputs.len());

        let mut entries: Vec<QueueEntryView> = Vec::new();
        let mut cache: TitleQueryCache = HashMap::new();
        for (index, candidate) in candidates.iter().enumerate().skip(start).take(page_size) {
            let _ = index;
            if let Some(view) = self.queue_entry_view(candidate, &mut cache).await {
                entries.push(view);
            }
        }
        let task_matches = candidates.len();
        for (offset, input_name) in sampling_inputs.iter().enumerate() {
            let index = task_matches.saturating_add(offset);
            if index < start || index >= start.saturating_add(page_size) {
                continue;
            }
            entries.push(QueueEntryView {
                input_name: Arc::clone(input_name),
                task_key: None,
                generation: 0,
                kind: QueueTaskKind::Sampling,
                enqueued_at: 0,
                reason: ResolveReasonSet::default(),
                item_type: None,
                title: None,
                group: None,
            });
        }

        Ok(QueueListResult {
            entries,
            total: u64::try_from(total).unwrap_or(u64::MAX),
            page: page.page.max(1),
            page_size: page.page_size.clamp(1, 200),
        })
    }

    /// Removes one entry when its generation still matches. Returns true
    /// when an entry was removed and the pending count was decremented.
    fn remove_queue_entry(
        &self,
        input_name: &Arc<str>,
        task_key: &TaskKey,
        expected_generation: Option<u64>,
    ) -> Option<RetryDomain> {
        let worker_ref = self.workers.get(input_name.as_ref())?;
        let pending_tasks = Arc::clone(&worker_ref.pending_tasks);
        let pending_task_count = Arc::clone(&worker_ref.pending_task_count);
        drop(worker_ref);
        let mut removed_domain: Option<RetryDomain> = None;
        let removed = match pending_tasks.entry(task_key.clone()) {
            Entry::Occupied(entry) => {
                let generation_matches = expected_generation
                    .is_none_or(|expected| entry.get().generation.load(Ordering::Relaxed) == expected);
                if !generation_matches {
                    return None;
                }
                {
                    let task = entry.get().task.lock();
                    removed_domain = Some(domain_for_queue_task(&task));
                }
                entry.remove();
                true
            }
            Entry::Vacant(_) => false,
        };
        if removed {
            Self::decrement_pending_task_count(&pending_task_count);
        }
        removed_domain
    }

    /// Builds the digest-to-key map for one input. The scan reads keys
    /// only; no task payload is cloned or locked.
    fn stream_digest_map(&self, input_name: &Arc<str>) -> HashMap<String, TaskKey> {
        let mut map = HashMap::new();
        if let Some(worker_ref) = self.workers.get(input_name.as_ref()) {
            for entry in worker_ref.pending_tasks.iter() {
                if let TaskKey::Stream { scope, id } = entry.key() {
                    map.insert(stream_key_digest(scope, id), entry.key().clone());
                }
            }
        }
        map
    }

    /// Candidate identities a filter action must skip: the excluded ids
    /// resolved to concrete keys, matched by input and key only. A reason
    /// merge bumps the generation of an unchecked row, so the generation
    /// never takes part in the exclude match.
    fn excluded_candidate_keys(&self, exclude_ids: &[QueueEntryId]) -> HashSet<(Arc<str>, TaskKey)> {
        let mut excluded = HashSet::new();
        let mut digest_maps: HashMap<Arc<str>, HashMap<String, TaskKey>> = HashMap::new();
        for id in exclude_ids {
            if let Some(task_key) = self.resolve_entry_key(id, &mut digest_maps) {
                excluded.insert((Arc::clone(&id.input_name), task_key));
            }
        }
        excluded
    }

    /// Concrete key of one entry id, or none when a stream digest matches
    /// no pending stream key of its input. Stream digests resolve through
    /// a per-input map built once per request, not once per id.
    fn resolve_entry_key(
        &self,
        id: &QueueEntryId,
        digest_maps: &mut HashMap<Arc<str>, HashMap<String, TaskKey>>,
    ) -> Option<TaskKey> {
        match &id.key {
            QueueEntryKey::Key(task_key) => Some(task_key.clone()),
            QueueEntryKey::StreamDigest(digest) => {
                let input_name = Arc::clone(&id.input_name);
                let map =
                    digest_maps.entry(Arc::clone(&input_name)).or_insert_with(|| self.stream_digest_map(&input_name));
                map.get(digest).cloned()
            }
        }
    }

    /// Deletes the listed entries. Missing entries and stale generations
    /// count as skipped.
    pub fn delete_queue_entries(&self, ids: &[QueueEntryId]) -> QueueActionResult {
        let mut result = QueueActionResult::default();
        let mut digest_maps: HashMap<Arc<str>, HashMap<String, TaskKey>> = HashMap::new();
        for id in ids {
            let Some(task_key) = self.resolve_entry_key(id, &mut digest_maps) else {
                result.skipped += 1;
                continue;
            };
            if self.remove_queue_entry(&id.input_name, &task_key, Some(id.generation)).is_some() {
                result.matched += 1;
            } else {
                result.skipped += 1;
            }
        }
        if result.matched > 0 {
            self.queue_changed.bump();
        }
        result
    }

    /// Counts the listed entries still present at their generation.
    /// Missing entries and stale generations do not count. Duplicate
    /// ids count once per entry, matching what delete or ignore
    /// removes for the same selector.
    pub fn count_queue_entries(&self, ids: &[QueueEntryId]) -> usize {
        let mut matched = 0_usize;
        let mut matched_keys: HashSet<(Arc<str>, TaskKey)> = HashSet::new();
        let mut digest_maps: HashMap<Arc<str>, HashMap<String, TaskKey>> = HashMap::new();
        for id in ids {
            let Some(task_key) = self.resolve_entry_key(id, &mut digest_maps) else {
                continue;
            };
            let present = self.workers.get(id.input_name.as_ref()).is_some_and(|worker_ref| {
                worker_ref
                    .pending_tasks
                    .get(&task_key)
                    .is_some_and(|entry| entry.generation.load(Ordering::Relaxed) == id.generation)
            });
            if present && matched_keys.insert((Arc::clone(&id.input_name), task_key)) {
                matched += 1;
            }
        }
        matched
    }

    /// Counts the entries a filter action would act on: the filter
    /// matches minus the excluded entries still in the queue. Sampling
    /// rows never count, matching the delete and ignore actions. The
    /// matching reuses the filter actions; no entry leaves the queue.
    pub async fn count_queue_by_filter(
        &self,
        filter: &QueueFilter,
        exclude_ids: &[QueueEntryId],
    ) -> Result<usize, QueueViewError> {
        let regex = compile_queue_regex(filter)?;
        let candidates = self.collect_matching_candidates(filter, regex.as_ref()).await;
        let excluded = self.excluded_candidate_keys(exclude_ids);
        Ok(candidates
            .iter()
            .filter(|candidate| !excluded.contains(&(Arc::clone(&candidate.input_name), candidate.task_key.clone())))
            .count())
    }

    /// Deletes every entry matching the filter. Sampling rows are not
    /// deletable and never count as matched.
    pub async fn delete_queue_by_filter(
        &self,
        filter: &QueueFilter,
        exclude_ids: &[QueueEntryId],
    ) -> Result<QueueActionResult, QueueViewError> {
        let regex = compile_queue_regex(filter)?;
        let candidates = self.collect_matching_candidates(filter, regex.as_ref()).await;
        let excluded = self.excluded_candidate_keys(exclude_ids);
        let mut result = QueueActionResult::default();
        for candidate in &candidates {
            if excluded.contains(&(Arc::clone(&candidate.input_name), candidate.task_key.clone())) {
                continue;
            }
            if self.remove_queue_entry(&candidate.input_name, &candidate.task_key, Some(candidate.generation)).is_some()
            {
                result.matched += 1;
            } else {
                result.skipped += 1;
            }
        }
        if result.matched > 0 {
            self.queue_changed.bump();
        }
        Ok(result)
    }
}

fn domain_for_queue_task(task: &UpdateTask) -> RetryDomain { super::InputWorker::retry_domain_for_task(task) }

/// Recorded ignores grouped per input for one batched disk write.
type GroupedIgnores = Vec<(Arc<str>, Vec<(TaskKey, RetryDomain, i64)>)>;

/// Appends one recorded ignore to its per-input group, keeping first-seen
/// input order so the batch persist stays deterministic.
fn push_grouped_ignore(grouped: &mut GroupedIgnores, input_name: Arc<str>, ignore: (TaskKey, RetryDomain, i64)) {
    match grouped.iter_mut().find(|(input, _)| Arc::ptr_eq(input, &input_name) || input.as_ref() == input_name.as_ref())
    {
        Some((_, ignores)) => ignores.push(ignore),
        None => grouped.push((input_name, vec![ignore])),
    }
}

fn ignore_cooldown_secs(domain: RetryDomain, settings: &MetadataUpdateRuntimeSettings) -> i64 {
    match domain {
        RetryDomain::Probe => settings.probe_cooldown_secs,
        _ => settings.resolve_exhaustion_reset_gap_secs,
    }
}

/// Writes one ignore cooldown into the per-input retry state file through
/// the batched writer, keeping the other domains of the stored bundle.
#[cfg(test)]
pub(super) fn persist_queue_ignore_to_disk(
    path: &Path,
    task_key: &TaskKey,
    domain: RetryDomain,
    until_ts: i64,
) -> io::Result<()> {
    persist_queue_ignores_to_disk(path, &[(task_key.clone(), domain, until_ts)])
}

impl MetadataUpdateManager {
    /// Rebuilds the producer-side enqueue suppressions from loaded retry
    /// states. Explicit ignores land in the generalized domain-keyed map;
    /// normal resolve backoffs keep the resolve map; probe and TMDB
    /// backoffs load into no suppression map.
    pub(super) fn rebuild_queue_suppressions_for_input(
        &self,
        input_name: &Arc<str>,
        states: &HashMap<TaskKey, TaskRetryState>,
        now_ts: i64,
    ) {
        for (task_key, state) in states {
            let scoped_key = ScopedTaskKey::new(Arc::clone(input_name), task_key.clone());
            for domain in [RetryDomain::Resolve, RetryDomain::Probe, RetryDomain::Tmdb] {
                let ignore_until_ts = state.get(domain).and_then(|domain_state| domain_state.ignored_until_ts);
                if let Some(ignore_until_ts) = ignore_until_ts.filter(|until_ts| *until_ts > now_ts) {
                    self.enqueue_suppressions
                        .entry((scoped_key.clone(), domain))
                        .and_modify(|until_ts| *until_ts = (*until_ts).max(ignore_until_ts))
                        .or_insert(ignore_until_ts);
                }
            }
            if let Some(resolve_state) = state.resolve.as_ref() {
                let suppressed_until_ts = resolve_state.cooldown_until_ts.unwrap_or(resolve_state.next_allowed_at_ts);
                if suppressed_until_ts > now_ts {
                    self.resolve_enqueue_suppressions.insert(scoped_key.clone(), suppressed_until_ts);
                }
            }
            if let Some(source_last_modified) =
                state.tmdb.as_ref().and_then(|tmdb_state| tmdb_state.source_last_modified)
            {
                self.tmdb_source_markers.insert(scoped_key, source_last_modified);
            }
        }
    }

    /// Records one ignore in the runtime suppression map and returns the
    /// tuple the per-input batch persist writes to disk.
    fn record_queue_ignore(
        &self,
        input_name: &Arc<str>,
        task_key: TaskKey,
        domain: RetryDomain,
        settings: &MetadataUpdateRuntimeSettings,
    ) -> (TaskKey, RetryDomain, i64) {
        let until_ts = chrono::Utc::now().timestamp().saturating_add(ignore_cooldown_secs(domain, settings));
        let scoped_key = ScopedTaskKey::new(Arc::clone(input_name), task_key.clone());
        self.enqueue_suppressions.insert((scoped_key, domain), until_ts);
        (task_key, domain, until_ts)
    }

    async fn persist_queue_ignores(&self, input_name: &Arc<str>, ignores: Vec<(TaskKey, RetryDomain, i64)>) {
        if ignores.is_empty() {
            return;
        }
        let bound_ctx = {
            let guard = self.ctx.lock().await;
            guard.clone()
        };
        let Some(ctx) = bound_ctx else {
            return;
        };
        let storage_dir = ctx.app_config.config.load().storage_dir.clone();
        let Ok(storage_path) = get_input_storage_path(input_name, &storage_dir).await else {
            return;
        };
        let retry_path: PathBuf = storage_path.join(METADATA_RETRY_STATE_FILE);
        // A failed write keeps the runtime suppression; the log names the input.
        let result = spawn_blocking_limited(move || persist_queue_ignores_to_disk(&retry_path, &ignores)).await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!("Failed to persist queue ignores for input {input_name}: {err}"),
            Err(err) => warn!("Failed to persist queue ignores for input {input_name}: {err}"),
        }
    }

    async fn persist_recorded_ignores(&self, grouped: GroupedIgnores) {
        for (input_name, ignores) in grouped {
            self.persist_queue_ignores(&input_name, ignores).await;
        }
    }

    async fn queue_ignore_settings(&self) -> MetadataUpdateRuntimeSettings {
        let bound_ctx = {
            let guard = self.ctx.lock().await;
            guard.clone()
        };
        MetadataUpdateRuntimeSettings::from_ctx(bound_ctx.as_ref())
    }

    /// Removes the listed entries and suppresses their re-enqueue until the
    /// domain cooldown expires. The suppression persists like the resolve
    /// suppressions. Missing entries and stale generations count as skipped.
    pub async fn ignore_queue_entries(&self, ids: &[QueueEntryId]) -> QueueActionResult {
        let settings = self.queue_ignore_settings().await;
        let mut result = QueueActionResult::default();
        let mut grouped: GroupedIgnores = Vec::new();
        let mut digest_maps: HashMap<Arc<str>, HashMap<String, TaskKey>> = HashMap::new();
        for id in ids {
            let Some(task_key) = self.resolve_entry_key(id, &mut digest_maps) else {
                result.skipped += 1;
                continue;
            };
            match self.remove_queue_entry(&id.input_name, &task_key, Some(id.generation)) {
                Some(domain) => {
                    let ignore = self.record_queue_ignore(&id.input_name, task_key, domain, &settings);
                    push_grouped_ignore(&mut grouped, Arc::clone(&id.input_name), ignore);
                    result.matched += 1;
                }
                None => result.skipped += 1,
            }
        }
        self.persist_recorded_ignores(grouped).await;
        if result.matched > 0 {
            self.queue_changed.bump();
        }
        result
    }

    /// Ignores every entry matching the filter except the excluded ids.
    /// Sampling rows are not ignorable and never count as matched.
    pub async fn ignore_queue_by_filter(
        &self,
        filter: &QueueFilter,
        exclude_ids: &[QueueEntryId],
    ) -> Result<QueueActionResult, QueueViewError> {
        let regex = compile_queue_regex(filter)?;
        let candidates = self.collect_matching_candidates(filter, regex.as_ref()).await;
        let excluded = self.excluded_candidate_keys(exclude_ids);
        let settings = self.queue_ignore_settings().await;
        let mut result = QueueActionResult::default();
        let mut grouped: GroupedIgnores = Vec::new();
        for candidate in &candidates {
            if excluded.contains(&(Arc::clone(&candidate.input_name), candidate.task_key.clone())) {
                continue;
            }
            match self.remove_queue_entry(&candidate.input_name, &candidate.task_key, Some(candidate.generation)) {
                Some(domain) => {
                    let ignore =
                        self.record_queue_ignore(&candidate.input_name, candidate.task_key.clone(), domain, &settings);
                    push_grouped_ignore(&mut grouped, Arc::clone(&candidate.input_name), ignore);
                    result.matched += 1;
                }
                None => result.skipped += 1,
            }
        }
        self.persist_recorded_ignores(grouped).await;
        if result.matched > 0 {
            self.queue_changed.bump();
        }
        Ok(result)
    }

    /// Waits while sampling for this input is paused. Returns false on cancel.
    pub(super) async fn wait_while_sampling_paused(&self, input_name: &str, cancel_token: &CancellationToken) -> bool {
        let pause = Arc::clone(&self.queue_pause);
        let input = input_name.to_string();
        self.queue_pause
            .wait_until_unpaused(&move || pause.is_paused_for(&input, QueueTaskKind::Sampling), cancel_token)
            .await
    }
}

/// Outcome of the worker pause gate for one picked task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueuePauseGate {
    /// The task may run now.
    Run,
    /// The task stays queued; its key waits in the worker-local parked deque.
    Parked,
    /// The picked entry no longer exists.
    Gone,
    /// The worker was cancelled.
    Cancelled,
}

/// Outcome of draining immediate channel signals in the worker waits.
#[derive(Debug, Clone)]
pub(super) enum ChannelDrain {
    /// A runnable task snapshot, gated run at pick time.
    Task((TaskKey, UpdateTask, u64)),
    /// The worker was cancelled while draining.
    Cancelled,
    /// No runnable signal remains in the channel right now.
    Drained,
}

impl super::InputWorker {
    /// Gates one picked task on the runtime pauses. A paused task releases
    /// the cached db handles and parks its key worker-locally, never back
    /// into the channel, so unpaused work keeps running and no key depends
    /// on channel space. A generation mismatch also parks: promotion then
    /// reloads the current snapshot. A deleted entry never runs.
    pub(super) fn gate_parked_task(&mut self, key: &TaskKey, generation: u64, task: &UpdateTask) -> QueuePauseGate {
        if self.cancel_token.is_cancelled() {
            return QueuePauseGate::Cancelled;
        }
        let generation_mismatch = match self.pending_tasks.get(key) {
            None => return QueuePauseGate::Gone,
            Some(entry) => entry.generation.load(Ordering::Relaxed) != generation,
        };
        let kind = QueueTaskKind::for_task(task);
        if !generation_mismatch && !self.queue_pause.is_paused_for(self.input_name.as_ref(), kind) {
            return QueuePauseGate::Run;
        }
        // Release cached read handles before parking, so a parked worker
        // never holds a file read lock.
        self.release_db_handles();
        self.park_key(key.clone());
        QueuePauseGate::Parked
    }

    /// Parks one key at the deque end unless it already waits there.
    pub(super) fn park_key(&mut self, key: TaskKey) {
        if self.parked_set.insert(key.clone()) {
            self.parked.push_back(key);
        }
    }

    /// Drops one key from the parked deque and its mirror set.
    pub(super) fn unpark_key(&mut self, key: &TaskKey) {
        if self.parked_set.remove(key) {
            self.parked.retain(|parked_key| parked_key != key);
        }
    }

    fn remove_parked_at(&mut self, index: usize) {
        if let Some(key) = self.parked.remove(index) {
            self.parked_set.remove(&key);
        }
    }

    /// Returns the first parked task that is no longer paused, in dequeue
    /// order. Keys without a pending entry drop out silently, so a task
    /// deleted or ignored while parked never runs.
    pub(super) fn take_runnable_parked_task(&mut self) -> Option<(TaskKey, UpdateTask, u64)> {
        let mut index = 0;
        while index < self.parked.len() {
            let key = self.parked[index].clone();
            match self.load_task_snapshot(key) {
                None => {
                    self.remove_parked_at(index);
                }
                Some(snapshot) => {
                    let kind = QueueTaskKind::for_task(&snapshot.1);
                    if self.queue_pause.is_paused_for(self.input_name.as_ref(), kind) {
                        index += 1;
                    } else {
                        self.remove_parked_at(index);
                        return Some(snapshot);
                    }
                }
            }
        }
        None
    }

    /// Drains the channel signals available right now. Paused keys park
    /// directly, so one drain parks every paused key in channel order
    /// without rescanning the parked deque for each key. Phantom signals
    /// drop out silently.
    pub(super) fn drain_channel_park_paused(&mut self, channel_open: &mut bool) -> ChannelDrain {
        loop {
            match self.receiver.try_recv() {
                Ok(key) => {
                    if self.cancel_token.is_cancelled() {
                        return ChannelDrain::Cancelled;
                    }
                    if let Some(snapshot) = self.load_task_snapshot(key) {
                        match self.gate_parked_task(&snapshot.0, snapshot.2, &snapshot.1) {
                            QueuePauseGate::Run => return ChannelDrain::Task(snapshot),
                            QueuePauseGate::Parked | QueuePauseGate::Gone => {}
                            QueuePauseGate::Cancelled => return ChannelDrain::Cancelled,
                        }
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    *channel_open = false;
                    return ChannelDrain::Drained;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => return ChannelDrain::Drained,
            }
        }
    }
}
