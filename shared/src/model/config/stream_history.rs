use crate::{
    defaults::{
        default_stream_history_batch_size, default_stream_history_retention_days, is_blank_stream_history_directory,
        is_default_stream_history_batch_size, is_default_stream_history_retention_days, is_false,
        DEFAULT_STREAM_HISTORY_DIR,
    },
    error::TuliproxError,
};
use std::path::PathBuf;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StreamHistoryConfigDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream_history_enabled: bool,
    #[serde(
        default = "default_stream_history_batch_size",
        skip_serializing_if = "is_default_stream_history_batch_size"
    )]
    pub stream_history_batch_size: usize,
    #[serde(
        default = "default_stream_history_retention_days",
        skip_serializing_if = "is_default_stream_history_retention_days"
    )]
    pub stream_history_retention_days: u16,
    #[serde(default, skip_serializing_if = "is_blank_stream_history_directory")]
    pub stream_history_directory: String,
    /// Only streams matching this filter are written to the stream history.
    /// `None` (or blank text) records every stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
}

impl Default for StreamHistoryConfigDto {
    fn default() -> Self {
        Self {
            stream_history_enabled: false,
            stream_history_batch_size: default_stream_history_batch_size(),
            stream_history_retention_days: default_stream_history_retention_days(),
            stream_history_directory: String::new(),
            filter: None,
        }
    }
}

impl StreamHistoryConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.stream_history_enabled
            && self.stream_history_batch_size == default_stream_history_batch_size()
            && self.stream_history_retention_days == default_stream_history_retention_days()
            && self.stream_history_directory.trim().is_empty()
            && self.filter.as_ref().is_none_or(|filter| filter.trim().is_empty())
    }

    pub(crate) fn prepare(&mut self, storage_dir: &str) -> Result<(), TuliproxError> {
        self.filter = self.filter.take().map(|text| text.trim().to_string()).filter(|text| !text.is_empty());
        if !self.stream_history_enabled {
            return Ok(());
        }

        if self.stream_history_batch_size == 0 {
            return Err(TuliproxError::ConfigStreamHistory(
                "`stream_history_batch_size` must be > 0 when stream history is enabled".to_string(),
            ));
        }
        if self.stream_history_retention_days == 0 {
            return Err(TuliproxError::ConfigStreamHistory(
                "`stream_history_retention_days` must be > 0 when stream history is enabled".to_string(),
            ));
        }

        // Use the default subdirectory name when the user left the field blank.
        let directory = self.stream_history_directory.trim();
        let directory = if directory.is_empty() { DEFAULT_STREAM_HISTORY_DIR } else { directory };

        let directory_path = PathBuf::from(directory);
        self.stream_history_directory = if directory_path.is_absolute() {
            directory.to_string()
        } else {
            // Join with storage_dir, then resolve to an absolute path so that a
            // subsequent prepare() call (e.g. after a UI save-round-trip) sees an
            // absolute path and skips the join, preventing double-normalization
            // (e.g. "history" -> "data/history" -> "data/data/history").
            let joined = PathBuf::from(storage_dir).join(directory_path);
            std::path::absolute(&joined).unwrap_or(joined).to_string_lossy().to_string()
        };

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_is_trimmed_and_blank_text_means_none() {
        for (written, expected) in
            [(None, None), (Some("   "), None), (Some("  Group = \"News\" "), Some("Group = \"News\""))]
        {
            let mut dto = StreamHistoryConfigDto { filter: written.map(str::to_string), ..Default::default() };
            dto.prepare("").expect("prepares");
            assert_eq!(dto.filter.as_deref(), expected);
        }
    }

    #[test]
    fn filter_only_block_is_not_empty() {
        let dto = StreamHistoryConfigDto { filter: Some("Group = \"News\"".to_string()), ..Default::default() };
        assert!(!dto.is_empty());
        let blank = StreamHistoryConfigDto { filter: Some("  ".to_string()), ..Default::default() };
        assert!(blank.is_empty());
    }
}
