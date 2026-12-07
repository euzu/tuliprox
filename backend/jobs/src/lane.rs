use crate::{
    clock::now_ms,
    executor::ProgressSink,
    state::{Effects, LaneState, Start},
    JobAccepted, JobActionError, JobContext, JobEventSink, JobExecutor, JobOutcome, JobRejection, JobRequest, JobStore,
    LaneSettings,
};
use log::{debug, error, warn};
use shared::model::{JobChange, JobDto, JobLaneDto, JobLaneMetricsDto};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};
use tokio::{
    sync::{oneshot, watch, Notify},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// What the API layer needs from a lane, without its payload type.
pub trait LaneHandle: Send + Sync {
    fn name(&self) -> &str;
    fn snapshot(&self) -> JobLaneDto;
    fn metrics(&self) -> JobLaneMetricsDto;
    fn job(&self, id: &str) -> Option<JobDto>;
    /// Removes a waiting job, or asks a running one to stop. Returns the job as it is now.
    fn cancel(&self, id: &str) -> Result<JobDto, JobActionError>;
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
    /// Refuses new jobs and stops starting waiting ones. Running jobs are left to finish.
    fn shutdown(&self);
}

struct LaneInner<X: JobExecutor> {
    name: String,
    executor: Arc<X>,
    state: Mutex<LaneState<X::Payload>>,
    events: Arc<dyn JobEventSink>,
    store: Arc<dyn JobStore>,
    wake: Notify,
    persist: watch::Sender<u64>,
    /// Bumped whenever the history changes; the history loop writes the newest one.
    history_persist: watch::Sender<u64>,
    shutdown: CancellationToken,
    /// Callers of [`JobLane::wait_for`], by job id.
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
        let name = name.into();
        let persisted = if settings.persist_pending { load(&store, &name).await } else { Vec::new() };
        let executor = Arc::new(executor);
        let history = if settings.persist_history { load_history(&store, &name).await } else { Vec::new() };
        let mut state = LaneState::new(name.clone(), settings);
        state.restore_history(history);
        let restored = state.restore(persisted, |value| executor.decode(value), Instant::now(), now_ms());
        if restored > 0 {
            log::info!("Restored {restored} waiting job(s) of lane {name}");
        }
        let (persist, persist_rx) = watch::channel(0);
        let (history_persist, history_rx) = watch::channel(0);
        let inner = Arc::new(LaneInner {
            name,
            executor,
            state: Mutex::new(state),
            events,
            store,
            wake: Notify::new(),
            persist,
            history_persist,
            shutdown: CancellationToken::new(),
            waiters: Mutex::new(HashMap::new()),
        });
        // Bring the store in line with what was restored, or clear a file left
        // behind by a run that persisted when this one does not.
        inner.persist.send_modify(|generation| *generation = generation.wrapping_add(1));
        // Likewise for the history: drop a file kept by a run that persisted it when this one does not.
        inner.history_persist.send_modify(|generation| *generation = generation.wrapping_add(1));
        tokio::spawn(dispatch(Arc::clone(&inner)));
        tokio::spawn(persist_loop(Arc::clone(&inner), persist_rx));
        tokio::spawn(history_loop(Arc::clone(&inner), history_rx));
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

    /// Queues a job unless a waiting or running job already holds one of its resources:
    /// then nothing is queued and the answer is `Ok(None)`.
    ///
    /// The check and the queueing happen under one lock, so a job queued meanwhile
    /// by someone else cannot slip in between.
    pub fn submit_unless_active(&self, request: JobRequest<X::Payload>) -> Result<Option<JobAccepted>, JobRejection> {
        let result = self.inner.state().submit_unless_active(request, Instant::now(), now_ms());
        match result {
            Ok(Some((accepted, effects))) => {
                self.inner.apply(effects);
                Ok(Some(accepted))
            }
            Ok(None) => Ok(None),
            Err(rejection) => {
                debug!("Lane {} refused a job: {}", self.inner.name, rejection.message());
                Err(rejection)
            }
        }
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

type JobWait = std::pin::Pin<Box<dyn std::future::Future<Output = Option<JobDto>> + Send>>;

fn futures_ready(job: Option<JobDto>) -> JobWait { Box::pin(std::future::ready(job)) }

fn futures_wait(receiver: Option<oneshot::Receiver<JobDto>>) -> JobWait {
    Box::pin(async move {
        match receiver {
            Some(receiver) => receiver.await.ok(),
            None => None,
        }
    })
}

async fn load(store: &Arc<dyn JobStore>, name: &str) -> Vec<crate::PersistedJob> {
    let store = Arc::clone(store);
    let lane = name.to_string();
    match tokio::task::spawn_blocking(move || store.load(&lane)).await {
        Ok(Ok(jobs)) => jobs,
        Ok(Err(err)) => {
            error!("Could not read the persisted jobs of lane {name}; starting with an empty queue: {err}");
            Vec::new()
        }
        Err(err) => {
            error!("Reading the persisted jobs of lane {name} panicked: {err}");
            Vec::new()
        }
    }
}

async fn load_history(store: &Arc<dyn JobStore>, name: &str) -> Vec<JobDto> {
    let store = Arc::clone(store);
    let lane = name.to_string();
    match tokio::task::spawn_blocking(move || store.load_history(&lane)).await {
        Ok(Ok(jobs)) => jobs,
        Ok(Err(err)) => {
            error!("Could not read the job history of lane {name}; starting with an empty one: {err}");
            Vec::new()
        }
        Err(err) => {
            error!("Reading the job history of lane {name} panicked: {err}");
            Vec::new()
        }
    }
}

/// Starts jobs as slots free up and expires the ones that waited too long.
async fn dispatch<X: JobExecutor>(inner: Arc<LaneInner<X>>) {
    loop {
        let (starts, effects, next_expiry) = {
            let now = Instant::now();
            let at = now_ms();
            let mut state = inner.state();
            let mut effects = state.expire(now, at);
            effects.merge(state.check_deadlines(now));
            let executor = &inner.executor;
            let (starts, started) = state.take_startable(now, at, &mut |payload| executor.prepare(payload));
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

/// Writes the newest set of waiting jobs whenever it changes, coalescing bursts.
async fn persist_loop<X: JobExecutor>(inner: Arc<LaneInner<X>>, mut changes: watch::Receiver<u64>) {
    loop {
        tokio::select! {
            biased;
            () = inner.shutdown.cancelled() => break,
            result = changes.changed() => if result.is_err() { break },
        }
        let jobs = inner.state().persisted(|payload| inner.executor.encode(payload));
        let store = Arc::clone(&inner.store);
        let lane = inner.name.clone();
        match tokio::task::spawn_blocking(move || store.save(&lane, &jobs)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!("Could not persist the waiting jobs of lane {}: {err}", inner.name),
            Err(err) => warn!("Persisting the waiting jobs of lane {} panicked: {err}", inner.name),
        }
    }
}

/// Writes the newest history whenever it changes, coalescing bursts.
async fn history_loop<X: JobExecutor>(inner: Arc<LaneInner<X>>, mut changes: watch::Receiver<u64>) {
    loop {
        tokio::select! {
            biased;
            () = inner.shutdown.cancelled() => break,
            result = changes.changed() => if result.is_err() { break },
        }
        let jobs = inner.state().history_for_store();
        let store = Arc::clone(&inner.store);
        let lane = inner.name.clone();
        match tokio::task::spawn_blocking(move || store.save_history(&lane, &jobs)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!("Could not persist the job history of lane {}: {err}", inner.name),
            Err(err) => warn!("Persisting the job history of lane {} panicked: {err}", inner.name),
        }
    }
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
        let cleared = self.inner.state().clear_history();
        self.inner.history_persist.send_modify(|generation| *generation = generation.wrapping_add(1));
        cleared
    }

    fn settings(&self) -> LaneSettings { self.inner.state().settings().clone() }

    fn add_requester(&self, id: &str, source: &shared::model::JobSourceDto) -> Option<JobDto> {
        self.inner.state().add_requester(id, source)
    }

    fn reconfigure(&self, settings: LaneSettings) {
        let effects = self.inner.state().reconfigure(settings);
        self.inner.apply(effects);
        // History size or persistence may have changed what is kept.
        self.inner.history_persist.send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    fn shutdown(&self) {
        self.inner.state().close();
        self.inner.shutdown.cancel();
    }
}
