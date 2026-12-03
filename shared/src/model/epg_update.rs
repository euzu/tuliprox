//! Request, result and health DTOs for standalone EPG refreshes (`POST /api/v1/epg/update`,
//! `POST /api/v1/epg/source/test`, `GET /api/v1/playlist/source_status`).

use crate::model::{EpgSourceTypeDto, InputRefreshPolicy};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Body of `POST /api/v1/epg/update`. Empty `targets` and `epg_sources` mean "everything".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpgUpdateRequestDto {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub epg_sources: Vec<String>,
    #[serde(default)]
    pub policy: InputRefreshPolicy,
    /// Wait (bounded) for the refresh to finish instead of returning `202 Accepted` immediately.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wait: bool,
}

/// Body of `POST /api/v1/epg/source/test`: fetches and parses a candidate source into a throwaway store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpgSourceTestRequestDto {
    #[serde(default, rename = "type")]
    pub source_type: EpgSourceTypeDto,
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Required for ICS sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpgSourceTestResultDto {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub channel_count: u32,
    /// Channels with at least one programme ending after now.
    pub active_channel_count: u32,
    pub programme_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_start: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_stop: Option<i64>,
    pub downloaded_bytes: u64,
}

/// Health of a parsed EPG store, recorded in its `meta.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpgStoreStatus {
    /// Last attempt succeeded and replaced the store.
    #[default]
    Ok,
    /// Last attempt failed or was rejected; an older good store is still served.
    Degraded,
    /// Last attempt failed and there is no good store to serve.
    Error,
}

/// Why the quality gate rejected a fresh ingest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpgQualityRejection {
    pub at: i64,
    pub reason: String,
    pub candidate_channel_count: u32,
    pub candidate_active_channel_count: u32,
    pub candidate_programme_count: u64,
    pub previous_channel_count: u32,
    pub previous_programme_count: u64,
}

/// Outcome of one standalone EPG refresh run, carried by the `EpgUpdate` event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpgUpdateSummary {
    /// Sources brought up to date: fetched when due, otherwise served from their fresh store.
    pub checked_sources: u32,
    pub updated_targets: Vec<String>,
    /// Published live channels without an EPG id that received one.
    #[serde(default)]
    pub newly_matched_channels: u32,
    pub skipped_targets: Vec<String>,
    /// Failed or rejected source updates (served from their last known good store) and target failures.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    pub duration_ms: u64,
}

/// Coarse state a source-editor block shows as a status dot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockHealthState {
    #[default]
    Unknown,
    Ok,
    Degraded,
    Error,
    Updating,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockHealthInfo {
    pub state: BlockHealthState,
    /// One short line for the tooltip header.
    pub summary_label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<i64>,
}

/// Health of every input and shared EPG source, keyed by configured name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceEditorHealthMapDto {
    #[serde(default)]
    pub inputs: BTreeMap<String, BlockHealthInfo>,
    #[serde(default)]
    pub epg_sources: BTreeMap<String, BlockHealthInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epg_update_request_defaults_to_everything_with_normal_policy() {
        let dto: EpgUpdateRequestDto = serde_json::from_str("{}").expect("empty request parses");
        assert_eq!(dto.targets, Vec::<String>::new());
        assert_eq!(dto.epg_sources, Vec::<String>::new());
        assert_eq!(dto.policy, InputRefreshPolicy::NORMAL);
        assert!(!dto.wait);
    }

    #[test]
    fn epg_update_request_rejects_unknown_fields() {
        assert!(serde_json::from_str::<EpgUpdateRequestDto>(r#"{"target": ["a"]}"#).is_err());
    }

    #[test]
    fn health_state_serializes_snake_case() {
        assert_eq!(serde_json::to_value(BlockHealthState::Degraded).expect("serialize"), "degraded");
    }
}
