//! A lane's bookkeeping, free of tasks and locks so every rule can be tested directly.
//!
//! Each operation mutates the state and returns what the lane must do once the
//! lock is released: events to publish, whether to persist, jobs to start.

use crate::{
    clock::{add_ms, duration_ms},
    metrics::LaneMetrics,
    JobAccepted, JobActionError, JobOutcome, JobOutcomeState, JobRejection, JobRequest, JobResources, LaneSettings,
    PersistedJob,
};
use shared::model::{
    JobChange, JobDto, JobEventDto, JobLaneConfigDto, JobLaneDto, JobPriority, JobRejectReason, JobSourceDto, JobState,
};
use std::{cmp::Reverse, collections::VecDeque, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// A retry hint for a full queue when the lane has never finished a job.
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub(crate) struct JobInfo {
    pub(crate) id: String,
    pub(crate) source: JobSourceDto,
    pub(crate) priority: JobPriority,
    pub(crate) summary: String,
    pub(crate) resources: JobResources,
    pub(crate) dedupe_key: Option<String>,
    pub(crate) queued_at: i64,
    pub(crate) merged_requests: u32,
    pub(crate) cancellable_while_running: bool,
    /// Other sources this job also answers, besides `source`.
    pub(crate) requested_by: Vec<JobSourceDto>,
}

impl JobInfo {
    /// Records that `source` is waiting on this job too; `false` if it already was.
    fn add_requester(&mut self, source: &JobSourceDto) -> bool {
        if &self.source == source || self.requested_by.contains(source) {
            return false;
        }
        self.requested_by.push(source.clone());
        true
    }

    fn dto(&self, lane: &str, state: JobState) -> JobDto {
        JobDto {
            id: self.id.clone(),
            lane: lane.to_string(),
            state,
            source: self.source.clone(),
            priority: self.priority,
            summary: self.summary.clone(),
            resources: self.resources.key_list(),
            exclusive: self.resources.is_exclusive(),
            position: None,
            queued_at: self.queued_at,
            started_at: None,
            finished_at: None,
            expires_at: None,
            wait_ms: None,
            run_ms: None,
            cancel_requested: false,
            cancellable: true,
            merged_requests: self.merged_requests,
            requested_by: self.requested_by.clone(),
            progress: None,
            error: None,
            result: None,
        }
    }
}

pub(crate) struct Waiting<P> {
    info: JobInfo,
    /// Arrival order within a priority; promotion takes a rank below every other.
    rank: i64,
    enqueued: Instant,
    expires: Option<(Instant, i64)>,
    payload: P,
}

impl<P> Waiting<P> {
    fn order(&self) -> (Reverse<JobPriority>, i64) { (Reverse(self.info.priority), self.rank) }

    fn dto(&self, lane: &str, position: usize) -> JobDto {
        let mut dto = self.info.dto(lane, JobState::Queued);
        dto.position = Some(u32::try_from(position + 1).unwrap_or(u32::MAX));
        dto.expires_at = self.expires.map(|(_, at)| at);
        dto
    }
}

pub(crate) struct Running {
    info: JobInfo,
    wait_ms: u64,
    started: Instant,
    started_at: i64,
    cancel: CancellationToken,
    cancel_requested: bool,
    progress: Option<String>,
}

impl Running {
    fn dto(&self, lane: &str) -> JobDto {
        let mut dto = self.info.dto(lane, JobState::Running);
        dto.started_at = Some(self.started_at);
        dto.wait_ms = Some(self.wait_ms);
        dto.cancel_requested = self.cancel_requested;
        dto.cancellable = self.info.cancellable_while_running && !self.cancel_requested;
        dto.progress.clone_from(&self.progress);
        dto
    }
}

/// A job the lane must start now.
pub(crate) struct Start<P> {
    pub(crate) id: String,
    pub(crate) payload: P,
    pub(crate) cancel: CancellationToken,
}

/// What the lane does after releasing its lock.
#[derive(Debug, Default)]
#[must_use]
pub(crate) struct Effects {
    pub(crate) events: Vec<JobEventDto>,
    /// Waiting jobs changed and the lane persists them.
    pub(crate) persist: bool,
    /// Something changed that may let another job start.
    pub(crate) wake: bool,
}

impl Effects {
    pub(crate) fn merge(&mut self, other: Self) {
        self.events.extend(other.events);
        self.persist |= other.persist;
        self.wake |= other.wake;
    }
}

pub(crate) struct LaneState<P> {
    lane: String,
    settings: LaneSettings,
    closed: bool,
    next_rank: i64,
    /// Sorted by [`Waiting::order`]: the order jobs start in.
    waiting: Vec<Waiting<P>>,
    running: Vec<Running>,
    /// Newest first.
    history: VecDeque<JobDto>,
    metrics: LaneMetrics,
}

impl<P> LaneState<P> {
    pub(crate) fn new(lane: impl Into<String>, settings: LaneSettings) -> Self {
        Self {
            lane: lane.into(),
            settings,
            closed: false,
            next_rank: 0,
            waiting: Vec::new(),
            running: Vec::new(),
            history: VecDeque::new(),
            metrics: LaneMetrics::default(),
        }
    }

    pub(crate) fn settings(&self) -> &LaneSettings { &self.settings }

    fn event(&self, change: JobChange, job: JobDto) -> JobEventDto {
        debug_assert_eq!(job.lane, self.lane);
        JobEventDto { change, job }
    }

    fn insert_waiting(&mut self, waiting: Waiting<P>) -> usize {
        let order = waiting.order();
        let index = self.waiting.partition_point(|existing| existing.order() <= order);
        self.waiting.insert(index, waiting);
        self.metrics.observe_depth(self.waiting.len(), self.running.len());
        index
    }

    fn take_rank(&mut self) -> i64 {
        let rank = self.next_rank;
        self.next_rank += 1;
        rank
    }

    fn retry_after(&self) -> Duration {
        self.metrics.run.mean().map_or(DEFAULT_RETRY_AFTER, |mean_ms| {
            let per_slot = mean_ms / u64::try_from(self.settings.max_parallel).unwrap_or(1).max(1);
            Duration::from_millis(per_slot).max(Duration::from_secs(1))
        })
    }

    fn rejection(&self, reason: JobRejectReason) -> JobRejection {
        JobRejection {
            reason,
            queued: u32::try_from(self.waiting.len()).unwrap_or(u32::MAX),
            queue_size: u32::try_from(self.settings.queue_size).unwrap_or(u32::MAX),
            retry_after: (reason != JobRejectReason::Closed).then(|| self.retry_after()),
        }
    }

    fn persist_flag(&self) -> bool { self.settings.persist_pending }

    /// Like [`Self::submit`], but `Ok(None)` and nothing queued when a waiting or running job
    /// already holds a resource of the request. Checked and queued in one step, so no job
    /// can appear between the check and the submit.
    pub(crate) fn submit_unless_active(
        &mut self,
        request: JobRequest<P>,
        now: Instant,
        now_ms: i64,
    ) -> Result<Option<(JobAccepted, Effects)>, JobRejection> {
        let active = self
            .waiting
            .iter()
            .map(|job| &job.info)
            .chain(self.running.iter().map(|job| &job.info))
            .any(|info| info.resources.conflicts_with(&request.resources));
        if active && !self.closed {
            self.metrics.submitted += 1;
            return Ok(None);
        }
        self.submit(request, now, now_ms).map(Some)
    }

    pub(crate) fn submit(
        &mut self,
        request: JobRequest<P>,
        now: Instant,
        now_ms: i64,
    ) -> Result<(JobAccepted, Effects), JobRejection> {
        self.metrics.submitted += 1;
        if self.closed {
            return Err(self.rejection(JobRejectReason::Closed));
        }
        let priority = request.priority.unwrap_or_else(|| request.source.kind.default_priority());

        if let Some(key) = request.dedupe_key.as_deref() {
            if let Some(index) = self.waiting.iter().position(|job| job.info.dedupe_key.as_deref() == Some(key)) {
                return Ok(self.merge_into(index, priority, &request.source));
            }
            if request.reuse_running {
                if let Some(index) = self.running.iter().position(|job| job.info.dedupe_key.as_deref() == Some(key)) {
                    return Ok(self.reuse(index, &request.source));
                }
            }
        }

        if self.waiting.len() >= self.settings.queue_size {
            self.metrics.rejected_full += 1;
            return Err(self.rejection(JobRejectReason::QueueFull));
        }
        let plugin_limit =
            self.settings.per_plugin_limit.filter(|_| request.source.kind == shared::model::JobSourceKind::Plugin);
        let limit = match (self.settings.per_source_limit, plugin_limit) {
            (Some(source), Some(plugin)) => Some(source.min(plugin)),
            (source, plugin) => source.or(plugin),
        };
        if let Some(limit) = limit {
            if self.waiting.iter().filter(|job| job.info.source == request.source).count() >= limit {
                self.metrics.rejected_source_limit += 1;
                return Err(self.rejection(JobRejectReason::SourceLimit));
            }
        }

        let id = request.id.unwrap_or_else(crate::generate_job_id);
        let ttl = request.expires_in.or(self.settings.pending_ttl);
        let rank = self.take_rank();
        let waiting = Waiting {
            info: JobInfo {
                id: id.clone(),
                source: request.source,
                priority,
                summary: request.summary,
                resources: request.resources,
                dedupe_key: request.dedupe_key,
                queued_at: now_ms,
                merged_requests: 0,
                cancellable_while_running: request.cancellable_while_running,
                requested_by: Vec::new(),
            },
            rank,
            enqueued: now,
            expires: ttl.map(|ttl| (now + ttl, add_ms(now_ms, ttl))),
            payload: request.payload,
        };
        self.metrics.accepted += 1;
        let index = self.insert_waiting(waiting);
        let event = self.event(JobChange::Queued, self.waiting[index].dto(&self.lane, index));
        Ok((
            JobAccepted { id, position: u32::try_from(index + 1).unwrap_or(u32::MAX), merged: false },
            Effects { events: vec![event], persist: self.persist_flag(), wake: true },
        ))
    }

    /// Answers a request with the running job `index` that does the same work.
    fn reuse(&mut self, index: usize, source: &JobSourceDto) -> (JobAccepted, Effects) {
        self.metrics.merged += 1;
        let job = &mut self.running[index];
        job.info.merged_requests = job.info.merged_requests.saturating_add(1);
        job.info.add_requester(source);
        let (id, dto) = (job.info.id.clone(), job.dto(&self.lane));
        let event = self.event(JobChange::Merged, dto);
        (JobAccepted { id, position: 0, merged: true }, Effects { events: vec![event], ..Effects::default() })
    }

    /// Folds a request into the waiting job at `index`, raising its priority if the request ranks higher.
    fn merge_into(&mut self, index: usize, priority: JobPriority, source: &JobSourceDto) -> (JobAccepted, Effects) {
        self.metrics.merged += 1;
        let mut job = self.waiting.remove(index);
        job.info.merged_requests = job.info.merged_requests.saturating_add(1);
        job.info.add_requester(source);
        job.info.priority = job.info.priority.max(priority);
        let id = job.info.id.clone();
        let index = self.insert_waiting(job);
        let event = self.event(JobChange::Merged, self.waiting[index].dto(&self.lane, index));
        (
            JobAccepted { id, position: u32::try_from(index + 1).unwrap_or(u32::MAX), merged: true },
            Effects { events: vec![event], persist: self.persist_flag(), wake: false },
        )
    }

    fn record_history(&mut self, job: JobDto) {
        self.history.push_front(job);
        self.history.truncate(self.settings.history_size);
    }

    /// Drops every waiting job whose expiry has passed.
    pub(crate) fn expire(&mut self, now: Instant, now_ms: i64) -> Effects {
        let mut effects = Effects::default();
        let mut index = 0;
        while index < self.waiting.len() {
            if self.waiting[index].expires.is_some_and(|(at, _)| at <= now) {
                let job = self.waiting.remove(index);
                self.metrics.expired += 1;
                let mut dto = job.info.dto(&self.lane, JobState::Expired);
                dto.cancellable = false;
                dto.finished_at = Some(now_ms);
                dto.expires_at = job.expires.map(|(_, at)| at);
                dto.error = Some("Waited longer than the queue's expiry".to_string());
                self.record_history(dto.clone());
                effects.events.push(self.event(JobChange::Finished, dto));
                effects.persist = self.persist_flag();
            } else {
                index += 1;
            }
        }
        effects
    }

    /// The earliest moment a waiting job expires.
    pub(crate) fn next_expiry(&self) -> Option<Instant> {
        self.waiting.iter().filter_map(|job| job.expires.map(|(at, _)| at)).min()
    }

    /// Moves every job that may start now from the queue to the running set.
    ///
    /// Walks the queue in order. A job that conflicts with a running job, or with
    /// an earlier job that is itself waiting on a conflict, stays: its resources
    /// join the blocked set, so no later job sharing them can overtake it.
    ///
    /// `prepare` (the executor's [`crate::JobExecutor::prepare`]) refreshes each
    /// considered job's resources first, so a job is checked against what it
    /// will touch now, not what it touched when it was queued.
    pub(crate) fn take_startable(
        &mut self,
        now: Instant,
        now_ms: i64,
        prepare: &mut dyn FnMut(&mut P) -> Option<JobResources>,
    ) -> (Vec<Start<P>>, Effects) {
        let mut starts = Vec::new();
        let mut effects = Effects::default();
        if self.closed {
            return (starts, effects);
        }
        let mut blocked: Vec<JobResources> = self.running.iter().map(|job| job.info.resources.clone()).collect();
        let mut index = 0;
        while index < self.waiting.len() && self.running.len() < self.settings.max_parallel {
            if let Some(fresh) = prepare(&mut self.waiting[index].payload) {
                self.waiting[index].info.resources = fresh;
            }
            let resources = &self.waiting[index].info.resources;
            if blocked.iter().any(|held| held.conflicts_with(resources)) {
                blocked.push(resources.clone());
                index += 1;
                continue;
            }
            let job = self.waiting.remove(index);
            blocked.push(job.info.resources.clone());
            let wait_ms = duration_ms(now.saturating_duration_since(job.enqueued));
            self.metrics.started += 1;
            self.metrics.wait.record(wait_ms);
            // Not a child of the lane's shutdown: a lane that stops dispatching leaves running jobs alone.
            let cancel = CancellationToken::new();
            let running = Running {
                info: job.info,
                wait_ms,
                started: now,
                started_at: now_ms,
                cancel: cancel.clone(),
                cancel_requested: false,
                progress: None,
            };
            effects.events.push(self.event(JobChange::Started, running.dto(&self.lane)));
            starts.push(Start { id: running.info.id.clone(), payload: job.payload, cancel });
            self.running.push(running);
            self.metrics.observe_depth(self.waiting.len(), self.running.len());
        }
        if !starts.is_empty() {
            effects.persist = self.persist_flag();
        }
        (starts, effects)
    }

    /// Records the end of a running job.
    pub(crate) fn finish(&mut self, id: &str, outcome: JobOutcome, now: Instant, now_ms: i64) -> Effects {
        let Some(index) = self.running.iter().position(|job| job.info.id == id) else {
            return Effects::default();
        };
        let job = self.running.remove(index);
        let run_ms = duration_ms(now.saturating_duration_since(job.started));
        self.metrics.run.record(run_ms);
        let state = match outcome.state {
            JobOutcomeState::Succeeded => {
                self.metrics.succeeded += 1;
                for resource in job.info.resources.key_list() {
                    self.metrics.last_success.insert(resource, now_ms);
                }
                JobState::Succeeded
            }
            JobOutcomeState::Partial => {
                self.metrics.partial += 1;
                JobState::Partial
            }
            JobOutcomeState::Failed => {
                self.metrics.failed += 1;
                JobState::Failed
            }
            JobOutcomeState::Cancelled => {
                self.metrics.cancelled += 1;
                JobState::Cancelled
            }
        };
        let mut dto = job.dto(&self.lane);
        dto.state = state;
        dto.cancel_requested = false;
        dto.cancellable = false;
        dto.finished_at = Some(now_ms);
        dto.run_ms = Some(run_ms);
        dto.error = outcome.error;
        dto.result = outcome.result;
        self.record_history(dto.clone());
        Effects { events: vec![self.event(JobChange::Finished, dto)], persist: false, wake: true }
    }

    /// Cancels a waiting job outright, or asks a running one to stop.
    pub(crate) fn cancel(&mut self, id: &str, now_ms: i64) -> Result<(JobDto, Effects), JobActionError> {
        if let Some(index) = self.waiting.iter().position(|job| job.info.id == id) {
            let job = self.waiting.remove(index);
            self.metrics.cancelled += 1;
            let mut dto = job.info.dto(&self.lane, JobState::Cancelled);
            dto.cancellable = false;
            dto.finished_at = Some(now_ms);
            self.record_history(dto.clone());
            let effects = Effects {
                events: vec![self.event(JobChange::Finished, dto.clone())],
                persist: self.persist_flag(),
                // A cancelled job may have been the one holding later jobs back.
                wake: true,
            };
            return Ok((dto, effects));
        }
        if let Some(job) = self.running.iter_mut().find(|job| job.info.id == id) {
            if !job.info.cancellable_while_running {
                return Err(JobActionError::NotCancellable(Box::new(job.dto(&self.lane))));
            }
            job.cancel_requested = true;
            job.cancel.cancel();
            let dto = job.dto(&self.lane);
            let effects =
                Effects { events: vec![self.event(JobChange::CancelRequested, dto.clone())], ..Effects::default() };
            return Ok((dto, effects));
        }
        Err(self.finished(id).map_or(JobActionError::NotFound, |dto| JobActionError::AlreadyFinished(Box::new(dto))))
    }

    /// Moves a waiting job to the front of the queue.
    pub(crate) fn promote(&mut self, id: &str) -> Result<(JobDto, Effects), JobActionError> {
        let Some(index) = self.waiting.iter().position(|job| job.info.id == id) else {
            if let Some(job) = self.running.iter().find(|job| job.info.id == id) {
                return Err(JobActionError::NotQueued(Box::new(job.dto(&self.lane))));
            }
            return Err(self
                .finished(id)
                .map_or(JobActionError::NotFound, |dto| JobActionError::AlreadyFinished(Box::new(dto))));
        };
        let mut job = self.waiting.remove(index);
        let front = self.waiting.iter().map(|job| job.rank).min().unwrap_or(job.rank);
        job.info.priority = JobPriority::High;
        job.rank = front.min(job.rank) - 1;
        let index = self.insert_waiting(job);
        let dto = self.waiting[index].dto(&self.lane, index);
        let effects = Effects {
            events: vec![self.event(JobChange::Promoted, dto.clone())],
            persist: self.persist_flag(),
            wake: true,
        };
        Ok((dto, effects))
    }

    /// Recomputes what every waiting job touches, for when what decided it
    /// changed (a sources reload). Running jobs keep theirs: they already hold it.
    pub(crate) fn refresh_resources(&mut self, mut resources: impl FnMut(&mut P) -> Option<JobResources>) -> Effects {
        let mut changed = false;
        for job in &mut self.waiting {
            let Some(fresh) = resources(&mut job.payload) else {
                continue;
            };
            if fresh != job.info.resources {
                job.info.resources = fresh;
                changed = true;
            }
        }
        // A narrower set may let a job start that was blocked before.
        Effects { events: Vec::new(), persist: changed && self.persist_flag(), wake: changed }
    }

    /// Records that `source` waits on this waiting or running job too, so it can
    /// read the job as its own. `None` for a job that is not waiting or running.
    pub(crate) fn add_requester(&mut self, id: &str, source: &JobSourceDto) -> Option<JobDto> {
        if let Some(index) = self.waiting.iter().position(|job| job.info.id == id) {
            self.waiting[index].info.add_requester(source);
            return Some(self.waiting[index].dto(&self.lane, index));
        }
        let job = self.running.iter_mut().find(|job| job.info.id == id)?;
        job.info.add_requester(source);
        Some(job.dto(&self.lane))
    }

    pub(crate) fn progress(&mut self, id: &str, progress: String) -> Effects {
        let Some(job) = self.running.iter_mut().find(|job| job.info.id == id) else {
            return Effects::default();
        };
        job.progress = Some(progress);
        let dto = job.dto(&self.lane);
        Effects { events: vec![self.event(JobChange::Progress, dto)], ..Effects::default() }
    }

    /// Applies new settings. Waiting jobs above a smaller `queue_size` stay; only new requests are refused.
    pub(crate) fn reconfigure(&mut self, settings: LaneSettings) -> Effects {
        let persist_toggled = settings.persist_pending != self.settings.persist_pending;
        self.settings = settings;
        self.history.truncate(self.settings.history_size);
        Effects { events: Vec::new(), persist: persist_toggled || self.persist_flag(), wake: true }
    }

    pub(crate) fn close(&mut self) { self.closed = true; }

    fn finished(&self, id: &str) -> Option<JobDto> { self.history.iter().find(|job| job.id == id).cloned() }

    pub(crate) fn job(&self, id: &str) -> Option<JobDto> {
        if let Some(index) = self.waiting.iter().position(|job| job.info.id == id) {
            return Some(self.waiting[index].dto(&self.lane, index));
        }
        if let Some(job) = self.running.iter().find(|job| job.info.id == id) {
            return Some(job.dto(&self.lane));
        }
        self.finished(id)
    }

    pub(crate) fn snapshot(&self) -> JobLaneDto {
        JobLaneDto {
            lane: self.lane.clone(),
            settings: JobLaneConfigDto::from(&self.settings),
            queued: self.waiting.iter().enumerate().map(|(index, job)| job.dto(&self.lane, index)).collect(),
            running: self.running.iter().map(|job| job.dto(&self.lane)).collect(),
            history: self.history.iter().cloned().collect(),
            metrics: self.metrics(),
        }
    }

    pub(crate) fn metrics(&self) -> shared::model::JobLaneMetricsDto {
        self.metrics.to_dto(self.waiting.len(), self.running.len())
    }

    /// The waiting jobs to persist, in queue order; a job the executor cannot encode is skipped.
    pub(crate) fn persisted(&self, encode: impl Fn(&P) -> Option<serde_json::Value>) -> Vec<PersistedJob> {
        if !self.settings.persist_pending {
            return Vec::new();
        }
        self.waiting
            .iter()
            .filter_map(|job| {
                Some(PersistedJob {
                    id: job.info.id.clone(),
                    source: job.info.source.clone(),
                    priority: job.info.priority,
                    summary: job.info.summary.clone(),
                    exclusive: job.info.resources.is_exclusive(),
                    resources: job.info.resources.key_list(),
                    dedupe_key: job.info.dedupe_key.clone(),
                    queued_at: job.info.queued_at,
                    merged_requests: job.info.merged_requests,
                    cancellable_while_running: job.info.cancellable_while_running,
                    requested_by: job.info.requested_by.clone(),
                    payload: encode(&job.payload)?,
                })
            })
            .collect()
    }

    /// Puts jobs from a previous run back in the queue, past the size limits: they were accepted once.
    ///
    /// Their expiry restarts now. Returns how many were restored.
    pub(crate) fn restore(
        &mut self,
        jobs: Vec<PersistedJob>,
        decode: impl Fn(serde_json::Value) -> Option<P>,
        now: Instant,
        now_ms: i64,
    ) -> usize {
        let mut restored = 0;
        for job in jobs {
            if self.job(&job.id).is_some() {
                continue;
            }
            let Some(payload) = decode(job.payload) else {
                log::warn!("Dropping restored job {} of lane {}: its payload no longer decodes", job.id, self.lane);
                continue;
            };
            let rank = self.take_rank();
            let ttl = self.settings.pending_ttl;
            self.insert_waiting(Waiting {
                info: JobInfo {
                    id: job.id,
                    source: job.source,
                    priority: job.priority,
                    summary: job.summary,
                    resources: JobResources::from_parts(job.exclusive, job.resources),
                    dedupe_key: job.dedupe_key,
                    queued_at: job.queued_at,
                    merged_requests: job.merged_requests,
                    cancellable_while_running: job.cancellable_while_running,
                    requested_by: job.requested_by,
                },
                rank,
                enqueued: now,
                expires: ttl.map(|ttl| (now + ttl, add_ms(now_ms, ttl))),
                payload,
            });
            restored += 1;
        }
        self.metrics.restored += u64::try_from(restored).unwrap_or(u64::MAX);
        restored
    }
}
