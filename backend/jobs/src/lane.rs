use crate::{
    clock::now_ms,
    executor::ProgressSink,
    state::{Effects, LaneState, Start},
    JobAccepted, JobActionError, JobContext, JobEventSink, JobExecutor, JobOutcome, JobRejection, JobRequest, JobStore,
    JobSubmitOutcome, LaneSettings,
};
use log::{debug, error, warn};
use shared::model::{JobChange, JobDto, JobLaneDto, JobLaneMetricsDto};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::Duration,
};
use tokio::{
    sync::{oneshot, watch, Notify},
    task::JoinError,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// Resolves once a job reaches a terminal state.
pub type JobWait = Pin<Box<dyn Future<Output = Option<JobDto>> + Send>>;

/// Resolves once a lane's background persistence loops finish draining.
pub type JobFlush = Pin<Box<dyn Future<Output = ()> + Send>>;
/// Resolves with the outcome of a write.
pub type JobWrite = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// What the API layer needs from a lane, without its payload type.
pub trait LaneHandle: Send + Sync {
    fn name(&self) -> &str;
    fn snapshot(&self) -> JobLaneDto;
    fn metrics(&self) -> JobLaneMetricsDto;
    fn job(&self, id: &str) -> Option<JobDto>;
    /// Removes a waiting job, or asks a running one to stop. Returns the job as it is now.
    fn cancel(&self, id: &str) -> Result<JobDto, JobActionError>;
    /// Cancels `id` only if `source` owns it and no other requester is recorded.
    fn cancel_for_source(&self, id: &str, source: &shared::model::JobSourceDto) -> Result<JobDto, JobActionError>;
    /// Moves a waiting job to the front of the queue.
    fn promote(&self, id: &str) -> Result<JobDto, JobActionError>;
    /// Queues a finished job again as a new job of `source`; see [`JobActionError::NotRetryable`].
    fn retry(&self, id: &str, source: shared::model::JobSourceDto) -> Result<JobAccepted, JobActionError>;
    /// Forgets every finished job, here and on disk. Returns how many there were.
    fn clear_history(&self) -> usize;
    fn settings(&self) -> LaneSettings;
    /// Records that `source` waits on this waiting or running job too (a merged
    /// or reused request), so it can read the job as its own.
    fn add_requester(&self, id: &str, source: &shared::model::JobSourceDto) -> Option<JobDto>;
    /// Applies new settings at once; a higher `max_parallel` starts waiting jobs straight away.
    fn reconfigure(&self, settings: LaneSettings);
    /// Starts dispatching on a lane created with [`JobLane::start_paused`].
    fn resume(&self);
    /// Holds waiting jobs back until told otherwise, also across a restart; running jobs go on.
    /// [`Self::flush`] waits until the change is stored.
    fn set_paused(&self, paused: bool);
    /// Whether [`Self::set_paused`] holds the lane; a startup that is not done yet does not count.
    fn is_paused(&self) -> bool;
    /// Refuses new jobs and stops starting waiting ones. Running jobs are left to finish.
    fn shutdown(&self);
    /// Waits for pending queue and history writes to finish after [`Self::shutdown`].
    fn flush(&self) -> JobFlush;
    /// Waits until the queue and the pause asked for so far were written, or reports why not. A failed write is
    /// tried again in the background.
    fn pending_written(&self) -> JobWrite;
}

/// The last write that was tried.
#[derive(Default)]
struct Written {
    generation: u64,
    error: Option<String>,
}

struct LaneInner<X: JobExecutor> {
    name: String,
    executor: Arc<X>,
    state: Mutex<LaneState<X::Payload>>,
    events: Arc<dyn JobEventSink>,
    store: Arc<dyn JobStore>,
    wake: Notify,
    /// Bumped whenever the waiting jobs change; the pending loop writes the newest set.
    persist: watch::Sender<u64>,
    /// The last write of `persist`.
    persist_saved: watch::Sender<Written>,
    /// Bumped whenever the history changes; the history loop writes the newest one.
    history_persist: watch::Sender<u64>,
    /// The last write of `history_persist`.
    history_saved: watch::Sender<Written>,
    /// False while the lane starts paused: nothing runs and nothing is written until resumed.
    dispatch_ready: watch::Sender<bool>,
    shutdown: CancellationToken,
    /// Callers of [`JobLane::wait_for`] or [`JobLane::submit_and_wait`], by job id.
    waiters: Mutex<HashMap<String, Vec<oneshot::Sender<JobDto>>>>,
}

impl<X: JobExecutor> LaneInner<X> {
    fn waiters(&self) -> MutexGuard<'_, HashMap<String, Vec<oneshot::Sender<JobDto>>>> {
        self.waiters.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn state(&self) -> MutexGuard<'_, LaneState<X::Payload>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Carries out what a state change asked for. Never called with the lock held.
    fn apply(&self, effects: Effects) {
        let finished = effects.events.iter().any(|event| event.change == JobChange::Finished);
        for event in effects.events {
            if event.change == JobChange::Finished {
                if let Some(waiters) = self.waiters().remove(&event.job.id) {
                    for waiter in waiters {
                        let _ = waiter.send(event.job.clone());
                    }
                }
            }
            self.events.job_changed(event);
        }
        if finished {
            self.history_persist.send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        if effects.persist {
            self.persist.send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        if effects.wake {
            self.wake.notify_one();
        }
    }

    fn finish(&self, id: &str, outcome: JobOutcome, retry: Option<X::Payload>) {
        let effects = self.state().finish(id, outcome, retry, Instant::now(), now_ms());
        self.apply(effects);
    }
}

impl<X: JobExecutor> ProgressSink for LaneInner<X> {
    fn report_progress(&self, id: &str, progress: String) {
        let effects = self.state().progress(id, progress);
        self.apply(effects);
    }
}

/// One named queue running jobs of one executor.
pub struct JobLane<X: JobExecutor> {
    inner: Arc<LaneInner<X>>,
}

impl<X: JobExecutor> Clone for JobLane<X> {
    fn clone(&self) -> Self { Self { inner: Arc::clone(&self.inner) } }
}

impl<X: JobExecutor> JobLane<X> {
    /// Creates the lane, restores its persisted jobs and starts its dispatcher.
    ///
    /// Must be called inside a Tokio runtime.
    pub async fn start(
        name: impl Into<String>,
        executor: X,
        settings: LaneSettings,
        events: Arc<dyn JobEventSink>,
        store: Arc<dyn JobStore>,
    ) -> Self {
        Self::start_with_mode(name, executor, settings, events, store, false).await
    }

    /// Creates the lane and restores its persisted jobs without starting dispatch
    /// until [`LaneHandle::resume`] is called.
    pub async fn start_paused(
        name: impl Into<String>,
        executor: X,
        settings: LaneSettings,
        events: Arc<dyn JobEventSink>,
        store: Arc<dyn JobStore>,
    ) -> Self {
        Self::start_with_mode(name, executor, settings, events, store, true).await
    }

    async fn start_with_mode(
        name: impl Into<String>,
        executor: X,
        settings: LaneSettings,
        events: Arc<dyn JobEventSink>,
        store: Arc<dyn JobStore>,
        paused: bool,
    ) -> Self {
        let name = name.into();
        let held = load_paused(&store, &name).await;
        let persisted = if settings.persist_pending || held { load(&store, &name).await } else { Some(Vec::new()) };
        let executor = Arc::new(executor);
        let history = if settings.persist_history { load_history(&store, &name).await } else { Some(Vec::new()) };
        let sync_pending = persisted.is_some();
        let sync_history = history.is_some();
        let mut state = LaneState::new(name.clone(), settings);
        if held {
            log::info!("Lane {name} is still paused; its jobs wait until it is resumed");
            let _ = state.set_paused(true, Instant::now());
        }
        if let Some(history) = history {
            state.restore_history(history);
        }
        let restored = persisted
            .map_or(0, |persisted| state.restore(persisted, |value| executor.decode(value), Instant::now(), now_ms()));
        if restored > 0 {
            log::info!("Restored {restored} waiting job(s) of lane {name}");
        }
        let (persist, persist_rx) = watch::channel(0);
        let (history_persist, history_rx) = watch::channel(0);
        let (dispatch_ready, dispatch_ready_rx) = watch::channel(!paused);
        let inner = Arc::new(LaneInner {
            name,
            executor,
            state: Mutex::new(state),
            events,
            store,
            wake: Notify::new(),
            persist,
            persist_saved: watch::Sender::default(),
            history_persist,
            history_saved: watch::Sender::default(),
            dispatch_ready,
            shutdown: CancellationToken::new(),
            waiters: Mutex::new(HashMap::new()),
        });
        // Bring the store in line with what was restored, or clear a file left
        // behind by a run that persisted when this one does not. Skip when the
        // initial read failed so an unreadable file is not deleted on startup. A paused lane
        // writes only once resumed, so a startup that fails keeps the files as they were.
        if sync_pending {
            inner.persist.send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        if sync_history {
            inner.history_persist.send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        tokio::spawn(dispatch(Arc::clone(&inner), dispatch_ready_rx));
        tokio::spawn(store_loop(Arc::clone(&inner), StoreKind::Pending, persist_rx));
        tokio::spawn(store_loop(Arc::clone(&inner), StoreKind::History, history_rx));
        Self { inner }
    }

    /// Queues a job, folds it into an identical waiting one, or refuses it.
    pub fn submit(&self, request: JobRequest<X::Payload>) -> Result<JobAccepted, JobRejection> {
        let result = self.inner.state().submit(request, Instant::now(), now_ms());
        match result {
            Ok((accepted, effects)) => {
                self.inner.apply(effects);
                Ok(accepted)
            }
            Err(rejection) => {
                debug!("Lane {} refused a job: {}", self.inner.name, rejection.message());
                Err(rejection)
            }
        }
    }

    /// Like [`Self::submit`], and registers a completion receiver under the state lock so
    /// completion is delivered even when `history_size` is zero or a reused run ends at once.
    pub fn submit_and_wait(&self, request: JobRequest<X::Payload>) -> Result<(JobAccepted, JobWait), JobRejection> {
        self.submit_waiting(request, false)
    }

    /// Like [`Self::submit_and_wait`], but a paused lane refuses the request: for callers that
    /// cannot wait until somebody resumes the lane.
    pub fn submit_and_wait_unless_paused(
        &self,
        request: JobRequest<X::Payload>,
    ) -> Result<(JobAccepted, JobWait), JobRejection> {
        self.submit_waiting(request, true)
    }

    fn submit_waiting(
        &self,
        request: JobRequest<X::Payload>,
        refuse_paused: bool,
    ) -> Result<(JobAccepted, JobWait), JobRejection> {
        let (result, receiver) = {
            let mut state = self.inner.state();
            // Checked under the lock that queues, so a pause cannot slip in between.
            let submitted = if refuse_paused && state.is_paused() {
                Err(state.rejection(shared::model::JobRejectReason::Paused))
            } else {
                state.submit(request, Instant::now(), now_ms())
            };
            match submitted {
                Ok((accepted, effects)) => {
                    let (sender, receiver) = oneshot::channel();
                    self.inner.waiters().entry(accepted.id.clone()).or_default().push(sender);
                    (Ok((accepted, effects)), Some(receiver))
                }
                Err(rejection) => (Err(rejection), None),
            }
        };
        match result {
            Ok((accepted, effects)) => {
                self.inner.apply(effects);
                Ok((accepted, futures_wait(receiver)))
            }
            Err(rejection) => {
                debug!("Lane {} refused a job: {}", self.inner.name, rejection.message());
                Err(rejection)
            }
        }
    }

    /// Queues a job unless a waiting or running job already holds one of its resources:
    /// then nothing is queued and the covering job's id is returned in [`JobSubmitOutcome::CoveredBy`].
    ///
    /// The check, optional requester recording, and queueing happen under one lock, so a job
    /// queued or finished meanwhile cannot slip in between.
    pub fn submit_unless_active(
        &self,
        request: JobRequest<X::Payload>,
        add_requester_on_skip: bool,
    ) -> Result<JobSubmitOutcome, JobRejection> {
        let result = self.inner.state().submit_unless_active(request, add_requester_on_skip, Instant::now(), now_ms());
        match result {
            Ok((outcome, effects)) => {
                self.inner.apply(effects);
                Ok(outcome)
            }
            Err(rejection) => {
                debug!("Lane {} refused a job: {}", self.inner.name, rejection.message());
                Err(rejection)
            }
        }
    }

    /// Stops dispatching and awaits the final queue and history writes.
    pub async fn shutdown_and_flush(&self) {
        LaneHandle::shutdown(self);
        LaneHandle::flush(self).await;
    }

    /// Recomputes the resources of every waiting job, for when what they depend
    /// on changed. A job whose set shrank may start at once.
    pub fn refresh_resources(&self, resources: impl Fn(&X::Payload) -> crate::JobResources) {
        let effects = self.inner.state().refresh_resources(|payload| Some(resources(payload)));
        self.inner.apply(effects);
    }

    /// Re-runs the executor's [`JobExecutor::prepare`] for every waiting job, for
    /// when what it depends on changed; a job whose set shrank may start at once.
    pub fn refresh(&self) {
        let executor = &self.inner.executor;
        let effects = self.inner.state().refresh_resources(|payload| executor.prepare(payload));
        self.inner.apply(effects);
    }

    /// The executor this lane runs, for callers that build payloads from its state.
    #[must_use]
    pub fn executor(&self) -> &X { &self.inner.executor }

    /// Resolves with the finished job once it reaches a terminal state.
    ///
    /// Resolves at once for a job already in the history, and with `None` for an
    /// id the lane does not know or once the lane is dropped.
    pub fn wait_for(&self, id: &str) -> impl std::future::Future<Output = Option<JobDto>> + Send + 'static {
        let receiver = {
            // Checked and registered under the state lock: `finish` updates the
            // state under it and notifies waiters after releasing it, so a job
            // either is terminal here or will notify this waiter.
            let state = self.inner.state();
            match state.job(id) {
                None => None,
                Some(job) if job.state.is_terminal() => return futures_ready(Some(job)),
                Some(_) => {
                    let (sender, receiver) = oneshot::channel();
                    self.inner.waiters().entry(id.to_string()).or_default().push(sender);
                    Some(receiver)
                }
            }
        };
        futures_wait(receiver)
    }
}

fn futures_ready(job: Option<JobDto>) -> JobWait { Box::pin(std::future::ready(job)) }

fn futures_wait(receiver: Option<oneshot::Receiver<JobDto>>) -> JobWait {
    Box::pin(async move {
        match receiver {
            Some(receiver) => receiver.await.ok(),
            None => None,
        }
    })
}

async fn load(store: &Arc<dyn JobStore>, name: &str) -> Option<Vec<crate::PersistedJob>> {
    let store = Arc::clone(store);
    let lane = name.to_string();
    match tokio::task::spawn_blocking(move || store.load(&lane)).await {
        Ok(Ok(jobs)) => Some(jobs),
        Ok(Err(err)) => {
            error!("Could not read the persisted jobs of lane {name}; starting with an empty queue: {err}");
            None
        }
        Err(err) => {
            error!("Reading the persisted jobs of lane {name} panicked: {err}");
            None
        }
    }
}

/// Whether the lane starts paused. An unreadable mark counts as paused: the stored jobs are then kept, and
/// someone can resume the lane.
async fn load_paused(store: &Arc<dyn JobStore>, name: &str) -> bool {
    let store = Arc::clone(store);
    let lane = name.to_string();
    match tokio::task::spawn_blocking(move || store.load_paused(&lane)).await {
        Ok(Ok(paused)) => paused,
        Ok(Err(err)) => {
            error!("Could not read whether lane {name} is paused; it stays paused until it is resumed: {err}");
            true
        }
        Err(err) => {
            error!("Reading whether lane {name} is paused panicked; it stays paused until it is resumed: {err}");
            true
        }
    }
}

async fn load_history(store: &Arc<dyn JobStore>, name: &str) -> Option<Vec<JobDto>> {
    let store = Arc::clone(store);
    let lane = name.to_string();
    match tokio::task::spawn_blocking(move || store.load_history(&lane)).await {
        Ok(Ok(jobs)) => Some(jobs),
        Ok(Err(err)) => {
            error!("Could not read the job history of lane {name}; starting with an empty one: {err}");
            None
        }
        Err(err) => {
            error!("Reading the job history of lane {name} panicked: {err}");
            None
        }
    }
}

/// Starts jobs as slots free up and expires the ones that waited too long.
async fn dispatch<X: JobExecutor>(inner: Arc<LaneInner<X>>, mut ready: watch::Receiver<bool>) {
    if !*ready.borrow() {
        tokio::select! {
            biased;
            () = inner.shutdown.cancelled() => return,
            res = ready.wait_for(|&started| started) => {
                if res.is_err() {
                    return;
                }
            }
        }
    }
    loop {
        let (starts, effects, next_expiry) = {
            let mut state = inner.state();
            let now = Instant::now();
            let at = now_ms();
            let mut effects = state.expire(now, at);
            effects.merge(state.check_deadlines(now));
            let executor = &inner.executor;
            let (starts, started) = state
                .take_startable_with_clock(&mut || (Instant::now(), now_ms()), &mut |payload| {
                    executor.prepare(payload)
                });
            effects.merge(started);
            // Waking ourselves would spin; the loop re-checks before waiting anyway.
            effects.wake = false;
            (starts, effects, state.next_deadline(now))
        };
        inner.apply(effects);
        for start in starts {
            spawn_job(&inner, start);
        }
        tokio::select! {
            biased;
            () = inner.shutdown.cancelled() => break,
            () = inner.wake.notified() => {}
            () = sleep_until(next_expiry) => {}
        }
    }
    debug!("Lane {} stopped dispatching", inner.name);
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn spawn_job<X: JobExecutor>(inner: &Arc<LaneInner<X>>, start: Start<X::Payload>) {
    let Start { id, payload, cancel } = start;
    let sink: Arc<dyn ProgressSink> = Arc::clone(inner) as Arc<dyn ProgressSink>;
    let progress: Weak<dyn ProgressSink> = Arc::downgrade(&sink);
    drop(sink);
    let ctx = JobContext::new(id.clone(), cancel, progress);
    let executor = Arc::clone(&inner.executor);
    // Kept aside before the run consumes the payload: what a retry or a retry-from-history runs.
    let retry = executor.retry_payload(&payload);
    let lane = Arc::clone(inner);
    tokio::spawn(async move {
        // The executor runs on a task of its own so a panic inside it is
        // reported as a failed job instead of leaving the slot taken forever.
        let run = tokio::spawn(async move { executor.run(payload, ctx).await });
        let outcome = match run.await {
            Ok(outcome) => outcome,
            Err(err) if err.is_panic() => {
                error!("Job {id} of lane {} panicked", lane.name);
                JobOutcome::failed("The job panicked")
            }
            Err(_) => JobOutcome::cancelled(),
        };
        lane.finish(&id, outcome, retry);
    });
}

/// Pause before a failed write is tried again. It doubles with each failure up to the longest one.
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LONGEST_RETRY: Duration = Duration::from_secs(60);

async fn save_pending_once<X: JobExecutor>(inner: &LaneInner<X>) -> Result<(), String> {
    let (jobs, paused) = {
        let state = inner.state();
        (state.persisted(|payload| inner.executor.encode(payload)), state.is_paused())
    };
    let store = Arc::clone(&inner.store);
    let lane = inner.name.clone();
    // The mark never stands without the jobs it holds: written after them, removed before them.
    let write = move || {
        if paused {
            store.save(&lane, &jobs)?;
            store.save_paused(&lane, true)
        } else {
            let unmarked = store.save_paused(&lane, false);
            store.save(&lane, &jobs).and(unmarked)
        }
    };
    outcome(tokio::task::spawn_blocking(write).await)
}

async fn save_history_once<X: JobExecutor>(inner: &LaneInner<X>) -> Result<(), String> {
    let jobs = inner.state().history_for_store();
    let store = Arc::clone(&inner.store);
    let lane = inner.name.clone();
    outcome(tokio::task::spawn_blocking(move || store.save_history(&lane, &jobs)).await)
}

fn outcome(result: Result<std::io::Result<()>, JoinError>) -> Result<(), String> {
    result.map_err(|err| err.to_string())?.map_err(|err| err.to_string())
}

#[derive(Clone, Copy)]
enum StoreKind {
    Pending,
    History,
}

/// Writes the newest waiting jobs or history whenever they change, coalescing bursts.
///
/// Waits for the lane to be resumed first. It keeps running after shutdown, so a job that
/// finishes while the server stops still reaches the history; [`LaneHandle::flush`] waits for it.
async fn store_loop<X: JobExecutor>(inner: Arc<LaneInner<X>>, kind: StoreKind, mut changes: watch::Receiver<u64>) {
    let mut ready = inner.dispatch_ready.subscribe();
    if ready.wait_for(|&ready| ready).await.is_err() {
        return;
    }
    let (saved, what) = match kind {
        StoreKind::Pending => (&inner.persist_saved, "waiting jobs"),
        StoreKind::History => (&inner.history_saved, "job history"),
    };
    let mut retry = FIRST_RETRY;
    loop {
        let generation = *changes.borrow_and_update();
        let due = {
            let last = saved.borrow();
            last.generation != generation || last.error.is_some()
        };
        let mut failed = false;
        if due {
            let error = match kind {
                StoreKind::Pending => save_pending_once(&inner).await,
                StoreKind::History => save_history_once(&inner).await,
            }
            .err();
            if let Some(err) = &error {
                warn!("Could not persist the {what} of lane {}, trying again: {err}", inner.name);
                failed = true;
            }
            saved.send_replace(Written { generation, error });
        }
        let changed = changes.changed();
        let open = if failed {
            let pause = retry;
            retry = (retry * 2).min(LONGEST_RETRY);
            tokio::time::timeout(pause, changed).await.unwrap_or(Ok(()))
        } else {
            retry = FIRST_RETRY;
            changed.await
        };
        if open.is_err() {
            return;
        }
    }
}

/// Whether generation `saved` is `wanted` or newer; generations wrap.
pub(crate) const fn reached(saved: u64, wanted: u64) -> bool { saved.wrapping_sub(wanted) < u64::MAX / 2 }

/// Resolves once the writes asked for up to now were tried; at once on a lane never resumed.
fn written(ready: bool, wanted: u64, saved: &watch::Sender<Written>) -> JobWrite {
    let mut saved = saved.subscribe();
    Box::pin(async move {
        if !ready {
            return Ok(());
        }
        let result = match saved.wait_for(|last| reached(last.generation, wanted)).await {
            Ok(last) => last.error.clone().map_or(Ok(()), Err),
            Err(_) => Ok(()),
        };
        result
    })
}

impl<X: JobExecutor> LaneHandle for JobLane<X> {
    fn name(&self) -> &str { &self.inner.name }

    fn snapshot(&self) -> JobLaneDto { self.inner.state().snapshot() }

    fn metrics(&self) -> JobLaneMetricsDto { self.inner.state().metrics() }

    fn job(&self, id: &str) -> Option<JobDto> { self.inner.state().job(id) }

    fn cancel(&self, id: &str) -> Result<JobDto, JobActionError> {
        let result = self.inner.state().cancel(id, now_ms());
        result.map(|(job, effects)| {
            self.inner.apply(effects);
            job
        })
    }

    fn cancel_for_source(&self, id: &str, source: &shared::model::JobSourceDto) -> Result<JobDto, JobActionError> {
        let result = self.inner.state().cancel_for_source(id, source, now_ms());
        result.map(|(job, effects)| {
            self.inner.apply(effects);
            job
        })
    }

    fn promote(&self, id: &str) -> Result<JobDto, JobActionError> {
        let result = self.inner.state().promote(id);
        result.map(|(job, effects)| {
            self.inner.apply(effects);
            job
        })
    }

    fn retry(&self, id: &str, source: shared::model::JobSourceDto) -> Result<JobAccepted, JobActionError> {
        let executor = &self.inner.executor;
        let result =
            self.inner.state().retry_with(id, source, Instant::now(), now_ms(), |payload| executor.restamp(payload));
        result.map(|(accepted, effects)| {
            self.inner.apply(effects);
            accepted
        })
    }

    fn clear_history(&self) -> usize {
        let mut state = self.inner.state();
        let cleared = state.clear_history();
        self.inner.history_persist.send_modify(|generation| *generation = generation.wrapping_add(1));
        cleared
    }

    fn settings(&self) -> LaneSettings { self.inner.state().settings().clone() }

    fn add_requester(&self, id: &str, source: &shared::model::JobSourceDto) -> Option<JobDto> {
        let (dto, effects) = self.inner.state().add_requester(id, source)?;
        self.inner.apply(effects);
        Some(dto)
    }

    fn reconfigure(&self, settings: LaneSettings) {
        let effects = self.inner.state().reconfigure(settings);
        self.inner.apply(effects);
        // History size or persistence may have changed what is kept.
        self.inner.history_persist.send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    fn resume(&self) { self.inner.dispatch_ready.send_replace(true); }

    fn set_paused(&self, paused: bool) {
        let effects = self.inner.state().set_paused(paused, Instant::now());
        self.inner.apply(effects);
    }

    fn is_paused(&self) -> bool { self.inner.state().is_paused() }

    fn shutdown(&self) {
        self.inner.state().close();
        self.inner.shutdown.cancel();
    }

    fn flush(&self) -> JobFlush {
        let ready = *self.inner.dispatch_ready.borrow();
        let pending = written(ready, *self.inner.persist.borrow(), &self.inner.persist_saved);
        let history = written(ready, *self.inner.history_persist.borrow(), &self.inner.history_saved);
        Box::pin(async move {
            // A failure is logged where it happens. Waiting for a better one could hold the shutdown forever.
            let _ = pending.await;
            let _ = history.await;
        })
    }

    fn pending_written(&self) -> JobWrite {
        let ready = *self.inner.dispatch_ready.borrow();
        written(ready, *self.inner.persist.borrow(), &self.inner.persist_saved)
    }
}
