use crate::model::{ApiProxyConfigDto, ConfigDto, MappingsDto, SourcesConfigDto, TemplateDefinitionDto};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AppConfigDto {
    pub config: ConfigDto,
    pub sources: SourcesConfigDto,
    pub mappings: Option<MappingsDto>,
    pub templates: Option<TemplateDefinitionDto>,
    pub api_proxy: Option<ApiProxyConfigDto>,
    /// Server-computed copy of the music API switch. It stays visible
    /// when the config itself is masked for lack of `ConfigRead`.
    #[serde(default)]
    pub subsonic_enabled: bool,
}

impl AppConfigDto {
    pub fn is_stream_history_enabled(&self) -> bool { self.config.is_stream_history_enabled() }

    pub fn is_qos_aggregation_enabled(&self) -> bool { self.config.is_qos_aggregation_enabled() }

    pub fn is_recording_enabled(&self) -> bool { self.config.is_recording_enabled() }

    pub fn is_subsonic_enabled(&self) -> bool {
        self.subsonic_enabled || self.config.subsonic.as_ref().is_some_and(|subsonic| subsonic.enabled)
    }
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
    fn app_config_subsonic_enabled_reads_flag_or_block() {
        use crate::model::config::SubsonicConfigDto;

        let mut app_cfg = AppConfigDto::default();
        assert!(!app_cfg.is_subsonic_enabled());

        app_cfg.subsonic_enabled = true;
        assert!(app_cfg.is_subsonic_enabled());

        app_cfg.subsonic_enabled = false;
        app_cfg.config.subsonic = Some(SubsonicConfigDto { enabled: true, ..SubsonicConfigDto::default() });
        assert!(app_cfg.is_subsonic_enabled());

        app_cfg.config.subsonic = Some(SubsonicConfigDto { enabled: false, ..SubsonicConfigDto::default() });
        assert!(!app_cfg.is_subsonic_enabled());
    }
}
