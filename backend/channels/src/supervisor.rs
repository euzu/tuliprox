//! Lazy channel pipeline supervision.
//!
//! One supervisor owns one pipeline (an encoder session) per channel. It
//! starts on the first subscriber (singleflight: concurrent first
//! subscribers share one start), applies idle policies when the last
//! subscriber leaves, honors restart requests at item boundaries, and
//! backs off after failures instead of hot-looping. The ffmpeg pipeline is
//! a later slice; hosts implement [`Pipeline`] and tests use a fake.

use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineError(pub String);

impl PipelineError {
    pub fn new(message: impl Into<String>) -> Self { Self(message.into()) }
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "pipeline error: {}", self.0) }
}

impl std::error::Error for PipelineError {}

/// The media pipeline one supervisor drives. `stop` consumes the handle so
/// a stopped pipeline cannot be stopped twice.
pub trait Pipeline: Send + Sync {
    type Handle: Send;

    fn start(
        &self,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> impl Future<Output = Result<Self::Handle, PipelineError>> + Send;

    fn stop(&self, handle: Self::Handle) -> impl Future<Output = ()> + Send;

    /// Identity of the session that owns a started handle. Failure
    /// reports carry it so a late report from an older session cannot
    /// stop a newer one. Handles without a session identity report 0.
    fn session_id(&self, _handle: &Self::Handle) -> u64 { 0 }

    /// True when the session already ended on its own (for example its
    /// encoder exited) before the supervisor could install the handle.
    fn is_dead(&self, _handle: &Self::Handle) -> bool { false }

    /// Current playback position of the session as (candidate,
    /// offset, occurrence start), captured when an idle stop under
    /// `PauseOnIdle` pauses the channel. The boundary position
    /// alone replays the track head, so pipelines that track
    /// their own position report it here. `None` falls back to
    /// the last boundary position.
    fn position(&self, _handle: &Self::Handle) -> Option<(String, u64, Option<u64>)> { None }

    /// The schedule position an on-demand start joins right now, as
    /// (candidate, offset, occurrence start). The supervisor consults
    /// it after a dead-handle cleanup that outlasted the backoff, so
    /// the immediate retry joins the schedule as it stands after
    /// cleanup instead of the position resolved before it. `None`
    /// keeps the caller-passed position.
    fn resolve_on_demand_position(&self) -> Option<(String, u64, Option<u64>)> { None }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdlePolicy {
    /// Stop after the idle grace; the playout clock keeps ticking, so the
    /// next subscriber joins wherever the schedule now stands.
    OnDemand,
    /// Stop after the idle grace but keep the position: the next subscriber
    /// resumes the paused item at the paused offset.
    PauseOnIdle,
    /// Never stop for idleness.
    KeepRunning,
}

#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub idle_policy: IdlePolicy,
    pub idle_grace: Duration,
    pub backoff_base: Duration,
    pub backoff_cap: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            idle_policy: IdlePolicy::OnDemand,
            idle_grace: Duration::from_secs(30),
            backoff_base: Duration::from_secs(1),
            backoff_cap: Duration::from_secs(30),
        }
    }
}

/// Exponential backoff: base, 2x base, 4x base, ... capped. `failures` is
/// the count including the failure that just happened (1 = first failure).
pub fn backoff_delay(base: Duration, cap: Duration, failures: u32) -> Duration {
    if failures == 0 || base.is_zero() {
        return base.min(cap);
    }
    let shift = (failures - 1).min(31);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    base.checked_mul(factor).map_or(cap, |delay| delay.min(cap))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SupervisorError {
    #[error("channel supervisor is stopped")]
    Stopped,
    #[error("pipeline restart is backing off for {retry_after:?}")]
    Backoff { retry_after: Duration },
    #[error("{0}")]
    Pipeline(#[from] PipelineError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorRuntimeState {
    Idle,
    Starting,
    Running,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorStatus {
    pub state: SupervisorRuntimeState,
    pub subscribers: usize,
    pub restart_requested: bool,
    pub last_error: Option<String>,
    pub current_position: Option<(String, u64, Option<u64>)>,
}

/// How [`ChannelSupervisor::start_and_install`] treats the new handle:
/// `subscribe` counts a subscriber, the boundary modes skip the install
/// when nobody listens, and `Restart` keeps the current positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartInstall {
    Subscribe,
    Boundary,
    Restart,
}

struct StartingGuard<'a>(&'a AtomicBool);

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) { self.0.store(false, Ordering::SeqCst); }
}

struct State<H> {
    handle: Option<H>,
    subscribers: usize,
    stopped: bool,
    restart_requested: bool,
    failures: u32,
    last_error: Option<String>,
    next_attempt_at: Option<Instant>,
    current_position: Option<(String, u64, Option<u64>)>,
    paused_position: Option<(String, u64, Option<u64>)>,
    idle_generation: u64,
    run_generation: u64,
    handle_session_id: u64,
}

impl<H> State<H> {
    fn new() -> Self {
        Self {
            handle: None,
            subscribers: 0,
            stopped: false,
            restart_requested: false,
            failures: 0,
            last_error: None,
            next_attempt_at: None,
            current_position: None,
            paused_position: None,
            idle_generation: 0,
            run_generation: 0,
            handle_session_id: 0,
        }
    }
}

/// Supervises one pipeline instance. Wrap it in an `Arc` so the idle timer
/// can outlive a single unsubscribe call.
pub struct ChannelSupervisor<P: Pipeline> {
    pipeline: Arc<P>,
    config: SupervisorConfig,
    // Held across a start attempt on purpose: it is the singleflight lock.
    // The state lock is never held across an await.
    start_lock: Mutex<()>,
    starting: AtomicBool,
    state: Mutex<State<P::Handle>>,
}

impl<P: Pipeline + 'static> ChannelSupervisor<P> {
    pub fn new(pipeline: Arc<P>, config: SupervisorConfig) -> Arc<Self> {
        Arc::new(Self {
            pipeline,
            config,
            start_lock: Mutex::new(()),
            starting: AtomicBool::new(false),
            state: Mutex::new(State::new()),
        })
    }

    pub fn config(&self) -> &SupervisorConfig { &self.config }

    /// A session that already ended before its handle could be installed
    /// is stopped here and turned into a start failure, so a dead handle
    /// is never stored as the running one.
    async fn reap_if_dead(&self, result: Result<P::Handle, PipelineError>) -> Result<P::Handle, PipelineError> {
        match result {
            Ok(handle) if self.pipeline.is_dead(&handle) => {
                self.pipeline.stop(handle).await;
                Err(PipelineError::new("pipeline stopped unexpectedly"))
            }
            other => other,
        }
    }

    /// Records one start failure (count, last error, backoff) and
    /// returns the error the caller should surface. A stopped
    /// supervisor reports `Stopped` instead and records nothing.
    async fn record_start_failure(&self, error: PipelineError) -> SupervisorError {
        let mut state = self.state.lock().await;
        self.starting.store(false, Ordering::SeqCst);
        if state.stopped {
            return SupervisorError::Stopped;
        }
        state.failures += 1;
        state.last_error = Some(error.0.clone());
        let delay = backoff_delay(self.config.backoff_base, self.config.backoff_cap, state.failures);
        state.next_attempt_at = Some(Instant::now() + delay);
        SupervisorError::Pipeline(error)
    }

    /// Starts the pipeline and installs the handle under the state lock.
    /// The caller holds `start_lock` and already passed its pre-start
    /// checks. A stopped supervisor or a handle that died before the
    /// install is stopped again and reported, never stored.
    async fn start_and_install(
        &self,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
        mode: StartInstall,
    ) -> Result<(), SupervisorError> {
        self.starting.store(true, Ordering::SeqCst);
        let _starting_guard = StartingGuard(&self.starting);
        let result = self.pipeline.start(candidate_id, offset_ms, start_utc_ms).await;
        let result = self.reap_if_dead(result).await;
        match result {
            Ok(handle) => {
                let session_id = self.pipeline.session_id(&handle);
                let mut state = self.state.lock().await;
                if state.stopped {
                    self.starting.store(false, Ordering::SeqCst);
                    drop(state);
                    self.pipeline.stop(handle).await;
                    return Err(SupervisorError::Stopped);
                }
                if mode != StartInstall::Subscribe
                    && state.subscribers == 0
                    && self.config.idle_policy != IdlePolicy::KeepRunning
                {
                    self.pause_at_if_needed(&mut state, candidate_id, offset_ms, start_utc_ms);
                    self.starting.store(false, Ordering::SeqCst);
                    drop(state);
                    self.pipeline.stop(handle).await;
                    return Ok(());
                }
                // Re-check under the install lock: a worker that ended
                // after the reap check already fired its failure report
                // into a state with no handle installed, so installing
                // it now would wedge the channel on a dead pipeline.
                // A report arriving later blocks on this lock and then
                // finds the installed handle and applies there.
                if self.pipeline.is_dead(&handle) {
                    drop(state);
                    self.pipeline.stop(handle).await;
                    return Err(self.record_start_failure(PipelineError::new("pipeline stopped unexpectedly")).await);
                }
                state.handle = Some(handle);
                state.handle_session_id = session_id;
                state.run_generation += 1;
                if mode == StartInstall::Subscribe {
                    state.subscribers += 1;
                }
                state.failures = 0;
                state.last_error = None;
                state.next_attempt_at = None;
                if mode != StartInstall::Restart {
                    state.paused_position = None;
                    state.current_position = Some((candidate_id.to_string(), offset_ms, start_utc_ms));
                }
                self.starting.store(false, Ordering::SeqCst);
                Ok(())
            }
            Err(error) => Err(self.record_start_failure(error).await),
        }
    }

    pub async fn is_running(&self) -> bool { self.state.lock().await.handle.is_some() }

    /// Whether a start, a stop or a boundary change is in progress. A stopping pipeline has already
    /// given up its handle, so [`Self::is_running`] is false while the encoder still winds down.
    pub fn is_transitioning(&self) -> bool { self.start_lock.try_lock().is_err() }

    pub async fn subscriber_count(&self) -> usize { self.state.lock().await.subscribers }

    /// Monotonic count of handles installed so far. A failure report
    /// fenced by [`Self::report_failure_for`] only applies while its
    /// session still owns the installed handle.
    pub async fn run_generation(&self) -> u64 { self.state.lock().await.run_generation }

    /// Snapshot of the supervisor runtime state for admin status views.
    pub async fn status(&self) -> SupervisorStatus {
        let state = self.state.lock().await;
        let is_starting = !state.stopped && self.starting.load(Ordering::SeqCst);
        let runtime_state = if is_starting {
            SupervisorRuntimeState::Starting
        } else if state.handle.is_some() {
            SupervisorRuntimeState::Running
        } else if state.last_error.is_some() {
            SupervisorRuntimeState::Error
        } else {
            SupervisorRuntimeState::Idle
        };
        SupervisorStatus {
            state: runtime_state,
            subscribers: state.subscribers,
            restart_requested: state.restart_requested,
            last_error: state.last_error.clone(),
            current_position: state.current_position.clone(),
        }
    }

    /// The position saved when the pipeline paused on idle, if any.
    pub async fn paused_position(&self) -> Option<(String, u64, Option<u64>)> {
        self.state.lock().await.paused_position.clone()
    }

    /// The live playback position of the installed session: the
    /// pipeline feeder position while running, else the last
    /// boundary position. A resumed pause reports the resumed
    /// occurrence, not the wall-clock schedule item.
    pub async fn current_position(&self) -> Option<(String, u64, Option<u64>)> {
        if self.is_running().await {
            let state = self.state.lock().await;
            if let Some(handle) = state.handle.as_ref() {
                if let Some(position) = self.pipeline.position(handle) {
                    return Some(position);
                }
            }
            return state.current_position.clone();
        }
        self.state.lock().await.current_position.clone()
    }

    /// The session id of the installed pipeline session, or 0 when
    /// no session is installed. Boundary callbacks carry the id of
    /// the session that emitted them so the radio host can reject
    /// callbacks from a replaced runtime.
    pub async fn handle_session_id(&self) -> u64 {
        match self.state.lock().await.handle.as_ref() {
            Some(handle) => self.pipeline.session_id(handle),
            None => 0,
        }
    }

    /// Registers a subscriber, starting the pipeline when needed. When the
    /// policy pauses on idle, a saved position wins over the passed one.
    pub async fn subscribe(&self, candidate_id: &str, offset_ms: u64) -> Result<(), SupervisorError> {
        self.subscribe_at(candidate_id, offset_ms, None).await
    }

    /// Like [`Self::subscribe`], plus the scheduled occurrence
    /// (slot start timestamp) the position was resolved from, so
    /// the pipeline joins that exact slot instead of guessing
    /// among repeated candidates.
    pub async fn subscribe_at(
        &self,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        let _start_guard = self.start_lock.lock().await;
        let (start_at, already_running, dead_handle, backoff) = {
            let mut state = self.state.lock().await;
            if state.stopped {
                return Err(SupervisorError::Stopped);
            }
            state.idle_generation += 1;
            if state.handle.as_ref().is_some_and(|handle| self.pipeline.is_dead(handle)) {
                // The installed session already ended but its failure
                // report has not reaped it yet. Record that failure
                // once here (the late report then finds no handle and
                // stays a no-op) and back off instead of joining a
                // dead fan-out.
                state.failures += 1;
                state.last_error = Some("pipeline stopped unexpectedly".to_string());
                let delay = backoff_delay(self.config.backoff_base, self.config.backoff_cap, state.failures);
                state.next_attempt_at = Some(Instant::now() + delay);
                let dead = state.handle.take();
                (None, false, dead, Some(delay))
            } else if state.handle.is_some() {
                state.subscribers += 1;
                (None, true, None, None)
            } else {
                if let Some(at) = state.next_attempt_at {
                    let now = Instant::now();
                    if at > now {
                        return Err(SupervisorError::Backoff { retry_after: at.duration_since(now) });
                    }
                }
                let position = match (self.config.idle_policy, &state.paused_position) {
                    (IdlePolicy::PauseOnIdle, Some(paused)) => paused.clone(),
                    _ => (candidate_id.to_string(), offset_ms, start_utc_ms),
                };
                (Some(position), false, None, None)
            }
        };
        if let Some(dead) = dead_handle {
            self.pipeline.stop(dead).await;
        }
        if backoff.is_some() {
            // The backoff deadline was recorded before the dead
            // handle cleanup above. Cleanup may have outlasted it:
            // recompute the remaining delay now, and fall through
            // to the normal start path when none remains.
            let (remaining, start_at) = {
                let mut state = self.state.lock().await;
                if state.stopped {
                    return Err(SupervisorError::Stopped);
                }
                let remaining = state
                    .next_attempt_at
                    .and_then(|at| at.checked_duration_since(Instant::now()))
                    .filter(|delay| !delay.is_zero());
                let start_at = if remaining.is_some() {
                    None
                } else if state.handle.is_some() {
                    state.idle_generation += 1;
                    state.subscribers += 1;
                    return Ok(());
                } else {
                    // Cleanup above may have crossed a schedule
                    // boundary: an on-demand start re-resolves its
                    // position now, while a saved paused position
                    // still wins for PauseOnIdle.
                    let position = match (self.config.idle_policy, &state.paused_position) {
                        (IdlePolicy::PauseOnIdle, Some(paused)) => paused.clone(),
                        _ => self
                            .pipeline
                            .resolve_on_demand_position()
                            .unwrap_or_else(|| (candidate_id.to_string(), offset_ms, start_utc_ms)),
                    };
                    Some(position)
                };
                (remaining, start_at)
            };
            if let Some(retry_after) = remaining {
                return Err(SupervisorError::Backoff { retry_after });
            }
            let Some((start_id, start_offset, start_utc)) = start_at else { return Ok(()) };
            return self.start_and_install(&start_id, start_offset, start_utc, StartInstall::Subscribe).await;
        }
        if already_running {
            return Ok(());
        }
        let Some((start_id, start_offset, start_utc)) = start_at else { return Ok(()) };
        self.start_and_install(&start_id, start_offset, start_utc, StartInstall::Subscribe).await
    }

    /// Drops one subscriber. When the last one leaves under `OnDemand` or
    /// `PauseOnIdle`, an idle timer stops the pipeline after the grace; a new
    /// subscriber cancels it through the generation counter.
    pub async fn unsubscribe(self: &Arc<Self>) {
        let generation = {
            let mut state = self.state.lock().await;
            state.subscribers = state.subscribers.saturating_sub(1);
            if state.subscribers > 0 || state.handle.is_none() || state.stopped {
                return;
            }
            if self.config.idle_policy == IdlePolicy::KeepRunning {
                return;
            }
            state.idle_generation += 1;
            state.idle_generation
        };
        let supervisor = Arc::clone(self);
        let grace = self.config.idle_grace;
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            supervisor.on_idle_expired(generation).await;
        });
    }

    async fn on_idle_expired(&self, generation: u64) {
        let _start_guard = self.start_lock.lock().await;
        let handle = {
            let mut state = self.state.lock().await;
            if state.stopped || state.subscribers > 0 || state.idle_generation != generation {
                return;
            }
            let Some(handle) = state.handle.take() else { return };
            if self.config.idle_policy == IdlePolicy::PauseOnIdle {
                // Prefer the live session position: the boundary
                // position alone is the item head and would replay
                // the part of a long track that already played.
                let live = self.pipeline.position(&handle);
                state.paused_position = live.or_else(|| state.current_position.clone());
                state.current_position = None;
            }
            handle
        };
        self.pipeline.stop(handle).await;
    }

    fn pause_at_if_needed(
        &self,
        state: &mut State<P::Handle>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) {
        if self.config.idle_policy == IdlePolicy::PauseOnIdle {
            state.paused_position = Some((candidate_id.to_string(), offset_ms, start_utc_ms));
            state.current_position = None;
        }
    }

    /// Records the live position so `PauseOnIdle` resumes where playback was.
    pub async fn update_position(&self, candidate_id: &str, offset_ms: u64) {
        let mut state = self.state.lock().await;
        let start_utc_ms = match &state.current_position {
            Some((current_id, _, current_start)) if current_id == candidate_id => *current_start,
            _ => None,
        };
        state.current_position = Some((candidate_id.to_string(), offset_ms, start_utc_ms));
    }

    /// Asks for a restart at the next item boundary. Nothing restarts now.
    pub async fn request_restart(&self) { self.state.lock().await.restart_requested = true; }

    /// Seeds the paused position on a freshly constructed runtime
    /// (an idle rebuild after a config edit), so the next subscribe
    /// resumes there instead of at the wall-clock schedule position.
    pub async fn seed_paused_position(&self, candidate_id: &str, offset_ms: u64, start_utc_ms: Option<u64>) {
        if self.config.idle_policy != IdlePolicy::PauseOnIdle {
            return;
        }
        let mut state = self.state.lock().await;
        state.paused_position = Some((candidate_id.to_string(), offset_ms, start_utc_ms));
    }

    /// Seeds the initial subscriber count on a freshly constructed boundary
    /// runtime before exposing it to listeners.
    pub async fn seed_subscribers(&self, count: usize) {
        let mut state = self.state.lock().await;
        state.subscribers = count;
    }

    /// Starts a boundary replacement runtime under `start_lock`, preserving
    /// any subscriber count seeded at the handoff. Skips starting when all
    /// listeners already left before start completed (unless `KeepRunning`).
    pub async fn start_boundary(&self, candidate_id: &str, offset_ms: u64) -> Result<(), SupervisorError> {
        self.start_boundary_at(candidate_id, offset_ms, None).await
    }

    /// Like [`Self::start_boundary`], plus the scheduled
    /// occurrence start timestamp.
    pub async fn start_boundary_at(
        &self,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        let _start_guard = self.start_lock.lock().await;
        {
            let mut state = self.state.lock().await;
            if state.stopped {
                return Err(SupervisorError::Stopped);
            }
            if state.handle.is_some() {
                return Ok(());
            }
            if let Some(at) = state.next_attempt_at {
                let now = Instant::now();
                if at > now {
                    return Err(SupervisorError::Backoff { retry_after: at.duration_since(now) });
                }
            }
            if state.subscribers == 0 && self.config.idle_policy != IdlePolicy::KeepRunning {
                self.pause_at_if_needed(&mut state, candidate_id, offset_ms, start_utc_ms);
                return Ok(());
            }
        }
        self.start_and_install(candidate_id, offset_ms, start_utc_ms, StartInstall::Boundary).await
    }

    /// Item boundary hook: applies a pending restart here and only here.
    pub async fn on_item_boundary(&self, candidate_id: &str, offset_ms: u64) -> Result<(), SupervisorError> {
        self.on_item_boundary_at(candidate_id, offset_ms, None).await
    }

    /// Like [`Self::on_item_boundary`], plus the scheduled
    /// occurrence start timestamp of the boundary item.
    pub async fn on_item_boundary_at(
        &self,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        {
            let mut state = self.state.lock().await;
            state.current_position = Some((candidate_id.to_string(), offset_ms, start_utc_ms));
            if state.stopped {
                return Err(SupervisorError::Stopped);
            }
            if !state.restart_requested {
                return Ok(());
            }
        }
        let _start_guard = self.start_lock.lock().await;
        let handle = {
            let mut state = self.state.lock().await;
            if state.stopped {
                return Err(SupervisorError::Stopped);
            }
            if !state.restart_requested {
                return Ok(());
            }
            state.restart_requested = false;
            state.handle.take()
        };
        let Some(handle) = handle else { return Ok(()) };
        self.pipeline.stop(handle).await;
        {
            let mut state = self.state.lock().await;
            if state.stopped {
                return Err(SupervisorError::Stopped);
            }
            if state.subscribers == 0 && self.config.idle_policy != IdlePolicy::KeepRunning {
                self.pause_at_if_needed(&mut state, candidate_id, offset_ms, start_utc_ms);
                return Ok(());
            }
        }
        self.start_and_install(candidate_id, offset_ms, start_utc_ms, StartInstall::Restart).await
    }

    /// Reports that the running pipeline died. The handle is stopped, the
    /// failure count grows, and the next subscribe waits out the backoff.
    /// After an explicit stop, or while no pipeline is installed, this is
    /// a no-op: an idle channel stays idle instead of entering backoff.
    pub async fn report_failure(&self) { self.report_failure_inner(None).await }

    /// Fenced variant of [`Self::report_failure`]: the report applies
    /// only while the installed handle still belongs to `session_id`.
    /// A late report from an older session that already ended must not
    /// stop or back off the healthy session that replaced it.
    pub async fn report_failure_for(&self, session_id: u64) { self.report_failure_inner(Some(session_id)).await; }

    async fn report_failure_inner(&self, expected_session: Option<u64>) {
        let expected_generation = if expected_session.is_none() {
            let state = self.state.lock().await;
            if state.stopped || state.handle.is_none() {
                return;
            }
            Some(state.run_generation)
        } else {
            None
        };
        let _start_guard = self.start_lock.lock().await;
        let handle = {
            let mut state = self.state.lock().await;
            if state.stopped || state.handle.is_none() {
                return;
            }
            if let Some(session_id) = expected_session {
                if state.handle_session_id != session_id {
                    return;
                }
            }
            if let Some(generation) = expected_generation {
                if state.run_generation != generation {
                    return;
                }
            }
            state.failures += 1;
            state.last_error = Some("pipeline stopped unexpectedly".to_string());
            let delay = backoff_delay(self.config.backoff_base, self.config.backoff_cap, state.failures);
            state.next_attempt_at = Some(Instant::now() + delay);
            state.handle.take()
        };
        if let Some(handle) = handle {
            self.pipeline.stop(handle).await;
        }
    }

    /// Marks the supervisor stopped so later `subscribe` calls fail without
    /// waiting for the running handle to shut down. Callers still call `stop`
    /// afterward to reap the handle.
    pub async fn mark_stopped(&self) {
        let mut state = self.state.lock().await;
        state.stopped = true;
        state.idle_generation += 1;
    }

    /// Stops the pipeline for good. Later subscribes fail and late failure
    /// reports cannot restart anything. Waits for an in-flight start
    /// (which owns the start lock) to settle, so no encoder process
    /// starts after this returns; the stopped flag set first keeps
    /// that start from installing its late handle.
    pub async fn stop(&self) {
        {
            let mut state = self.state.lock().await;
            state.stopped = true;
            state.last_error = None;
            state.idle_generation += 1;
        }
        let _start_guard = self.start_lock.lock().await;
        let handle = {
            let mut state = self.state.lock().await;
            state.handle.take()
        };
        if let Some(handle) = handle {
            self.pipeline.stop(handle).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex as StdMutex,
    };

    #[derive(Default)]
    struct FakePipeline {
        starts: AtomicUsize,
        stops: AtomicUsize,
        start_args: StdMutex<Vec<(String, u64)>>,
        fail_next_starts: AtomicUsize,
        start_delay: Duration,
        stop_delay: Duration,
        active_runs: AtomicUsize,
        max_concurrent_runs: AtomicUsize,
        dead_first_handle: AtomicBool,
        dead_checks: std::sync::atomic::AtomicU64,
        dead_from_check: std::sync::atomic::AtomicU64,
        reported_position: StdMutex<Option<(String, u64, Option<u64>)>>,
        resolved_position: StdMutex<Option<(String, u64, Option<u64>)>>,
        stop_advances_to: StdMutex<Option<(String, u64, Option<u64>)>>,
        start_positions: StdMutex<Vec<(String, u64, Option<u64>)>>,
    }

    impl FakePipeline {
        fn new() -> Arc<Self> { Arc::new(Self::default()) }

        fn with_failure_budget(count: usize) -> Arc<Self> {
            Arc::new(Self { fail_next_starts: AtomicUsize::new(count), ..Self::default() })
        }

        fn with_start_delay(delay: Duration) -> Arc<Self> { Arc::new(Self { start_delay: delay, ..Self::default() }) }

        fn starts(&self) -> usize { self.starts.load(Ordering::SeqCst) }

        fn stops(&self) -> usize { self.stops.load(Ordering::SeqCst) }

        fn max_concurrent_runs(&self) -> usize { self.max_concurrent_runs.load(Ordering::SeqCst) }

        fn last_start(&self) -> (String, u64) { self.start_args.lock().unwrap().last().cloned().unwrap() }

        fn set_reported_position(&self, position: Option<(String, u64, Option<u64>)>) {
            *self.reported_position.lock().unwrap() = position;
        }

        fn last_start_position(&self) -> (String, u64, Option<u64>) {
            self.start_positions.lock().unwrap().last().cloned().unwrap()
        }
    }

    impl Pipeline for FakePipeline {
        type Handle = u64;

        async fn start(
            &self,
            candidate_id: &str,
            offset_ms: u64,
            start_utc_ms: Option<u64>,
        ) -> Result<Self::Handle, PipelineError> {
            let active = self.active_runs.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent_runs.fetch_max(active, Ordering::SeqCst);
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.start_args.lock().unwrap().push((candidate_id.to_string(), offset_ms));
            self.start_positions.lock().unwrap().push((candidate_id.to_string(), offset_ms, start_utc_ms));
            if !self.start_delay.is_zero() {
                tokio::time::sleep(self.start_delay).await;
            }
            if self.fail_next_starts.load(Ordering::SeqCst) > 0 {
                self.fail_next_starts.fetch_sub(1, Ordering::SeqCst);
                self.active_runs.fetch_sub(1, Ordering::SeqCst);
                return Err(PipelineError::new("fake start failure"));
            }
            Ok(self.starts.load(Ordering::SeqCst) as u64)
        }

        async fn stop(&self, _handle: Self::Handle) {
            self.stops.fetch_add(1, Ordering::SeqCst);
            if !self.stop_delay.is_zero() {
                tokio::time::sleep(self.stop_delay).await;
            }
            if let Some(advanced) = self.stop_advances_to.lock().unwrap().clone() {
                *self.resolved_position.lock().unwrap() = Some(advanced);
            }
            self.active_runs.fetch_sub(1, Ordering::SeqCst);
        }

        fn session_id(&self, handle: &Self::Handle) -> u64 { *handle }

        fn is_dead(&self, handle: &Self::Handle) -> bool {
            let check = self.dead_checks.fetch_add(1, Ordering::SeqCst) + 1;
            let from = self.dead_from_check.load(Ordering::SeqCst);
            (self.dead_first_handle.load(Ordering::SeqCst) && *handle == 1) || (from > 0 && check >= from)
        }

        fn position(&self, _handle: &Self::Handle) -> Option<(String, u64, Option<u64>)> {
            self.reported_position.lock().unwrap().clone()
        }

        fn resolve_on_demand_position(&self) -> Option<(String, u64, Option<u64>)> {
            self.resolved_position.lock().unwrap().clone()
        }
    }

    fn config(policy: IdlePolicy, grace: Duration) -> SupervisorConfig {
        SupervisorConfig { idle_policy: policy, idle_grace: grace, ..SupervisorConfig::default() }
    }

    async fn run_pending() {
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn backoff_delay_doubles_until_the_cap() {
        let delays: Vec<Duration> =
            (1..=7).map(|failures| backoff_delay(Duration::from_secs(1), Duration::from_secs(30), failures)).collect();
        assert_eq!(
            delays,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
                Duration::from_secs(30),
                Duration::from_secs(30),
            ]
        );
        assert_eq!(backoff_delay(Duration::from_secs(5), Duration::from_secs(3), 1), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn current_position_reports_live_then_paused_position() {
        let pipeline = FakePipeline::new();
        pipeline.set_reported_position(Some(("track-b".to_string(), 500, Some(123_456))));
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        supervisor.subscribe("track-b", 500).await.unwrap();

        assert_eq!(
            supervisor.current_position().await,
            Some(("track-b".to_string(), 500, Some(123_456))),
            "a running session reports its live pipeline position"
        );
        assert_eq!(supervisor.paused_position().await, None);
        assert_eq!(supervisor.handle_session_id().await, pipeline.starts() as u64);

        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        run_pending().await;
        assert_eq!(pipeline.stops(), 1);
        assert_eq!(
            supervisor.paused_position().await,
            Some(("track-b".to_string(), 500, Some(123_456))),
            "the idle stop saves the live position as the paused one"
        );
        assert_eq!(supervisor.handle_session_id().await, 0, "no session is installed after the idle stop");
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_first_subscribers_start_one_pipeline() {
        let pipeline = FakePipeline::with_start_delay(Duration::from_secs(5));
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(30)));
        let mut tasks = Vec::new();
        for _ in 0..10 {
            let supervisor = supervisor.clone();
            tasks.push(tokio::spawn(async move { supervisor.subscribe("a", 0).await }));
        }
        tokio::time::advance(Duration::from_secs(5)).await;
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(pipeline.starts(), 1);
        assert_eq!(supervisor.subscriber_count().await, 10);
        assert!(supervisor.is_running().await);
    }

    #[tokio::test(start_paused = true)]
    async fn on_demand_stops_exactly_after_the_grace() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(30)));
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_millis(29_999)).await;
        run_pending().await;
        assert!(supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 0);
        tokio::time::advance(Duration::from_millis(1)).await;
        run_pending().await;
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn resubscribe_cancels_the_idle_stop() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(30)));
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_secs(29)).await;
        run_pending().await;
        supervisor.subscribe("a", 29_000).await.unwrap();
        tokio::time::advance(Duration::from_secs(60)).await;
        run_pending().await;
        assert!(supervisor.is_running().await);
        assert_eq!(pipeline.starts(), 1);
        assert_eq!(pipeline.stops(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn pause_on_idle_resumes_the_paused_position() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        supervisor.subscribe("track-a", 100).await.unwrap();
        supervisor.update_position("track-a", 150).await;
        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        run_pending().await;
        assert_eq!(pipeline.stops(), 1);
        supervisor.subscribe("track-b", 9_999).await.unwrap();
        assert_eq!(pipeline.last_start(), ("track-a".to_string(), 150));
    }

    #[tokio::test(start_paused = true)]
    async fn seeded_paused_position_wins_over_subscribe_position() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        supervisor.seed_paused_position("track-a", 150, Some(1_234)).await;
        supervisor.subscribe("track-b", 9_999).await.unwrap();
        assert_eq!(pipeline.last_start(), ("track-a".to_string(), 150));
    }

    #[tokio::test(start_paused = true)]
    async fn on_demand_resumes_at_the_live_position() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(10)));
        supervisor.subscribe("track-a", 100).await.unwrap();
        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        run_pending().await;
        supervisor.subscribe("track-b", 9_999).await.unwrap();
        assert_eq!(pipeline.last_start(), ("track-b".to_string(), 9_999));
    }

    #[tokio::test(start_paused = true)]
    async fn keep_running_never_stops_for_idleness() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::KeepRunning, Duration::from_secs(1)));
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_secs(3_600)).await;
        run_pending().await;
        assert!(supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn restart_applies_only_at_an_item_boundary() {
        let pipeline = FakePipeline::new();
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.request_restart().await;
        run_pending().await;
        assert_eq!((pipeline.starts(), pipeline.stops()), (1, 0));
        supervisor.on_item_boundary("b", 0).await.unwrap();
        assert_eq!((pipeline.starts(), pipeline.stops()), (2, 1));
        assert_eq!(pipeline.last_start(), ("b".to_string(), 0));
        supervisor.on_item_boundary("c", 0).await.unwrap();
        assert_eq!((pipeline.starts(), pipeline.stops()), (2, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_starts_back_off_with_exact_delays() {
        let pipeline = FakePipeline::with_failure_budget(10);
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        let first = supervisor.subscribe("a", 0).await;
        assert!(matches!(first, Err(SupervisorError::Pipeline(_))));
        assert_eq!(pipeline.starts(), 1);
        // First failure: exactly the 1 s base delay remains.
        assert_eq!(
            supervisor.subscribe("a", 0).await,
            Err(SupervisorError::Backoff { retry_after: Duration::from_secs(1) })
        );
        assert_eq!(pipeline.starts(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(supervisor.subscribe("a", 0).await, Err(SupervisorError::Pipeline(_))));
        assert_eq!(pipeline.starts(), 2);
        // Second failure: the 2 s delay runs from the second attempt.
        assert_eq!(
            supervisor.subscribe("a", 0).await,
            Err(SupervisorError::Backoff { retry_after: Duration::from_secs(2) })
        );
        tokio::time::advance(Duration::from_millis(1_999)).await;
        assert!(matches!(supervisor.subscribe("a", 0).await, Err(SupervisorError::Backoff { .. })));
        assert_eq!(pipeline.starts(), 2);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(supervisor.subscribe("a", 0).await, Err(SupervisorError::Pipeline(_))));
        assert_eq!(pipeline.starts(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn reported_failure_stops_and_recovers_after_backoff() {
        let pipeline = FakePipeline::new();
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.report_failure().await;
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 1);
        assert_eq!(
            supervisor.subscribe("a", 0).await,
            Err(SupervisorError::Backoff { retry_after: Duration::from_secs(1) })
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        supervisor.subscribe("a", 0).await.unwrap();
        assert_eq!(pipeline.starts(), 2);
        assert!(supervisor.is_running().await);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_prevents_any_restart() {
        let pipeline = FakePipeline::new();
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.stop().await;
        assert_eq!(pipeline.stops(), 1);
        supervisor.report_failure().await;
        tokio::time::advance(Duration::from_secs(120)).await;
        run_pending().await;
        assert_eq!((pipeline.starts(), pipeline.stops()), (1, 1));
        assert_eq!(supervisor.subscribe("a", 0).await, Err(SupervisorError::Stopped));
        assert_eq!(pipeline.starts(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn status_tracks_idle_starting_running_and_error() {
        let pipeline = FakePipeline::with_start_delay(Duration::from_secs(2));
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        assert_eq!(supervisor.status().await.state, SupervisorRuntimeState::Idle);

        let sup_clone = Arc::clone(&supervisor);
        let task = tokio::spawn(async move { sup_clone.subscribe("a", 0).await });
        run_pending().await;
        assert_eq!(supervisor.status().await.state, SupervisorRuntimeState::Starting);

        tokio::time::advance(Duration::from_secs(2)).await;
        task.await.unwrap().unwrap();
        let running = supervisor.status().await;
        assert_eq!(running.state, SupervisorRuntimeState::Running);
        assert_eq!(running.subscribers, 1);
        assert_eq!(running.last_error, None);

        supervisor.report_failure().await;
        let errored = supervisor.status().await;
        assert_eq!(errored.state, SupervisorRuntimeState::Error);
        assert!(errored.last_error.is_some());

        let failing = FakePipeline::with_failure_budget(1);
        let fail_sup = ChannelSupervisor::new(failing, SupervisorConfig::default());
        assert!(fail_sup.subscribe("a", 0).await.is_err());
        let err_status = fail_sup.status().await;
        assert_eq!(err_status.state, SupervisorRuntimeState::Error);
        assert_eq!(err_status.last_error.as_deref(), Some("fake start failure"));
    }

    #[tokio::test(start_paused = true)]
    async fn on_item_boundary_holds_start_lock_across_concurrent_subscribe() {
        let pipeline = FakePipeline::with_start_delay(Duration::from_secs(5));
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(30)));
        let initial = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("a", 0).await }
        });
        tokio::time::advance(Duration::from_secs(5)).await;
        initial.await.unwrap().unwrap();
        supervisor.request_restart().await;

        let boundary = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.on_item_boundary("b", 0).await }
        });
        run_pending().await;
        assert_eq!(pipeline.stops(), 1);
        assert_eq!(pipeline.starts(), 2);

        let concurrent = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("b", 0).await }
        });
        run_pending().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        boundary.await.unwrap().unwrap();
        concurrent.await.unwrap().unwrap();

        assert_eq!(pipeline.starts(), 2, "concurrent subscribe must reuse the boundary restart");
        assert_eq!(pipeline.stops(), 1);
        assert_eq!(supervisor.subscriber_count().await, 2);
        assert!(supervisor.is_running().await);
    }

    #[tokio::test(start_paused = true)]
    async fn joining_subscriber_does_not_clobber_current_position() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        supervisor.subscribe("track-a", 100).await.unwrap();
        supervisor.update_position("track-a", 150).await;
        supervisor.subscribe("track-b", 9_999).await.unwrap();
        assert_eq!(supervisor.status().await.current_position, Some(("track-a".to_string(), 150, None)));
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_failed_start_after_stop_returns_stopped() {
        let failing = Arc::new(FakePipeline {
            fail_next_starts: AtomicUsize::new(1),
            start_delay: Duration::from_secs(5),
            ..FakePipeline::default()
        });
        let supervisor = ChannelSupervisor::new(failing, SupervisorConfig::default());
        let task = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("a", 0).await }
        });
        run_pending().await;
        supervisor.mark_stopped().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(task.await.unwrap(), Err(SupervisorError::Stopped));
        assert_eq!(supervisor.status().await.last_error, None);
    }

    #[tokio::test(start_paused = true)]
    async fn boundary_does_not_install_when_subscribers_left_during_start() {
        let pipeline = FakePipeline::with_start_delay(Duration::from_secs(5));
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(30)));
        let initial = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("a", 0).await }
        });
        tokio::time::advance(Duration::from_secs(5)).await;
        initial.await.unwrap().unwrap();
        supervisor.request_restart().await;
        let boundary = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.on_item_boundary("b", 0).await }
        });
        run_pending().await;
        assert_eq!((pipeline.starts(), pipeline.stops()), (2, 1));
        supervisor.unsubscribe().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        boundary.await.unwrap().unwrap();
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn report_failure_when_idle_is_ignored() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(10)));
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        run_pending().await;
        assert!(!supervisor.is_running().await);
        supervisor.report_failure().await;
        assert_eq!(supervisor.status().await.state, SupervisorRuntimeState::Idle);
        assert_eq!(supervisor.status().await.last_error, None);
        supervisor.subscribe("a", 0).await.unwrap();
        assert_eq!(pipeline.starts(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn stale_failure_report_does_not_stop_the_newer_run() {
        let pipeline = FakePipeline::new();
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        assert_eq!(supervisor.run_generation().await, 1);
        // Late report from an unknown older session: ignored.
        supervisor.report_failure_for(999).await;
        assert!(supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 0);
        // Report for the installed session (handle 1): applies.
        supervisor.report_failure_for(1).await;
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        supervisor.subscribe("a", 0).await.unwrap();
        assert_eq!(supervisor.run_generation().await, 2);
        // The first session reports again, late: must not kill run 2.
        supervisor.report_failure_for(1).await;
        assert!(supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn handle_that_died_before_install_is_not_stored_as_running() {
        let pipeline = Arc::new(FakePipeline { dead_first_handle: AtomicBool::new(true), ..FakePipeline::default() });
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        let result = supervisor.subscribe("a", 0).await;
        assert_eq!(result, Err(SupervisorError::Pipeline(PipelineError::new("pipeline stopped unexpectedly"))));
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 1);
        assert_eq!(supervisor.subscriber_count().await, 0);
        // The failure backs off like a failed start.
        assert_eq!(
            supervisor.subscribe("a", 0).await,
            Err(SupervisorError::Backoff { retry_after: Duration::from_secs(1) })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stop_during_on_item_boundary_stops_the_new_handle_and_keeps_supervisor_stopped() {
        let pipeline = FakePipeline::with_start_delay(Duration::from_secs(5));
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(30)));
        let initial = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("a", 0).await }
        });
        tokio::time::advance(Duration::from_secs(5)).await;
        initial.await.unwrap().unwrap();
        supervisor.request_restart().await;

        let boundary = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.on_item_boundary("b", 0).await }
        });
        run_pending().await;
        assert_eq!(pipeline.stops(), 1);
        assert_eq!(pipeline.starts(), 2);

        let stop_task = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.stop().await }
        });
        run_pending().await;
        assert!(!stop_task.is_finished(), "stop waits for the boundary start to settle");
        tokio::time::advance(Duration::from_secs(5)).await;
        stop_task.await.unwrap();
        let result = boundary.await.unwrap();
        assert_eq!(result, Err(SupervisorError::Stopped));
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 2, "new handle started during stop must be stopped");
    }

    #[tokio::test(start_paused = true)]
    async fn handle_that_dies_between_the_reap_check_and_install_is_not_stored() {
        // Check 1 is the reap check right after start; check 2 is the
        // install-time check under the state lock. A worker that ends
        // between the two must not be installed as the running handle.
        let pipeline =
            Arc::new(FakePipeline { dead_from_check: std::sync::atomic::AtomicU64::new(2), ..FakePipeline::default() });
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        let result = supervisor.subscribe("a", 0).await;
        assert_eq!(result, Err(SupervisorError::Pipeline(PipelineError::new("pipeline stopped unexpectedly"))));
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 1);
        assert_eq!(supervisor.subscriber_count().await, 0);
        assert_eq!(
            supervisor.subscribe("a", 0).await,
            Err(SupervisorError::Backoff { retry_after: Duration::from_secs(1) })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_at_dead_installed_handle_backs_off_without_counting_subscriber() {
        let pipeline = FakePipeline::new();
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        assert_eq!(supervisor.subscriber_count().await, 1);
        // Checks 1-2 ran for the first install; the installed handle is dead from check 3.
        pipeline.dead_from_check.store(3, Ordering::SeqCst);
        let result = supervisor.subscribe("b", 0).await;
        assert_eq!(result, Err(SupervisorError::Backoff { retry_after: Duration::from_secs(1) }));
        assert_eq!(supervisor.subscriber_count().await, 1, "dead session gains no subscriber");
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_after_slow_dead_stop_starts_when_backoff_already_passed() {
        // Stop of the dead handle takes 2 s; the 1 s backoff expires
        // during cleanup, so this subscribe starts immediately
        // instead of reporting a stale full backoff.
        let pipeline = Arc::new(FakePipeline { stop_delay: Duration::from_secs(2), ..FakePipeline::default() });
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        pipeline.dead_from_check.store(3, Ordering::SeqCst);
        let sub = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("b", 0).await }
        });
        run_pending().await;
        // Only the already-installed handle reads dead; the fresh
        // start after cleanup installs normally.
        pipeline.dead_from_check.store(u64::MAX, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(2)).await;
        let result = sub.await.unwrap();
        assert_eq!(result, Ok(()));
        assert!(supervisor.is_running().await);
        assert_eq!(pipeline.starts(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_retry_after_dead_cleanup_resolves_fresh_on_demand_position() {
        // Cleanup of the dead handle outlasts the backoff and crosses
        // from track A into track B: the immediate retry must start
        // at the position resolved after cleanup, not the A position
        // the caller resolved before it.
        let pipeline = Arc::new(FakePipeline { stop_delay: Duration::from_secs(2), ..FakePipeline::default() });
        pipeline.stop_advances_to.lock().unwrap().replace(("b".to_string(), 250, Some(2222)));
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe_at("a", 0, Some(1111)).await.unwrap();
        pipeline.dead_from_check.store(3, Ordering::SeqCst);
        let sub = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe_at("a", 0, Some(1111)).await }
        });
        run_pending().await;
        pipeline.dead_from_check.store(u64::MAX, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(sub.await.unwrap(), Ok(()));
        assert_eq!(
            pipeline.last_start_position(),
            ("b".to_string(), 250, Some(2222)),
            "the retry starts at the post-cleanup on-demand position"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn boundary_handle_that_dies_before_install_is_not_stored() {
        let pipeline = FakePipeline::new();
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.request_restart().await;
        // Checks 1-2 ran for the first install. The boundary start must
        // survive check 3 (reap) and be rejected at check 4 (install).
        pipeline.dead_from_check.store(4, Ordering::SeqCst);
        let result = supervisor.on_item_boundary("b", 0).await;
        assert_eq!(result, Err(SupervisorError::Pipeline(PipelineError::new("pipeline stopped unexpectedly"))));
        assert!(!supervisor.is_running().await);
        assert_eq!((pipeline.starts(), pipeline.stops()), (2, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn on_idle_expired_holds_start_lock_across_concurrent_subscribe() {
        let pipeline = Arc::new(FakePipeline { stop_delay: Duration::from_secs(5), ..FakePipeline::default() });
        let supervisor = ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::OnDemand, Duration::from_secs(1)));
        supervisor.subscribe("a", 0).await.unwrap();
        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        run_pending().await;
        assert_eq!(pipeline.stops(), 1);

        let sub = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("b", 0).await }
        });
        run_pending().await;
        assert_eq!(pipeline.max_concurrent_runs(), 1, "subscribe must wait for idle stop to finish");

        tokio::time::advance(Duration::from_secs(5)).await;
        sub.await.unwrap().unwrap();
        assert_eq!(pipeline.starts(), 2);
        assert_eq!(pipeline.max_concurrent_runs(), 1);
        assert!(supervisor.is_running().await);
    }

    #[tokio::test(start_paused = true)]
    async fn report_failure_for_holds_start_lock_across_concurrent_subscribe() {
        let pipeline = Arc::new(FakePipeline { stop_delay: Duration::from_secs(5), ..FakePipeline::default() });
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        let fail_task = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.report_failure_for(1).await }
        });
        run_pending().await;
        assert_eq!(pipeline.stops(), 1);

        // Backoff (1 s) expires while stop (5 s) is still running.
        tokio::time::advance(Duration::from_secs(1)).await;
        let sub = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("b", 0).await }
        });
        run_pending().await;
        assert_eq!(pipeline.max_concurrent_runs(), 1, "subscribe must wait for failure stop to finish");

        tokio::time::advance(Duration::from_secs(4)).await;
        fail_task.await.unwrap();
        sub.await.unwrap().unwrap();
        assert_eq!(pipeline.starts(), 2);
        assert_eq!(pipeline.max_concurrent_runs(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pause_on_idle_preserves_paused_position_across_boundary_disconnects() {
        // 1. Last subscriber leaves during on_item_boundary stop (before start).
        let stop_slow = Arc::new(FakePipeline { stop_delay: Duration::from_secs(5), ..FakePipeline::default() });
        let sup1 = ChannelSupervisor::new(stop_slow.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        sup1.subscribe("a", 100).await.unwrap();
        sup1.request_restart().await;
        let b1 = tokio::spawn({
            let sup = Arc::clone(&sup1);
            async move { sup.on_item_boundary("b", 200).await }
        });
        run_pending().await;
        sup1.unsubscribe().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        b1.await.unwrap().unwrap();
        sup1.subscribe("z", 9_999).await.unwrap();
        assert_eq!(stop_slow.last_start(), ("b".to_string(), 200));

        // 2. Last subscriber leaves during on_item_boundary start.
        let start_slow = FakePipeline::with_start_delay(Duration::from_secs(5));
        let sup2 = ChannelSupervisor::new(start_slow.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        let init = tokio::spawn({
            let sup = Arc::clone(&sup2);
            async move { sup.subscribe("a", 100).await }
        });
        tokio::time::advance(Duration::from_secs(5)).await;
        init.await.unwrap().unwrap();
        sup2.request_restart().await;
        let b2 = tokio::spawn({
            let sup = Arc::clone(&sup2);
            async move { sup.on_item_boundary("b", 300).await }
        });
        run_pending().await;
        sup2.unsubscribe().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        b2.await.unwrap().unwrap();
        let resume_on_item = tokio::spawn({
            let sup = Arc::clone(&sup2);
            async move { sup.subscribe("z", 9_999).await }
        });
        tokio::time::advance(Duration::from_secs(5)).await;
        resume_on_item.await.unwrap().unwrap();
        assert_eq!(start_slow.last_start(), ("b".to_string(), 300));

        // 3. start_boundary called with 0 subscribers.
        let p3 = FakePipeline::new();
        let sup3 = ChannelSupervisor::new(p3.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        sup3.start_boundary("b", 400).await.unwrap();
        sup3.subscribe("z", 9_999).await.unwrap();
        assert_eq!(p3.last_start(), ("b".to_string(), 400));

        // 4. Seeded subscriber leaves during start_boundary start.
        let p4 = FakePipeline::with_start_delay(Duration::from_secs(5));
        let sup4 = ChannelSupervisor::new(p4.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        sup4.seed_subscribers(1).await;
        let b4 = tokio::spawn({
            let sup = Arc::clone(&sup4);
            async move { sup.start_boundary("b", 500).await }
        });
        run_pending().await;
        sup4.unsubscribe().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        b4.await.unwrap().unwrap();
        let resume_boundary = tokio::spawn({
            let sup = Arc::clone(&sup4);
            async move { sup.subscribe("z", 9_999).await }
        });
        tokio::time::advance(Duration::from_secs(5)).await;
        resume_boundary.await.unwrap().unwrap();
        assert_eq!(p4.last_start(), ("b".to_string(), 500));
    }

    #[tokio::test(start_paused = true)]
    async fn status_stays_starting_during_reap_of_dead_handle() {
        let pipeline = Arc::new(FakePipeline {
            dead_first_handle: AtomicBool::new(true),
            stop_delay: Duration::from_secs(5),
            ..FakePipeline::default()
        });
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        let task = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("a", 0).await }
        });
        run_pending().await;
        assert_eq!(pipeline.stops(), 1, "reap_if_dead must be stopping the dead handle");
        assert_eq!(supervisor.status().await.state, SupervisorRuntimeState::Starting);

        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(task.await.unwrap().is_err());
        assert_eq!(supervisor.status().await.state, SupervisorRuntimeState::Error);
    }

    #[tokio::test(start_paused = true)]
    async fn pause_on_idle_captures_the_active_playback_position() {
        let pipeline = FakePipeline::new();
        let supervisor =
            ChannelSupervisor::new(pipeline.clone(), config(IdlePolicy::PauseOnIdle, Duration::from_secs(10)));
        supervisor.subscribe("track-a", 0).await.unwrap();
        // The feeder only reported the item start (offset 0); the
        // session itself stands at 42 s into the track when the
        // idle grace expires.
        pipeline.set_reported_position(Some(("track-a".to_string(), 42_000, None)));
        supervisor.unsubscribe().await;
        run_pending().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        run_pending().await;
        assert_eq!(pipeline.stops(), 1);
        supervisor.subscribe("track-b", 9_999).await.unwrap();
        assert_eq!(pipeline.last_start(), ("track-a".to_string(), 42_000));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_waits_for_an_inflight_start_before_returning() {
        let pipeline = FakePipeline::with_start_delay(Duration::from_secs(5));
        let supervisor = ChannelSupervisor::new(pipeline.clone(), SupervisorConfig::default());
        let subscribe_task = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.subscribe("a", 0).await }
        });
        run_pending().await;
        assert_eq!(pipeline.starts(), 1);
        let stop_task = tokio::spawn({
            let sup = Arc::clone(&supervisor);
            async move { sup.stop().await }
        });
        run_pending().await;
        assert!(!stop_task.is_finished(), "stop must wait for the in-flight start");
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(subscribe_task.await.unwrap(), Err(SupervisorError::Stopped));
        stop_task.await.unwrap();
        assert_eq!(pipeline.stops(), 1, "the late handle must be stopped before stop returns");
        assert!(!supervisor.is_running().await);
    }
}
