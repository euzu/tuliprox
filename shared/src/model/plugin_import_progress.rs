use serde::{Deserialize, Serialize};

/// Optional HTTP request header carrying a client-generated correlation ID for
/// long-running plugin import/install/update operations.
pub const HEADER_PROGRESS_ID: &str = "X-Progress-Id";

/// Maximum accepted length of a client-supplied progress correlation ID.
pub const MAX_PROGRESS_ID_LEN: usize = 64;

/// Sanitizes a client-supplied `X-Progress-Id` header value.
///
/// Only short ASCII tokens (`[A-Za-z0-9_-]`) are accepted so untrusted input
/// cannot bloat WebSocket broadcasts.
#[must_use]
pub fn sanitize_progress_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PROGRESS_ID_LEN {
        return None;
    }
    trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_').then(|| trimmed.to_owned())
}

/// Server-side phase of a plugin upload, marketplace download, validation,
/// WASM compilation, installation, or update.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginImportPhase {
    Downloading,
    Extracting,
    Validating,
    Compiling,
    Installing,
    Reloading,
    Completed,
    Failed,
}

/// Real-time progress update emitted while importing, approving, or updating a plugin.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PluginImportProgressEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    pub phase: PluginImportPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
}

impl PluginImportProgressEvent {
    #[must_use]
    pub fn new(
        operation_id: Option<String>,
        plugin_id: Option<String>,
        phase: PluginImportPhase,
        bytes: Option<u64>,
        total_bytes: Option<u64>,
    ) -> Self {
        Self { operation_id, plugin_id, phase, bytes, total_bytes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_progress_id_accepts_short_ascii_tokens_and_rejects_noise() {
        assert_eq!(sanitize_progress_id("  op-123_abc  "), Some("op-123_abc".to_string()));
        assert_eq!(sanitize_progress_id(""), None);
        assert_eq!(sanitize_progress_id("   "), None);
        assert_eq!(sanitize_progress_id("bad value"), None);
        assert_eq!(sanitize_progress_id("bad/value"), None);
        assert_eq!(sanitize_progress_id(&"a".repeat(MAX_PROGRESS_ID_LEN + 1)), None);
        assert_eq!(sanitize_progress_id(&"a".repeat(MAX_PROGRESS_ID_LEN)), Some("a".repeat(MAX_PROGRESS_ID_LEN)));
    }

    #[test]
    fn plugin_import_progress_event_roundtrips_json() {
        let event = PluginImportProgressEvent::new(
            Some("op-1".to_string()),
            Some("matchday".to_string()),
            PluginImportPhase::Compiling,
            Some(512),
            Some(1024),
        );
        let json = serde_json::to_string(&event).unwrap();
        let decoded: PluginImportProgressEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, event);
    }
}
