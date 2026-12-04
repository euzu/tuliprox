use shared::model::JobLaneConfigDto;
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
        }
    }
}
