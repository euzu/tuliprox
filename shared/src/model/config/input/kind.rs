use crate::{
    model::ClusterFlags,
    utils::{arc_str_option_serde, is_blank_optional_arc_str},
};
use std::sync::Arc;
use strum_macros::{AsRefStr, Display, EnumIter, EnumString};

#[derive(
    Debug,
    Copy,
    Clone,
    serde::Serialize,
    serde::Deserialize,
    PartialEq,
    Eq,
    Default,
    EnumIter,
    Display,
    EnumString,
    AsRefStr,
)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum InputType {
    #[default]
    M3u,
    Xtream,
    M3uBatch,
    XtreamBatch,
    Stalker,
    StalkerBatch,
    Library,
    MusicLibrary,
    MusicRadio,
    TvChannel,
    Emby,
    Jellyfin,
    Plex,
    Silo,
    Staged,
    /// Provided by a plugin: `type: plugin` plus `plugin: <id>` (plan §18 Q6).
    ///
    /// A unit variant on purpose: `Copy`, `Default`, `EnumIter`, `EnumString`,
    /// `AsRefStr` and `Display` all survive, and the id lives in
    /// `ConfigInputDto::plugin`. The source editor offers it with a picker over
    /// the installed plugins that export `input.fetch`.
    Plugin,
}

#[derive(Debug, Copy, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, Default, Display, EnumString)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum StagedInputType {
    #[default]
    M3u,
    Xtream,
}

impl StagedInputType {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::M3u) }

    pub const fn input_type(self) -> InputType {
        match self {
            Self::M3u => InputType::M3u,
            Self::Xtream => InputType::Xtream,
        }
    }
}

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfigInputStagedDto {
    #[serde(
        default,
        alias = "provider",
        skip_serializing_if = "is_blank_optional_arc_str",
        with = "arc_str_option_serde"
    )]
    pub for_input: Option<Arc<str>>,
    #[serde(default)]
    pub clusters: ClusterFlags,
}

impl InputType {
    pub fn is_xtream(&self) -> bool { matches!(self, Self::Xtream | Self::XtreamBatch) }
    pub fn is_m3u(&self) -> bool { matches!(self, Self::M3u | Self::M3uBatch) }
    pub fn is_stalker(&self) -> bool { matches!(self, Self::Stalker | Self::StalkerBatch) }
    pub fn uses_standard_input_url(&self) -> bool {
        matches!(
            self,
            Self::M3u | Self::Xtream | Self::M3uBatch | Self::XtreamBatch | Self::Stalker | Self::StalkerBatch
        )
    }
    /// True for the local catalog inputs (`library` and `music_library`).
    pub fn is_library(&self) -> bool { matches!(self, Self::Library | Self::MusicLibrary) }
    pub fn is_music_library(&self) -> bool { matches!(self, Self::MusicLibrary) }
    pub fn is_music_radio(&self) -> bool { matches!(self, Self::MusicRadio) }
    /// True for the music inputs (`music_library` and `music_radio`).
    pub fn is_music(&self) -> bool { matches!(self, Self::MusicLibrary | Self::MusicRadio) }
    /// True when this input feeds a `subsonic` output: `music_library`
    /// and `music_radio` do, every other input does not.
    pub const fn feeds_subsonic(self) -> bool { matches!(self, Self::MusicLibrary | Self::MusicRadio) }
    /// True when this input feeds an IPTV output (`xtream`, `m3u`, `strm`,
    /// `hdhomerun`): `music_radio` stations are live channels there, and
    /// every input except `music_library` feeds IPTV outputs.
    pub const fn feeds_iptv(self) -> bool { !matches!(self, Self::MusicLibrary) }
    pub fn is_tv_channel(&self) -> bool { matches!(self, Self::TvChannel) }
    pub fn is_media_server(&self) -> bool { matches!(self, Self::Emby | Self::Jellyfin | Self::Plex | Self::Silo) }
    pub fn is_batch(&self) -> bool { matches!(self, Self::M3uBatch | Self::XtreamBatch | Self::StalkerBatch) }
    pub fn is_staged(&self) -> bool { matches!(self, Self::Staged) }
    pub fn is_plugin(&self) -> bool { matches!(self, Self::Plugin) }

    /// Single source of truth for the categorical behavior of an input type.
    ///
    /// Adding a new [`InputType`] variant forces an arm here (the match is
    /// exhaustive), and every site that consumes [`InputCapabilities`] —
    /// persistence/load routing, probe requirements, the custom-provider
    /// endpoint gate — stays in sync automatically instead of relying on a
    /// parallel `match` somewhere else that is easy to forget.
    #[must_use]
    pub const fn capabilities(self) -> InputCapabilities {
        match self {
            Self::M3u | Self::M3uBatch => InputCapabilities {
                persistence: InputPersistence::M3u,
                requires_provider_connection_for_probe: true,
                served_on_custom_provider_endpoint: true,
            },
            Self::Xtream | Self::XtreamBatch => InputCapabilities {
                persistence: InputPersistence::Xtream,
                requires_provider_connection_for_probe: true,
                served_on_custom_provider_endpoint: true,
            },
            Self::Stalker | Self::StalkerBatch => InputCapabilities {
                persistence: InputPersistence::Stalker,
                requires_provider_connection_for_probe: true,
                served_on_custom_provider_endpoint: true,
            },
            Self::Library | Self::MusicLibrary | Self::MusicRadio | Self::TvChannel => InputCapabilities {
                persistence: InputPersistence::Library,
                requires_provider_connection_for_probe: false,
                served_on_custom_provider_endpoint: false,
            },
            Self::Emby | Self::Jellyfin | Self::Plex | Self::Silo => InputCapabilities {
                persistence: InputPersistence::MediaServer,
                requires_provider_connection_for_probe: false,
                served_on_custom_provider_endpoint: false,
            },
            Self::Staged => InputCapabilities {
                persistence: InputPersistence::M3u,
                requires_provider_connection_for_probe: false,
                served_on_custom_provider_endpoint: false,
            },
            // Plugin items enter the M3U path (grouping, caching, `on-playlist-loaded`). The plugin, not
            // a provider account, supplies the playlist and the stream URLs, so the host holds no
            // provider connection for probing and the custom-provider endpoint has nothing to serve.
            Self::Plugin => InputCapabilities {
                persistence: InputPersistence::M3u,
                requires_provider_connection_for_probe: false,
                served_on_custom_provider_endpoint: false,
            },
        }
    }

    /// Persistence/load backend family for this input type.
    #[must_use]
    pub const fn persistence(self) -> InputPersistence { self.capabilities().persistence }
}

/// Storage/loading backend family an [`InputType`] maps onto.
///
/// Multiple input variants collapse onto the same persistence family (for
/// example every media-server variant shares the same on-disk format), so
/// persist/load routing can match on this instead of re-listing variants.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum InputPersistence {
    M3u,
    Xtream,
    Library,
    MediaServer,
    Stalker,
}

/// Categorical capabilities of an [`InputType`], declared once in
/// [`InputType::capabilities`].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct InputCapabilities {
    /// Storage/loading backend family.
    pub persistence: InputPersistence,
    /// Whether generic stream probing must open a provider connection.
    pub requires_provider_connection_for_probe: bool,
    /// Whether the custom-provider HTTP endpoint can serve this input.
    pub served_on_custom_provider_endpoint: bool,
}

#[derive(
    Debug,
    Copy,
    Clone,
    serde::Serialize,
    serde::Deserialize,
    EnumIter,
    PartialEq,
    Eq,
    Default,
    Display,
    EnumString,
    AsRefStr,
)]
#[strum(serialize_all = "UPPERCASE")]
#[serde(rename_all = "UPPERCASE")]
pub enum InputFetchMethod {
    #[default]
    GET,
    POST,
}

impl InputFetchMethod {
    pub fn is_default(value: &InputFetchMethod) -> bool { matches!(value, Self::GET) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_type_music_library_roundtrips_and_shares_library_capabilities() {
        assert_eq!(serde_json::to_string(&InputType::MusicLibrary).unwrap(), "\"music_library\"");
        assert_eq!(serde_json::from_str::<InputType>("\"music_library\"").unwrap(), InputType::MusicLibrary);
        assert_eq!(serde_saphyr::to_string(&InputType::MusicLibrary).unwrap().trim(), "music_library");
        assert_eq!(serde_saphyr::from_str::<InputType>("music_library").unwrap(), InputType::MusicLibrary);
        assert_eq!(InputType::MusicLibrary.to_string(), "music_library");
        assert_eq!(InputType::MusicLibrary.as_ref(), "music_library");
        assert_eq!("music_library".parse::<InputType>().unwrap(), InputType::MusicLibrary);
        assert!(InputType::MusicLibrary.is_library());
        assert!(InputType::MusicLibrary.is_music_library());
        assert!(!InputType::Library.is_music_library());
        assert_eq!(InputType::MusicLibrary.capabilities(), InputType::Library.capabilities());
        assert_eq!(InputType::MusicLibrary.persistence(), InputPersistence::Library);
        assert!(!InputType::MusicLibrary.uses_standard_input_url());
    }

    #[test]
    fn input_feeding_follows_the_media_of_each_type() {
        use strum::IntoEnumIterator;
        for input_type in InputType::iter() {
            let expected_subsonic = matches!(input_type, InputType::MusicLibrary | InputType::MusicRadio);
            let expected_iptv = !matches!(input_type, InputType::MusicLibrary);
            assert_eq!(input_type.feeds_subsonic(), expected_subsonic, "{input_type}");
            assert_eq!(input_type.feeds_iptv(), expected_iptv, "{input_type}");
        }
        assert!(InputType::MusicRadio.feeds_subsonic() && InputType::MusicRadio.feeds_iptv(), "radio feeds both");
        assert!(InputType::MusicLibrary.feeds_subsonic() && !InputType::MusicLibrary.feeds_iptv());
    }

    #[test]
    fn input_type_silo_roundtrips_json_and_yaml() {
        assert_eq!(serde_json::to_string(&InputType::Silo).unwrap(), "\"silo\"");
        assert_eq!(serde_json::from_str::<InputType>("\"silo\"").unwrap(), InputType::Silo);

        assert_eq!(serde_saphyr::to_string(&InputType::Silo).unwrap().trim(), "silo");
        assert_eq!(serde_saphyr::from_str::<InputType>("silo").unwrap(), InputType::Silo);

        assert!(InputType::Silo.is_media_server());
        assert_eq!(InputType::Silo.persistence(), InputPersistence::MediaServer);
        let caps = InputType::Silo.capabilities();
        assert!(!caps.requires_provider_connection_for_probe);
        assert!(!caps.served_on_custom_provider_endpoint);
    }
}
