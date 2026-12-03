#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
pub enum ScheduleTaskType {
    #[default]
    PlaylistUpdate,
    LibraryScan,
    GeoIpUpdate,
    ImdbRatingsUpdate,
    /// A plugin's `tasks:` entry, named by the schedule's `plugin` + `task`
    /// (plan §7 *Scheduled plugin tasks*). A unit variant, like `InputType::Plugin`
    /// (§18 Q6), so the enum stays `Copy`.
    PluginTask,
    /// Refreshes EPG sources and rebuilds target guides without re-ingesting playlists.
    /// `targets` and `epg_sources` narrow the scope.
    EpgUpdate,
}

const fn default_schedule_task_type() -> ScheduleTaskType { ScheduleTaskType::PlaylistUpdate }

fn parse_schedule_task_type(value: &str) -> Option<ScheduleTaskType> {
    match value.trim().to_ascii_lowercase().as_str() {
        "playlistupdate" | "playlist_update" | "playlist-update" | "update" => Some(ScheduleTaskType::PlaylistUpdate),
        "libraryscan" | "library_scan" | "library-scan" | "scan" => Some(ScheduleTaskType::LibraryScan),
        "geoipupdate" | "geo_ip_update" | "geoip_update" | "geoip-update" | "geoip" => {
            Some(ScheduleTaskType::GeoIpUpdate)
        }
        "imdbratingsupdate" | "imdb_ratings_update" | "imdb-ratings-update" | "imdb" => {
            Some(ScheduleTaskType::ImdbRatingsUpdate)
        }
        "plugintask" | "plugin_task" | "plugin-task" => Some(ScheduleTaskType::PluginTask),
        "epgupdate" | "epg_update" | "epg-update" | "epg" => Some(ScheduleTaskType::EpgUpdate),
        _ => None,
    }
}

fn deserialize_schedule_task_type<'de, D>(deserializer: D) -> Result<ScheduleTaskType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum CompatTaskType {
        Enum(ScheduleTaskType),
        String(String),
    }

    let value = Option::<CompatTaskType>::deserialize(deserializer)?;
    match value {
        None => Ok(default_schedule_task_type()),
        Some(CompatTaskType::Enum(task_type)) => Ok(task_type),
        Some(CompatTaskType::String(raw)) => {
            if raw.trim().is_empty() {
                Ok(default_schedule_task_type())
            } else if let Some(task_type) = parse_schedule_task_type(&raw) {
                Ok(task_type)
            } else {
                Err(serde::de::Error::custom(format!(
                    "invalid schedule type '{raw}', expected one of: PlaylistUpdate, LibraryScan, GeoIpUpdate, ImdbRatingsUpdate, PluginTask, EpgUpdate"
                )))
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScheduleConfigDto {
    #[serde(default)]
    pub schedule: String,
    #[serde(
        default = "default_schedule_task_type",
        rename = "type",
        alias = "task_type",
        deserialize_with = "deserialize_schedule_task_type"
    )]
    pub task_type: ScheduleTaskType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    /// `type: epg_update` only: refresh just these top-level `epg_sources` (and the targets using them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_sources: Option<Vec<String>>,
    /// `type: plugin_task` only: the plugin id and its manifest `tasks[].id`.
    /// Checked against the loaded plugins after they load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{ScheduleConfigDto, ScheduleTaskType};

    #[test]
    fn defaults_to_playlist_update_when_type_is_missing() {
        let dto: ScheduleConfigDto = serde_saphyr::from_str("schedule: \"0 0 * * * * *\"\ntargets: [\"main\"]")
            .expect("schedule dto should parse");
        assert_eq!(dto.task_type, ScheduleTaskType::PlaylistUpdate);
    }

    #[test]
    fn defaults_to_playlist_update_when_type_is_null_or_empty() {
        let null_type: ScheduleConfigDto =
            serde_saphyr::from_str("schedule: \"0 0 * * * * *\"\ntype: ~").expect("null type should parse");
        let empty_type: ScheduleConfigDto =
            serde_saphyr::from_str("schedule: \"0 0 * * * * *\"\ntype: \"\"").expect("empty type should parse");

        assert_eq!(null_type.task_type, ScheduleTaskType::PlaylistUpdate);
        assert_eq!(empty_type.task_type, ScheduleTaskType::PlaylistUpdate);
    }

    #[test]
    fn accepts_legacy_task_type_aliases() {
        let legacy: ScheduleConfigDto = serde_saphyr::from_str("schedule: \"0 0 * * * * *\"\ntask_type: scan")
            .expect("legacy task_type alias should parse");
        assert_eq!(legacy.task_type, ScheduleTaskType::LibraryScan);
    }

    #[test]
    fn accepts_geoip_update_aliases() {
        let legacy: ScheduleConfigDto =
            serde_saphyr::from_str("schedule: \"0 0 * * * * *\"\ntype: geoip").expect("geoip alias should parse");
        assert_eq!(legacy.task_type, ScheduleTaskType::GeoIpUpdate);
    }

    #[test]
    fn accepts_imdb_ratings_update_aliases() {
        for alias in ["imdbratingsupdate", "imdb_ratings_update", "imdb-ratings-update", "imdb"] {
            let yaml = format!("schedule: \"0 0 * * * * *\"\ntype: {alias}");
            let dto: ScheduleConfigDto = serde_saphyr::from_str(&yaml).expect("imdb alias should parse");
            assert_eq!(dto.task_type, ScheduleTaskType::ImdbRatingsUpdate, "failed for alias: {alias}");
        }
    }

    #[test]
    fn accepts_epg_update_aliases() {
        for alias in ["EpgUpdate", "epgupdate", "epg_update", "epg-update", "epg"] {
            let yaml = format!("schedule: \"0 0 * * * * *\"\ntype: {alias}\nepg_sources: [\"tvguide\"]");
            let dto: ScheduleConfigDto = serde_saphyr::from_str(&yaml).expect("epg alias should parse");
            assert_eq!(dto.task_type, ScheduleTaskType::EpgUpdate, "failed for alias: {alias}");
            assert_eq!(dto.epg_sources.as_deref(), Some(&["tvguide".to_string()][..]));
        }
    }

    #[test]
    fn epg_update_serializes_pascal_case() {
        let dto = ScheduleConfigDto {
            schedule: "0 0 * * * * *".to_string(),
            task_type: ScheduleTaskType::EpgUpdate,
            ..ScheduleConfigDto::default()
        };
        let json = serde_json::to_value(&dto).expect("serialize");
        assert_eq!(json["type"], "EpgUpdate");
    }

    #[test]
    fn parses_a_plugin_task_schedule() {
        let dto: ScheduleConfigDto = serde_saphyr::from_str(
            "schedule: \"0 0 4 * * *\"\ntype: plugin_task\nplugin: sports-enricher\ntask: refresh-fixtures",
        )
        .expect("plugin task schedule should parse");
        assert_eq!(dto.task_type, ScheduleTaskType::PluginTask);
        assert_eq!(dto.plugin.as_deref(), Some("sports-enricher"));
        assert_eq!(dto.task.as_deref(), Some("refresh-fixtures"));
    }
}
