use shared::model::{JobLaneConfigDto, MAX_JOB_RETRY_DELAY_SECS};
use std::time::Duration;

/// The effective settings of one lane; see [`JobLaneConfigDto`] for what each one means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneSettings {
    pub queue_size: usize,
    pub history_size: usize,
    pub max_parallel: usize,
    /// `None` keeps a waiting job until it runs.
    pub pending_ttl: Option<Duration>,
    /// `None` is no per-source limit.
    pub per_source_limit: Option<usize>,
    /// Waiting jobs one plugin source may hold; `None` is no plugin-specific limit.
    pub per_plugin_limit: Option<usize>,
    pub persist_pending: bool,
    /// Keep finished jobs across a restart.
    pub persist_history: bool,
    /// Flag and stop a job that runs this long; `None` lets it run.
    pub max_run: Option<Duration>,
    /// Extra attempts after a failure.
    pub retry_attempts: u32,
    /// Wait before the first retry; doubles per attempt, capped at [`MAX_JOB_RETRY_DELAY_SECS`].
    pub retry_backoff: Duration,
    /// Raise an alert for a job that waits this long.
    pub wait_alert: Option<Duration>,
}

impl Default for LaneSettings {
    fn default() -> Self { Self::from(&JobLaneConfigDto::default()) }
}

impl From<&JobLaneConfigDto> for LaneSettings {
    fn from(config: &JobLaneConfigDto) -> Self {
        Self {
            // A zero would make the lane refuse everything or run nothing; the
            // config validation rejects it, and this keeps an unvalidated value safe.
            queue_size: usize::from(config.queue_size.max(1)),
            history_size: usize::from(config.history_size),
            max_parallel: usize::from(config.max_parallel.max(1)),
            pending_ttl: (config.pending_ttl_secs > 0).then(|| Duration::from_secs(u64::from(config.pending_ttl_secs))),
            per_source_limit: (config.per_source_limit > 0).then_some(usize::from(config.per_source_limit)),
            per_plugin_limit: (config.per_plugin_limit > 0).then_some(usize::from(config.per_plugin_limit)),
            persist_pending: config.persist_pending,
            persist_history: config.persist_history,
            max_run: (config.max_run_secs > 0).then(|| Duration::from_secs(u64::from(config.max_run_secs))),
            retry_attempts: u32::from(config.retry_attempts),
            retry_backoff: Duration::from_secs(u64::from(config.retry_backoff_secs)),
            wait_alert: (config.wait_alert_secs > 0).then(|| Duration::from_secs(u64::from(config.wait_alert_secs))),
        }
    }
}

impl From<&LaneSettings> for JobLaneConfigDto {
    fn from(settings: &LaneSettings) -> Self {
        Self {
            queue_size: u16::try_from(settings.queue_size).unwrap_or(u16::MAX),
            history_size: u16::try_from(settings.history_size).unwrap_or(u16::MAX),
            max_parallel: u8::try_from(settings.max_parallel).unwrap_or(u8::MAX),
            pending_ttl_secs: settings.pending_ttl.map_or(0, |ttl| u32::try_from(ttl.as_secs()).unwrap_or(u32::MAX)),
            per_source_limit: settings.per_source_limit.map_or(0, |limit| u16::try_from(limit).unwrap_or(u16::MAX)),
            per_plugin_limit: settings.per_plugin_limit.map_or(0, |limit| u16::try_from(limit).unwrap_or(u16::MAX)),
            persist_pending: settings.persist_pending,
            persist_history: settings.persist_history,
            max_run_secs: secs(settings.max_run.unwrap_or_default()),
            retry_attempts: u8::try_from(settings.retry_attempts).unwrap_or(u8::MAX),
            retry_backoff_secs: secs(settings.retry_backoff),
            wait_alert_secs: secs(settings.wait_alert.unwrap_or_default()),
        }
    }
}

fn secs(duration: Duration) -> u32 { u32::try_from(duration.as_secs()).unwrap_or(u32::MAX) }

impl LaneSettings {
    /// How long a job that just failed its `attempt`-th run (counting from 1) waits before the next one.
    #[must_use]
    pub fn retry_delay(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(20);
        let delay = self.retry_backoff.saturating_mul(1u32 << doublings);
        delay.min(Duration::from_secs(u64::from(MAX_JOB_RETRY_DELAY_SECS)))
    }
}
