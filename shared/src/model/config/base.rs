use crate::{
    defaults::{
        default_as_true, default_connect_timeout_secs, default_custom_stream_response_error_status,
        default_custom_stream_response_path, default_default_user_agent, default_event_channel_capacity,
        default_interner_gc_interval_secs, default_interner_gc_min_pool_size, is_blank_or_default_backup_dir,
        is_blank_or_default_mapping_path, is_blank_or_default_storage_dir, is_blank_or_default_template_path,
        is_blank_or_default_user_config_dir, is_default_connect_timeout_secs, is_default_event_channel_capacity,
        is_false, is_none_or_empty_metadata_update, is_true,
    },
    model::{
        is_default_custom_stream_response_config, is_default_interner_gc_config, ConfigApiDto,
        CustomStreamResponseConfigDto, FailoverGroupsConfig, HdHomeRunConfigDto, InternerGcConfigDto, IpCheckConfigDto,
        LibraryConfigDto, LogConfigDto, McpConfigDto, MessagingConfigDto, MetadataUpdateConfigDto, NamedProxyConfigDto,
        PluginsConfigDto, ProxyConfigDto, ReverseProxyConfigDto, ScheduleConfigDto, SubsonicConfigDto, VideoConfigDto,
        WebPlayerConfigDto, WebUiConfigDto,
    },
    utils::is_blank_optional_string,
};

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ConfigDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub process_parallel: bool,
    pub api: ConfigApiDto,
    #[serde(default, alias = "working_dir", skip_serializing_if = "is_blank_or_default_storage_dir")]
    pub storage_dir: Option<String>,
    #[serde(default = "default_default_user_agent", skip_serializing_if = "is_blank_optional_string")]
    pub default_user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_or_default_backup_dir")]
    pub backup_dir: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_or_default_user_config_dir")]
    pub user_config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_or_default_mapping_path")]
    pub mapping_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_or_default_template_path")]
    pub template_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub failover_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_default_custom_stream_response_config")]
    pub custom_stream_response: CustomStreamResponseConfigDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoConfigDto>,
    #[serde(default, skip_serializing_if = "is_none_or_empty_metadata_update")]
    pub metadata_update: Option<MetadataUpdateConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedules: Option<Vec<ScheduleConfigDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogConfigDto>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub user_access_control: bool,
    #[serde(default = "default_connect_timeout_secs", skip_serializing_if = "is_default_connect_timeout_secs")]
    pub connect_timeout_secs: u32,
    #[serde(default, skip_serializing_if = "is_default_interner_gc_config")]
    pub interner_gc: InternerGcConfigDto,
    #[serde(default = "default_event_channel_capacity", skip_serializing_if = "is_default_event_channel_capacity")]
    pub event_channel_capacity: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_timer_mins: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub update_on_boot: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub config_hot_reload: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disk_based_processing: bool,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub auto_write_config_files: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub accept_insecure_ssl_certificates: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_ui: Option<WebUiConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messaging: Option<MessagingConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverse_proxy: Option<ReverseProxyConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdhomerun: Option<HdHomeRunConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxies: Option<Vec<NamedProxyConfigDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipcheck: Option<IpCheckConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<LibraryConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_groups: Option<FailoverGroupsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<PluginsConfigDto>,
    /// Background job queues; absent means every lane takes its defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<crate::model::JobsConfigDto>,
    /// Subsonic-compatible music API; absent means disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsonic: Option<SubsonicConfigDto>,
    /// Web player stream and conversion limits; absent means defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_player: Option<WebPlayerConfigDto>,
}

impl Default for ConfigDto {
    fn default() -> Self {
        Self {
            process_parallel: false,
            api: ConfigApiDto::default(),
            storage_dir: None,
            default_user_agent: default_default_user_agent(),
            backup_dir: None,
            user_config_dir: None,
            mapping_path: None,
            template_path: None,
            failover_path: None,
            custom_stream_response: CustomStreamResponseConfigDto::default(),
            video: None,
            metadata_update: None,
            schedules: None,
            log: None,
            user_access_control: false,
            connect_timeout_secs: default_connect_timeout_secs(),
            interner_gc: InternerGcConfigDto::default(),
            event_channel_capacity: default_event_channel_capacity(),
            sleep_timer_mins: None,
            update_on_boot: false,
            config_hot_reload: false,
            disk_based_processing: false,
            auto_write_config_files: true,
            accept_insecure_ssl_certificates: false,
            web_ui: None,
            messaging: None,
            reverse_proxy: None,
            hdhomerun: None,
            proxy: None,
            proxies: None,
            ipcheck: None,
            library: None,
            failover_groups: None,
            mcp: None,
            plugins: None,
            jobs: None,
            subsonic: None,
            web_player: None,
        }
    }
}

// Raw block form: every field is optional so an absent field can be told
// from a field that holds the default value. `path` uses `RawPathValue` so
// an explicit `null` can be told from an absent field; a double option
// does not keep that split with every deserializer.
#[derive(Debug, Default, Clone, PartialEq)]
enum RawPathValue {
    #[default]
    Absent,
    Null,
    Text(String),
}

impl<'de> serde::Deserialize<'de> for RawPathValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PathVisitor;
        impl<'de> serde::de::Visitor<'de> for PathVisitor {
            type Value = RawPathValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or null")
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(RawPathValue::Null) }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(RawPathValue::Null) }

            fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
                <String as serde::Deserialize<'de>>::deserialize(deserializer).map(RawPathValue::Text)
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(RawPathValue::Text(value.to_string()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(RawPathValue::Text(value))
            }
        }
        deserializer.deserialize_option(PathVisitor)
    }
}

impl RawPathValue {
    fn resolve(self, fallback: RawPathValue) -> Option<String> {
        match self {
            Self::Text(value) => Some(value),
            Self::Null => None,
            Self::Absent => match fallback {
                Self::Text(value) => Some(value),
                Self::Null => None,
                Self::Absent => default_custom_stream_response_path(),
            },
        }
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCustomStreamResponseConfig {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    path: RawPathValue,
    #[serde(default)]
    timeout_secs: Option<u32>,
    #[serde(default)]
    error_status: Option<u16>,
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInternerGcConfig {
    #[serde(default)]
    interval_secs: Option<u32>,
    #[serde(default)]
    min_pool_size: Option<u32>,
}

/// The flat keys that the blocks replaced. They are read only here, never
/// stored on `ConfigDto` and never serialized.
struct DeprecatedConfigKeys {
    custom_stream_response_path: RawPathValue,
    custom_stream_response_timeout_secs: Option<u32>,
    custom_stream_response_enabled: Option<bool>,
    custom_stream_response_error_status: Option<u16>,
    interner_gc_interval_secs: Option<u32>,
    interner_gc_min_pool_size: Option<u32>,
}

impl DeprecatedConfigKeys {
    fn custom_stream_response(&self, raw: Option<RawCustomStreamResponseConfig>) -> CustomStreamResponseConfigDto {
        let raw = raw.unwrap_or_default();
        CustomStreamResponseConfigDto {
            enabled: raw.enabled.or(self.custom_stream_response_enabled).unwrap_or(true),
            path: raw.path.resolve(self.custom_stream_response_path.clone()),
            timeout_secs: raw.timeout_secs.or(self.custom_stream_response_timeout_secs).unwrap_or(0),
            error_status: raw
                .error_status
                .or(self.custom_stream_response_error_status)
                .unwrap_or_else(default_custom_stream_response_error_status),
        }
    }

    fn interner_gc(&self, raw: Option<RawInternerGcConfig>) -> InternerGcConfigDto {
        let raw = raw.unwrap_or_default();
        InternerGcConfigDto {
            interval_secs: raw
                .interval_secs
                .or(self.interner_gc_interval_secs)
                .unwrap_or_else(default_interner_gc_interval_secs),
            min_pool_size: raw
                .min_pool_size
                .or(self.interner_gc_min_pool_size)
                .unwrap_or_else(default_interner_gc_min_pool_size),
        }
    }
}

// Hand-written deserialization keeps the top-level schema strict while
// preserving the project-specific defaults used by the configuration form.
// The old flat keys are listed in `Raw` and gathered into
// `DeprecatedConfigKeys`: `deny_unknown_fields` does not work together with
// `serde(flatten)`, so a flattened struct would let unknown keys through.
impl<'de> serde::Deserialize<'de> for ConfigDto {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(default, skip_serializing_if = "is_false")]
            process_parallel: bool,
            api: ConfigApiDto,
            #[serde(default, alias = "working_dir")]
            storage_dir: Option<String>,
            #[serde(default = "default_default_user_agent")]
            default_user_agent: Option<String>,
            #[serde(default)]
            backup_dir: Option<String>,
            #[serde(default)]
            user_config_dir: Option<String>,
            #[serde(default)]
            mapping_path: Option<String>,
            #[serde(default)]
            template_path: Option<String>,
            #[serde(default)]
            failover_path: Option<String>,
            #[serde(default)]
            custom_stream_response: Option<RawCustomStreamResponseConfig>,
            #[serde(default)]
            custom_stream_response_path: RawPathValue,
            #[serde(default)]
            custom_stream_response_timeout_secs: Option<u32>,
            #[serde(default)]
            custom_stream_response_enabled: Option<bool>,
            #[serde(default)]
            custom_stream_response_error_status: Option<u16>,
            #[serde(default = "default_event_channel_capacity")]
            event_channel_capacity: u32,
            #[serde(default)]
            video: Option<VideoConfigDto>,
            #[serde(default)]
            metadata_update: Option<MetadataUpdateConfigDto>,
            #[serde(default)]
            schedules: Option<Vec<ScheduleConfigDto>>,
            #[serde(default)]
            log: Option<LogConfigDto>,
            #[serde(default)]
            user_access_control: bool,
            #[serde(default = "default_connect_timeout_secs")]
            connect_timeout_secs: u32,
            #[serde(default)]
            interner_gc: Option<RawInternerGcConfig>,
            #[serde(default)]
            interner_gc_interval_secs: Option<u32>,
            #[serde(default)]
            interner_gc_min_pool_size: Option<u32>,
            #[serde(default)]
            sleep_timer_mins: Option<u32>,
            #[serde(default)]
            update_on_boot: bool,
            #[serde(default)]
            config_hot_reload: bool,
            #[serde(default)]
            disk_based_processing: bool,
            #[serde(default = "default_as_true")]
            auto_write_config_files: bool,
            #[serde(default)]
            accept_insecure_ssl_certificates: bool,
            #[serde(default)]
            web_ui: Option<WebUiConfigDto>,
            #[serde(default)]
            messaging: Option<MessagingConfigDto>,
            #[serde(default)]
            reverse_proxy: Option<ReverseProxyConfigDto>,
            #[serde(default)]
            hdhomerun: Option<HdHomeRunConfigDto>,
            #[serde(default)]
            proxy: Option<ProxyConfigDto>,
            #[serde(default)]
            proxies: Option<Vec<NamedProxyConfigDto>>,
            #[serde(default)]
            ipcheck: Option<IpCheckConfigDto>,
            #[serde(default)]
            library: Option<LibraryConfigDto>,
            #[serde(default)]
            failover_groups: Option<FailoverGroupsConfig>,
            #[serde(default)]
            mcp: Option<McpConfigDto>,
            #[serde(default)]
            plugins: Option<PluginsConfigDto>,
            #[serde(default)]
            jobs: Option<crate::model::JobsConfigDto>,
            #[serde(default)]
            subsonic: Option<SubsonicConfigDto>,
            #[serde(default)]
            web_player: Option<WebPlayerConfigDto>,
        }

        let raw = Raw::deserialize(deserializer)?;
        let deprecated = DeprecatedConfigKeys {
            custom_stream_response_path: raw.custom_stream_response_path,
            custom_stream_response_timeout_secs: raw.custom_stream_response_timeout_secs,
            custom_stream_response_enabled: raw.custom_stream_response_enabled,
            custom_stream_response_error_status: raw.custom_stream_response_error_status,
            interner_gc_interval_secs: raw.interner_gc_interval_secs,
            interner_gc_min_pool_size: raw.interner_gc_min_pool_size,
        };
        let custom_stream_response = deprecated.custom_stream_response(raw.custom_stream_response);
        let interner_gc = deprecated.interner_gc(raw.interner_gc);

        Ok(Self {
            process_parallel: raw.process_parallel,
            api: raw.api,
            storage_dir: raw.storage_dir,
            default_user_agent: raw.default_user_agent,
            backup_dir: raw.backup_dir,
            user_config_dir: raw.user_config_dir,
            mapping_path: raw.mapping_path,
            template_path: raw.template_path,
            failover_path: raw.failover_path,
            custom_stream_response,
            video: raw.video,
            metadata_update: raw.metadata_update,
            schedules: raw.schedules,
            log: raw.log,
            user_access_control: raw.user_access_control,
            connect_timeout_secs: raw.connect_timeout_secs,
            interner_gc,
            event_channel_capacity: raw.event_channel_capacity,
            sleep_timer_mins: raw.sleep_timer_mins,
            update_on_boot: raw.update_on_boot,
            config_hot_reload: raw.config_hot_reload,
            disk_based_processing: raw.disk_based_processing,
            auto_write_config_files: raw.auto_write_config_files,
            accept_insecure_ssl_certificates: raw.accept_insecure_ssl_certificates,
            web_ui: raw.web_ui,
            messaging: raw.messaging,
            reverse_proxy: raw.reverse_proxy,
            hdhomerun: raw.hdhomerun,
            proxy: raw.proxy,
            proxies: raw.proxies,
            ipcheck: raw.ipcheck,
            library: raw.library,
            failover_groups: raw.failover_groups,
            mcp: raw.mcp,
            plugins: raw.plugins,
            jobs: raw.jobs,
            subsonic: raw.subsonic,
            web_player: raw.web_player,
        })
    }
}

#[cfg(test)]
mod tests;

mod prepare;
mod views;
pub use views::{HdHomeRunDeviceOverview, MainConfigDto, SchedulesConfigDto};
