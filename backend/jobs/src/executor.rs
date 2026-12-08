use std::{future::Future, sync::Weak};
use tokio_util::sync::CancellationToken;

/// The work a lane runs.
///
/// The lane owns scheduling; the executor owns the job's meaning. `run` is
/// called on its own task once the job's turn comes, and the job is finished
/// when the returned future resolves.
pub trait JobExecutor: Send + Sync + 'static {
    /// What one job carries to its executor.
    type Payload: Send + 'static;

    fn run(&self, payload: Self::Payload, ctx: JobContext) -> impl Future<Output = JobOutcome> + Send;

    /// Called for a waiting job each time the lane considers starting it, with
    /// the lane's lock held: return what the job will touch if it starts now, or
    /// `None` to keep the resources it was queued with.
    ///
    /// An executor whose resources depend on state that can change while the job
    /// waits (a playlist update reads the then-current sources) resolves that
    /// state here and keeps it in the payload, so the reservation the lane makes
    /// and the work the job does agree. Must be quick and must not block.
    fn prepare(&self, payload: &mut Self::Payload) -> Option<crate::JobResources> {
        let _ = payload;
        None
    }

    /// A copy of the payload the lane keeps while the job runs, so a failed job can
    /// be run again (the lane's retries) and a finished one queued again from the
    /// history. `None` for work that cannot be repeated: such a job is never retried.
    fn retry_payload(&self, payload: &Self::Payload) -> Option<Self::Payload> {
        let _ = payload;
        None
    }

    /// Called on the payload of a finished job that is queued again by hand, before it
    /// goes back in the queue. Return the id the new job should take, when the payload
    /// carries an identity of its own (a playlist update's run id) that must be fresh.
    fn restamp(&self, payload: &mut Self::Payload) -> Option<String> {
        let _ = payload;
        None
    }

    /// The payload in a form that survives a restart, or `None` if this job
    /// must not be kept. Called only when the lane persists waiting jobs.
    fn encode(&self, payload: &Self::Payload) -> Option<serde_json::Value> {
        let _ = payload;
        None
    }

    /// The payload back from [`Self::encode`]'s value, or `None` to drop the job.
    fn decode(&self, value: serde_json::Value) -> Option<Self::Payload> {
        let _ = value;
        None
    }
}

/// How a job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOutcomeState {
    Succeeded,
    Partial,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobOutcome {
    pub state: JobOutcomeState,
    pub error: Option<String>,
    /// What the job produced, reported with the finished job.
    pub result: Option<serde_json::Value>,
    /// A failure that would repeat on every attempt: the lane does not retry it.
    pub no_retry: bool,
}

impl JobOutcome {
    #[must_use]
    pub const fn succeeded() -> Self {
        Self { state: JobOutcomeState::Succeeded, error: None, result: None, no_retry: false }
    }

    #[must_use]
    pub fn partial(error: Option<String>) -> Self {
        Self { state: JobOutcomeState::Partial, error, result: None, no_retry: false }
    }

    #[must_use]
    pub fn failed(error: impl Into<String>) -> Self {
        Self { state: JobOutcomeState::Failed, error: Some(error.into()), result: None, no_retry: false }
    }

    #[must_use]
    pub const fn cancelled() -> Self {
        Self { state: JobOutcomeState::Cancelled, error: None, result: None, no_retry: false }
    }

    /// Marks a failure that retrying cannot fix (the target is gone, the server is stopping).
    #[must_use]
    pub const fn without_retry(mut self) -> Self {
        self.no_retry = true;
        self
    }

    /// Attaches what the job produced.
    #[must_use]
    pub fn with_result(mut self, result: serde_json::Value) -> Self {
        self.result = Some(result);
        self
    }
}

/// Where a lane takes progress lines from a running job.
pub(crate) trait ProgressSink: Send + Sync {
    fn report_progress(&self, id: &str, progress: String);
}

/// What a running job knows about itself.
#[derive(Clone)]
pub struct JobContext {
    id: String,
    cancel: CancellationToken,
    progress: Weak<dyn ProgressSink>,
}

impl JobContext {
    pub(crate) fn new(id: String, cancel: CancellationToken, progress: Weak<dyn ProgressSink>) -> Self {
        Self { id, cancel, progress }
    }

    #[must_use]
    pub fn id(&self) -> &str { &self.id }

    /// Fires when the job is cancelled (by request or `max_run`); lane shutdown leaves running jobs to finish.
    #[must_use]
    pub fn cancellation(&self) -> &CancellationToken { &self.cancel }

    #[must_use]
    pub fn is_cancelled(&self) -> bool { self.cancel.is_cancelled() }

    /// Resolves when the job is cancelled.
    pub async fn cancelled(&self) { self.cancel.cancelled().await; }

    /// Replaces the job's progress line, shown with the running job.
    pub fn report_progress(&self, progress: impl Into<String>) {
        if let Some(sink) = self.progress.upgrade() {
            sink.report_progress(&self.id, progress.into());
        }
    }
}

impl std::fmt::Debug for JobContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobContext")
            .field("id", &self.id)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}
