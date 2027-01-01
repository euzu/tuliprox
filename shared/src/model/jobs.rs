//! Wire types of the background job queue.
//!
//! A *lane* is one named queue: `playlist_update`, `library_scan`,
//! `geoip_update` and `imdb_ratings_update`. Every lane reports the
//! same shapes, so the Web UI, the REST API, MCP and plugins read any lane the
//! same way: [`JobDto`] for one job, [`JobLaneDto`] for a lane's queue, running
//! jobs, history and metrics, and [`JobEventDto`] for a change pushed over the
//! event bus.

use crate::model::Permission;
use serde::{Deserialize, Serialize};

/// Name of the playlist update lane.
pub const JOB_LANE_PLAYLIST_UPDATE: &str = "playlist_update";
/// Name of the local library scan lane.
pub const JOB_LANE_LIBRARY_SCAN: &str = "library_scan";
/// Name of the `GeoIp` database update lane.
pub const JOB_LANE_GEOIP_UPDATE: &str = "geoip_update";
/// Name of the `IMDb` ratings update lane.
pub const JOB_LANE_IMDB_RATINGS_UPDATE: &str = "imdb_ratings_update";
/// Name of the plugin task lane: scheduled, manual and plugin-requested task runs.
pub const JOB_LANE_PLUGIN_TASK: &str = "plugin_task";
/// Name of the scheduled alias account check lane.
pub const JOB_LANE_ALIAS_ACCOUNT_CHECK: &str = "alias_account_check";

/// Every lane, in the order the API and the Web UI list them.
pub const JOB_LANES: [&str; 6] = [
    JOB_LANE_PLAYLIST_UPDATE,
    JOB_LANE_LIBRARY_SCAN,
    JOB_LANE_GEOIP_UPDATE,
    JOB_LANE_IMDB_RATINGS_UPDATE,
    JOB_LANE_PLUGIN_TASK,
    JOB_LANE_ALIAS_ACCOUNT_CHECK,
];

/// The permission that lets a caller see a lane's jobs.
///
/// A lane's jobs describe the work of the feature behind it, so seeing them is
/// the same question as seeing that feature. Unknown lanes fall back to the
/// system-wide read.
#[must_use]
pub fn job_lane_read_permission(lane: &str) -> Permission {
    match lane {
        JOB_LANE_PLAYLIST_UPDATE => Permission::PlaylistRead,
        JOB_LANE_LIBRARY_SCAN => Permission::LibraryRead,
        _ => Permission::SystemRead,
    }
}

/// The permission that lets a caller cancel or reorder a lane's jobs.
#[must_use]
pub fn job_lane_write_permission(lane: &str) -> Permission {
    match lane {
        JOB_LANE_PLAYLIST_UPDATE => Permission::PlaylistWrite,
        JOB_LANE_LIBRARY_SCAN => Permission::LibraryWrite,
        _ => Permission::SystemWrite,
    }
}

/// Where a job is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Waiting for a free slot.
    Queued,
    /// Its executor is running.
    Running,
    Succeeded,
    /// Finished, but only part of the work landed.
    Partial,
    Failed,
    /// Cancelled while waiting, or stopped while running.
    Cancelled,
    /// Waited longer than the lane's `pending_ttl_secs` and was dropped.
    Expired,
}

impl JobState {
    /// Whether the job is finished and will not change again.
    #[must_use]
    pub const fn is_terminal(self) -> bool { !matches!(self, Self::Queued | Self::Running) }
}

/// Who asked for a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobSourceKind {
    /// The REST API, which is also what the Web UI calls.
    Api,
    Mcp,
    MediaServer,
    Failover,
    Plugin,
    Schedule,
    Boot,
    /// A playlist update started because background metadata resolution finished.
    MetadataTrigger,
    System,
}

impl JobSourceKind {
    /// The priority a job from this source gets when the caller does not choose one.
    ///
    /// A person waiting on a result goes first, automation second, and the
    /// background refreshes nobody is watching last.
    #[must_use]
    pub const fn default_priority(self) -> JobPriority {
        match self {
            Self::Api | Self::Mcp | Self::MediaServer | Self::Failover => JobPriority::High,
            Self::Plugin => JobPriority::Normal,
            Self::Schedule | Self::Boot | Self::MetadataTrigger | Self::System => JobPriority::Low,
        }
    }
}

impl std::fmt::Display for JobSourceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Api => "api",
            Self::Mcp => "mcp",
            Self::MediaServer => "media_server",
            Self::Failover => "failover",
            Self::Plugin => "plugin",
            Self::Schedule => "schedule",
            Self::Boot => "boot",
            Self::MetadataTrigger => "metadata_trigger",
            Self::System => "system",
        })
    }
}

/// Who asked for a job, down to the plugin id, schedule or user where there is one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobSourceDto {
    pub kind: JobSourceKind,
    /// The plugin id, the user name, the schedule expression - whatever tells
    /// two sources of the same kind apart. Per-source limits count by kind and id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl JobSourceDto {
    #[must_use]
    pub const fn new(kind: JobSourceKind) -> Self { Self { kind, id: None } }

    #[must_use]
    pub fn with_id(kind: JobSourceKind, id: impl Into<String>) -> Self { Self { kind, id: Some(id.into()) } }
}

impl std::fmt::Display for JobSourceDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.id {
            Some(id) => write!(f, "{}:{id}", self.kind),
            None => write!(f, "{}", self.kind),
        }
    }
}

/// Order among waiting jobs. Higher runs first; equal priorities run in arrival order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPriority {
    Low,
    #[default]
    Normal,
    High,
}

/// One job, waiting, running or finished.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobDto {
    pub id: String,
    pub lane: String,
    pub state: JobState,
    pub source: JobSourceDto,
    pub priority: JobPriority,
    /// What the job does, in a line.
    pub summary: String,
    /// What the job touches (`target:<name>`, `input:<name>`). Two jobs that share
    /// one never run at the same time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
    /// Runs alone: nothing else in the lane runs beside it.
    #[serde(default)]
    pub exclusive: bool,
    /// 1-based place in the queue; only for waiting jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Unix milliseconds.
    pub queued_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// When a waiting job is dropped unless it starts first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Time spent waiting; set once the job left the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// Time spent running; set once the job finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_ms: Option<u64>,
    /// A running job was asked to stop and has not stopped yet.
    #[serde(default)]
    pub cancel_requested: bool,
    /// Whether the job can still be cancelled. A waiting job always can; some
    /// running jobs (a library scan, a database download) cannot be stopped midway.
    #[serde(default = "default_true")]
    pub cancellable: bool,
    /// Identical requests folded into this job while it waited.
    #[serde(default)]
    pub merged_requests: u32,
    /// Other sources whose request this job also answers (merged or reused), besides `source`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_by: Vec<JobSourceDto>,
    /// Which run this is, counting from 1. Above 1 when the lane retried the job after a failure.
    #[serde(default = "default_attempt")]
    pub attempt: u32,
    /// When a job waiting out its retry backoff may start again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
    /// The job ran past the lane's `max_run_secs`.
    #[serde(default)]
    pub timed_out: bool,
    /// The job failed its last allowed attempt after the lane retried it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retries_exhausted: bool,
    /// A finished job that can be queued again from the history.
    #[serde(default)]
    pub retryable: bool,
    /// Latest progress line reported by the executor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What the job produced, in the executor's own shape (scan counts, rows loaded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
}

const fn default_true() -> bool { true }
const fn default_attempt() -> u32 { 1 }

/// Count, mean, 95th percentile and maximum of a duration, in milliseconds.
///
/// Computed over the lane's most recent samples, not over its whole life.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JobDurationStatsDto {
    pub samples: u32,
    pub avg_ms: u64,
    pub p95_ms: u64,
    pub max_ms: u64,
}

/// When a resource last had a job succeed on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResourceSuccessDto {
    pub resource: String,
    /// Unix milliseconds.
    pub at: i64,
}

/// A lane's counters since the process started.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JobLaneMetricsDto {
    /// Every request, accepted or not.
    pub submitted: u64,
    pub accepted: u64,
    /// Folded into a waiting job with the same work.
    pub merged: u64,
    /// Turned away because the queue was full.
    pub rejected_full: u64,
    /// Turned away because their source already had its share of the queue.
    pub rejected_source_limit: u64,
    pub started: u64,
    pub succeeded: u64,
    pub partial: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub expired: u64,
    /// Restored from disk at startup.
    pub restored: u64,
    pub queued: u32,
    pub running: u32,
    pub peak_queued: u32,
    pub peak_running: u32,
    pub wait: JobDurationStatsDto,
    pub run: JobDurationStatsDto,
    /// Share of finished runs that succeeded, partial counting as half; `None` before the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_success: Vec<JobResourceSuccessDto>,
}

/// Everything about one lane: settings, queue, running jobs, recent history and metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobLaneDto {
    pub lane: String,
    pub settings: JobLaneConfigDto,
    /// An operator holds the lane: jobs queue up but none starts.
    #[serde(default)]
    pub paused: bool,
    /// In the order they will start.
    pub queued: Vec<JobDto>,
    pub running: Vec<JobDto>,
    /// Newest first.
    pub history: Vec<JobDto>,
    pub metrics: JobLaneMetricsDto,
}

/// Every lane.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JobsSnapshotDto {
    pub lanes: Vec<JobLaneDto>,
}

/// Just the metrics of every lane.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JobsMetricsDto {
    pub lanes: Vec<JobLaneMetricsEntryDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobLaneMetricsEntryDto {
    pub lane: String,
    pub metrics: JobLaneMetricsDto,
}

/// What happened to a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobChange {
    Queued,
    /// An identical request was folded into this waiting job.
    Merged,
    /// Moved to the front of the queue.
    Promoted,
    Started,
    Progress,
    /// A running job was asked to stop.
    CancelRequested,
    /// A failed job went back in the queue for another attempt; see its `attempt` and `retry_at`.
    Retrying,
    /// A running job passed the lane's `max_run_secs`; it is stopped if it can be.
    TimedOut,
    /// A waiting job passed the lane's `wait_alert_secs`.
    Delayed,
    /// Reached a terminal state; see the job's `state`.
    Finished,
}

/// A change to one job, as pushed over the event bus (`job.changed`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobEventDto {
    pub change: JobChange,
    pub job: JobDto,
}

impl JobEventDto {
    /// The event as a plugin may see it: which kind of source asked, but not who (an API
    /// user name, another plugin's id), and not what the job produced (another plugin's
    /// task result). Everything else, such as lane, state, timing and summary, stays.
    #[must_use]
    pub fn redacted_for_plugins(&self) -> Self {
        let mut event = self.clone();
        event.job.source = JobSourceDto::new(event.job.source.kind);
        event.job.requested_by = event.job.requested_by.iter().map(|source| JobSourceDto::new(source.kind)).collect();
        event.job.result = None;
        event
    }
}

/// Why a job needs attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobAlertReason {
    /// The job ran past the lane's `max_run_secs`.
    TimedOut,
    /// The job waited past the lane's `wait_alert_secs` without starting.
    WaitedTooLong,
    /// A job the lane retried failed its last attempt.
    RetriesExhausted,
}

impl JobAlertReason {
    /// A job that waits is slow; one that hung or gave up is broken.
    #[must_use]
    pub const fn severity(self) -> crate::model::notification::Severity {
        match self {
            Self::WaitedTooLong => crate::model::notification::Severity::Warn,
            Self::TimedOut | Self::RetriesExhausted => crate::model::notification::Severity::Error,
        }
    }
}

/// A job that needs attention, as published by `job.alert`.
///
/// The lane's own events (`job.changed`) say what happened to every job; this one
/// is the short list an operator wants pushed to a phone. A job's ordinary
/// failure is not here: the feature that ran it reports that itself
/// (`playlist.update`, `library.scan.failed`, `scheduled_task.failed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAlertDto {
    pub reason: JobAlertReason,
    pub lane: String,
    pub job_id: String,
    /// What the job does, in a line.
    pub summary: String,
    /// The run the alert is about, counting from 1.
    pub attempt: u32,
    /// How long the job had run (timed out) or waited (waited too long) when the alert was raised,
    /// in seconds. `0` for exhausted retries.
    #[serde(default)]
    pub after_secs: u64,
    /// The last error, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl JobAlertDto {
    /// One alert per lane, reason and piece of work: a nightly job that times out
    /// every night says so the same way each time.
    #[must_use]
    pub fn dedup_key(&self) -> String { format!("job-alert:{}:{:?}:{}", self.lane, self.reason, self.summary) }
}

/// Why a lane refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobRejectReason {
    QueueFull,
    SourceLimit,
    /// The lane is shutting down.
    Closed,
    /// The lane is paused and the caller would wait for the job to finish.
    Paused,
}

/// The body of a refused request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRejectedDto {
    pub error: String,
    pub reason: JobRejectReason,
    pub lane: String,
    /// Jobs waiting when the request was refused.
    pub queued: u32,
    pub queue_size: u32,
    /// A hint for when to try again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

pub const DEFAULT_JOB_QUEUE_SIZE: u16 = 16;
pub const DEFAULT_JOB_HISTORY_SIZE: u16 = 30;
pub const DEFAULT_JOB_MAX_PARALLEL: u8 = 1;
/// Waiting jobs one plugin may hold in a lane unless configured otherwise.
pub const DEFAULT_JOB_PER_PLUGIN_LIMIT: u16 = 4;
pub const MAX_JOB_QUEUE_SIZE: u16 = 1024;
pub const MAX_JOB_HISTORY_SIZE: u16 = 1000;
pub const MAX_JOB_PARALLEL: u8 = 16;
/// Most extra attempts a lane may make after a failure.
pub const MAX_JOB_RETRY_ATTEMPTS: u8 = 10;
/// Seconds before the first retry unless configured otherwise; each further one waits twice as long.
pub const DEFAULT_JOB_RETRY_BACKOFF_SECS: u32 = 30;
/// Longest time a job may be configured to run, wait or back off: seven days.
pub const MAX_JOB_SECS: u32 = 7 * 24 * 60 * 60;
/// No retry wait grows past this, however many attempts doubled it.
pub const MAX_JOB_RETRY_DELAY_SECS: u32 = 60 * 60;
/// Plugin tasks of different plugins ran side by side before the queue; the lane keeps that.
pub const DEFAULT_PLUGIN_TASK_MAX_PARALLEL: u8 = 4;

const fn default_job_queue_size() -> u16 { DEFAULT_JOB_QUEUE_SIZE }
const fn default_job_history_size() -> u16 { DEFAULT_JOB_HISTORY_SIZE }
const fn default_job_max_parallel() -> u8 { DEFAULT_JOB_MAX_PARALLEL }
const fn default_job_per_plugin_limit() -> u16 { DEFAULT_JOB_PER_PLUGIN_LIMIT }
const fn default_job_retry_backoff_secs() -> u32 { DEFAULT_JOB_RETRY_BACKOFF_SECS }
const fn default_true_flag() -> bool { true }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_job_retry_backoff_secs(value: &u32) -> bool { *value == DEFAULT_JOB_RETRY_BACKOFF_SECS }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u8(value: &u8) -> bool { *value == 0 }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_true(value: &bool) -> bool { *value }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_job_per_plugin_limit(value: &u16) -> bool { *value == DEFAULT_JOB_PER_PLUGIN_LIMIT }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_job_queue_size(value: &u16) -> bool { *value == DEFAULT_JOB_QUEUE_SIZE }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_job_history_size(value: &u16) -> bool { *value == DEFAULT_JOB_HISTORY_SIZE }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_job_max_parallel(value: &u8) -> bool { *value == DEFAULT_JOB_MAX_PARALLEL }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u16(value: &u16) -> bool { *value == 0 }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u32(value: &u32) -> bool { *value == 0 }
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool { !*value }

/// Settings of one lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobLaneConfigDto {
    /// Jobs that may wait at once; one more is refused.
    #[serde(default = "default_job_queue_size", skip_serializing_if = "is_default_job_queue_size")]
    pub queue_size: u16,
    /// Finished jobs kept for the history view and the status endpoint.
    #[serde(default = "default_job_history_size", skip_serializing_if = "is_default_job_history_size")]
    pub history_size: u16,
    /// Jobs that may run at once. Jobs that share a target or input still run one after the other.
    #[serde(default = "default_job_max_parallel", skip_serializing_if = "is_default_job_max_parallel")]
    pub max_parallel: u8,
    /// Drop a job that waited this long without starting; `0` keeps it until it runs.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub pending_ttl_secs: u32,
    /// Jobs one source (a plugin, a user, a schedule) may have waiting; `0` is no limit.
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub per_source_limit: u16,
    /// Jobs one plugin may have waiting (`host-v1-3::enqueue-job`); `0` is no plugin-specific limit.
    /// `per_source_limit`, when lower, applies to plugins as well.
    #[serde(default = "default_job_per_plugin_limit", skip_serializing_if = "is_default_job_per_plugin_limit")]
    pub per_plugin_limit: u16,
    /// Keep waiting jobs across a restart.
    #[serde(default, skip_serializing_if = "is_false")]
    pub persist_pending: bool,
    /// Keep the finished jobs across a restart, so the history still says why last night's run failed.
    #[serde(default = "default_true_flag", skip_serializing_if = "is_true")]
    pub persist_history: bool,
    /// Stop a job that has run this long, and mark it timed out; `0` lets it run as long as it needs.
    /// A job that cannot be stopped midway is only flagged and reported.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub max_run_secs: u32,
    /// Extra attempts after a failed run; `0` never retries. A cancelled, partial or timed-out job is not retried.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub retry_attempts: u8,
    /// Seconds before the first retry; each further retry waits twice as long, up to an hour.
    #[serde(default = "default_job_retry_backoff_secs", skip_serializing_if = "is_default_job_retry_backoff_secs")]
    pub retry_backoff_secs: u32,
    /// Raise a `job.alert` when a job waits this long without starting; `0` is never.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub wait_alert_secs: u32,
}

impl Default for JobLaneConfigDto {
    fn default() -> Self {
        Self {
            queue_size: DEFAULT_JOB_QUEUE_SIZE,
            history_size: DEFAULT_JOB_HISTORY_SIZE,
            max_parallel: DEFAULT_JOB_MAX_PARALLEL,
            pending_ttl_secs: 0,
            per_source_limit: 0,
            per_plugin_limit: DEFAULT_JOB_PER_PLUGIN_LIMIT,
            persist_pending: false,
            persist_history: true,
            max_run_secs: 0,
            retry_attempts: 0,
            retry_backoff_secs: DEFAULT_JOB_RETRY_BACKOFF_SECS,
            wait_alert_secs: 0,
        }
    }
}

impl JobLaneConfigDto {
    /// Rejects values the queue cannot honour.
    pub fn validate(&self, lane: &str) -> Result<(), String> {
        if self.queue_size == 0 || self.queue_size > MAX_JOB_QUEUE_SIZE {
            return Err(format!("`jobs.{lane}.queue_size` must be between 1 and {MAX_JOB_QUEUE_SIZE}"));
        }
        if self.history_size > MAX_JOB_HISTORY_SIZE {
            return Err(format!("`jobs.{lane}.history_size` must be at most {MAX_JOB_HISTORY_SIZE}"));
        }
        if self.max_parallel == 0 || self.max_parallel > MAX_JOB_PARALLEL {
            return Err(format!("`jobs.{lane}.max_parallel` must be between 1 and {MAX_JOB_PARALLEL}"));
        }
        if self.retry_attempts > MAX_JOB_RETRY_ATTEMPTS {
            return Err(format!("`jobs.{lane}.retry_attempts` must be at most {MAX_JOB_RETRY_ATTEMPTS}"));
        }
        for (name, value) in [
            ("max_run_secs", self.max_run_secs),
            ("retry_backoff_secs", self.retry_backoff_secs),
            ("wait_alert_secs", self.wait_alert_secs),
            ("pending_ttl_secs", self.pending_ttl_secs),
        ] {
            if value > MAX_JOB_SECS {
                return Err(format!("`jobs.{lane}.{name}` must be at most {MAX_JOB_SECS} (seven days)"));
            }
        }
        if self.per_source_limit > self.queue_size {
            return Err(format!("`jobs.{lane}.per_source_limit` must not exceed `queue_size`"));
        }
        // `per_plugin_limit` may exceed `queue_size`: the queue fills first, so a
        // larger plugin limit is simply not reached. Rejecting it would make a small
        // queue fail validation on the plugin limit's default alone.
        Ok(())
    }

    #[must_use]
    pub fn is_default(&self) -> bool { *self == Self::default() }

    /// The defaults of the `plugin_task` lane: four tasks may run at once.
    #[must_use]
    pub fn plugin_task_default() -> Self { Self { max_parallel: DEFAULT_PLUGIN_TASK_MAX_PARALLEL, ..Self::default() } }

    #[must_use]
    pub fn is_plugin_task_default(&self) -> bool { *self == Self::plugin_task_default() }

    /// The defaults of the named lane.
    #[must_use]
    pub fn default_for(lane: &str) -> Self {
        if lane == JOB_LANE_PLUGIN_TASK {
            Self::plugin_task_default()
        } else {
            Self::default()
        }
    }
}

/// The `jobs:` block of `config.yml`: one entry per lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobsConfigDto {
    #[serde(
        default,
        skip_serializing_if = "JobLaneConfigDto::is_default",
        serialize_with = "lane_serde::serialize_generic",
        deserialize_with = "lane_serde::deserialize_generic"
    )]
    pub playlist_update: JobLaneConfigDto,
    #[serde(
        default,
        skip_serializing_if = "JobLaneConfigDto::is_default",
        serialize_with = "lane_serde::serialize_generic",
        deserialize_with = "lane_serde::deserialize_generic"
    )]
    pub library_scan: JobLaneConfigDto,
    #[serde(
        default,
        skip_serializing_if = "JobLaneConfigDto::is_default",
        serialize_with = "lane_serde::serialize_generic",
        deserialize_with = "lane_serde::deserialize_generic"
    )]
    pub geoip_update: JobLaneConfigDto,
    #[serde(
        default,
        skip_serializing_if = "JobLaneConfigDto::is_default",
        serialize_with = "lane_serde::serialize_generic",
        deserialize_with = "lane_serde::deserialize_generic"
    )]
    pub imdb_ratings_update: JobLaneConfigDto,
    /// Different tasks run side by side (default 4); one task never runs twice at once.
    #[serde(
        default = "JobLaneConfigDto::plugin_task_default",
        skip_serializing_if = "JobLaneConfigDto::is_plugin_task_default",
        serialize_with = "lane_serde::serialize_plugin_task",
        deserialize_with = "lane_serde::deserialize_plugin_task"
    )]
    pub plugin_task: JobLaneConfigDto,
    /// One login at a time, whatever `max_parallel` says.
    #[serde(
        default,
        skip_serializing_if = "JobLaneConfigDto::is_default",
        serialize_with = "lane_serde::serialize_generic",
        deserialize_with = "lane_serde::deserialize_generic"
    )]
    pub alias_account_check: JobLaneConfigDto,
}

impl Default for JobsConfigDto {
    fn default() -> Self {
        Self {
            playlist_update: JobLaneConfigDto::default(),
            library_scan: JobLaneConfigDto::default(),
            geoip_update: JobLaneConfigDto::default(),
            imdb_ratings_update: JobLaneConfigDto::default(),
            plugin_task: JobLaneConfigDto::plugin_task_default(),
            alias_account_check: JobLaneConfigDto::default(),
        }
    }
}

impl JobsConfigDto {
    /// Every lane's settings with its name, in [`JOB_LANES`] order.
    #[must_use]
    pub fn lanes(&self) -> [(&'static str, &JobLaneConfigDto); 6] {
        [
            (JOB_LANE_PLAYLIST_UPDATE, &self.playlist_update),
            (JOB_LANE_LIBRARY_SCAN, &self.library_scan),
            (JOB_LANE_GEOIP_UPDATE, &self.geoip_update),
            (JOB_LANE_IMDB_RATINGS_UPDATE, &self.imdb_ratings_update),
            (JOB_LANE_PLUGIN_TASK, &self.plugin_task),
            (JOB_LANE_ALIAS_ACCOUNT_CHECK, &self.alias_account_check),
        ]
    }

    /// The settings of the named lane.
    #[must_use]
    pub fn lane(&self, name: &str) -> Option<&JobLaneConfigDto> {
        self.lanes().into_iter().find(|(lane, _)| *lane == name).map(|(_, config)| config)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.lanes().into_iter().try_for_each(|(lane, config)| config.validate(lane))
    }

    #[must_use]
    pub fn is_default(&self) -> bool { *self == Self::default() }
}

/// The `jobs:` lanes in `config.yml` read and write against their own lane's defaults.
///
/// `JobLaneConfigDto`'s derived serde compares every field with the generic
/// defaults. The `plugin_task` lane has its own `max_parallel` default (4), so
/// with the derive a partial `plugin_task: { history_size: 50 }` would load
/// `max_parallel` as 1, and an explicit `max_parallel: 1` would be dropped on
/// save and come back as 4. Here every missing field takes the lane's default,
/// and only fields that differ from it are written.
mod lane_serde {
    use super::JobLaneConfigDto;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Default, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LaneFields {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_size: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_size: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_parallel: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_ttl_secs: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        per_source_limit: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        per_plugin_limit: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persist_pending: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persist_history: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_run_secs: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_attempts: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_backoff_secs: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_alert_secs: Option<u32>,
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        defaults: JobLaneConfigDto,
    ) -> Result<JobLaneConfigDto, D::Error> {
        let fields = LaneFields::deserialize(deserializer)?;
        Ok(JobLaneConfigDto {
            queue_size: fields.queue_size.unwrap_or(defaults.queue_size),
            history_size: fields.history_size.unwrap_or(defaults.history_size),
            max_parallel: fields.max_parallel.unwrap_or(defaults.max_parallel),
            pending_ttl_secs: fields.pending_ttl_secs.unwrap_or(defaults.pending_ttl_secs),
            per_source_limit: fields.per_source_limit.unwrap_or(defaults.per_source_limit),
            per_plugin_limit: fields.per_plugin_limit.unwrap_or(defaults.per_plugin_limit),
            persist_pending: fields.persist_pending.unwrap_or(defaults.persist_pending),
            persist_history: fields.persist_history.unwrap_or(defaults.persist_history),
            max_run_secs: fields.max_run_secs.unwrap_or(defaults.max_run_secs),
            retry_attempts: fields.retry_attempts.unwrap_or(defaults.retry_attempts),
            retry_backoff_secs: fields.retry_backoff_secs.unwrap_or(defaults.retry_backoff_secs),
            wait_alert_secs: fields.wait_alert_secs.unwrap_or(defaults.wait_alert_secs),
        })
    }

    /// The value when it differs from the lane's default; a default is not written.
    fn differs<T: PartialEq>(value: T, default: T) -> Option<T> { (value != default).then_some(value) }

    fn write<S: Serializer>(
        lane: &JobLaneConfigDto,
        defaults: &JobLaneConfigDto,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        LaneFields {
            queue_size: differs(lane.queue_size, defaults.queue_size),
            history_size: differs(lane.history_size, defaults.history_size),
            max_parallel: differs(lane.max_parallel, defaults.max_parallel),
            pending_ttl_secs: differs(lane.pending_ttl_secs, defaults.pending_ttl_secs),
            per_source_limit: differs(lane.per_source_limit, defaults.per_source_limit),
            per_plugin_limit: differs(lane.per_plugin_limit, defaults.per_plugin_limit),
            persist_pending: differs(lane.persist_pending, defaults.persist_pending),
            persist_history: differs(lane.persist_history, defaults.persist_history),
            max_run_secs: differs(lane.max_run_secs, defaults.max_run_secs),
            retry_attempts: differs(lane.retry_attempts, defaults.retry_attempts),
            retry_backoff_secs: differs(lane.retry_backoff_secs, defaults.retry_backoff_secs),
            wait_alert_secs: differs(lane.wait_alert_secs, defaults.wait_alert_secs),
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize_generic<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<JobLaneConfigDto, D::Error> {
        read(deserializer, JobLaneConfigDto::default())
    }

    pub(super) fn deserialize_plugin_task<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<JobLaneConfigDto, D::Error> {
        read(deserializer, JobLaneConfigDto::plugin_task_default())
    }

    pub(super) fn serialize_generic<S: Serializer>(lane: &JobLaneConfigDto, serializer: S) -> Result<S::Ok, S::Error> {
        write(lane, &JobLaneConfigDto::default(), serializer)
    }

    pub(super) fn serialize_plugin_task<S: Serializer>(
        lane: &JobLaneConfigDto,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        write(lane, &JobLaneConfigDto::plugin_task_default(), serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_block_takes_the_defaults() {
        let config: JobsConfigDto = serde_json::from_str("{}").unwrap();
        assert_eq!(config.playlist_update.queue_size, 16);
        assert_eq!(config.playlist_update.history_size, 30);
        assert_eq!(config.playlist_update.max_parallel, 1);
        assert!(config.is_default());
        assert_eq!(serde_json::to_string(&config).unwrap(), "{}");
    }

    #[test]
    fn validation_bounds_every_limit() {
        let lane = |change: fn(&mut JobLaneConfigDto)| {
            let mut config = JobLaneConfigDto::default();
            change(&mut config);
            config.validate("x")
        };
        assert!(lane(|_| {}).is_ok());
        assert!(lane(|c| c.queue_size = 0).is_err());
        assert!(lane(|c| c.queue_size = MAX_JOB_QUEUE_SIZE + 1).is_err());
        assert!(lane(|c| c.max_parallel = 0).is_err());
        assert!(lane(|c| c.max_parallel = MAX_JOB_PARALLEL + 1).is_err());
        assert!(lane(|c| c.history_size = MAX_JOB_HISTORY_SIZE + 1).is_err());
        assert!(lane(|c| c.per_source_limit = 17).is_err());
        assert!(lane(|c| c.per_plugin_limit = 17).is_ok(), "a plugin limit above the queue size is never reached");
        assert!(lane(|c| c.queue_size = 2).is_ok(), "a small queue must not fail on the plugin limit's default");
        assert!(lane(|c| c.per_plugin_limit = 0).is_ok());
        assert!(lane(|c| c.history_size = 0).is_ok());
        assert!(lane(|c| c.retry_attempts = MAX_JOB_RETRY_ATTEMPTS).is_ok());
        assert!(lane(|c| c.retry_attempts = MAX_JOB_RETRY_ATTEMPTS + 1).is_err());
        assert!(lane(|c| c.max_run_secs = MAX_JOB_SECS).is_ok());
        assert!(lane(|c| c.max_run_secs = MAX_JOB_SECS + 1).is_err());
        assert!(lane(|c| c.retry_backoff_secs = MAX_JOB_SECS + 1).is_err());
        assert!(lane(|c| c.wait_alert_secs = MAX_JOB_SECS + 1).is_err());
    }

    #[test]
    fn the_watchdog_retry_and_history_settings_round_trip_and_default_quietly() {
        let defaults = JobLaneConfigDto::default();
        assert!(defaults.persist_history, "history is kept across a restart unless switched off");
        assert_eq!((defaults.max_run_secs, defaults.retry_attempts, defaults.wait_alert_secs), (0, 0, 0));
        assert_eq!(defaults.retry_backoff_secs, DEFAULT_JOB_RETRY_BACKOFF_SECS);

        let mut config = JobsConfigDto::default();
        config.library_scan.max_run_secs = 900;
        config.library_scan.retry_attempts = 2;
        config.library_scan.retry_backoff_secs = 10;
        config.library_scan.wait_alert_secs = 120;
        config.library_scan.persist_history = false;
        let saved = serde_json::to_string(&config).unwrap();
        assert_eq!(
            saved,
            r#"{"library_scan":{"persist_history":false,"max_run_secs":900,"retry_attempts":2,"retry_backoff_secs":10,"wait_alert_secs":120}}"#
        );
        let reloaded: JobsConfigDto = serde_json::from_str(&saved).unwrap();
        assert_eq!(reloaded, config);
        let old_style: JobsConfigDto = serde_json::from_str(r#"{"library_scan":{"queue_size":4}}"#).unwrap();
        assert!(old_style.library_scan.persist_history);
    }

    #[test]
    fn a_partial_plugin_task_block_keeps_its_own_parallel_default() {
        let partial: JobsConfigDto = serde_json::from_str(r#"{"plugin_task":{"history_size":50}}"#).unwrap();
        assert_eq!(partial.plugin_task.max_parallel, DEFAULT_PLUGIN_TASK_MAX_PARALLEL);
        assert_eq!(partial.plugin_task.history_size, 50);
        let empty: JobsConfigDto = serde_json::from_str(r#"{"plugin_task":{}}"#).unwrap();
        assert_eq!(empty.plugin_task, JobLaneConfigDto::plugin_task_default());
        assert_eq!(serde_json::to_string(&empty).unwrap(), "{}");
    }

    #[test]
    fn an_explicit_value_equal_to_the_generic_default_survives_a_round_trip() {
        let mut config = JobsConfigDto::default();
        config.plugin_task.max_parallel = 1;
        let saved = serde_json::to_string(&config).unwrap();
        assert_eq!(saved, r#"{"plugin_task":{"max_parallel":1}}"#);
        let reloaded: JobsConfigDto = serde_json::from_str(&saved).unwrap();
        assert_eq!(reloaded.plugin_task.max_parallel, 1);

        config.playlist_update.max_parallel = 3;
        let reloaded: JobsConfigDto = serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(reloaded, config);
        assert!(serde_json::from_str::<JobsConfigDto>(r#"{"library_scan":{"nope":1}}"#).is_err());
    }

    #[test]
    fn every_lane_is_listed_with_its_settings() {
        let config = JobsConfigDto::default();
        let names: Vec<&str> = config.lanes().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, JOB_LANES);
        assert!(config.lane(JOB_LANE_LIBRARY_SCAN).is_some());
        assert_eq!(config.plugin_task.max_parallel, DEFAULT_PLUGIN_TASK_MAX_PARALLEL);
        assert_eq!(serde_json::to_string(&config).unwrap(), "{}");
        let plugin_task: JobsConfigDto = serde_json::from_str("{}").unwrap();
        assert_eq!(plugin_task, config);
        assert!(config.lane("nope").is_none());
        let mut bad = JobsConfigDto::default();
        bad.imdb_ratings_update.queue_size = 0;
        assert!(bad.validate().unwrap_err().contains("imdb_ratings_update"));
    }

    #[test]
    fn the_alias_account_check_lane_is_listed_and_configurable() {
        assert!(JOB_LANES.contains(&JOB_LANE_ALIAS_ACCOUNT_CHECK));
        assert!(JobsConfigDto::default().lane(JOB_LANE_ALIAS_ACCOUNT_CHECK).is_some());
    }

    #[test]
    fn people_outrank_automation_and_background_work() {
        assert!(JobSourceKind::Api.default_priority() > JobSourceKind::Plugin.default_priority());
        assert!(JobSourceKind::Plugin.default_priority() > JobSourceKind::Schedule.default_priority());
    }

    #[test]
    fn a_plugin_sees_the_kind_of_source_but_not_who_or_what_the_job_produced() {
        let source = |kind, id: &str| JobSourceDto::with_id(kind, id);
        let event = JobEventDto {
            change: JobChange::Finished,
            job: JobDto {
                id: "job-1".to_string(),
                lane: JOB_LANE_PLUGIN_TASK.to_string(),
                state: JobState::Succeeded,
                source: source(JobSourceKind::Api, "alice"),
                priority: JobPriority::Normal,
                summary: "matchday / import".to_string(),
                resources: vec!["plugin_task:matchday/import".to_string()],
                exclusive: false,
                position: None,
                queued_at: 1,
                started_at: Some(2),
                finished_at: Some(3),
                expires_at: None,
                wait_ms: Some(1),
                run_ms: Some(1),
                cancel_requested: false,
                cancellable: false,
                merged_requests: 1,
                requested_by: vec![source(JobSourceKind::Plugin, "other-plugin")],
                attempt: 1,
                retry_at: None,
                timed_out: false,
                retries_exhausted: false,
                retryable: false,
                progress: None,
                error: None,
                result: Some(serde_json::json!({ "secret": "value" })),
            },
        };
        let seen = event.redacted_for_plugins();
        assert_eq!(seen.job.source, JobSourceDto::new(JobSourceKind::Api));
        assert_eq!(seen.job.requested_by, vec![JobSourceDto::new(JobSourceKind::Plugin)]);
        assert_eq!(seen.job.result, None);
        // What stays is what a plugin needs to follow a job.
        assert_eq!(
            (seen.change, seen.job.state, seen.job.lane.as_str()),
            (JobChange::Finished, JobState::Succeeded, JOB_LANE_PLUGIN_TASK)
        );
        assert_eq!(seen.job.summary, event.job.summary);
        assert_eq!(event.job.source.id.as_deref(), Some("alice"), "the original is untouched");
    }
}
