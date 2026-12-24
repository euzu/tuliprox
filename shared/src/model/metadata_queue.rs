//! Wire types for the metadata queue view.
//!
//! Entry ids are opaque strings the client passes back unchanged. Stream
//! URLs never appear in these types.

use crate::defaults::{default_page, default_page_size};
use serde::{Deserialize, Serialize};

/// Display and pause category of one queue entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataQueueKindDto {
    ResolveVod,
    ResolveSeries,
    ProbeLive,
    ProbeVod,
    ProbeSeries,
    Sampling,
}

/// Field a queue regex runs against. The stream URL is never a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataQueueRegexTargetDto {
    #[default]
    Title,
    Input,
    Group,
}

/// One queued entry. `id` is opaque; a stale generation counts as skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueEntryDto {
    pub id: String,
    pub input: String,
    #[serde(rename = "type")]
    pub entry_type: MetadataQueueKindDto,
    pub tmdb: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub enqueued_at: i64,
}

/// Pending count for one kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueKindCountDto {
    #[serde(rename = "type")]
    pub entry_type: MetadataQueueKindDto,
    pub count: u64,
}

/// Live pause sets. Pauses are runtime state and end on restart.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueuePauseDto {
    pub global_paused: bool,
    pub paused_types: Vec<MetadataQueueKindDto>,
    pub paused_inputs: Vec<String>,
}

/// Queue counters and rates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueStatsDto {
    pub pending_total: u64,
    pub pending_by_kind: Vec<MetadataQueueKindCountDto>,
    /// Distinct sorted input names of the pending entries.
    #[serde(default)]
    pub pending_inputs: Vec<String>,
    pub processed_total: u64,
    pub failed_total: u64,
    pub rate_per_minute: u64,
    pub errors_last_hour: u64,
    pub oldest_pending_age_secs: Option<i64>,
    pub pause: MetadataQueuePauseDto,
}

/// Counts-only queue snapshot carried by the websocket change event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueCountsDto {
    pub pending_total: u64,
    pub pending_by_kind: Vec<MetadataQueueKindCountDto>,
}

/// Filters shared by listing and filter-based actions.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueFilterDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub entry_type: Option<MetadataQueueKindDto>,
    #[serde(default)]
    pub tmdb: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    #[serde(default)]
    pub regex_target: MetadataQueueRegexTargetDto,
}

/// Query parameters of the paged queue listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueListQueryDto {
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_page_size")]
    pub page_size: u16,
    #[serde(flatten)]
    pub filter: MetadataQueueFilterDto,
}

/// Flat query parameters of the paged queue listing, for urlencoded
/// deserialization. The flattened DTO above rejects a bool filter field
/// under `serde_urlencoded`, so the GET handler reads this shape instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueListQueryParamsDto {
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_page_size")]
    pub page_size: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub entry_type: Option<MetadataQueueKindDto>,
    #[serde(default)]
    pub tmdb: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    #[serde(default)]
    pub regex_target: MetadataQueueRegexTargetDto,
}

impl From<&MetadataQueueListQueryParamsDto> for MetadataQueueFilterDto {
    fn from(params: &MetadataQueueListQueryParamsDto) -> Self {
        Self {
            input: params.input.clone(),
            entry_type: params.entry_type,
            tmdb: params.tmdb,
            regex: params.regex.clone(),
            regex_target: params.regex_target,
        }
    }
}

/// One page of queue entries plus the queue statistics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetadataQueueListResponseDto {
    #[serde(flatten)]
    pub page: crate::model::PagedResponseDto<MetadataQueueEntryDto>,
    pub stats: MetadataQueueStatsDto,
}

/// Bulk action target: explicit ids or every entry matching a filter.
/// A filter target may carry entry ids the server skips, for rows the
/// user unchecked in select-all mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetadataQueueSelectorDto {
    Ids {
        ids: Vec<String>,
    },
    Filter {
        filter: MetadataQueueFilterDto,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exclude: Vec<String>,
    },
}

/// How many entries a filter selector covers right now: the filter
/// matches minus the excluded entries still in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueCountResponseDto {
    pub matched: u64,
}

/// Outcome of a delete or ignore action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueueActionResultDto {
    pub matched: usize,
    pub skipped: usize,
}

/// Scope of one pause or resume request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataQueuePauseScopeDto {
    Global,
    Type,
    Input,
}

/// Pause or resume request. Scope `type` requires `type`; scope `input`
/// requires `input`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataQueuePauseRequestDto {
    pub scope: MetadataQueuePauseScopeDto,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub entry_type: Option<MetadataQueueKindDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    pub paused: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> MetadataQueueEntryDto {
        MetadataQueueEntryDto {
            id: "mq1.aW5wdXQ.vod.42.7".to_string(),
            input: "input_a".to_string(),
            entry_type: MetadataQueueKindDto::ResolveVod,
            tmdb: true,
            title: Some("Some Movie".to_string()),
            group: Some("Movies".to_string()),
            enqueued_at: 1_700_000_000,
        }
    }

    #[test]
    fn metadata_queue_entry_round_trip_and_wire_names() {
        let value = entry();
        let json = serde_json::to_string(&value).unwrap();
        assert!(json.contains(r#""type":"resolve_vod""#), "wire name: {json}");
        assert!(json.contains(r#""tmdb":true"#), "wire name: {json}");
        assert!(json.contains(r#""enqueuedAt":1700000000"#), "wire name: {json}");
        assert!(!json.contains("url"), "entry carries no URL: {json}");
        let decoded: MetadataQueueEntryDto = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, value);
    }

    #[test]
    fn metadata_queue_entry_omits_unknown_title_and_group() {
        let value = MetadataQueueEntryDto { title: None, group: None, ..entry() };
        let json = serde_json::to_string(&value).unwrap();
        assert!(!json.contains("title"), "no title key: {json}");
        assert!(!json.contains("group"), "no group key: {json}");
        let decoded: MetadataQueueEntryDto = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, value);
    }

    #[test]
    fn metadata_queue_kind_wire_names_are_stable() {
        let names: Vec<String> = [
            MetadataQueueKindDto::ResolveVod,
            MetadataQueueKindDto::ResolveSeries,
            MetadataQueueKindDto::ProbeLive,
            MetadataQueueKindDto::ProbeVod,
            MetadataQueueKindDto::ProbeSeries,
            MetadataQueueKindDto::Sampling,
        ]
        .into_iter()
        .map(|kind| serde_json::to_string(&kind).unwrap())
        .collect();
        assert_eq!(
            names,
            [
                "\"resolve_vod\"",
                "\"resolve_series\"",
                "\"probe_live\"",
                "\"probe_vod\"",
                "\"probe_series\"",
                "\"sampling\""
            ]
        );
    }

    #[test]
    fn metadata_queue_stats_and_counts_round_trip() {
        let stats = MetadataQueueStatsDto {
            pending_total: 3,
            pending_by_kind: vec![
                MetadataQueueKindCountDto { entry_type: MetadataQueueKindDto::ResolveVod, count: 2 },
                MetadataQueueKindCountDto { entry_type: MetadataQueueKindDto::ProbeLive, count: 1 },
            ],
            pending_inputs: vec!["input_a".to_string(), "input_b".to_string()],
            processed_total: 10,
            failed_total: 1,
            rate_per_minute: 4,
            errors_last_hour: 2,
            oldest_pending_age_secs: Some(90),
            pause: MetadataQueuePauseDto {
                global_paused: true,
                paused_types: vec![MetadataQueueKindDto::Sampling],
                paused_inputs: vec!["input_b".to_string()],
            },
        };
        let json = serde_json::to_string(&stats).unwrap();
        assert!(json.contains(r#""ratePerMinute":4"#), "wire name: {json}");
        assert!(json.contains(r#""errorsLastHour":2"#), "wire name: {json}");
        assert!(json.contains(r#""globalPaused":true"#), "wire name: {json}");
        assert!(json.contains(r#""pendingInputs":["input_a","input_b"]"#), "wire name: {json}");
        let decoded: MetadataQueueStatsDto = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, stats);

        let counts = MetadataQueueCountsDto {
            pending_total: stats.pending_total,
            pending_by_kind: stats.pending_by_kind.clone(),
        };
        let decoded: MetadataQueueCountsDto = serde_json::from_str(&serde_json::to_string(&counts).unwrap()).unwrap();
        assert_eq!(decoded, counts);
    }

    #[test]
    fn metadata_queue_selector_accepts_ids_and_filter() {
        let by_ids: MetadataQueueSelectorDto = serde_json::from_str(r#"{"ids":["a","b"]}"#).unwrap();
        assert_eq!(by_ids, MetadataQueueSelectorDto::Ids { ids: vec!["a".to_string(), "b".to_string()] });

        let by_filter: MetadataQueueSelectorDto = serde_json::from_str(
            r#"{"filter":{"input":"input_a","type":"probe_vod","tmdb":true,"regex":"^Sport","regexTarget":"title"}}"#,
        )
        .unwrap();
        assert_eq!(
            by_filter,
            MetadataQueueSelectorDto::Filter {
                filter: MetadataQueueFilterDto {
                    input: Some("input_a".to_string()),
                    entry_type: Some(MetadataQueueKindDto::ProbeVod),
                    tmdb: true,
                    regex: Some("^Sport".to_string()),
                    regex_target: MetadataQueueRegexTargetDto::Title,
                },
                exclude: Vec::new()
            }
        );

        let with_exclude: MetadataQueueSelectorDto = serde_json::from_str(r#"{"filter":{},"exclude":["x"]}"#).unwrap();
        assert_eq!(
            with_exclude,
            MetadataQueueSelectorDto::Filter {
                filter: MetadataQueueFilterDto::default(),
                exclude: vec!["x".to_string()]
            }
        );

        let empty_filter: MetadataQueueSelectorDto = serde_json::from_str(r#"{"filter":{}}"#).unwrap();
        assert_eq!(
            empty_filter,
            MetadataQueueSelectorDto::Filter { filter: MetadataQueueFilterDto::default(), exclude: Vec::new() }
        );
    }

    #[test]
    fn metadata_queue_pause_request_round_trip() {
        let request = MetadataQueuePauseRequestDto {
            scope: MetadataQueuePauseScopeDto::Type,
            entry_type: Some(MetadataQueueKindDto::ResolveSeries),
            input: None,
            paused: true,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""scope":"type""#), "wire name: {json}");
        assert!(json.contains(r#""type":"resolve_series""#), "wire name: {json}");
        let decoded: MetadataQueuePauseRequestDto = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, request);

        let global: MetadataQueuePauseRequestDto =
            serde_json::from_str(r#"{"scope":"global","paused":false}"#).unwrap();
        assert_eq!(
            global,
            MetadataQueuePauseRequestDto {
                scope: MetadataQueuePauseScopeDto::Global,
                entry_type: None,
                input: None,
                paused: false,
            }
        );
    }

    #[test]
    fn metadata_queue_list_query_defaults_and_flattened_filter() {
        let query: MetadataQueueListQueryDto =
            serde_json::from_str(r#"{"page":2,"pageSize":100,"input":"input_a","regexTarget":"group"}"#).unwrap();
        assert_eq!(query.page, 2);
        assert_eq!(query.page_size, 100);
        assert_eq!(query.filter.input.as_deref(), Some("input_a"));
        assert_eq!(query.filter.regex_target, MetadataQueueRegexTargetDto::Group);

        let defaults: MetadataQueueListQueryDto = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.page, 1);
        assert_eq!(defaults.page_size, 25);
        assert_eq!(defaults.filter, MetadataQueueFilterDto::default());
    }

    #[test]
    fn metadata_queue_list_response_flattens_the_page() {
        let response = MetadataQueueListResponseDto {
            page: crate::model::PagedResponseDto::new(vec![entry()], 1, 50, 1),
            stats: MetadataQueueStatsDto {
                pending_total: 1,
                pending_by_kind: vec![MetadataQueueKindCountDto {
                    entry_type: MetadataQueueKindDto::ResolveVod,
                    count: 1,
                }],
                pending_inputs: vec!["input_a".to_string()],
                processed_total: 0,
                failed_total: 0,
                rate_per_minute: 0,
                errors_last_hour: 0,
                oldest_pending_age_secs: None,
                pause: MetadataQueuePauseDto::default(),
            },
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains(r#""items":""#) || json.contains(r#""items":["#), "page fields present: {json}");
        assert!(json.contains(r#""totalItems":1"#), "wire name: {json}");
        assert!(json.contains(r#""stats":"#), "stats present: {json}");
        let decoded: MetadataQueueListResponseDto = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, response);
    }

    #[test]
    fn metadata_queue_stats_without_pending_inputs_defaults_to_empty() {
        let decoded: MetadataQueueStatsDto = serde_json::from_str(
            r#"{"pendingTotal":0,"pendingByKind":[],"processedTotal":0,"failedTotal":0,"ratePerMinute":0,"errorsLastHour":0,"oldestPendingAgeSecs":null,"pause":{"globalPaused":false,"pausedTypes":[],"pausedInputs":[]}}"#,
        )
        .unwrap();
        assert_eq!(decoded.pending_inputs, Vec::<String>::new());
    }

    #[test]
    fn metadata_queue_count_response_round_trip() {
        let value = MetadataQueueCountResponseDto { matched: 7 };
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, r#"{"matched":7}"#);
        let decoded: MetadataQueueCountResponseDto = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, value);
    }

    #[test]
    fn metadata_queue_action_result_round_trip() {
        let result = MetadataQueueActionResultDto { matched: 2, skipped: 1 };
        let decoded: MetadataQueueActionResultDto =
            serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
        assert_eq!(decoded, result);
    }
}
