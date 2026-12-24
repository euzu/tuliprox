use crate::model::{EpgSourceTypeDto, TargetType};
use serde::{Deserialize, Serialize};

pub const TARGET_ANALYTICS_VERSION: u8 = 1;

const fn default_analytics_version() -> u8 { TARGET_ANALYTICS_VERSION }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ClusterAnalytics {
    pub count: usize,
    pub groups: usize,
    pub input_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GroupCount {
    pub name: String,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpgSourceAnalytics {
    pub input: String,
    pub label: String,
    /// Configured source URL, sanitized like log output (credentials masked when enabled).
    #[serde(default)]
    pub url: String,
    pub kind: EpgSourceTypeDto,
    #[serde(default)]
    pub mapped_channels: usize,
    #[serde(default)]
    pub guide_days: Option<u16>,
    #[serde(default)]
    pub fetched_at: Option<u64>,
    #[serde(default)]
    pub failed_at: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
    /// Name in `epg_sources`, absent for a source defined in the input.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EpgAnalytics {
    pub live_channels: usize,
    pub mapped: usize,
    #[serde(default)]
    pub guide_until: Option<i64>,
    #[serde(default)]
    pub sources: Vec<EpgSourceAnalytics>,
    #[serde(default)]
    pub missing_by_group: Vec<GroupCount>,
    #[serde(default)]
    pub missing_other: usize,
}

/// Per-group catch-up counters. `max_days` is `None` when no channel in the
/// group states a depth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CatchupGroupAnalytics {
    pub name: String,
    pub live_channels: usize,
    pub catchup_channels: usize,
    #[serde(default)]
    pub max_days: Option<u32>,
    pub catchup_with_epg: usize,
}

/// Catch-up status of one configured output. `status` is `supported` for
/// formats that can carry catch-up and `not_supported` for the rest.
/// `carried` and `dropped` count published catch-up channels by whether
/// the output filter kept them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatchupOutputAnalytics {
    #[serde(default = "default_catchup_output_type")]
    pub output: TargetType,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub carried: usize,
    #[serde(default)]
    pub dropped: usize,
}

const fn default_catchup_output_type() -> TargetType { TargetType::M3u }

impl Default for CatchupOutputAnalytics {
    fn default() -> Self { Self { output: TargetType::M3u, status: String::new(), carried: 0, dropped: 0 } }
}

/// Catch-up counters for one target. Averages and medians are stored as
/// tenths of a day so the DTO stays `Eq`. They are `None` when no catch-up
/// channel states a depth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CatchupAnalytics {
    pub channels: usize,
    pub without_epg: usize,
    pub days_1: usize,
    pub days_2_3: usize,
    pub days_4_6: usize,
    pub days_7: usize,
    pub days_8_plus: usize,
    pub unknown_depth: usize,
    #[serde(default)]
    pub avg_days_tenths: Option<u32>,
    #[serde(default)]
    pub median_days_tenths: Option<u32>,
    #[serde(default)]
    pub max_days: Option<u32>,
    #[serde(default)]
    pub by_type: Vec<GroupCount>,
    #[serde(default)]
    pub by_input: Vec<GroupCount>,
    #[serde(default)]
    pub groups: Vec<CatchupGroupAnalytics>,
    pub groups_omitted: usize,
    // Catch-up loss tracking. Appended last and defaulted, so snapshots
    // written before this section existed still decode: all zero or empty.
    #[serde(default)]
    pub loss_input: usize,
    #[serde(default)]
    pub loss_after_filter: usize,
    #[serde(default)]
    pub loss_after_mapping: usize,
    #[serde(default)]
    pub loss_merged_failover: usize,
    #[serde(default)]
    pub loss_total: usize,
    #[serde(default)]
    pub loss_truncated: usize,
    #[serde(default)]
    pub loss_by_reason: Vec<GroupCount>,
    #[serde(default)]
    pub outputs: Vec<CatchupOutputAnalytics>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetAnalyticsDto {
    #[serde(default = "default_analytics_version")]
    pub version: u8,
    pub success: bool,
    pub updated_at: u64,
    /// Time of the last published run; `None` when nothing was published yet.
    #[serde(default)]
    pub published_at: Option<u64>,
    pub took_secs: u64,
    #[serde(default)]
    pub inputs: Vec<String>,
    pub live: ClusterAnalytics,
    pub vod: ClusterAnalytics,
    pub series: ClusterAnalytics,
    #[serde(default)]
    pub episodes: Option<usize>,
    /// False when only part of the series were resolved; `episodes` is then a lower bound.
    #[serde(default)]
    pub episodes_complete: bool,
    #[serde(default)]
    pub catchup_channels: usize,
    #[serde(default)]
    pub catchup_max_days: Option<u32>,
    /// Detailed catch-up counters. `None` on snapshots written before this
    /// field existed: unknown, not zero.
    #[serde(default)]
    pub catchup: Option<CatchupAnalytics>,
    #[serde(default)]
    pub top_live_groups: Vec<GroupCount>,
    #[serde(default)]
    pub epg: Option<EpgAnalytics>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetAnalyticsEntryDto {
    pub target_id: u16,
    pub name: String,
    #[serde(default)]
    pub outputs: Vec<TargetType>,
    #[serde(default)]
    pub next_scheduled: Option<i64>,
    #[serde(default)]
    pub analytics: Option<TargetAnalyticsDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TargetAnalyticsResponseDto {
    #[serde(default)]
    pub targets: Vec<TargetAnalyticsEntryDto>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_analytics_dto_serde_round_trip() {
        let dto = TargetAnalyticsDto {
            version: TARGET_ANALYTICS_VERSION,
            success: true,
            updated_at: 1_700_000_000,
            published_at: Some(1_700_000_000),
            took_secs: 5,
            inputs: vec!["provider1".to_string(), "provider2".to_string()],
            live: ClusterAnalytics { count: 120, groups: 12, input_count: 150 },
            vod: ClusterAnalytics { count: 450, groups: 30, input_count: 500 },
            series: ClusterAnalytics { count: 80, groups: 8, input_count: 90 },
            episodes: Some(1200),
            episodes_complete: true,
            catchup_channels: 25,
            catchup_max_days: Some(7),
            catchup: Some(CatchupAnalytics {
                channels: 25,
                without_epg: 3,
                days_1: 2,
                days_2_3: 5,
                days_4_6: 6,
                days_7: 8,
                days_8_plus: 3,
                unknown_depth: 1,
                avg_days_tenths: Some(52),
                median_days_tenths: Some(60),
                max_days: Some(14),
                by_type: vec![GroupCount { name: "xtream".to_string(), count: 20 }],
                by_input: vec![GroupCount { name: "provider1".to_string(), count: 25 }],
                groups: vec![CatchupGroupAnalytics {
                    name: "Sports".to_string(),
                    live_channels: 50,
                    catchup_channels: 20,
                    max_days: Some(14),
                    catchup_with_epg: 18,
                }],
                groups_omitted: 0,
                loss_input: 30,
                loss_after_filter: 27,
                loss_after_mapping: 25,
                loss_merged_failover: 2,
                loss_total: 5,
                loss_truncated: 0,
                loss_by_reason: vec![GroupCount { name: "filter:removed_by_filter".to_string(), count: 3 }],
                outputs: vec![
                    CatchupOutputAnalytics {
                        output: TargetType::M3u,
                        status: "supported".to_string(),
                        carried: 20,
                        dropped: 5,
                    },
                    CatchupOutputAnalytics {
                        output: TargetType::HdHomeRun,
                        status: "not_supported".to_string(),
                        carried: 0,
                        dropped: 25,
                    },
                ],
            }),
            top_live_groups: vec![
                GroupCount { name: "Sports".to_string(), count: 50 },
                GroupCount { name: "News".to_string(), count: 30 },
            ],
            epg: Some(EpgAnalytics {
                live_channels: 120,
                mapped: 110,
                guide_until: Some(1_700_604_800),
                sources: vec![EpgSourceAnalytics {
                    input: "provider1".to_string(),
                    label: "guide.xml".to_string(),
                    url: "http://example.com/guide.xml".to_string(),
                    kind: EpgSourceTypeDto::Xmltv,
                    mapped_channels: 110,
                    guide_days: Some(7),
                    fetched_at: Some(1_699_990_000),
                    failed_at: None,
                    error: None,
                    name: None,
                }],
                missing_by_group: vec![GroupCount { name: "Local".to_string(), count: 10 }],
                missing_other: 0,
            }),
        };

        let json = serde_json::to_string_pretty(&dto).expect("serialize TargetAnalyticsDto");
        let decoded: TargetAnalyticsDto = serde_json::from_str(&json).expect("deserialize TargetAnalyticsDto");
        assert_eq!(decoded, dto);

        let response = TargetAnalyticsResponseDto {
            targets: vec![TargetAnalyticsEntryDto {
                target_id: 1,
                name: "Main Target".to_string(),
                outputs: vec![TargetType::M3u, TargetType::Xtream],
                next_scheduled: Some(1_700_003_600),
                analytics: Some(dto),
            }],
        };

        let resp_json = serde_json::to_string(&response).expect("serialize TargetAnalyticsResponseDto");
        let resp_decoded: TargetAnalyticsResponseDto =
            serde_json::from_str(&resp_json).expect("deserialize TargetAnalyticsResponseDto");
        assert_eq!(resp_decoded, response);
    }

    #[test]
    fn test_legacy_default_deserialization() {
        let minimal_json = r#"{
            "success": true,
            "updated_at": 1700000000,
            "took_secs": 2,
            "live": {"count": 10, "groups": 2, "input_count": 10},
            "vod": {"count": 0, "groups": 0, "input_count": 0},
            "series": {"count": 0, "groups": 0, "input_count": 0}
        }"#;

        let decoded: TargetAnalyticsDto = serde_json::from_str(minimal_json).expect("deserialize minimal analytics");
        assert_eq!(decoded.version, TARGET_ANALYTICS_VERSION);
        assert!(decoded.success);
        assert_eq!(decoded.inputs, Vec::<String>::new());
        assert_eq!(decoded.episodes, None);
        assert!(!decoded.episodes_complete);
        assert_eq!(decoded.catchup_channels, 0);
        assert_eq!(decoded.catchup_max_days, None);
        assert_eq!(decoded.published_at, None);
        assert_eq!(decoded.catchup, None);
        assert_eq!(decoded.top_live_groups, Vec::<GroupCount>::new());
        assert_eq!(decoded.epg, None);

        let minimal_entry = r#"{
            "target_id": 5,
            "name": "Target 5"
        }"#;
        let entry_decoded: TargetAnalyticsEntryDto =
            serde_json::from_str(minimal_entry).expect("deserialize minimal entry");
        assert_eq!(entry_decoded.target_id, 5);
        assert_eq!(entry_decoded.name, "Target 5");
        assert_eq!(entry_decoded.outputs, Vec::<TargetType>::new());
        assert_eq!(entry_decoded.next_scheduled, None);
        assert_eq!(entry_decoded.analytics, None);
    }

    #[test]
    fn test_old_catchup_snapshot_without_loss_fields() {
        let old_json = r#"{
            "success": true,
            "updated_at": 1700000000,
            "took_secs": 2,
            "live": {"count": 10, "groups": 2, "input_count": 10},
            "vod": {"count": 0, "groups": 0, "input_count": 0},
            "series": {"count": 0, "groups": 0, "input_count": 0},
            "catchup": {
                "channels": 4,
                "without_epg": 1,
                "days_1": 1,
                "days_2_3": 1,
                "days_4_6": 1,
                "days_7": 1,
                "days_8_plus": 0,
                "unknown_depth": 0,
                "groups_omitted": 0
            }
        }"#;

        let decoded: TargetAnalyticsDto = serde_json::from_str(old_json).expect("deserialize old snapshot");
        let catchup = decoded.catchup.expect("catchup present");
        assert_eq!(catchup.channels, 4);
        assert_eq!(catchup.loss_input, 0);
        assert_eq!(catchup.loss_after_filter, 0);
        assert_eq!(catchup.loss_after_mapping, 0);
        assert_eq!(catchup.loss_merged_failover, 0);
        assert_eq!(catchup.loss_total, 0);
        assert_eq!(catchup.loss_truncated, 0);
        assert_eq!(catchup.loss_by_reason, Vec::<GroupCount>::new());
        assert_eq!(catchup.outputs, Vec::<CatchupOutputAnalytics>::new());
    }

    #[test]
    fn test_old_positional_record_without_loss_fields() {
        // Positional records hold one slot per field in declaration order.
        // A record written before the loss section has 15 slots.
        let current = CatchupAnalytics {
            channels: 9,
            loss_input: 12,
            loss_after_filter: 11,
            loss_after_mapping: 10,
            ..Default::default()
        };
        let encoded = rmp_serde::to_vec(&current).expect("encode current record");
        let fields: Vec<serde_json::Value> = rmp_serde::from_slice(&encoded).expect("decode fields");
        assert_eq!(fields.len(), 23);
        let old_bytes = rmp_serde::to_vec(&fields[..15]).expect("encode old record");
        let decoded: CatchupAnalytics = rmp_serde::from_slice(&old_bytes).expect("decode old record");
        assert_eq!(decoded.channels, 9);
        assert_eq!(decoded.loss_input, 0);
        assert_eq!(decoded.loss_after_filter, 0);
        assert_eq!(decoded.loss_after_mapping, 0);
        assert_eq!(decoded.outputs, Vec::<CatchupOutputAnalytics>::new());
    }
}
