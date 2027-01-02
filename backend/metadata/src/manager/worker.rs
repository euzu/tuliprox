use super::{
    spawn_blocking_limited, DbHandle, MetadataUpdateManager, MetadataUpdateRuntimeSettings, PendingTask, RetryDomain,
    RetryState, ScopedTaskKey, TaskKey, TaskRetryState, RUNTIME_SETTINGS_REFRESH_INTERVAL_SECS,
    TASK_ERR_UPDATE_IN_PROGRESS,
};
use crate::ctx::{BoundMetadataUpdateCtx, MetadataUpdateCtx};
use dashmap::DashMap;
use log::{debug, error, info, warn};
use shared::{
    model::{
        EventMessage, EventSink, LiveStreamProperties, MetadataUpdateFailure, PlaylistItemType, SeriesStreamProperties,
        UUIDType, VideoStreamProperties, VirtualId, XtreamCluster, XtreamPlaylistItem,
    },
    utils::{generate_provider_playlist_uuid, sanitize_sensitive_info},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, RwLock};
use tokio_util::sync::CancellationToken;
use tuliprox_core::model::{BatchResultCollector, ProviderIdType, ResolveReasonSet, UpdateTask};
use tuliprox_repository::{write_playlist_batch_item_upsert, xtream_get_file_path, BPlusTreeQuery, TargetIdMapping};

/// Per-input worker context. Each input has its own worker
/// that processes tasks sequentially with rate limiting.
#[derive(Clone)]
pub(super) struct InputWorkerContext {
    pub(super) worker_id: u64,
    pub(super) sender: mpsc::Sender<TaskKey>,
    pub(super) pending_tasks: Arc<DashMap<TaskKey, PendingTask>>,
    pub(super) pending_task_count: Arc<AtomicUsize>,
}

impl MetadataUpdateManager {
    /// Requests graceful shutdown for all metadata workers and delayed requeue tasks.
    /// This operation is idempotent.
    pub fn shutdown(&self) {
        let _guard = self.worker_lifecycle_lock.lock();
        self.is_shutdown_flag.store(true, Ordering::Release);
        self.cancel_token.load_full().cancel();
        self.resolve_enqueue_suppressions.clear();
        self.enqueue_suppressions.clear();
        self.queue_pause.clear_all();
        self.tmdb_source_markers.clear();
        self.enqueue_state_loaded_inputs.clear();
        self.enqueue_state_load_retry_at_ts.clear();
        self.sampling_inputs.clear();
    }

    /// Returns true once shutdown has been requested.
    pub fn is_shutdown(&self) -> bool { self.is_shutdown_flag.load(Ordering::Acquire) }

    /// Rotates the cancellation token for metadata workers.
    /// Existing workers are cancelled and removed so new tasks start with fresh runtime state.
    pub fn rotate_cancel_token(&self, cancel_token: CancellationToken) {
        let old_token = {
            let _guard = self.worker_lifecycle_lock.lock();
            if self.is_shutdown_flag.load(Ordering::Acquire) {
                self.workers.clear();
                cancel_token.cancel();
                return;
            }

            let old_token = self.cancel_token.swap(Arc::new(cancel_token));
            self.workers.clear();
            self.resolve_enqueue_suppressions.clear();
            self.enqueue_suppressions.clear();
            self.tmdb_source_markers.clear();
            self.enqueue_state_loaded_inputs.clear();
            self.enqueue_state_load_retry_at_ts.clear();
            old_token
        };
        old_token.cancel();
    }

    /// Acquire the exclusive gate for a foreground playlist update.
    /// While any handle is held, background workers wait before starting heavy metadata/probe steps.
    ///
    /// Updates running at the same time share one write guard: the first takes
    /// it, the rest get a handle to it, and it is released with the last handle.
    pub async fn acquire_update_pause_guard(&self) -> tuliprox_processing::metadata_sink::UpdatePauseGuard {
        let mut holder = self.update_pause_holder.lock().await;
        if let Some(guard) = holder.upgrade() {
            return guard;
        }
        let guard = std::sync::Arc::new(self.update_pause_gate.clone().write_owned().await);
        *holder = std::sync::Arc::downgrade(&guard);
        guard
    }

    pub(super) fn remove_worker_context_if_id(
        workers: &DashMap<Arc<str>, InputWorkerContext>,
        input_name: &Arc<str>,
        worker_id: u64,
    ) -> bool {
        workers.remove_if(input_name, |_, context| context.worker_id == worker_id).is_some()
    }

    /// Get the number of active workers (for monitoring/debugging)
    pub fn active_worker_count(&self) -> usize { self.workers.len() }
}

pub(super) struct InputWorker {
    pub(super) input_name: Arc<str>,
    pub(super) sender: mpsc::Sender<TaskKey>,
    pub(super) receiver: mpsc::Receiver<TaskKey>,
    pub(super) pending_tasks: Arc<DashMap<TaskKey, PendingTask>>,
    pub(super) pending_task_count: Arc<AtomicUsize>,
    pub(super) bound_ctx: Option<BoundMetadataUpdateCtx>,
    pub(super) update_pause_gate: Arc<RwLock<()>>,
    pub(super) cancel_token: CancellationToken,
    pub(super) batch_buffer: BatchResultCollector,
    pub(super) db_handles: HashMap<XtreamCluster, DbHandle>,
    pub(super) failed_clusters: HashSet<XtreamCluster>,
    pub(super) retry_states: HashMap<TaskKey, TaskRetryState>,
    pub(super) resolve_exhausted: HashMap<TaskKey, i64>,
    pub(super) last_cycle_completed_at_ts: Option<i64>,
    pub(super) metadata_retry_state_path: Option<PathBuf>,
    pub(super) metadata_retry_loaded: bool,
    pub(super) metadata_retry_load_retry_at_ts: Option<i64>,
    pub(super) last_retry_state_prune_at_ts: Option<i64>,
    // Shared with detached delayed requeue tasks spawned in `schedule_requeue_at`.
    // A plain HashMap cannot be moved safely into those `'static` tasks.
    pub(super) scheduled_requeues: Arc<DashMap<TaskKey, i64>>,
    // Cache of tasks that recently completed with no changes (Ok(None)).
    // Prevents repeated resolution of already-resolved items across playlist refreshes.
    // Stores the reason set so that tasks with new/different reasons are not wrongly skipped.
    pub(super) recently_completed_no_change: HashMap<TaskKey, (Instant, ResolveReasonSet)>,
    pub(super) resolve_enqueue_suppressions: Arc<DashMap<ScopedTaskKey, i64>>,
    pub(super) enqueue_suppressions: Arc<DashMap<(ScopedTaskKey, RetryDomain), i64>>,
    pub(super) tmdb_source_markers: Arc<DashMap<ScopedTaskKey, u64>>,
    pub(super) dirty_retry_state_keys: HashSet<TaskKey>,
    pub(super) queue_pause: Arc<super::queue_view::QueuePauseState>,
    pub(super) queue_stats: Arc<super::queue_view::QueueStatsState>,
    pub(super) queue_changed: Arc<super::queue_view::QueueChangeSignal>,
    /// Keys of pending tasks held back by a pause, in dequeue order. RAM
    /// bound: at most one entry per pending task of this input. The set
    /// mirrors the deque so a key parks only once.
    pub(super) parked: VecDeque<TaskKey>,
    pub(super) parked_set: HashSet<TaskKey>,
}

struct WorkerRunState {
    processed_vod_count: usize,
    processed_series_count: usize,
    last_queue_log_at: Instant,
    last_progress_log_at: Instant,
    queue_cycle_active: bool,
    cycle_had_changes: bool,
    // Tasks that burned through their retries this cycle. A cycle that
    // exhausts work is the only signal an operator gets that an input has
    // stopped resolving - `InputMetadataUpdatesCompleted` fires only when
    // something actually changed, so a permanently broken input would
    // otherwise emit a start and then nothing at all.
    cycle_failed_tasks: usize,
    cycle_last_error: Option<String>,
    consecutive_resolve_tasks: usize,
    runtime_settings: MetadataUpdateRuntimeSettings,
    last_runtime_settings_refresh_at: Instant,
    // Keep one prefetched task to minimize channel waits/lock churn.
    next_task: Option<(TaskKey, UpdateTask, u64)>,
}

impl WorkerRunState {
    fn new(runtime_settings: MetadataUpdateRuntimeSettings) -> Self {
        let now = Instant::now();
        Self {
            processed_vod_count: 0,
            processed_series_count: 0,
            last_queue_log_at: now,
            last_progress_log_at: now,
            queue_cycle_active: false,
            cycle_had_changes: false,
            cycle_failed_tasks: 0,
            cycle_last_error: None,
            consecutive_resolve_tasks: 0,
            runtime_settings,
            last_runtime_settings_refresh_at: now,
            next_task: None,
        }
    }

    fn reset_cycle(&mut self) {
        self.queue_cycle_active = false;
        self.processed_vod_count = 0;
        self.processed_series_count = 0;
        self.consecutive_resolve_tasks = 0;
        self.cycle_had_changes = false;
        self.cycle_failed_tasks = 0;
        self.cycle_last_error = None;
    }
}

enum RunLoopControl {
    Proceed,
    Continue,
    Break,
}

enum TmdbRetryCheck {
    Proceed { clear_tmdb_state: bool },
    Skip,
}

enum PersistRetryState {
    NoChange,
    Clear,
    Update(Box<TaskRetryState>),
}

struct TaskPostAction {
    remove_current_task: bool,
    apply_rate_limit: bool,
    schedule_requeue_at_ts: Option<i64>,
    metadata_persist_state: PersistRetryState,
}

enum TaskExecStep {
    Done(Box<TaskPostAction>),
    Continue,
    Break,
}

struct PreparedTask {
    task_for_execution: UpdateTask,
    skip_execution: bool,
    post_action: TaskPostAction,
}

impl InputWorker {
    pub(super) async fn run(mut self) {
        debug!("Metadata worker started for input {}", self.input_name);

        let input_name = self.input_name.clone();
        let bound_ctx = self.bound_ctx.clone();
        let runtime_settings = self.runtime_settings();
        self.ensure_metadata_retry_state_loaded(&input_name, bound_ctx.as_ref(), &runtime_settings).await;
        let mut state = WorkerRunState::new(runtime_settings);

        loop {
            let Some((current_key, current_task, current_generation)) =
                self.acquire_next_task(&mut state, &input_name, bound_ctx.as_ref()).await
            else {
                break;
            };
            if self.cancel_token.is_cancelled() {
                break;
            }
            match self
                .check_parked_gate(
                    &current_key,
                    current_generation,
                    &current_task,
                    &mut state,
                    &input_name,
                    bound_ctx.as_ref(),
                )
                .await
            {
                RunLoopControl::Proceed => {}
                RunLoopControl::Continue => continue,
                RunLoopControl::Break => break,
            }
            if !self.metadata_retry_loaded {
                self.ensure_metadata_retry_state_loaded(&input_name, bound_ctx.as_ref(), &state.runtime_settings).await;
            }
            let now_ts = chrono::Utc::now().timestamp();
            self.prune_retry_tracking_maps_if_needed(now_ts, &state.runtime_settings).await;
            self.start_cycle_if_needed(&mut state, &input_name, bound_ctx.as_ref(), now_ts);

            let current_retry_domain = Self::retry_domain_for_task(&current_task);
            let delay_secs = current_task.delay();
            let prepared = self.prepare_task_for_execution(
                &current_key,
                &current_task,
                now_ts,
                &input_name,
                &state.runtime_settings,
            );
            let post_action = if prepared.skip_execution {
                prepared.post_action
            } else {
                match self
                    .execute_prepared_task(
                        &current_key,
                        current_generation,
                        &current_task,
                        &prepared.task_for_execution,
                        now_ts,
                        &mut state,
                        &input_name,
                        bound_ctx.as_ref(),
                    )
                    .await
                {
                    TaskExecStep::Done(mut action) => {
                        if matches!(action.metadata_persist_state, PersistRetryState::NoChange) {
                            action.metadata_persist_state = prepared.post_action.metadata_persist_state;
                        }
                        *action
                    }
                    TaskExecStep::Continue => continue,
                    TaskExecStep::Break => break,
                }
            };

            if !self
                .finish_task_iteration(
                    &current_key,
                    current_generation,
                    current_retry_domain,
                    delay_secs,
                    post_action,
                    &mut state,
                    &input_name,
                    bound_ctx.as_ref(),
                )
                .await
            {
                break;
            }
        }

        // Final flush
        self.release_db_handles();
        if !self.batch_buffer.is_empty() {
            if let Some(_pause_guard) = self.wait_for_update_pause_window().await {
                Self::flush_batch_static(&input_name, bound_ctx.as_ref(), &mut self.batch_buffer).await;
            }
        }
        self.flush_dirty_retry_states().await;

        debug!("Metadata worker stopped for input {input_name}");
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_prepared_task(
        &mut self,
        current_key: &TaskKey,
        current_generation: u64,
        current_task: &UpdateTask,
        task_for_execution: &UpdateTask,
        now_ts: i64,
        state: &mut WorkerRunState,
        input_name: &Arc<str>,
        bound_ctx: Option<&BoundMetadataUpdateCtx>,
    ) -> TaskExecStep {
        debug!(
            "[Task] Executing task for input {}: {} (retry_domain={:?})",
            input_name,
            task_for_execution,
            Self::retry_domain_for_task(task_for_execution)
        );
        let task_result = {
            let Some(_pause_guard) = self.wait_for_update_pause_window().await else {
                return TaskExecStep::Break;
            };
            // A pause that landed during the wait still stops this
            // task: it has not run yet, so the gate parks it again.
            if self.gate_parked_task(current_key, current_generation, task_for_execution)
                != super::queue_view::QueuePauseGate::Run
            {
                return TaskExecStep::Continue;
            }
            Self::process_task_static(
                input_name,
                bound_ctx,
                task_for_execution,
                &mut self.batch_buffer,
                &mut self.db_handles,
                &mut self.failed_clusters,
            )
            .await
        };

        let post_action = match task_result {
            Ok(task_outcome) => {
                self.record_task_success(current_key, task_for_execution, task_outcome, now_ts, state, input_name)
            }
            Err(err) => self.record_task_error(
                current_key,
                current_task,
                task_for_execution,
                err.message(),
                now_ts,
                state,
                input_name,
            ),
        };
        TaskExecStep::Done(Box::new(post_action))
    }

    async fn acquire_next_task(
        &mut self,
        state: &mut WorkerRunState,
        input_name: &str,
        bound_ctx: Option<&BoundMetadataUpdateCtx>,
    ) -> Option<(TaskKey, UpdateTask, u64)> {
        if state.last_runtime_settings_refresh_at.elapsed()
            >= Duration::from_secs(RUNTIME_SETTINGS_REFRESH_INTERVAL_SECS)
        {
            state.runtime_settings = self.runtime_settings();
            state.last_runtime_settings_refresh_at = Instant::now();
        }
        let prefer_probe = state.consecutive_resolve_tasks >= state.runtime_settings.probe_fairness_resolve_burst;
        let task_data = if let Some(prefetched) = state.next_task.take() {
            if prefer_probe && Self::retry_domain_for_task(&prefetched.1) == RetryDomain::Resolve {
                if let Some(probe_task) = self.take_pending_probe_task_snapshot() {
                    state.next_task = Some(prefetched);
                    Some(probe_task)
                } else {
                    Some(prefetched)
                }
            } else {
                Some(prefetched)
            }
        } else if prefer_probe {
            if let Some(probe_task) = self.take_pending_probe_task_snapshot() {
                Some(probe_task)
            } else {
                self.wait_for_runnable_task(&state.runtime_settings).await
            }
        } else {
            self.wait_for_runnable_task(&state.runtime_settings).await
        };

        if task_data.is_none() && state.queue_cycle_active && !self.cancel_token.is_cancelled() {
            // An externally emptied queue (delete or ignore of the
            // last pending task) ends the wait without a final loop
            // pass: settle the cycle here so changes from earlier in
            // the cycle still publish. Cancellation keeps its path.
            self.flush_and_settle_cycle(
                input_name,
                bound_ctx,
                state.cycle_had_changes,
                state.cycle_failed_tasks,
                state.cycle_last_error.as_ref(),
            )
            .await;
        }
        task_data
    }

    async fn check_parked_gate(
        &mut self,
        current_key: &TaskKey,
        current_generation: u64,
        current_task: &UpdateTask,
        state: &mut WorkerRunState,
        input_name: &str,
        bound_ctx: Option<&BoundMetadataUpdateCtx>,
    ) -> RunLoopControl {
        // Pause gate: a paused task parks worker-locally so unpaused
        // kinds keep running; a deleted entry never runs.
        match self.gate_parked_task(current_key, current_generation, current_task) {
            super::queue_view::QueuePauseGate::Run => {
                self.unpark_key(current_key);
                RunLoopControl::Proceed
            }
            super::queue_view::QueuePauseGate::Parked => RunLoopControl::Continue,
            super::queue_view::QueuePauseGate::Gone => {
                // Deleting or ignoring the last pending task skips the
                // loop tail that settles a finished cycle. Settle here
                // when nothing remains; parked tasks stay pending and
                // keep the cycle open.
                if state.queue_cycle_active
                    && state.next_task.is_none()
                    && self.pending_tasks.is_empty()
                    && self.receiver.is_empty()
                    && self.scheduled_requeues.is_empty()
                {
                    if !self
                        .flush_and_settle_cycle(
                            input_name,
                            bound_ctx,
                            state.cycle_had_changes,
                            state.cycle_failed_tasks,
                            state.cycle_last_error.as_ref(),
                        )
                        .await
                    {
                        return RunLoopControl::Break;
                    }
                    state.reset_cycle();
                }
                RunLoopControl::Continue
            }
            super::queue_view::QueuePauseGate::Cancelled => RunLoopControl::Break,
        }
    }

    fn start_cycle_if_needed(
        &mut self,
        state: &mut WorkerRunState,
        input_name: &Arc<str>,
        bound_ctx: Option<&BoundMetadataUpdateCtx>,
        now_ts: i64,
    ) {
        if state.queue_cycle_active {
            return;
        }
        // First entry of a new processing cycle.
        state.queue_cycle_active = true;
        state.cycle_had_changes = false;
        state.cycle_failed_tasks = 0;
        state.cycle_last_error = None;
        state.processed_vod_count = 0;
        state.processed_series_count = 0;
        state.last_progress_log_at = Instant::now();
        // Emit queue logs promptly for the new cycle.
        state.last_queue_log_at = Instant::now()
            .checked_sub(state.runtime_settings.queue_log_interval + Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        if let Some(ctx) = bound_ctx {
            ctx.events.emit(EventMessage::InputMetadataUpdatesStarted(input_name.clone()));
        }
        if self
            .last_cycle_completed_at_ts
            .is_some_and(|last| now_ts.saturating_sub(last) >= state.runtime_settings.resolve_exhaustion_reset_gap_secs)
        {
            self.resolve_exhausted.clear();
        }
        debug!("Background metadata update queue has entries for input {input_name}; starting processing");
    }

    fn prepare_task_for_execution(
        &mut self,
        current_key: &TaskKey,
        current_task: &UpdateTask,
        now_ts: i64,
        input_name: &Arc<str>,
        runtime_settings: &MetadataUpdateRuntimeSettings,
    ) -> PreparedTask {
        let mut task_for_execution = current_task.clone();
        let mut post_action = TaskPostAction {
            remove_current_task: false,
            apply_rate_limit: false,
            schedule_requeue_at_ts: None,
            metadata_persist_state: PersistRetryState::NoChange,
        };

        if Self::is_resolve_task(&task_for_execution) && self.resolve_exhausted.contains_key(current_key) {
            debug!(
                "[Metadata-Task] Skipping task (resolve exhausted) for input {}: {} (reset window: {}s)",
                input_name, task_for_execution, runtime_settings.resolve_exhaustion_reset_gap_secs
            );
            self.scheduled_requeues.remove(current_key);
            post_action.remove_current_task = true;
            return PreparedTask { task_for_execution, skip_execution: true, post_action };
        }

        // Skip tasks that recently completed with no changes (already resolved in DB).
        // Only skip when the incoming reason set exactly matches the cached reason set.
        if self.should_skip_recent_no_change_task(current_key, &task_for_execution, runtime_settings) {
            debug!(
                "[Metadata-Task] Skipping task (recently completed with no changes) for input {input_name}: {task_for_execution}",
            );
            post_action.remove_current_task = true;
            return PreparedTask { task_for_execution, skip_execution: true, post_action };
        }

        let clear_tmdb_state =
            match self.evaluate_tmdb_retry_state(current_key, &mut task_for_execution, now_ts, input_name) {
                TmdbRetryCheck::Proceed { clear_tmdb_state } => clear_tmdb_state,
                TmdbRetryCheck::Skip => {
                    self.scheduled_requeues.remove(current_key);
                    post_action.remove_current_task = true;
                    return PreparedTask { task_for_execution, skip_execution: true, post_action };
                }
            };

        let active_retry_domain = Self::retry_domain_for_task(&task_for_execution);
        // An ignore recorded after the task passed the enqueue check
        // lives only in the shared map until the next persist.
        let live_ignore_until_ts = self
            .enqueue_suppressions
            .get(&(ScopedTaskKey::new(input_name.clone(), current_key.clone()), active_retry_domain))
            .map(|entry| *entry)
            .filter(|until_ts| *until_ts > now_ts);
        let (skip_execution, clear_active_retry_state) = if let Some(ignored_until_ts) = live_ignore_until_ts {
            debug!(
                "[Metadata-Task] Skipping task (queue ignore) for input {input_name}: {task_for_execution} (ignored_until={ignored_until_ts})"
            );
            self.scheduled_requeues.remove(current_key);
            post_action.remove_current_task = true;
            (true, false)
        } else {
            self.evaluate_active_retry_state(
                current_key,
                &task_for_execution,
                active_retry_domain,
                now_ts,
                input_name,
                &mut post_action,
            )
        };
        if clear_active_retry_state || clear_tmdb_state {
            post_action.metadata_persist_state = match self.clear_expired_retry_states(
                current_key,
                active_retry_domain,
                clear_active_retry_state,
                clear_tmdb_state,
                now_ts,
            ) {
                Some(cleared) => PersistRetryState::Update(Box::new(cleared)),
                None => PersistRetryState::Clear,
            };
        }

        PreparedTask { task_for_execution, skip_execution, post_action }
    }

    fn evaluate_tmdb_retry_state(
        &self,
        current_key: &TaskKey,
        task_for_execution: &mut UpdateTask,
        now_ts: i64,
        input_name: &str,
    ) -> TmdbRetryCheck {
        let Some(tmdb_state) = self.retry_states.get(current_key).and_then(|bundle| bundle.get(RetryDomain::Tmdb))
        else {
            return TmdbRetryCheck::Proceed { clear_tmdb_state: false };
        };
        let task_has_tmdb_reason = Self::task_has_tmdb_reason(task_for_execution);
        let source_unchanged = tmdb_state.source_last_modified.is_some()
            && tmdb_state.source_last_modified == Self::task_source_last_modified(task_for_execution);
        if source_unchanged && task_has_tmdb_reason {
            if let Some(stripped_task) = Self::strip_tmdb_reasons(task_for_execution) {
                debug!(
                    "[Task] TMDB/date unchanged for input {}: {}, continuing with non-TMDB reasons (last_modified={:?})",
                    input_name,
                    task_for_execution,
                    tmdb_state.source_last_modified
                );
                *task_for_execution = stripped_task;
                return TmdbRetryCheck::Proceed { clear_tmdb_state: false };
            }
            debug!(
                "[Metadata-Task] Skipping task (TMDB/date unresolved and source unchanged) for input {}: {} (last_modified={:?})",
                input_name,
                task_for_execution,
                tmdb_state.source_last_modified
            );
            return TmdbRetryCheck::Skip;
        }
        if task_has_tmdb_reason {
            if let Some(cooldown_until_ts) = tmdb_state.cooldown_until_ts {
                if now_ts < cooldown_until_ts {
                    if let Some(stripped_task) = Self::strip_tmdb_reasons(task_for_execution) {
                        debug!(
                            "[Task] TMDB cooldown active for input {}: {}, continuing with non-TMDB reasons (cooldown_until={}, remaining={}s)",
                            input_name,
                            task_for_execution,
                            cooldown_until_ts,
                            cooldown_until_ts.saturating_sub(now_ts)
                        );
                        *task_for_execution = stripped_task;
                        return TmdbRetryCheck::Proceed { clear_tmdb_state: false };
                    }
                    debug!(
                        "[Metadata-Task] Skipping task (TMDB-only in cooldown) for input {}: {} (cooldown_until={}, remaining={}s)",
                        input_name,
                        task_for_execution,
                        cooldown_until_ts,
                        cooldown_until_ts.saturating_sub(now_ts)
                    );
                    return TmdbRetryCheck::Skip;
                }
                return TmdbRetryCheck::Proceed { clear_tmdb_state: true };
            }
        }
        TmdbRetryCheck::Proceed { clear_tmdb_state: false }
    }

    fn evaluate_active_retry_state(
        &mut self,
        current_key: &TaskKey,
        task_for_execution: &UpdateTask,
        active_retry_domain: RetryDomain,
        now_ts: i64,
        input_name: &str,
        post_action: &mut TaskPostAction,
    ) -> (bool, bool) {
        let Some(active_state) = self.retry_states.get(current_key).and_then(|bundle| bundle.get(active_retry_domain))
        else {
            return (false, false);
        };
        if let Some(ignored_until_ts) =
            active_state.ignored_until_ts.filter(|ignored_until_ts| *ignored_until_ts > now_ts)
        {
            debug!(
                "[Metadata-Task] Skipping task (queue ignore) for input {}: {} (ignored_until={}, remaining={}s)",
                input_name,
                task_for_execution,
                ignored_until_ts,
                ignored_until_ts.saturating_sub(now_ts)
            );
            self.scheduled_requeues.remove(current_key);
            post_action.remove_current_task = true;
            return (true, false);
        }
        let mut clear_active_retry_state = false;
        if let Some(cooldown_until_ts) = active_state.cooldown_until_ts {
            if now_ts < cooldown_until_ts {
                let cooldown_label = if active_retry_domain == RetryDomain::Probe { "probe" } else { "resolve" };
                debug!(
                    "[Metadata-Task] Skipping task ({} cooldown) for input {}: {} (cooldown_until={}, remaining={}s)",
                    cooldown_label,
                    input_name,
                    task_for_execution,
                    cooldown_until_ts,
                    cooldown_until_ts.saturating_sub(now_ts)
                );
                self.scheduled_requeues.remove(current_key);
                post_action.remove_current_task = true;
                return (true, false);
            }
            clear_active_retry_state = true;
        }
        if active_state.next_allowed_at_ts > now_ts {
            debug!(
                "[Task] Deferring task (retry backoff) for input {}: {} (next_allowed_at={}, wait={}s, attempts={})",
                input_name,
                task_for_execution,
                active_state.next_allowed_at_ts,
                active_state.next_allowed_at_ts.saturating_sub(now_ts),
                active_state.attempts
            );
            post_action.schedule_requeue_at_ts = Some(active_state.next_allowed_at_ts);
            return (true, clear_active_retry_state);
        }
        (false, clear_active_retry_state)
    }

    fn clear_expired_retry_states(
        &mut self,
        current_key: &TaskKey,
        active_retry_domain: RetryDomain,
        clear_active_retry_state: bool,
        clear_tmdb_state: bool,
        now_ts: i64,
    ) -> Option<TaskRetryState> {
        let mut should_remove_retry_entry = false;
        let mut state_after_clear: Option<TaskRetryState> = None;

        if let Some(state_bundle) = self.retry_states.get_mut(current_key) {
            if clear_active_retry_state {
                state_bundle.clear_domain(active_retry_domain);
            }
            if clear_tmdb_state {
                state_bundle.clear_domain(RetryDomain::Tmdb);
            }
            if state_bundle.is_empty() {
                should_remove_retry_entry = true;
            } else {
                state_bundle.touch(now_ts);
                state_after_clear = Some(state_bundle.clone());
            }
        }

        if should_remove_retry_entry {
            self.retry_states.remove(current_key);
        }
        if clear_active_retry_state && active_retry_domain == RetryDomain::Resolve {
            self.clear_resolve_enqueue_suppression(current_key);
        }
        if clear_tmdb_state {
            self.clear_tmdb_source_marker(current_key);
        }
        state_after_clear
    }

    fn record_task_success(
        &mut self,
        current_key: &TaskKey,
        task_for_execution: &UpdateTask,
        task_outcome: super::task_processing::ProcessTaskOutcome,
        now_ts: i64,
        state: &mut WorkerRunState,
        input_name: &str,
    ) -> TaskPostAction {
        self.queue_stats.record_processed();
        if Self::is_vod_task_key(current_key) {
            state.processed_vod_count += 1;
        } else if Self::is_series_task_key(current_key) {
            state.processed_series_count += 1;
        }
        let trigger_playlist_update =
            Self::should_trigger_playlist_update_for_task(task_for_execution, task_outcome.task_changed);
        state.cycle_had_changes |= trigger_playlist_update;
        debug!(
            "[Metadata-Task] Task succeeded for input {input_name}: {task_for_execution} (changed={}, trigger_playlist_update={}, tmdb_pending={}, probe_pending={})",
            task_outcome.task_changed,
            trigger_playlist_update,
            task_outcome.tmdb_pending,
            task_outcome.probe_pending
        );

        let active_retry_domain = Self::retry_domain_for_task(task_for_execution);
        let metadata_persist_state = self.update_retry_state_on_success(
            current_key,
            task_for_execution,
            active_retry_domain,
            task_outcome.tmdb_pending,
            now_ts,
            &state.runtime_settings,
            input_name,
        );

        self.resolve_exhausted.remove(current_key);
        if active_retry_domain == RetryDomain::Resolve {
            self.clear_resolve_enqueue_suppression(current_key);
        }
        self.scheduled_requeues.remove(current_key);

        // Cache tasks that completed with no changes to skip redundant re-resolution.
        if !task_outcome.task_changed
            && Self::is_resolve_task(task_for_execution)
            && !task_outcome.tmdb_pending
            && !task_outcome.probe_pending
        {
            let reasons = Self::task_reason(task_for_execution);
            debug!(
                "[Task] Caching no-change result for input {}: {} (reasons={}, ttl={}s)",
                input_name, task_for_execution, reasons, state.runtime_settings.no_change_cache_ttl_secs
            );
            self.recently_completed_no_change.insert(current_key.clone(), (Instant::now(), reasons));
            // Set producer-side enqueue suppression so that future playlist
            // processing cycles do not re-queue this task during the TTL.
            let suppressed_until_ts = now_ts
                .saturating_add(i64::try_from(state.runtime_settings.no_change_cache_ttl_secs).unwrap_or(i64::MAX));
            self.set_resolve_enqueue_suppression(current_key, suppressed_until_ts);
        } else {
            self.recently_completed_no_change.remove(current_key);
        }

        if state.last_progress_log_at.elapsed() >= state.runtime_settings.progress_log_interval {
            // current_key is removed from pending_tasks later in this loop iteration;
            // subtract it here so "remaining" reflects the post-success queue size.
            let (mut remaining_vod, mut remaining_series) = Self::queue_resolve_counts(&self.pending_tasks);
            if Self::is_vod_task_key(current_key) {
                remaining_vod = remaining_vod.saturating_sub(1);
            } else if Self::is_series_task_key(current_key) {
                remaining_series = remaining_series.saturating_sub(1);
            }

            let total_vod = state.processed_vod_count.saturating_add(remaining_vod);
            let total_series = state.processed_series_count.saturating_add(remaining_series);
            let resolved_total = state.processed_vod_count.saturating_add(state.processed_series_count);
            let total_resolve = total_vod.saturating_add(total_series);

            info!("Background metadata update: {resolved_total} / {total_resolve} resolved for input {input_name} (vod: {}/{total_vod}, series: {}/{total_series})", state.processed_vod_count, state.processed_series_count);
            state.last_progress_log_at = Instant::now();
        }

        TaskPostAction {
            remove_current_task: true,
            apply_rate_limit: true,
            schedule_requeue_at_ts: None,
            metadata_persist_state,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_retry_state_on_success(
        &mut self,
        current_key: &TaskKey,
        task_for_execution: &UpdateTask,
        active_retry_domain: RetryDomain,
        tmdb_pending: bool,
        now_ts: i64,
        runtime_settings: &MetadataUpdateRuntimeSettings,
        input_name: &str,
    ) -> PersistRetryState {
        let task_has_tmdb_reason = Self::task_has_tmdb_reason(task_for_execution);
        let task_source_last_modified = Self::task_source_last_modified(task_for_execution);
        let mut should_remove_retry_entry = false;
        let mut clear_tmdb_marker = false;
        let mut state_after_success: Option<TaskRetryState> = None;

        if let Some(state_bundle) = self.retry_states.get_mut(current_key) {
            state_bundle.clear_domain(active_retry_domain);
            if task_has_tmdb_reason {
                if tmdb_pending {
                    let cooldown_until_ts = now_ts.saturating_add(runtime_settings.tmdb_cooldown_secs);
                    let tmdb_state = state_bundle.get_mut_or_insert(RetryDomain::Tmdb);
                    tmdb_state.attempts = 0;
                    tmdb_state.next_allowed_at_ts = cooldown_until_ts;
                    tmdb_state.cooldown_until_ts = Some(cooldown_until_ts);
                    tmdb_state.last_error = Some("TMDB lookup completed without matching result".to_string());
                    tmdb_state.source_last_modified = task_source_last_modified;
                    debug!(
                        "[Metadata-Task] TMDB resolve produced no match (existing retry state), entering cooldown for input {}: {} (cooldown_until={}, cooldown_duration={}s)",
                        input_name,
                        task_for_execution,
                        cooldown_until_ts,
                        runtime_settings.tmdb_cooldown_secs
                    );
                } else {
                    state_bundle.clear_domain(RetryDomain::Tmdb);
                    clear_tmdb_marker = true;
                }
            }

            if state_bundle.is_empty() {
                should_remove_retry_entry = true;
            } else {
                state_bundle.touch(now_ts);
                state_after_success = Some(state_bundle.clone());
            }
        } else if task_has_tmdb_reason && tmdb_pending {
            let cooldown_until_ts = now_ts.saturating_add(runtime_settings.tmdb_cooldown_secs);
            let state_bundle = TaskRetryState {
                resolve: None,
                probe: None,
                tmdb: Some(RetryState {
                    attempts: 0,
                    next_allowed_at_ts: cooldown_until_ts,
                    cooldown_until_ts: Some(cooldown_until_ts),
                    last_error: Some("TMDB lookup completed without matching result".to_string()),
                    source_last_modified: task_source_last_modified,
                    ignored_until_ts: None,
                }),
                updated_at_ts: now_ts.max(1),
            };
            self.retry_states.insert(current_key.clone(), state_bundle.clone());
            state_after_success = Some(state_bundle);
            debug!(
                "[Metadata-Task] TMDB resolve produced no match (new retry state), entering cooldown for input {}: {} (cooldown_until={}, cooldown_duration={}s)",
                input_name,
                task_for_execution,
                cooldown_until_ts,
                runtime_settings.tmdb_cooldown_secs
            );
        } else if task_has_tmdb_reason {
            self.clear_tmdb_source_marker(current_key);
        }

        if should_remove_retry_entry {
            self.retry_states.remove(current_key);
        }
        if clear_tmdb_marker {
            self.clear_tmdb_source_marker(current_key);
        }
        if tmdb_pending {
            if let Some(source_last_modified) = task_source_last_modified {
                self.set_tmdb_source_marker(current_key, source_last_modified);
            } else {
                self.clear_tmdb_source_marker(current_key);
            }
        }
        if should_remove_retry_entry {
            PersistRetryState::Clear
        } else if let Some(state_after_success) = state_after_success {
            PersistRetryState::Update(Box::new(state_after_success))
        } else {
            PersistRetryState::NoChange
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_task_error(
        &mut self,
        current_key: &TaskKey,
        current_task: &UpdateTask,
        task_for_execution: &UpdateTask,
        error_message: &str,
        now_ts: i64,
        state: &mut WorkerRunState,
        input_name: &str,
    ) -> TaskPostAction {
        if Self::is_permanent_not_found_error(error_message) {
            return self.record_permanent_not_found_error(
                current_key,
                task_for_execution,
                error_message,
                now_ts,
                &state.runtime_settings,
                input_name,
            );
        }
        if Self::is_transient_worker_error(error_message) {
            if error_message == TASK_ERR_UPDATE_IN_PROGRESS {
                // Drop cached readers quickly so foreground writer can progress.
                self.release_db_handles();
            }
            let retry_delay_secs = Self::compute_retry_delay_secs(current_task.delay(), &state.runtime_settings);
            let retry_delay_i64 = i64::try_from(retry_delay_secs).unwrap_or(i64::MAX);
            debug!(
                "[Metadata-Task] Task deferred (transient error) for input {input_name}: {task_for_execution} (retry_in={retry_delay_secs}s, error={error_message})"
            );
            return TaskPostAction {
                remove_current_task: false,
                apply_rate_limit: false,
                schedule_requeue_at_ts: Some(now_ts.saturating_add(retry_delay_i64)),
                metadata_persist_state: PersistRetryState::NoChange,
            };
        }
        self.record_retryable_task_error(current_key, task_for_execution, error_message, now_ts, state, input_name)
    }

    fn record_permanent_not_found_error(
        &mut self,
        current_key: &TaskKey,
        task_for_execution: &UpdateTask,
        error_message: &str,
        now_ts: i64,
        runtime_settings: &MetadataUpdateRuntimeSettings,
        input_name: &str,
    ) -> TaskPostAction {
        self.queue_stats.record_failed();
        debug!(
            "[Task] Task failed with permanent not-found for input {input_name}: {task_for_execution} (error={error_message})"
        );
        let retry_domain = Self::retry_domain_for_task(task_for_execution);
        self.scheduled_requeues.remove(current_key);
        let (max_attempts, cooldown_duration) = if retry_domain == RetryDomain::Probe {
            (runtime_settings.max_attempts_probe, runtime_settings.probe_cooldown_secs)
        } else {
            (runtime_settings.max_attempts_resolve, runtime_settings.resolve_exhaustion_reset_gap_secs)
        };
        let cooldown_until_ts = now_ts.saturating_add(cooldown_duration);
        let state_bundle_after_update = {
            let state_bundle = self.retry_states.entry(current_key.clone()).or_default();
            let retry_state = state_bundle.get_mut_or_insert(retry_domain);
            retry_state.attempts = max_attempts;
            retry_state.next_allowed_at_ts = cooldown_until_ts;
            retry_state.cooldown_until_ts = Some(cooldown_until_ts);
            retry_state.last_error = Some(error_message.to_string());
            state_bundle.touch(now_ts);
            state_bundle.clone()
        };
        if retry_domain == RetryDomain::Probe {
            debug!(
                "[Metadata-Task] Probe task entering cooldown after permanent not-found for input {input_name}: {task_for_execution} (cooldown_until={cooldown_until_ts}, cooldown_duration={cooldown_duration}s)"
            );
        } else {
            self.set_resolve_enqueue_suppression(current_key, cooldown_until_ts);
            self.resolve_exhausted.insert(current_key.clone(), now_ts);
            debug!(
                "[Metadata-Task] Resolve task entering cooldown after permanent not-found for input {input_name}: {task_for_execution} (cooldown_until={cooldown_until_ts}, cooldown_duration={cooldown_duration}s, error={error_message})"
            );
        }
        TaskPostAction {
            remove_current_task: true,
            apply_rate_limit: false,
            schedule_requeue_at_ts: None,
            metadata_persist_state: PersistRetryState::Update(Box::new(state_bundle_after_update)),
        }
    }

    fn record_retryable_task_error(
        &mut self,
        current_key: &TaskKey,
        task_for_execution: &UpdateTask,
        error_message: &str,
        now_ts: i64,
        state: &mut WorkerRunState,
        input_name: &str,
    ) -> TaskPostAction {
        let retry_domain = Self::retry_domain_for_task(task_for_execution);
        let max_attempts = if retry_domain == RetryDomain::Probe {
            state.runtime_settings.max_attempts_probe
        } else {
            state.runtime_settings.max_attempts_resolve
        };

        let (state_after_update, state_bundle_after_update) = {
            let state_bundle = self.retry_states.entry(current_key.clone()).or_default();
            let state_after_update = {
                let retry_state = state_bundle.get_mut_or_insert(retry_domain);
                retry_state.attempts = retry_state.attempts.saturating_add(1);
                retry_state.last_error = Some(error_message.to_string());

                if retry_state.attempts < max_attempts {
                    let backoff_secs = if retry_domain == RetryDomain::Probe {
                        Self::compute_probe_retry_backoff_secs(retry_state.attempts, &state.runtime_settings)
                    } else {
                        Self::compute_resolve_retry_backoff_secs(
                            task_for_execution.delay(),
                            retry_state.attempts,
                            &state.runtime_settings,
                        )
                    };
                    let backoff_i64 = i64::try_from(backoff_secs).unwrap_or(i64::MAX);
                    retry_state.next_allowed_at_ts = now_ts.saturating_add(backoff_i64);
                    retry_state.cooldown_until_ts = None;
                } else if retry_domain == RetryDomain::Probe {
                    retry_state.cooldown_until_ts =
                        Some(now_ts.saturating_add(state.runtime_settings.probe_cooldown_secs));
                    retry_state.next_allowed_at_ts = retry_state.cooldown_until_ts.unwrap_or(now_ts);
                }
                retry_state.clone()
            };
            state_bundle.touch(now_ts);

            (state_after_update, state_bundle.clone())
        };

        let attempts = state_after_update.attempts;
        if attempts < max_attempts {
            if retry_domain == RetryDomain::Resolve {
                self.set_resolve_enqueue_suppression(current_key, state_after_update.next_allowed_at_ts);
            }
            debug!(
                "[Metadata-Task] Task failed, scheduling retry for input {}: {} (attempt={}/{}, next_allowed_at={}, backoff={}s, error={})",
                input_name,
                task_for_execution,
                attempts,
                max_attempts,
                state_after_update.next_allowed_at_ts,
                state_after_update.next_allowed_at_ts.saturating_sub(now_ts),
                error_message
            );
            return TaskPostAction {
                remove_current_task: false,
                apply_rate_limit: false,
                schedule_requeue_at_ts: Some(state_after_update.next_allowed_at_ts),
                metadata_persist_state: PersistRetryState::Update(Box::new(state_bundle_after_update)),
            };
        }

        self.record_retryable_task_exhausted(
            current_key,
            task_for_execution,
            retry_domain,
            &state_after_update,
            state_bundle_after_update,
            max_attempts,
            error_message,
            now_ts,
            state,
            input_name,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_retryable_task_exhausted(
        &mut self,
        current_key: &TaskKey,
        task_for_execution: &UpdateTask,
        retry_domain: RetryDomain,
        state_after_update: &RetryState,
        state_bundle_after_update: TaskRetryState,
        max_attempts: u8,
        error_message: &str,
        now_ts: i64,
        state: &mut WorkerRunState,
        input_name: &str,
    ) -> TaskPostAction {
        let attempts = state_after_update.attempts;
        self.queue_stats.record_failed();
        state.cycle_failed_tasks = state.cycle_failed_tasks.saturating_add(1);
        state.cycle_last_error = Some(sanitize_sensitive_info(error_message).into_owned());
        self.scheduled_requeues.remove(current_key);

        let persist_bundle = if retry_domain == RetryDomain::Probe {
            let cooldown_until =
                state_after_update.cooldown_until_ts.map_or_else(|| "none".to_string(), |ts| ts.to_string());
            debug!(
                "Metadata-[Task] Probe task exhausted (max attempts reached) for input {}: {} (attempts={}/{}, cooldown_until={}, error={})",
                input_name, task_for_execution, state_after_update.attempts, max_attempts, cooldown_until, error_message
            );
            state_bundle_after_update
        } else {
            let cooldown_until_ts = now_ts.saturating_add(state.runtime_settings.resolve_exhaustion_reset_gap_secs);
            let state_bundle_after_update = {
                let state_bundle = self.retry_states.entry(current_key.clone()).or_default();
                let retry_state = state_bundle.get_mut_or_insert(RetryDomain::Resolve);
                retry_state.attempts = max_attempts;
                retry_state.next_allowed_at_ts = cooldown_until_ts;
                retry_state.cooldown_until_ts = Some(cooldown_until_ts);
                retry_state.last_error = Some(error_message.to_string());
                state_bundle.touch(now_ts);
                state_bundle.clone()
            };
            self.set_resolve_enqueue_suppression(current_key, cooldown_until_ts);
            self.resolve_exhausted.insert(current_key.clone(), now_ts);
            debug!(
                "[Metadata-Task] Resolve task exhausted (max attempts reached) for input {}: {} (attempts={}/{}, cooldown_duration={}s, error={})",
                input_name,
                task_for_execution,
                attempts,
                max_attempts,
                state.runtime_settings.resolve_exhaustion_reset_gap_secs,
                error_message
            );
            state_bundle_after_update
        };

        TaskPostAction {
            remove_current_task: true,
            apply_rate_limit: false,
            schedule_requeue_at_ts: None,
            metadata_persist_state: PersistRetryState::Update(Box::new(persist_bundle)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_task_iteration(
        &mut self,
        current_key: &TaskKey,
        current_generation: u64,
        current_retry_domain: RetryDomain,
        delay_secs: u16,
        post_action: TaskPostAction,
        state: &mut WorkerRunState,
        input_name: &Arc<str>,
        bound_ctx: Option<&BoundMetadataUpdateCtx>,
    ) -> bool {
        match post_action.metadata_persist_state {
            PersistRetryState::NoChange => {}
            PersistRetryState::Clear => {
                self.dirty_retry_state_keys.insert(current_key.clone());
                self.persist_metadata_retry_state(current_key, None).await;
            }
            PersistRetryState::Update(retry_state) => {
                self.dirty_retry_state_keys.insert(current_key.clone());
                self.persist_metadata_retry_state(current_key, Some(&retry_state)).await;
            }
        }

        // Check and flush batch
        if self.batch_buffer.should_flush() {
            self.release_db_handles();
            let Some(_pause_guard) = self.wait_for_update_pause_window().await else {
                return false;
            };
            Self::flush_batch_static(input_name, bound_ctx, &mut self.batch_buffer).await;
        }

        if let Some(retry_at_ts) = post_action.schedule_requeue_at_ts {
            debug!(
                "[Task] Scheduling requeue for input {}: {:?} (retry_at_ts={}, in={}s)",
                input_name,
                current_key,
                retry_at_ts,
                retry_at_ts.saturating_sub(chrono::Utc::now().timestamp())
            );
            self.schedule_requeue_at(current_key.clone(), retry_at_ts);
        }

        if post_action.remove_current_task {
            self.finalize_processed_task_success(current_key, current_generation, input_name);
        }

        if post_action.apply_rate_limit {
            // Rate limiting
            if delay_secs > 0 && self.pause_between_tasks(Duration::from_secs(u64::from(delay_secs))).await {
                return false;
            }
        }

        if current_retry_domain == RetryDomain::Resolve {
            state.consecutive_resolve_tasks = state.consecutive_resolve_tasks.saturating_add(1);
        } else {
            state.consecutive_resolve_tasks = 0;
        }

        self.check_prefetch_and_settle_cycle(state, input_name, bound_ctx).await
    }

    async fn check_prefetch_and_settle_cycle(
        &mut self,
        state: &mut WorkerRunState,
        input_name: &Arc<str>,
        bound_ctx: Option<&BoundMetadataUpdateCtx>,
    ) -> bool {
        // Try to get the next task immediately to keep locks open.
        // Ignore phantom signals (channel key without pending map entry).
        if state.next_task.is_none() {
            if self.cancel_token.is_cancelled() {
                return false;
            }
            state.next_task = self.prefetch_next_task();
        }

        let channel_has_work = state.next_task.is_some() || !self.receiver.is_empty();
        let queue_completely_empty =
            !channel_has_work && self.pending_tasks.is_empty() && self.scheduled_requeues.is_empty();

        // Avoid O(n) queue scans per task; report queue status periodically.
        if (channel_has_work || !self.pending_tasks.is_empty())
            && state.last_queue_log_at.elapsed() >= state.runtime_settings.queue_log_interval
        {
            let queue_counts = Self::queue_resolve_counts(&self.pending_tasks);
            debug!("In queue to resolve vod: {}, series: {} (input: {input_name})", queue_counts.0, queue_counts.1);
            state.last_queue_log_at = Instant::now();
        }

        // If no immediate work is available, flush buffered results now even when delayed retries remain pending.
        if !channel_has_work && !self.batch_buffer.is_empty() {
            self.release_db_handles();
            let Some(_pause_guard) = self.wait_for_update_pause_window().await else {
                return false;
            };
            Self::flush_batch_static(input_name, bound_ctx, &mut self.batch_buffer).await;
        }

        if state.queue_cycle_active && queue_completely_empty {
            if !self
                .flush_and_settle_cycle(
                    input_name,
                    bound_ctx,
                    state.cycle_had_changes,
                    state.cycle_failed_tasks,
                    state.cycle_last_error.as_ref(),
                )
                .await
            {
                return false;
            }
            state.reset_cycle();
        }
        true
    }

    /// Flushes buffered results and settles a finished cycle: the
    /// completion event fires when the cycle changed metadata, and the
    /// failure event alongside it when tasks exhausted their retries.
    /// Returns false when the update pause window closed through
    /// cancellation; the caller then stops without settling.
    pub(super) async fn flush_and_settle_cycle(
        &mut self,
        input_name: &str,
        bound_ctx: Option<&BoundMetadataUpdateCtx>,
        cycle_had_changes: bool,
        cycle_failed_tasks: usize,
        cycle_last_error: Option<&String>,
    ) -> bool {
        if !self.batch_buffer.is_empty() {
            self.release_db_handles();
            let Some(_pause_guard) = self.wait_for_update_pause_window().await else {
                return false;
            };
            Self::flush_batch_static(input_name, bound_ctx, &mut self.batch_buffer).await;
        }
        self.last_cycle_completed_at_ts = Some(chrono::Utc::now().timestamp());
        if cycle_had_changes {
            info!("All pending metadata resolves completed for input {input_name} (with changes)");
            if let Some(ctx) = bound_ctx {
                ctx.events.emit(EventMessage::InputMetadataUpdatesCompleted(Arc::from(input_name)));
            }
        } else {
            debug!(
                "All pending metadata resolves completed for input {input_name} (no changes, skipping playlist update trigger)"
            );
        }
        // Reported alongside the completion rather than instead of it:
        // a cycle can both produce changes and exhaust tasks, and
        // suppressing the completion would also suppress the playlist
        // update it triggers.
        if cycle_failed_tasks > 0 {
            warn!(
                "Metadata update cycle for input {input_name} exhausted {cycle_failed_tasks} task(s) without resolving them"
            );
            if let Some(ctx) = bound_ctx {
                ctx.events.emit(EventMessage::InputMetadataUpdatesFailed(MetadataUpdateFailure::new(
                    Arc::from(input_name),
                    cycle_failed_tasks,
                    cycle_had_changes,
                    cycle_last_error.cloned(),
                )));
            }
        }
        true
    }

    /// Fills the prefetch slot. A runnable parked task wins over channel
    /// keys, so resumed work keeps its parked-before-channel order.
    pub(super) fn prefetch_next_task(&mut self) -> Option<(TaskKey, UpdateTask, u64)> {
        if let Some(snapshot) = self.take_runnable_parked_task() {
            return Some(snapshot);
        }
        let mut channel_open = true;
        match self.drain_channel_park_paused(&mut channel_open) {
            super::queue_view::ChannelDrain::Task(snapshot) => Some(snapshot),
            super::queue_view::ChannelDrain::Cancelled | super::queue_view::ChannelDrain::Drained => None,
        }
    }

    /// Waits for the next runnable task. Parked keys promote before new
    /// channel keys. With nothing runnable the worker parks on a select
    /// over the channel, the resume signal, the next scheduled requeue
    /// deadline and shutdown; the idle timeout only ends a fully empty
    /// queue.
    pub(super) async fn wait_for_runnable_task(
        &mut self,
        runtime_settings: &MetadataUpdateRuntimeSettings,
    ) -> Option<(TaskKey, UpdateTask, u64)> {
        let mut waited_deadline_ts: Option<i64> = None;
        loop {
            if self.cancel_token.is_cancelled() {
                return None;
            }
            // Register the resume signal before re-checking conditions, so
            // a resume landing between the checks and the select still wakes.
            let queue_pause = Arc::clone(&self.queue_pause);
            let mut notified = queue_pause.resume_notified();
            if self.cancel_token.is_cancelled() {
                return None;
            }
            if let Some(snapshot) = self.take_runnable_parked_task() {
                return Some(snapshot);
            }

            // Fast path: drain immediate signals until we find a runnable
            // task. Paused keys park directly in channel order.
            let mut channel_open = true;
            match self.drain_channel_park_paused(&mut channel_open) {
                super::queue_view::ChannelDrain::Task(snapshot) => return Some(snapshot),
                super::queue_view::ChannelDrain::Cancelled => return None,
                super::queue_view::ChannelDrain::Drained => {}
            }
            if self.cancel_token.is_cancelled() {
                return None;
            }
            // The drain may park a key that is runnable right away (for
            // example after a merge changed its generation); no signal wakes
            // the wait below for it.
            if let Some(snapshot) = self.take_runnable_parked_task() {
                return Some(snapshot);
            }

            // When idle, release read handles to avoid writer starvation.
            self.release_db_handles();

            let now_ts = chrono::Utc::now().timestamp();
            let next_deadline_ts = self.scheduled_requeues.iter().map(|entry| *entry.value()).min();
            // A deadline already waited for stays pending: its sender task
            // delivers the key through the channel arm instead of spinning.
            let mut deadline_fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
                match next_deadline_ts {
                    Some(deadline_ts) if deadline_ts > now_ts && waited_deadline_ts != Some(deadline_ts) => {
                        let delay_secs = u64::try_from(deadline_ts.saturating_sub(now_ts)).unwrap_or(u64::MAX);
                        Box::pin(tokio::time::sleep(Duration::from_secs(delay_secs)))
                    }
                    _ => Box::pin(std::future::pending()),
                };
            let idle_secs = runtime_settings.worker_idle_timeout_secs.max(1);

            tokio::select! {
                biased;
                () = self.cancel_token.cancelled() => return None,
                () = &mut notified => {},
                res = self.receiver.recv(), if channel_open => {
                    match res {
                        Some(key) => {
                            if self.cancel_token.is_cancelled() {
                                return None;
                            }
                            if let Some(snapshot) = self.load_task_snapshot(key) {
                                match self.gate_parked_task(&snapshot.0, snapshot.2, &snapshot.1) {
                                    super::queue_view::QueuePauseGate::Run => return Some(snapshot),
                                    super::queue_view::QueuePauseGate::Parked
                                    | super::queue_view::QueuePauseGate::Gone => {
                                        match self.drain_channel_park_paused(&mut channel_open) {
                                            super::queue_view::ChannelDrain::Task(task) => return Some(task),
                                            super::queue_view::ChannelDrain::Cancelled => return None,
                                            super::queue_view::ChannelDrain::Drained => {}
                                        }
                                    }
                                    super::queue_view::QueuePauseGate::Cancelled => return None,
                                }
                            }
                        }
                        None => return None,
                    }
                }
                () = deadline_fut.as_mut() => {
                    waited_deadline_ts = next_deadline_ts;
                }
                () = tokio::time::sleep(Duration::from_secs(idle_secs)) => {
                    if self.pending_tasks.is_empty()
                        && self.receiver.is_empty()
                        && self.scheduled_requeues.is_empty()
                        && MetadataUpdateManager::close_pending_task_count(&self.pending_task_count)
                    {
                        self.receiver.close();
                        return None;
                    }
                }
            }
        }
    }

    async fn wait_for_update_pause_window(&mut self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        if let Ok(guard) = self.update_pause_gate.clone().try_read_owned() {
            return Some(guard);
        }

        // Foreground writer is active or queued. Release cached handles before waiting to avoid AB-BA patterns.
        self.release_db_handles();
        tokio::select! {
            () = self.cancel_token.cancelled() => None,
            guard = self.update_pause_gate.clone().read_owned() => {
                Some(guard)
            }
        }
    }

    pub(super) fn release_db_handles(&mut self) {
        if !self.db_handles.is_empty() {
            self.db_handles.clear();
        }
        if !self.failed_clusters.is_empty() {
            self.failed_clusters.clear();
        }
    }

    /// Waits before the next request and answers whether the worker was stopped. The read locks are given back
    /// first, or details that a viewer asks for could not be stored until the whole batch is through.
    pub(super) async fn pause_between_tasks(&mut self, duration: Duration) -> bool {
        self.db_handles.clear();
        Self::sleep_or_cancel(&self.cancel_token, duration).await
    }

    async fn sleep_or_cancel(cancel_token: &CancellationToken, duration: Duration) -> bool {
        tokio::select! {
            () = cancel_token.cancelled() => true,
            () = tokio::time::sleep(duration) => false,
        }
    }

    // Three associated functions generated by the `collect_virtual_updates!`
    // macro below. The macro body walks a single `BatchResultCollector` field
    // and builds a `HashMap<virtual_id, &Props>` of pending per-virtual updates.
    collect_virtual_updates!(collect_vod_virtual_updates, vod, VideoStreamProperties, PlaylistItemType::Video);
    collect_virtual_updates!(
        collect_series_virtual_updates,
        series,
        SeriesStreamProperties,
        PlaylistItemType::SeriesInfo
    );
    collect_virtual_updates!(collect_live_virtual_updates, live, LiveStreamProperties, PlaylistItemType::Live);

    apply_cascade_updates!(apply_vod_cascade_updates, VideoStreamProperties, XtreamCluster::Video, Video, "VOD");
    apply_cascade_updates!(
        apply_series_cascade_updates,
        SeriesStreamProperties,
        XtreamCluster::Series,
        Series,
        "Series"
    );
    apply_cascade_updates!(apply_live_cascade_updates, LiveStreamProperties, XtreamCluster::Live, Live, "Live");
}
