use crate::JobResources;
use shared::model::{JobDto, JobPriority, JobRejectReason, JobRejectedDto, JobSourceDto};
use std::time::Duration;

/// A request to queue one job.
#[derive(Debug, Clone)]
pub struct JobRequest<P> {
    pub payload: P,
    pub source: JobSourceDto,
    /// `None` takes the source's default; see [`shared::model::JobSourceKind::default_priority`].
    pub priority: Option<JobPriority>,
    pub summary: String,
    pub resources: JobResources,
    /// Requests with the same key are the same work: a new one is folded into a
    /// waiting one instead of queueing twice. A running job is matched only when
    /// `reuse_running` is set: it may have started before whatever prompted the new request.
    pub dedupe_key: Option<String>,
    /// With a `dedupe_key`, a running job with that key answers the request too, when
    /// no waiting job does. For work whose result does not depend on when it started,
    /// like downloading a file that was just downloaded.
    pub reuse_running: bool,
    /// Use this id instead of generating one; it must be unique in the lane.
    pub id: Option<String>,
    /// Overrides the lane's `pending_ttl` for this job.
    ///
    /// An unrepresentable deadline past the monotonic clock's range is treated as no expiry.
    pub expires_in: Option<Duration>,
    /// Whether the job can be stopped once it runs. A waiting job can always be cancelled.
    pub cancellable_while_running: bool,
}

impl<P> JobRequest<P> {
    pub fn new(payload: P, source: JobSourceDto, summary: impl Into<String>) -> Self {
        Self {
            payload,
            source,
            priority: None,
            summary: summary.into(),
            resources: JobResources::default(),
            dedupe_key: None,
            reuse_running: false,
            id: None,
            expires_in: None,
            cancellable_while_running: true,
        }
    }

    /// Marks the job as one that cannot be stopped once it runs.
    #[must_use]
    pub fn not_cancellable_while_running(mut self) -> Self {
        self.cancellable_while_running = false;
        self
    }

    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    #[must_use]
    pub fn with_priority(mut self, priority: JobPriority) -> Self {
        self.priority = Some(priority);
        self
    }

    #[must_use]
    pub fn with_resources(mut self, resources: JobResources) -> Self {
        self.resources = resources;
        self
    }

    #[must_use]
    pub fn with_dedupe_key(mut self, key: impl Into<String>) -> Self {
        self.dedupe_key = Some(key.into());
        self
    }

    /// A running job with the same dedupe key answers this request too; see [`JobRequest::reuse_running`].
    #[must_use]
    pub const fn reusing_running(mut self) -> Self {
        self.reuse_running = true;
        self
    }

    #[must_use]
    pub fn with_expiry(mut self, expires_in: Duration) -> Self {
        self.expires_in = Some(expires_in);
        self
    }
}

/// A request the lane took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobAccepted {
    /// The job's id. For a merged request, the id of the job it was folded into.
    pub id: String,
    /// 1-based place in the queue right after submitting.
    pub position: u32,
    /// Folded into a waiting job with the same `dedupe_key`, or into the running one
    /// for a request that reuses it (then `position` is `0`).
    pub merged: bool,
}

/// Outcome of submitting a request that skips when conflicting work is already active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobSubmitOutcome {
    /// Queued as a new job or folded into an identical waiting one.
    Accepted(JobAccepted),
    /// A waiting or running job already holds a conflicting resource and covers this request.
    CoveredBy { id: String },
}

/// A request the lane refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRejection {
    pub reason: JobRejectReason,
    pub queued: u32,
    pub queue_size: u32,
    /// A hint for when a retry may find room.
    pub retry_after: Option<Duration>,
}

impl JobRejection {
    #[must_use]
    pub fn message(&self) -> String {
        match self.reason {
            JobRejectReason::QueueFull => {
                format!("The job queue is full ({}/{} waiting); retry this request later", self.queued, self.queue_size)
            }
            JobRejectReason::SourceLimit => {
                "This source already has its share of the job queue waiting; retry this request later".to_string()
            }
            JobRejectReason::Closed => "The job queue is shutting down".to_string(),
            JobRejectReason::Paused => "The job queue is paused; resume it to run this request".to_string(),
        }
    }

    #[must_use]
    pub fn to_dto(&self, lane: &str) -> JobRejectedDto {
        JobRejectedDto {
            error: self.message(),
            reason: self.reason,
            lane: lane.to_string(),
            queued: self.queued,
            queue_size: self.queue_size,
            retry_after_secs: self.retry_after.map(|after| after.as_secs().max(1)),
        }
    }
}

/// Why cancelling or promoting a job did nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum JobActionError {
    NotFound,
    /// The job already finished; this is how it ended.
    AlreadyFinished(Box<JobDto>),
    /// Only a waiting job can be promoted; this one is running.
    NotQueued(Box<JobDto>),
    /// The job is running and cannot be stopped midway.
    NotCancellable(Box<JobDto>),
    /// Only a failed, partial, expired or cancelled job can be queued again, and only
    /// while the lane still holds what it needs to run it (not after a restart).
    NotRetryable(Box<JobDto>),
    /// The lane would not take the job again.
    Rejected(JobRejection),
}
