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
    /// Downloads EPG sources and assigns them to the stored playlists.
    EpgUpdate,
    /// Checks at most one opt-in Xtream alias account per run.
    AliasAccountCheck,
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
        "aliasaccountcheck" | "alias_account_check" | "alias-account-check" => {
            Some(ScheduleTaskType::AliasAccountCheck)
        }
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
                    "invalid schedule type '{raw}', expected one of: PlaylistUpdate, LibraryScan, GeoIpUpdate, ImdbRatingsUpdate, PluginTask, EpgUpdate, AliasAccountCheck"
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
    /// `type: EpgUpdate` only: names from `epg_sources` of `source.yml`. Without it every EPG source is downloaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_sources: Option<Vec<String>>,
    /// `type: plugin_task` only: the plugin id and its manifest `tasks[].id`.
    /// Checked against the loaded plugins after they load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// `type: PlaylistUpdate` only: replace target contents after a successful run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_target_contents: bool,
}

impl ScheduleConfigDto {
    pub fn prepare(&self) -> Result<(), crate::error::TuliproxError> {
        if self.replace_target_contents && self.task_type != ScheduleTaskType::PlaylistUpdate {
            return Err(crate::error::TuliproxError::ConfigBase(
                "Schedule `replace_target_contents` is only supported for PlaylistUpdate schedules".to_string(),
            ));
        }
        Ok(())
    }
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
    fn parses_an_epg_update_schedule() {
        for alias in ["EpgUpdate", "epg_update", "epg-update", "epg"] {
            let yaml = format!("schedule: \"0 0 * * * * *\"\ntype: {alias}\nepg_sources: [main]");
            let dto: ScheduleConfigDto = serde_saphyr::from_str(&yaml).expect("epg schedule should parse");
            assert_eq!(dto.task_type, ScheduleTaskType::EpgUpdate, "failed for alias: {alias}");
            assert_eq!(dto.epg_sources, Some(vec!["main".to_string()]));
        }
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
        assert!(!dto.replace_target_contents);
    }

    #[test]
    fn replace_target_contents_parses_skips_default_serialization_and_validates_type() {
        let default_dto: ScheduleConfigDto =
            serde_saphyr::from_str("schedule: \"0 0 * * * * *\"").expect("default schedule should parse");
        assert!(!default_dto.replace_target_contents);
        default_dto.prepare().expect("default playlist schedule is valid");
        let serialized_default = serde_saphyr::to_string(&default_dto).expect("default schedule should serialize");
        assert!(
            !serialized_default.contains("replace_target_contents"),
            "default false must not serialize: {serialized_default}"
        );

        let replacing_dto: ScheduleConfigDto =
            serde_saphyr::from_str("schedule: \"0 0 * * * * *\"\nreplace_target_contents: true")
                .expect("replacing schedule should parse");
        assert!(replacing_dto.replace_target_contents);
        replacing_dto.prepare().expect("playlist update replacement schedule is valid");
        let serialized_replacing =
            serde_saphyr::to_string(&replacing_dto).expect("replacing schedule should serialize");
        assert!(
            serialized_replacing.contains("replace_target_contents: true"),
            "enabled flag must serialize: {serialized_replacing}"
        );

        for task_type in
            ["LibraryScan", "GeoIpUpdate", "ImdbRatingsUpdate", "EpgUpdate", "PluginTask", "AliasAccountCheck"]
        {
            let yaml = format!("schedule: \"0 0 * * * * *\"\ntype: {task_type}\nreplace_target_contents: true");
            let dto: ScheduleConfigDto = serde_saphyr::from_str(&yaml).expect("schedule should parse");
            assert!(dto.prepare().is_err(), "{task_type} must reject replace_target_contents");
            let mut config = crate::model::ConfigDto { schedules: Some(vec![dto]), ..Default::default() };
            assert!(config.prepare(false).is_err(), "ConfigDto::prepare must reject {task_type}");
        }
    }

    #[test]
    fn accepts_alias_account_check_aliases() {
        for alias in ["AliasAccountCheck", "alias_account_check", "alias-account-check", "aliasaccountcheck"] {
            let yaml = format!("schedule: \"0 0 3 * * * *\"\ntype: {alias}");
            let dto: ScheduleConfigDto = serde_saphyr::from_str(&yaml).expect("alias_account_check should parse");
            assert_eq!(dto.task_type, ScheduleTaskType::AliasAccountCheck, "failed for alias: {alias}");
            dto.prepare().expect("valid alias_account_check schedule");
        }
    }
}
