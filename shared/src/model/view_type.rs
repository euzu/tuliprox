use crate::{error::TuliproxError, utils::Internable};
use serde::{Deserialize, Deserializer, Serialize};
use std::{fmt, str::FromStr, sync::Arc};
use strum_macros::EnumIter;

const DASHBOARD: &str = "dashboard";
const STATS: &str = "stats";
const STREAMS: &str = "streams";
const LOGS: &str = "logs";
const JOBS: &str = "jobs";
const USERS: &str = "users";
const PLANS: &str = "plans";
const CONFIG: &str = "config";
const PLAYLIST_UPDATE: &str = "playlist_update";
const PLAYLIST_STATS: &str = "playlist_stats";
const PLAYLIST_SETTINGS: &str = "playlist_settings";
const PLAYLIST_EXPLORER: &str = "playlist_explorer";
const PLAYLIST_EPG: &str = "playlist_epg";
const FAILOVER_GROUPS: &str = "failover_groups";
const RBAC: &str = "rbac";
const SOURCE_EDITOR: &str = "source_editor";
const TV_CHANNELS: &str = "tv_channels";
const STREAM_HISTORY: &str = "stream_history";
const RECORDING_LIBRARY: &str = "recording_library";
const RECORDING_RULES: &str = "recording_rules";
const RECORDING_RULE_FORM: &str = "recording_rule_form";
const PLUGINS: &str = "plugins";
const METADATA_QUEUE: &str = "metadata_queue";
const MAPPINGS: &str = "mappings";
const TEMPLATES: &str = "templates";
const WEB_PLAYER: &str = "web_player";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default, EnumIter)]
pub enum ViewType {
    #[default]
    Dashboard,
    Stats,
    Streams,
    Logs,
    Jobs,
    StreamHistory,
    Users,
    Plans,
    Config,
    SourceEditor,
    TvChannels,
    PlaylistUpdate,
    PlaylistStats,
    PlaylistSettings,
    PlaylistExplorer,
    PlaylistEpg,
    FailoverGroups,
    Rbac,
    RecordingLibrary,
    RecordingRules,
    RecordingRuleForm,
    Plugins,
    MetadataQueue,
    Mappings,
    Templates,
    WebPlayer,
}

impl ViewType {
    pub fn is_default(&self) -> bool { matches!(self, ViewType::Dashboard) }
    pub fn as_str(&self) -> &'static str {
        match self {
            ViewType::Dashboard => DASHBOARD,
            ViewType::Stats => STATS,
            ViewType::Streams => STREAMS,
            ViewType::Logs => LOGS,
            ViewType::Jobs => JOBS,
            ViewType::StreamHistory => STREAM_HISTORY,
            ViewType::Users => USERS,
            ViewType::Plans => PLANS,
            ViewType::Config => CONFIG,
            ViewType::SourceEditor => SOURCE_EDITOR,
            ViewType::TvChannels => TV_CHANNELS,
            ViewType::PlaylistUpdate => PLAYLIST_UPDATE,
            ViewType::PlaylistStats => PLAYLIST_STATS,
            ViewType::PlaylistSettings => PLAYLIST_SETTINGS,
            ViewType::PlaylistExplorer => PLAYLIST_EXPLORER,
            ViewType::PlaylistEpg => PLAYLIST_EPG,
            ViewType::FailoverGroups => FAILOVER_GROUPS,
            ViewType::Rbac => RBAC,
            ViewType::RecordingLibrary => RECORDING_LIBRARY,
            ViewType::RecordingRules => RECORDING_RULES,
            ViewType::RecordingRuleForm => RECORDING_RULE_FORM,
            ViewType::Plugins => PLUGINS,
            ViewType::MetadataQueue => METADATA_QUEUE,
            ViewType::Mappings => MAPPINGS,
            ViewType::Templates => TEMPLATES,
            ViewType::WebPlayer => WEB_PLAYER,
        }
    }
}

impl FromStr for ViewType {
    type Err = TuliproxError;

    fn from_str(s: &str) -> Result<Self, TuliproxError> {
        match s.to_lowercase().as_str() {
            DASHBOARD => Ok(ViewType::Dashboard),
            STATS => Ok(ViewType::Stats),
            STREAMS => Ok(ViewType::Streams),
            LOGS => Ok(ViewType::Logs),
            JOBS => Ok(ViewType::Jobs),
            STREAM_HISTORY => Ok(ViewType::StreamHistory),
            USERS => Ok(ViewType::Users),
            PLANS => Ok(ViewType::Plans),
            CONFIG => Ok(ViewType::Config),
            SOURCE_EDITOR => Ok(ViewType::SourceEditor),
            TV_CHANNELS => Ok(ViewType::TvChannels),
            PLAYLIST_UPDATE => Ok(ViewType::PlaylistUpdate),
            PLAYLIST_STATS => Ok(ViewType::PlaylistStats),
            PLAYLIST_SETTINGS => Ok(ViewType::PlaylistSettings),
            PLAYLIST_EXPLORER => Ok(ViewType::PlaylistExplorer),
            PLAYLIST_EPG => Ok(ViewType::PlaylistEpg),
            FAILOVER_GROUPS => Ok(ViewType::FailoverGroups),
            RBAC => Ok(ViewType::Rbac),
            RECORDING_LIBRARY => Ok(ViewType::RecordingLibrary),
            RECORDING_RULES => Ok(ViewType::RecordingRules),
            RECORDING_RULE_FORM => Ok(ViewType::RecordingRuleForm),
            PLUGINS => Ok(ViewType::Plugins),
            METADATA_QUEUE => Ok(ViewType::MetadataQueue),
            MAPPINGS => Ok(ViewType::Mappings),
            TEMPLATES => Ok(ViewType::Templates),
            WEB_PLAYER => Ok(ViewType::WebPlayer),
            _ => Err(TuliproxError::Config(format!("Unknown view type: {s}"))),
        }
    }
}

impl fmt::Display for ViewType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.as_str();
        write!(f, "{s}")
    }
}

impl Internable for ViewType {
    fn intern(self) -> Arc<str> { self.as_str().intern() }
}

impl<'de> Deserialize<'de> for ViewType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        ViewType::from_str(&s).map_err(serde::de::Error::custom)
    }
}
impl Serialize for ViewType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::ViewType;
    use std::str::FromStr;

    #[test]
    fn failover_groups_view_round_trips_through_its_string_form() {
        assert_eq!(ViewType::FailoverGroups.to_string(), "failover_groups");
        assert_eq!(ViewType::from_str("failover_groups").ok(), Some(ViewType::FailoverGroups));
        assert_eq!(ViewType::from_str("Failover_Groups").ok(), Some(ViewType::FailoverGroups));
    }

    #[test]
    fn logs_route_round_trips() {
        assert_eq!(ViewType::Logs.as_str(), "logs");
        assert_eq!(ViewType::from_str("logs").unwrap(), ViewType::Logs);
    }

    #[test]
    fn playlist_stats_route_round_trips() {
        assert_eq!(ViewType::PlaylistStats.as_str(), "playlist_stats");
        assert_eq!(ViewType::from_str("playlist_stats").unwrap(), ViewType::PlaylistStats);
    }

    #[test]
    fn standalone_downloads_route_is_removed() {
        assert!(ViewType::from_str("downloads").is_err());
    }

    #[test]
    fn mappings_route_round_trips() {
        assert_eq!(ViewType::Mappings.as_str(), "mappings");
        assert_eq!(ViewType::from_str("mappings").unwrap(), ViewType::Mappings);
        assert_eq!(ViewType::Templates.as_str(), "templates");
        assert_eq!(ViewType::from_str("templates").unwrap(), ViewType::Templates);
    }

    #[test]
    fn tv_channels_route_round_trips() {
        assert_eq!(ViewType::TvChannels.as_str(), "tv_channels");
        assert_eq!(ViewType::from_str("tv_channels").unwrap(), ViewType::TvChannels);
    }
}
