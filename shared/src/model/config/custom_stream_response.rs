use crate::defaults::{
    default_as_true, default_custom_stream_response_error_status, default_custom_stream_response_path,
    is_blank_or_default_custom_stream_response_path, is_default_custom_stream_response_error_status, is_true,
    is_zero_u32,
};

/// Settings for the custom fallback videos (`custom_stream_response:` in `config.yml`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomStreamResponseConfigDto {
    /// When `true` (default), serve the configured MPEG-TS video. When `false`, the factories skip
    /// the video and the call sites return `error_status` instead of an infinite 200 OK loop.
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(
        default = "default_custom_stream_response_path",
        skip_serializing_if = "is_blank_or_default_custom_stream_response_path"
    )]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub timeout_secs: u32,
    /// HTTP status code returned when `enabled` is `false`. Must be a 4xx or 5xx
    /// code; the `prepare()` step rejects anything outside that range, and a
    /// configured `0` is silently clamped to the default `502`.
    #[serde(
        default = "default_custom_stream_response_error_status",
        skip_serializing_if = "is_default_custom_stream_response_error_status"
    )]
    pub error_status: u16,
}

impl Default for CustomStreamResponseConfigDto {
    fn default() -> Self {
        Self { enabled: true, path: None, timeout_secs: 0, error_status: default_custom_stream_response_error_status() }
    }
}

/// Whether every field holds its default value, so the block is not written.
pub fn is_default_custom_stream_response_config(value: &CustomStreamResponseConfigDto) -> bool {
    value.enabled
        && value.timeout_secs == 0
        && value.error_status == default_custom_stream_response_error_status()
        && is_blank_or_default_custom_stream_response_path(&value.path)
}
