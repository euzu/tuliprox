use crate::model::PlayerRecordingLevel;
use serde::{Deserialize, Serialize};

/// One player-audience plugin function (`POST /api/v1/me/plugins/{id}/rpc/{method}`)
/// the caller may call right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRpcCapabilityDto {
    pub plugin: String,
    pub method: String,
}

/// Effective capabilities and limits of a playlist proxy user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerCapabilitiesDto {
    pub source_switch: bool,
    pub joinable_streams: bool,
    pub recording: PlayerRecordingLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_quota_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_recordings: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_recording_rules: Option<u32>,
    pub free_shared_joins: bool,
    pub max_free_shared_joins: u32,
    pub watch_progress: bool,
    pub event_stream: bool,
    #[serde(default)]
    pub sync: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_path: Option<String>,
    /// Deprecated alias of `sync`, kept until clients have switched. Remove together with the
    /// deprecated sync routes.
    #[serde(default)]
    pub vesper_sync: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vesper_sync_path: Option<String>,
    pub stream_split: bool,
    pub effective_permissions: Vec<String>,
    pub max_connections: u32,
    pub active_connections: u32,
    pub shared_joins: u32,
    pub free_shared_joins_in_use: u32,
    pub share_live_streams: bool,
    pub source_switch_protocols: Vec<String>,
    pub recording_enabled: bool,
    /// `false` when the user may not create private recordings or private rules; existing private
    /// recordings stay readable and can still be cancelled and deleted by their owner.
    #[serde(default = "crate::defaults::default_as_true")]
    pub private_recordings: bool,
    /// Every callable player plugin method; empty when the `plugin_rpc` feature is
    /// off, no plugin is loaded or the plugins host is disabled.
    #[serde(default)]
    pub plugin_rpc: Vec<PluginRpcCapabilityDto>,
    /// Whether the user may browse music in the Web UI: the `music`
    /// player feature is on, the account carries a music id and the
    /// user's target has a visible music catalog.
    #[serde(default)]
    pub music: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_capabilities_dto_serde_roundtrip() {
        let dto = PlayerCapabilitiesDto {
            source_switch: true,
            joinable_streams: true,
            recording: PlayerRecordingLevel::Private,
            recording_quota_bytes: Some(1024),
            max_concurrent_recordings: Some(2),
            max_recording_rules: Some(10),
            free_shared_joins: true,
            max_free_shared_joins: 3,
            watch_progress: true,
            event_stream: false,
            sync: true,
            sync_path: Some("/api/v1/me/sync".to_string()),
            vesper_sync: true,
            vesper_sync_path: Some("/api/v1/me/vesper-sync".to_string()),
            stream_split: true,
            effective_permissions: vec!["recording.read".to_string()],
            max_connections: 2,
            active_connections: 1,
            shared_joins: 0,
            free_shared_joins_in_use: 0,
            share_live_streams: true,
            source_switch_protocols: vec!["ts".to_string(), "hls".to_string()],
            recording_enabled: true,
            private_recordings: false,
            plugin_rpc: vec![PluginRpcCapabilityDto {
                plugin: "matchday".to_string(),
                method: "get-player-events".to_string(),
            }],
            music: true,
        };
        let json = serde_json::to_string(&dto).expect("serialize should succeed");
        assert!(json.contains("\"stream_split\":true"));
        assert!(json.contains("\"max_recording_rules\":10"));
        assert!(json.contains("\"watch_progress\":true"));
        assert!(json.contains("\"event_stream\":false"));
        assert!(json.contains("\"plugin_rpc\":[{\"plugin\":\"matchday\",\"method\":\"get-player-events\"}]"));
        assert!(json.contains("\"sync\":true"));
        assert!(json.contains("\"sync_path\":\"/api/v1/me/sync\""));
        assert!(json.contains("\"vesper_sync\":true"));
        assert!(json.contains("\"vesper_sync_path\":\"/api/v1/me/vesper-sync\""));
        assert!(json.contains("\"private_recordings\":false"));
        assert!(json.contains("\"music\":true"));
        let deserialized: PlayerCapabilitiesDto = serde_json::from_str(&json).expect("deserialize should succeed");
        assert_eq!(dto, deserialized);

        let disabled_dto =
            PlayerCapabilitiesDto { sync: false, sync_path: None, vesper_sync: false, vesper_sync_path: None, ..dto };
        let disabled_json = serde_json::to_string(&disabled_dto).expect("serialize disabled should succeed");
        assert!(disabled_json.contains("\"sync\":false"));
        assert!(!disabled_json.contains("\"sync_path\""));
        assert!(disabled_json.contains("\"vesper_sync\":false"));
        assert!(!disabled_json.contains("\"vesper_sync_path\""));
        let deserialized_disabled: PlayerCapabilitiesDto =
            serde_json::from_str(&disabled_json).expect("deserialize disabled should succeed");
        assert_eq!(disabled_dto, deserialized_disabled);
    }

    #[test]
    fn player_capabilities_dto_defaults_missing_sync_fields() {
        let legacy_json = r#"{
            "source_switch": true,
            "joinable_streams": false,
            "recording": "none",
            "free_shared_joins": false,
            "max_free_shared_joins": 1,
            "watch_progress": true,
            "event_stream": false,
            "stream_split": false,
            "effective_permissions": [],
            "max_connections": 2,
            "active_connections": 0,
            "shared_joins": 0,
            "free_shared_joins_in_use": 0,
            "share_live_streams": false,
            "source_switch_protocols": [],
            "recording_enabled": false
        }"#;
        let dto: PlayerCapabilitiesDto = serde_json::from_str(legacy_json).expect("legacy payload should deserialize");
        assert!(!dto.sync);
        assert_eq!(dto.sync_path, None);
        assert!(!dto.vesper_sync);
        assert_eq!(dto.vesper_sync_path, None);
        assert!(dto.private_recordings, "missing private_recordings defaults to true");
        assert!(!dto.music, "missing music defaults to false");
    }

    #[test]
    fn player_capabilities_dto_parses_new_names_only() {
        let json = r#"{
            "source_switch": true,
            "joinable_streams": false,
            "recording": "none",
            "free_shared_joins": false,
            "max_free_shared_joins": 1,
            "watch_progress": true,
            "event_stream": false,
            "sync": true,
            "sync_path": "/api/v1/me/sync",
            "stream_split": false,
            "effective_permissions": [],
            "max_connections": 2,
            "active_connections": 0,
            "shared_joins": 0,
            "free_shared_joins_in_use": 0,
            "share_live_streams": false,
            "source_switch_protocols": [],
            "recording_enabled": false
        }"#;
        let dto: PlayerCapabilitiesDto = serde_json::from_str(json).expect("new-names payload should deserialize");
        assert!(dto.sync);
        assert_eq!(dto.sync_path.as_deref(), Some("/api/v1/me/sync"));
        assert!(!dto.vesper_sync);
        assert_eq!(dto.vesper_sync_path, None);
    }
}
