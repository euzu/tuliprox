use crate::model::macros;
use shared::{
    defaults::{default_stream_history_batch_size, default_stream_history_retention_days},
    foundation::Filter,
    model::StreamHistoryConfigDto,
};

#[derive(Debug, Clone)]
pub struct StreamHistoryConfig {
    pub stream_history_enabled: bool,
    pub stream_history_batch_size: usize,
    pub stream_history_retention_days: u16,
    pub stream_history_directory: String,
    /// The text of `stream_history.filter`, compiled again whenever the templates change.
    pub filter_text: Option<String>,
    /// Set by [`crate::model::Config::set_filters`]. `None` records every stream.
    pub filter: Option<Filter>,
}

macros::from_impl!(StreamHistoryConfig);

impl From<&StreamHistoryConfigDto> for StreamHistoryConfig {
    fn from(dto: &StreamHistoryConfigDto) -> Self {
        Self {
            stream_history_enabled: dto.stream_history_enabled,
            stream_history_batch_size: dto.stream_history_batch_size,
            stream_history_retention_days: dto.stream_history_retention_days,
            stream_history_directory: dto.stream_history_directory.clone(),
            filter_text: dto.filter.clone(),
            filter: None,
        }
    }
}

impl From<&StreamHistoryConfig> for StreamHistoryConfigDto {
    fn from(instance: &StreamHistoryConfig) -> Self {
        Self {
            stream_history_enabled: instance.stream_history_enabled,
            stream_history_batch_size: instance.stream_history_batch_size,
            stream_history_retention_days: instance.stream_history_retention_days,
            stream_history_directory: instance.stream_history_directory.clone(),
            filter: instance.filter_text.clone(),
        }
    }
}

impl Default for StreamHistoryConfig {
    fn default() -> Self {
        Self {
            stream_history_enabled: false,
            stream_history_batch_size: default_stream_history_batch_size(),
            stream_history_retention_days: default_stream_history_retention_days(),
            stream_history_directory: String::new(),
            filter_text: None,
            filter: None,
        }
    }
}
