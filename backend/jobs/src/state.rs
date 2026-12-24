//! A lane's bookkeeping, free of tasks and locks so every rule can be tested directly.
//!
//! Each operation mutates the state and returns what the lane must do once the
//! lock is released: events to publish, whether to persist, jobs to start.

use crate::{
    clock::{add_ms, duration_ms},
    metrics::LaneMetrics,
    JobAccepted, JobActionError, JobOutcome, JobOutcomeState, JobRejection, JobRequest, JobResources, JobSubmitOutcome,
    LaneSettings, PersistedJob,
};
use shared::model::{
    JobChange, JobDto, JobEventDto, JobLaneConfigDto, JobLaneDto, JobPriority, JobRejectReason, JobSourceDto, JobState,
    MAX_JOB_RETRY_DELAY_SECS,
};
use std::{
    cmp::Reverse,
    collections::{HashMap, VecDeque},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// A limit in seconds as a person reads it.
fn describe_secs(secs: u64) -> String {
    match secs {
        0..=119 => format!("{secs}s"),
        120..=7199 => format!("{} min", secs / 60),
        _ => format!("{} h", secs / 3600),
    }
}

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
    /// Which run this is, counting from 1.
    pub(crate) attempt: u32,
    /// How the previous attempt failed, for a job waiting for its retry.
    pub(crate) last_error: Option<String>,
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
            attempt: self.attempt,
            retry_at: None,
            timed_out: false,
            retries_exhausted: false,
            retryable: false,
            progress: None,
            error: self.last_error.clone(),
            result: None,
        }
    }
}

pub(crate) struct Waiting<P> {
    info: JobInfo,
    /// Arrival order within a priority; promotion takes a rank below every other.
    rank: i64,
    enqueued: Instant,
    /// Wall-clock milliseconds of `enqueued`; `info.queued_at` keeps the first arrival across a restart.
    enqueued_ms: i64,
    expires: Option<(Instant, i64)>,
    /// Whether `expires` tracks `settings.pending_ttl` (rather than a request override or no-expiry retry).
    uses_default_ttl: bool,
    /// A retry does not start before this.
    not_before: Option<(Instant, i64)>,
    /// The wait alert was raised for this job.
    alerted: bool,
    payload: P,
}

fn deadline_at(now: Instant, now_ms: i64, duration: Duration) -> Option<(Instant, i64)> {
    now.checked_add(duration).map(|instant| (instant, add_ms(now_ms, duration)))
}

impl<P> Waiting<P> {
    fn order(&self) -> (Reverse<JobPriority>, i64) { (Reverse(self.info.priority), self.rank) }

    fn dto(&self, lane: &str, position: usize) -> JobDto {
        let mut dto = self.info.dto(lane, JobState::Queued);
        dto.position = Some(u32::try_from(position + 1).unwrap_or(u32::MAX));
        dto.expires_at = self.expires.map(|(_, at)| at);
        dto.retry_at = self.not_before.map(|(_, at)| at);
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
    /// The job passed `max_run`; the limit it passed, in seconds.
    timed_out: Option<u64>,
}

impl Running {
    fn dto(&self, lane: &str) -> JobDto {
        let mut dto = self.info.dto(lane, JobState::Running);
        dto.started_at = Some(self.started_at);
        dto.wait_ms = Some(self.wait_ms);
        dto.cancel_requested = self.cancel_requested;
        dto.cancellable = self.info.cancellable_while_running && !self.cancel_requested;
        dto.timed_out = self.timed_out.is_some();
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
    /// Set while an operator holds the lane: waiting jobs stay, and their clocks stand still.
    paused_since: Option<Instant>,
    next_rank: i64,
    /// Sorted by [`Waiting::order`]: the order jobs start in.
    waiting: Vec<Waiting<P>>,
    running: Vec<Running>,
    /// Newest first.
    history: VecDeque<JobDto>,
    /// What it takes to queue a finished job again, for the jobs still in `history`.
    retry_store: HashMap<String, (JobInfo, P)>,
    metrics: LaneMetrics,
}

impl<P> LaneState<P> {
    pub(crate) fn new(lane: impl Into<String>, settings: LaneSettings) -> Self {
        Self {
            lane: lane.into(),
            settings,
            closed: false,
            paused_since: None,
            next_rank: 0,
            waiting: Vec::new(),
            running: Vec::new(),
            history: VecDeque::new(),
            retry_store: HashMap::new(),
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

    pub(crate) fn rejection(&self, reason: JobRejectReason) -> JobRejection {
        JobRejection {
            reason,
            queued: u32::try_from(self.waiting.len()).unwrap_or(u32::MAX),
            queue_size: u32::try_from(self.settings.queue_size).unwrap_or(u32::MAX),
            // Nobody knows when a paused lane is resumed.
            retry_after: (!matches!(reason, JobRejectReason::Closed | JobRejectReason::Paused))
                .then(|| self.retry_after()),
        }
    }

    /// Whether waiting jobs belong on disk. A paused lane keeps them there whatever the setting
    /// says: the pause outlives a restart, so the work that piled up behind it does too.
    fn persist_flag(&self) -> bool { self.settings.persist_pending || self.is_paused() }

    pub(crate) fn is_paused(&self) -> bool { self.paused_since.is_some() }

    /// Holds waiting jobs back, or lets them start again. Running jobs are not touched.
    ///
    /// Jobs neither expire nor raise a wait alert during a pause; resuming moves their clocks on
    /// by the time they were held.
    pub(crate) fn set_paused(&mut self, paused: bool, now: Instant) -> Effects {
        match (self.paused_since, paused) {
            (None, true) => self.paused_since = Some(now),
            (Some(since), false) => {
                self.paused_since = None;
                for job in &mut self.waiting {
                    let held = now.saturating_duration_since(job.enqueued.max(since));
                    job.enqueued += held;
                    job.enqueued_ms = add_ms(job.enqueued_ms, held);
                    job.expires = job.expires.and_then(|(at, at_ms)| deadline_at(at, at_ms, held));
                }
            }
            _ => return Effects::default(),
        }
        Effects { persist: true, wake: true, ..Effects::default() }
    }

    fn waiting_dto(&self, index: usize) -> JobDto {
        let mut dto = self.waiting[index].dto(&self.lane, index);
        if self.is_paused() {
            dto.expires_at = None;
        }
        dto
    }

    /// Whether a new waiting job from `source` fits the queue and the source's share of it.
    fn admit(&mut self, source: &JobSourceDto) -> Result<(), JobRejection> {
        if self.waiting.len() >= self.settings.queue_size {
            self.metrics.rejected_full += 1;
            return Err(self.rejection(JobRejectReason::QueueFull));
        }
        let plugin_limit =
            self.settings.per_plugin_limit.filter(|_| source.kind == shared::model::JobSourceKind::Plugin);
        let limit = match (self.settings.per_source_limit, plugin_limit) {
            (Some(source), Some(plugin)) => Some(source.min(plugin)),
            (source, plugin) => source.or(plugin),
        };
        if let Some(limit) = limit {
            if self.waiting.iter().filter(|job| &job.info.source == source).count() >= limit {
                self.metrics.rejected_source_limit += 1;
                return Err(self.rejection(JobRejectReason::SourceLimit));
            }
        }
        Ok(())
    }

    /// Like [`Self::submit`], but returns [`JobSubmitOutcome::CoveredBy`] and queues nothing when
    /// a waiting or running job already holds a resource of the request. Checked and queued in one
    /// step, so no job can appear or finish between the check, requester attachment, and submit.
    pub(crate) fn submit_unless_active(
        &mut self,
        request: JobRequest<P>,
        add_requester_on_skip: bool,
        now: Instant,
        now_ms: i64,
    ) -> Result<(JobSubmitOutcome, Effects), JobRejection> {
        if !self.closed {
            if let Some(job) = self.running.iter_mut().find(|job| job.info.resources.conflicts_with(&request.resources))
            {
                self.metrics.submitted += 1;
                if add_requester_on_skip {
                    job.info.add_requester(&request.source);
                }
                return Ok((JobSubmitOutcome::CoveredBy { id: job.info.id.clone() }, Effects::default()));
            }
            if let Some(index) =
                self.waiting.iter().position(|job| job.info.resources.conflicts_with(&request.resources))
            {
                self.metrics.submitted += 1;
                let added = add_requester_on_skip && self.waiting[index].info.add_requester(&request.source);
                let id = self.waiting[index].info.id.clone();
                let effects = Effects { persist: added && self.persist_flag(), ..Effects::default() };
                return Ok((JobSubmitOutcome::CoveredBy { id }, effects));
            }
        }
        self.submit(request, now, now_ms).map(|(accepted, effects)| (JobSubmitOutcome::Accepted(accepted), effects))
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

        self.admit(&request.source)?;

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
                attempt: 1,
                last_error: None,
            },
            rank,
            enqueued: now,
            enqueued_ms: now_ms,
            expires: ttl.and_then(|ttl| deadline_at(now, now_ms, ttl)),
            uses_default_ttl: request.expires_in.is_none(),
            not_before: None,
            alerted: false,
            payload: request.payload,
        };
        self.metrics.accepted += 1;
        let index = self.insert_waiting(waiting);
        let event = self.event(JobChange::Queued, self.waiting_dto(index));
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
        let new_index = self.insert_waiting(job);
        let event = self.event(JobChange::Merged, self.waiting_dto(new_index));
        (
            JobAccepted { id, position: u32::try_from(new_index + 1).unwrap_or(u32::MAX), merged: true },
            Effects { events: vec![event], persist: self.persist_flag(), wake: new_index != index },
        )
    }

    fn record_history(&mut self, job: JobDto) {
        self.history.push_front(job);
        self.truncate_history();
    }

    /// Drops history entries past `history_size` and removes their retry payloads.
    fn truncate_history(&mut self) {
        while self.history.len() > self.settings.history_size {
            if let Some(evicted) = self.history.pop_back() {
                self.retry_store.remove(&evicted.id);
            }
        }
    }

    /// Remembers how to queue the finished job `id` again.
    fn keep_for_retry(&mut self, id: &str, info: JobInfo, payload: P) {
        if self.history.front().is_some_and(|job| job.id == id) || self.history.iter().any(|job| job.id == id) {
            self.retry_store.insert(id.to_string(), (info, payload));
        }
    }

    fn mark_retryable(&self, mut dto: JobDto) -> JobDto {
        dto.retryable = dto.state.is_terminal() && self.retry_store.contains_key(&dto.id);
        dto
    }

    fn expire_waiting_at(&mut self, index: usize, now_ms: i64, effects: &mut Effects) {
        let job = self.waiting.remove(index);
        self.metrics.expired += 1;
        let mut dto = job.info.dto(&self.lane, JobState::Expired);
        dto.cancellable = false;
        dto.finished_at = Some(now_ms);
        dto.expires_at = job.expires.map(|(_, at)| at);
        dto.error = Some("Waited longer than the queue's expiry".to_string());
        let Waiting { info, payload, .. } = job;
        self.record_history(dto.clone());
        self.keep_for_retry(&dto.id, info, payload);
        dto.retryable = self.retry_store.contains_key(&dto.id);
        effects.events.push(self.event(JobChange::Finished, dto));
        effects.persist = self.persist_flag();
    }

    /// Drops every waiting job whose expiry has passed.
    pub(crate) fn expire(&mut self, now: Instant, now_ms: i64) -> Effects {
        let mut effects = Effects::default();
        if self.is_paused() {
            return effects;
        }
        let mut index = 0;
        while index < self.waiting.len() {
            if self.waiting[index].expires.is_some_and(|(at, _)| at <= now) {
                self.expire_waiting_at(index, now_ms, &mut effects);
            } else {
                index += 1;
            }
        }
        effects
    }

    /// Flags every running job that passed `max_run` and every waiting job that passed `wait_alert`.
    ///
    /// A running job that can be stopped is asked to; one that cannot is only flagged.
    /// Either way the lane publishes the change once, and the job's end follows from its own run.
    pub(crate) fn check_deadlines(&mut self, now: Instant) -> Effects {
        let mut effects = Effects::default();
        if let Some(max_run) = self.settings.max_run {
            for index in 0..self.running.len() {
                let job = &mut self.running[index];
                let elapsed = now.saturating_duration_since(job.started);
                if job.timed_out.is_some() || elapsed < max_run {
                    continue;
                }
                job.timed_out = Some(max_run.as_secs());
                if job.info.cancellable_while_running {
                    job.cancel_requested = true;
                    job.cancel.cancel();
                }
                let mut dto = job.dto(&self.lane);
                dto.run_ms = Some(duration_ms(elapsed));
                effects.events.push(self.event(JobChange::TimedOut, dto));
            }
        }
        if let Some(wait_alert) = self.settings.wait_alert.filter(|_| !self.is_paused()) {
            for index in 0..self.waiting.len() {
                let job = &self.waiting[index];
                let elapsed = now.saturating_duration_since(job.enqueued);
                // A retry waits out its backoff on purpose; that is not a delay.
                if job.alerted || job.info.attempt > 1 || elapsed < wait_alert {
                    continue;
                }
                self.waiting[index].alerted = true;
                let mut dto = self.waiting_dto(index);
                dto.wait_ms = Some(duration_ms(elapsed));
                effects.events.push(self.event(JobChange::Delayed, dto));
            }
        }
        effects
    }

    /// The earliest moment after `now` that [`Self::expire`], [`Self::check_deadlines`]
    /// or a retry's backoff has something to do.
    ///
    /// Moments that already passed are not returned: whatever they were for was just
    /// handled, and sleeping until a past instant would only spin the dispatcher.
    pub(crate) fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let max_run = self.settings.max_run;
        let wait_alert = self.settings.wait_alert;
        let held = self.is_paused();
        let waiting = self.waiting.iter().filter(|_| !held).flat_map(|job| {
            let alert = wait_alert
                .filter(|_| !job.alerted && job.info.attempt <= 1)
                .and_then(|limit| job.enqueued.checked_add(limit));
            [job.expires.map(|(at, _)| at), job.not_before.map(|(at, _)| at), alert]
        });
        let running = self
            .running
            .iter()
            .map(|job| max_run.filter(|_| job.timed_out.is_none()).and_then(|limit| job.started.checked_add(limit)));
        waiting.chain(running).flatten().filter(|at| *at > now).min()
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
    #[cfg(test)]
    pub(crate) fn take_startable(
        &mut self,
        now: Instant,
        now_ms: i64,
        prepare: &mut dyn FnMut(&mut P) -> Option<JobResources>,
    ) -> (Vec<Start<P>>, Effects) {
        self.take_startable_with_clock(&mut || (now, now_ms), prepare)
    }

    /// Like [`Self::take_startable`], reading `clock` before each waiting-to-running
    /// transition so a job that expired during `prepare` never starts.
    pub(crate) fn take_startable_with_clock(
        &mut self,
        clock: &mut dyn FnMut() -> (Instant, i64),
        prepare: &mut dyn FnMut(&mut P) -> Option<JobResources>,
    ) -> (Vec<Start<P>>, Effects) {
        let mut starts = Vec::new();
        let mut effects = Effects::default();
        if self.closed || self.is_paused() {
            return (starts, effects);
        }
        let mut blocked: Vec<JobResources> = self.running.iter().map(|job| job.info.resources.clone()).collect();
        let mut index = 0;
        while index < self.waiting.len() && self.running.len() < self.settings.max_parallel {
            let (now, now_ms) = clock();
            if self.waiting[index].expires.is_some_and(|(at, _)| at <= now) {
                self.expire_waiting_at(index, now_ms, &mut effects);
                continue;
            }
            // A retry sitting out its backoff holds nothing back: it is waiting on time, not on a resource.
            if self.waiting[index].not_before.is_some_and(|(at, _)| at > now) {
                index += 1;
                continue;
            }
            if let Some(fresh) = prepare(&mut self.waiting[index].payload) {
                self.waiting[index].info.resources = fresh;
            }
            let resources = &self.waiting[index].info.resources;
            if blocked.iter().any(|held| held.conflicts_with(resources)) {
                blocked.push(resources.clone());
                index += 1;
                continue;
            }
            let (now, now_ms) = clock();
            if self.waiting[index].expires.is_some_and(|(at, _)| at <= now) {
                self.expire_waiting_at(index, now_ms, &mut effects);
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
                timed_out: None,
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
    pub(crate) fn finish(
        &mut self,
        id: &str,
        mut outcome: JobOutcome,
        retry: Option<P>,
        now: Instant,
        now_ms: i64,
    ) -> Effects {
        let Some(index) = self.running.iter().position(|job| job.info.id == id) else {
            return Effects::default();
        };
        let job = self.running.remove(index);
        let elapsed = now.saturating_duration_since(job.started);
        let run_ms = duration_ms(elapsed);
        self.metrics.run.record(run_ms);
        let timed_out_now = job.timed_out.is_none() && self.settings.max_run.is_some_and(|max_run| elapsed >= max_run);
        let timed_out = job.timed_out.is_some() || timed_out_now;
        let mut events = Vec::new();
        if timed_out_now {
            let mut timeout_dto = job.dto(&self.lane);
            timeout_dto.timed_out = true;
            timeout_dto.run_ms = Some(run_ms);
            events.push(self.event(JobChange::TimedOut, timeout_dto));
        }
        // A job stopped for running too long did not choose to stop: it failed.
        if let Some(limit_secs) = job.timed_out {
            if outcome.state == JobOutcomeState::Cancelled {
                outcome = JobOutcome {
                    state: JobOutcomeState::Failed,
                    error: Some(format!("Stopped after running longer than {}", describe_secs(limit_secs))),
                    result: outcome.result,
                    no_retry: true,
                };
            }
        }
        // A failed job goes back for another attempt while the lane allows it. A job that
        // ran too long or was already asked to stop is not retried.
        let may_retry = outcome.state == JobOutcomeState::Failed
            && !job.cancel_requested
            && !timed_out
            && !outcome.no_retry
            && !self.closed
            && job.info.attempt <= self.settings.retry_attempts;
        let retry = if may_retry {
            match retry {
                Some(payload) => return self.requeue_for_retry(job, outcome.error, payload, now, now_ms),
                None => None,
            }
        } else {
            retry
        };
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
        dto.timed_out = timed_out;
        dto.cancel_requested = false;
        dto.cancellable = false;
        dto.finished_at = Some(now_ms);
        dto.run_ms = Some(run_ms);
        dto.error = outcome.error;
        dto.result = outcome.result;
        // The last allowed attempt failed, after the lane had retried the job.
        dto.retries_exhausted = state == JobState::Failed
            && !job.cancel_requested
            && job.info.attempt > 1
            && job.info.attempt > self.settings.retry_attempts
            && !timed_out
            && !outcome.no_retry
            && !self.closed;
        self.record_history(dto.clone());
        if state != JobState::Succeeded {
            if let Some(payload) = retry {
                self.keep_for_retry(id, job.info, payload);
            }
        }
        dto.retryable = self.retry_store.contains_key(id);
        events.push(self.event(JobChange::Finished, dto));
        Effects { events, persist: false, wake: true }
    }

    /// Puts a failed job back in the queue for its next attempt, after the backoff.
    fn requeue_for_retry(
        &mut self,
        job: Running,
        error: Option<String>,
        payload: P,
        now: Instant,
        now_ms: i64,
    ) -> Effects {
        let delay = self.settings.retry_delay(job.info.attempt);
        let mut info = job.info;
        info.attempt += 1;
        info.last_error = error;
        info.queued_at = now_ms;
        let rank = self.take_rank();
        let index = self.insert_waiting(Waiting {
            info,
            rank,
            enqueued: now,
            enqueued_ms: now_ms,
            // The job was accepted once; it does not expire while it waits for its retry.
            expires: None,
            uses_default_ttl: false,
            not_before: deadline_at(now, now_ms, delay),
            alerted: false,
            payload,
        });
        let dto = self.waiting_dto(index);
        Effects { events: vec![self.event(JobChange::Retrying, dto)], persist: self.persist_flag(), wake: true }
    }

    /// Queues a finished job again as a new job of `source`.
    ///
    /// The old history entry stays. The lane keeps what it needs to run a job again only
    /// while the job is in the history and only until this process restarts.
    #[cfg(test)]
    pub(crate) fn retry(
        &mut self,
        id: &str,
        source: JobSourceDto,
        now: Instant,
        now_ms: i64,
    ) -> Result<(JobAccepted, Effects), JobActionError> {
        self.retry_with(id, source, now, now_ms, |_| None)
    }

    /// Like [`Self::retry`]; `restamp` may change the payload for its new life and name the new job's id.
    pub(crate) fn retry_with(
        &mut self,
        id: &str,
        source: JobSourceDto,
        now: Instant,
        now_ms: i64,
        restamp: impl FnOnce(&mut P) -> Option<String>,
    ) -> Result<(JobAccepted, Effects), JobActionError> {
        let Some((info, _)) = self.retry_store.get(id) else {
            return Err(self
                .job(id)
                .map_or(JobActionError::NotFound, |dto| JobActionError::NotRetryable(Box::new(dto))));
        };
        if self.closed {
            return Err(JobActionError::Rejected(self.rejection(JobRejectReason::Closed)));
        }
        // Checked before the payload leaves the store, so a refused retry can be tried again.
        let joins_waiting = info
            .dedupe_key
            .as_deref()
            .is_some_and(|key| self.waiting.iter().any(|job| job.info.dedupe_key.as_deref() == Some(key)));
        if !joins_waiting {
            self.admit(&source).map_err(JobActionError::Rejected)?;
        }
        let Some((info, mut payload)) = self.retry_store.remove(id) else {
            return Err(JobActionError::NotFound);
        };
        let new_id = restamp(&mut payload);
        let request = JobRequest {
            payload,
            source,
            priority: Some(info.priority),
            summary: info.summary,
            resources: info.resources,
            dedupe_key: info.dedupe_key,
            reuse_running: false,
            id: new_id,
            expires_in: None,
            cancellable_while_running: info.cancellable_while_running,
        };
        self.submit(request, now, now_ms).map_err(JobActionError::Rejected)
    }

    /// Forgets every finished job. Returns how many there were.
    pub(crate) fn clear_history(&mut self) -> usize {
        let cleared = self.history.len();
        self.history.clear();
        self.retry_store.clear();
        cleared
    }

    /// The finished jobs to keep across a restart, newest first.
    pub(crate) fn history_for_store(&self) -> Vec<JobDto> {
        if !self.settings.persist_history {
            return Vec::new();
        }
        self.history.iter().cloned().collect()
    }

    /// Takes the history a previous run kept; what it needs to run those jobs again is gone.
    pub(crate) fn restore_history(&mut self, jobs: Vec<JobDto>) {
        let lane = &self.lane;
        let mut kept: Vec<JobDto> = jobs
            .into_iter()
            .filter(|job| &job.lane == lane && job.state.is_terminal())
            .map(|mut job| {
                job.retryable = false;
                job
            })
            .collect();
        kept.truncate(self.settings.history_size);
        self.history = kept.into();
    }

    /// Cancels a waiting job outright, or asks a running one to stop.
    pub(crate) fn cancel(&mut self, id: &str, now_ms: i64) -> Result<(JobDto, Effects), JobActionError> {
        self.cancel_checked(id, None, now_ms)
    }

    /// Like [`Self::cancel`], but refuses unless `source` owns the job and no other requester waits on it.
    pub(crate) fn cancel_for_source(
        &mut self,
        id: &str,
        source: &JobSourceDto,
        now_ms: i64,
    ) -> Result<(JobDto, Effects), JobActionError> {
        self.cancel_checked(id, Some(source), now_ms)
    }

    fn cancel_checked(
        &mut self,
        id: &str,
        only_unshared_owner: Option<&JobSourceDto>,
        now_ms: i64,
    ) -> Result<(JobDto, Effects), JobActionError> {
        if let Some(index) = self.waiting.iter().position(|job| job.info.id == id) {
            if let Some(owner) = only_unshared_owner {
                let info = &self.waiting[index].info;
                if &info.source != owner && !info.requested_by.contains(owner) {
                    return Err(JobActionError::NotFound);
                }
                if &info.source != owner || info.requested_by.iter().any(|requester| requester != owner) {
                    return Err(JobActionError::NotCancellable(Box::new(self.waiting_dto(index))));
                }
            }
            let job = self.waiting.remove(index);
            self.metrics.cancelled += 1;
            let mut dto = job.info.dto(&self.lane, JobState::Cancelled);
            dto.cancellable = false;
            dto.finished_at = Some(now_ms);
            let Waiting { info, payload, .. } = job;
            self.record_history(dto.clone());
            self.keep_for_retry(&dto.id, info, payload);
            dto.retryable = self.retry_store.contains_key(&dto.id);
            let effects = Effects {
                events: vec![self.event(JobChange::Finished, dto.clone())],
                persist: self.persist_flag(),
                // A cancelled job may have been the one holding later jobs back.
                wake: true,
            };
            return Ok((dto, effects));
        }
        if let Some(job) = self.running.iter_mut().find(|job| job.info.id == id) {
            if let Some(owner) = only_unshared_owner {
                if &job.info.source != owner && !job.info.requested_by.contains(owner) {
                    return Err(JobActionError::NotFound);
                }
                if &job.info.source != owner || job.info.requested_by.iter().any(|requester| requester != owner) {
                    return Err(JobActionError::NotCancellable(Box::new(job.dto(&self.lane))));
                }
            }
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
        let Some(dto) = self.finished(id) else {
            return Err(JobActionError::NotFound);
        };
        if let Some(owner) = only_unshared_owner {
            if &dto.source != owner && !dto.requested_by.contains(owner) {
                return Err(JobActionError::NotFound);
            }
        }
        Err(JobActionError::AlreadyFinished(Box::new(dto)))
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
        let dto = self.waiting_dto(index);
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
    pub(crate) fn add_requester(&mut self, id: &str, source: &JobSourceDto) -> Option<(JobDto, Effects)> {
        if let Some(index) = self.waiting.iter().position(|job| job.info.id == id) {
            let added = self.waiting[index].info.add_requester(source);
            let effects = Effects { persist: added && self.persist_flag(), ..Effects::default() };
            return Some((self.waiting_dto(index), effects));
        }
        let job = self.running.iter_mut().find(|job| job.info.id == id)?;
        job.info.add_requester(source);
        Some((job.dto(&self.lane), Effects::default()))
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
        let ttl_changed = settings.pending_ttl != self.settings.pending_ttl;
        self.settings = settings;
        if ttl_changed {
            for job in &mut self.waiting {
                if job.uses_default_ttl {
                    job.expires =
                        self.settings.pending_ttl.and_then(|ttl| deadline_at(job.enqueued, job.enqueued_ms, ttl));
                }
            }
        }
        self.truncate_history();
        Effects { events: Vec::new(), persist: persist_toggled || self.persist_flag(), wake: true }
    }

    pub(crate) fn close(&mut self) { self.closed = true; }

    fn finished(&self, id: &str) -> Option<JobDto> {
        self.history.iter().find(|job| job.id == id).cloned().map(|job| self.mark_retryable(job))
    }

    pub(crate) fn job(&self, id: &str) -> Option<JobDto> {
        if let Some(index) = self.waiting.iter().position(|job| job.info.id == id) {
            return Some(self.waiting_dto(index));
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
            paused: self.is_paused(),
            queued: (0..self.waiting.len()).map(|index| self.waiting_dto(index)).collect(),
            running: self.running.iter().map(|job| job.dto(&self.lane)).collect(),
            history: self.history.iter().cloned().map(|job| self.mark_retryable(job)).collect(),
            metrics: self.metrics(),
        }
    }

    pub(crate) fn metrics(&self) -> shared::model::JobLaneMetricsDto {
        self.metrics.to_dto(self.waiting.len(), self.running.len())
    }

    /// The waiting jobs to persist, in queue order; a job the executor cannot encode is skipped.
    pub(crate) fn persisted(&self, encode: impl Fn(&P) -> Option<serde_json::Value>) -> Vec<PersistedJob> {
        if !self.persist_flag() {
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
                    attempt: job.info.attempt,
                    retry_at: job.not_before.map(|(_, at)| at),
                    cancellable_while_running: job.info.cancellable_while_running,
                    requested_by: job.info.requested_by.clone(),
                    payload: encode(&job.payload)?,
                })
            })
            .collect()
    }

    /// Puts jobs from a previous run back in the queue, past the size limits: they were accepted once.
    ///
    /// First-attempt expiry restarts now; automatic retries keep no pending expiry and resume any
    /// remaining backoff delay. Returns how many were restored.
    pub(crate) fn restore(
        &mut self,
        jobs: Vec<PersistedJob>,
        decode: impl Fn(serde_json::Value) -> Option<P>,
        now: Instant,
        now_ms: i64,
    ) -> usize {
        let max_retry_delay = Duration::from_secs(u64::from(MAX_JOB_RETRY_DELAY_SECS));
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
            let attempt = job.attempt.max(1);
            let uses_default_ttl = attempt == 1;
            let expires = uses_default_ttl
                .then_some(self.settings.pending_ttl)
                .flatten()
                .and_then(|ttl| deadline_at(now, now_ms, ttl));
            let not_before = job
                .retry_at
                .filter(|&retry_at| retry_at > now_ms)
                .and_then(|retry_at| u64::try_from(retry_at.saturating_sub(now_ms)).ok())
                .and_then(|remaining_ms| {
                    let remaining = Duration::from_millis(remaining_ms).min(max_retry_delay);
                    deadline_at(now, now_ms, remaining)
                });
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
                    attempt,
                    last_error: None,
                },
                rank,
                enqueued: now,
                enqueued_ms: now_ms,
                expires,
                uses_default_ttl,
                not_before,
                alerted: false,
                payload,
            });
            restored += 1;
        }
        self.metrics.restored += u64::try_from(restored).unwrap_or(u64::MAX);
        restored
    }
}
