use crate::model::{
    ApiProxyConfigDto, ConfigDto, LibraryDirectoryInfoDto, MappingsDto, SourcesConfigDto, TemplateDefinitionDto,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AppConfigDto {
    pub config: ConfigDto,
    pub sources: SourcesConfigDto,
    pub mappings: Option<MappingsDto>,
    pub templates: Option<TemplateDefinitionDto>,
    pub api_proxy: Option<ApiProxyConfigDto>,
    /// Live copy of the music API switch, computed by the server from
    /// the running config. It stays visible when the config itself
    /// is masked for lack of `ConfigRead`.
    #[serde(default)]
    pub subsonic_enabled: bool,
    /// Live copy of whether music is usable at all, through the
    /// Web UI or the Subsonic REST switch. The per-user scrobbling
    /// control follows this flag, not the REST switch alone.
    #[serde(default)]
    pub music_enabled: bool,
    /// Scan directory names and content types for the source editor.
    /// Filled for `SourceRead` holders even when the config itself
    /// stays masked for lack of `ConfigRead`; paths never ride along.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub library_directories: Vec<LibraryDirectoryInfoDto>,
}

impl AppConfigDto {
    pub fn is_stream_history_enabled(&self) -> bool { self.config.is_stream_history_enabled() }

    pub fn is_qos_aggregation_enabled(&self) -> bool { self.config.is_qos_aggregation_enabled() }

    pub fn is_recording_enabled(&self) -> bool { self.config.is_recording_enabled() }

    pub fn is_subsonic_enabled(&self) -> bool { self.subsonic_enabled }

    pub fn is_music_enabled(&self) -> bool { self.music_enabled }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::config::{RecordingConfigDto, VideoConfigDto};

    #[test]
    fn app_config_delegates_flags_to_config() {
        let mut app_cfg = AppConfigDto::default();
        assert!(!app_cfg.is_recording_enabled());

        let video = VideoConfigDto {
            recording: Some(RecordingConfigDto { enabled: true, ..Default::default() }),
            ..Default::default()
        };
        app_cfg.config.video = Some(video);
        assert!(app_cfg.is_recording_enabled());
    }

    #[test]
    fn app_config_subsonic_enabled_reads_only_the_live_flag() {
        use crate::model::config::SubsonicConfigDto;

        let mut app_cfg = AppConfigDto::default();
        assert!(!app_cfg.is_subsonic_enabled());

        app_cfg.subsonic_enabled = true;
        assert!(app_cfg.is_subsonic_enabled());

        // The saved block does not decide: with hot reload off it can
        // differ from what the server runs.
        app_cfg.subsonic_enabled = false;
        app_cfg.config.subsonic = Some(SubsonicConfigDto { enabled: true, ..SubsonicConfigDto::default() });
        assert!(!app_cfg.is_subsonic_enabled());
    }
}
