use crate::model::{macros, EpgSmartMatchConfig};
use shared::{
    model::{
        ConfigEpgQualityDto, ConfigEpgSourceDto, EpgConfigDto, EpgSourceDto, EpgSourceEntryDto, EpgSourceOriginDto,
        EpgSourceTypeDto, IcsDummyConfigDto, IcsEpgSourceConfigDto, IcsEventMappingDto, InputAutoEpgDto,
        InputFetchMethod, ResolvedEpgSourceDto, DEFAULT_EPG_FUTURE_RETENTION_SECS, DEFAULT_EPG_PAST_RETENTION_SECS,
    },
    utils::Internable,
};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum EpgSourceType {
    Xmltv,
    Ics,
}

impl From<EpgSourceTypeDto> for EpgSourceType {
    fn from(value: EpgSourceTypeDto) -> Self {
        match value {
            EpgSourceTypeDto::Xmltv => Self::Xmltv,
            EpgSourceTypeDto::Ics => Self::Ics,
        }
    }
}

impl From<EpgSourceType> for EpgSourceTypeDto {
    fn from(value: EpgSourceType) -> Self {
        match value {
            EpgSourceType::Xmltv => Self::Xmltv,
            EpgSourceType::Ics => Self::Ics,
        }
    }
}

/// Where a runtime EPG source came from; decides where its parsed store lives and who owns its status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EpgSourceOrigin {
    /// Legacy inline `inputs[].epg.sources` entry, stored under the input.
    #[default]
    Inline,
    /// The provider `xmltv.php` of the input, stored under the input.
    Auto,
    /// A top-level `epg_sources` entry, stored once under `{storage_dir}/epg_sources/{store_dir_name}`.
    Shared { name: Arc<str>, store_dir_name: Arc<str> },
}

impl EpgSourceOrigin {
    pub fn shared_name(&self) -> Option<&Arc<str>> {
        match self {
            Self::Shared { name, .. } => Some(name),
            Self::Inline | Self::Auto => None,
        }
    }

    pub const fn is_shared(&self) -> bool { matches!(self, Self::Shared { .. }) }
    pub const fn is_auto(&self) -> bool { matches!(self, Self::Auto) }
}

impl From<&EpgSourceOriginDto> for EpgSourceOrigin {
    fn from(value: &EpgSourceOriginDto) -> Self {
        match value {
            EpgSourceOriginDto::Inline => Self::Inline,
            EpgSourceOriginDto::Auto => Self::Auto,
            EpgSourceOriginDto::Shared { name, store_dir_name } => {
                Self::Shared { name: Arc::clone(name), store_dir_name: store_dir_name.as_str().intern() }
            }
        }
    }
}

/// Thresholds a fresh ingest must meet before replacing the last known good store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigEpgQuality {
    pub enabled: bool,
    pub min_channels: u32,
    pub min_channels_percent: u8,
    pub min_programmes_percent: u8,
    pub require_future_programmes: bool,
}

impl From<&ConfigEpgQualityDto> for ConfigEpgQuality {
    fn from(dto: &ConfigEpgQualityDto) -> Self {
        Self {
            enabled: dto.enabled,
            min_channels: dto.min_channels,
            min_channels_percent: dto.min_channels_percent,
            min_programmes_percent: dto.min_programmes_percent,
            require_future_programmes: dto.require_future_programmes,
        }
    }
}

impl From<&ConfigEpgQuality> for ConfigEpgQualityDto {
    fn from(value: &ConfigEpgQuality) -> Self {
        Self {
            enabled: value.enabled,
            min_channels: value.min_channels,
            min_channels_percent: value.min_channels_percent,
            min_programmes_percent: value.min_programmes_percent,
            require_future_programmes: value.require_future_programmes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EpgSource {
    pub source_type: EpgSourceType,
    pub url: String,
    pub priority: i16,
    pub logo_override: bool,
    pub channel_id: Option<Arc<str>>,
    pub channel_title: Option<Arc<str>>,
    pub match_names: Vec<Arc<str>>,
    pub ics: Option<IcsEpgSourceConfig>,
    pub origin: EpgSourceOrigin,
    /// `None` uses the owning input's `cache_duration` (legacy inline and `auto` behaviour).
    pub cache_duration_seconds: Option<u64>,
    /// Added to programme start/stop when the parsed store is read.
    pub time_shift_minutes: i32,
    pub past_retention_seconds: u64,
    pub future_retention_seconds: u64,
    pub quality: Option<ConfigEpgQuality>,
    /// Headers owned by a shared source; input-scoped sources send the input's headers.
    pub headers: HashMap<String, String>,
    pub method: Option<InputFetchMethod>,
}

impl Default for EpgSource {
    fn default() -> Self {
        Self {
            source_type: EpgSourceType::Xmltv,
            url: String::new(),
            priority: 0,
            logo_override: false,
            channel_id: None,
            channel_title: None,
            match_names: Vec::new(),
            ics: None,
            origin: EpgSourceOrigin::Inline,
            cache_duration_seconds: None,
            time_shift_minutes: 0,
            past_retention_seconds: DEFAULT_EPG_PAST_RETENTION_SECS,
            future_retention_seconds: DEFAULT_EPG_FUTURE_RETENTION_SECS,
            quality: None,
            headers: HashMap::new(),
            method: None,
        }
    }
}

impl EpgSource {
    /// The cache TTL for this source given its owning input's TTL.
    pub fn effective_cache_duration_seconds(&self, input_cache_duration_seconds: u64) -> u64 {
        self.cache_duration_seconds.unwrap_or(input_cache_duration_seconds)
    }
}

macros::from_impl!(EpgSource);
impl From<&EpgSourceDto> for EpgSource {
    fn from(dto: &EpgSourceDto) -> Self {
        Self {
            source_type: EpgSourceType::from(dto.source_type),
            url: dto.url.clone(),
            priority: dto.priority,
            logo_override: dto.logo_override,
            channel_id: dto.channel_id.as_deref().map(Internable::intern),
            channel_title: dto.channel_title.as_deref().map(Internable::intern),
            match_names: dto.match_names.iter().map(|name| name.as_str().intern()).collect(),
            ics: dto.ics.as_ref().map(IcsEpgSourceConfig::from),
            ..Self::default()
        }
    }
}

impl From<&ResolvedEpgSourceDto> for EpgSource {
    fn from(dto: &ResolvedEpgSourceDto) -> Self {
        Self {
            origin: EpgSourceOrigin::from(&dto.origin),
            cache_duration_seconds: dto.cache_duration_seconds,
            time_shift_minutes: dto.time_shift_minutes,
            past_retention_seconds: dto.past_retention_seconds,
            future_retention_seconds: dto.future_retention_seconds,
            quality: dto.quality.as_ref().map(ConfigEpgQuality::from),
            headers: dto.headers.clone(),
            method: dto.method,
            ..Self::from(&dto.source)
        }
    }
}

/// A top-level `epg_sources` entry at runtime.
#[derive(Debug, Clone)]
pub struct ConfigEpgSource {
    pub name: Arc<str>,
    pub enabled: bool,
    pub store_dir_name: Arc<str>,
    /// The source as an input would resolve it through an override-free link.
    pub source: EpgSource,
}

impl From<&ConfigEpgSourceDto> for ConfigEpgSource {
    fn from(dto: &ConfigEpgSourceDto) -> Self {
        let store_dir_name = dto.store_dir_name().intern();
        let source = EpgSource {
            origin: EpgSourceOrigin::Shared {
                name: Arc::clone(&dto.name),
                store_dir_name: Arc::clone(&store_dir_name),
            },
            cache_duration_seconds: Some(dto.cache_duration_seconds),
            time_shift_minutes: dto.time_shift_minutes,
            past_retention_seconds: dto.past_retention_seconds,
            future_retention_seconds: dto.future_retention_seconds,
            quality: dto.quality.as_ref().map(ConfigEpgQuality::from),
            headers: dto.headers.clone(),
            method: dto.method,
            ..EpgSource::from(&dto.to_epg_source_dto())
        };
        Self { name: Arc::clone(&dto.name), enabled: dto.enabled, store_dir_name, source }
    }
}

#[derive(Debug, Clone)]
pub struct IcsEpgSourceConfig {
    pub timezone: String,
    pub event: IcsEventMapping,
    pub dummy: IcsDummyConfig,
    pub include_cancelled: bool,
    pub max_events: usize,
    pub max_download_bytes: u64,
    pub max_decompressed_bytes: usize,
}

impl Default for IcsEpgSourceConfig {
    fn default() -> Self { Self::from(&IcsEpgSourceConfigDto::default()) }
}

impl From<&IcsEpgSourceConfigDto> for IcsEpgSourceConfig {
    fn from(dto: &IcsEpgSourceConfigDto) -> Self {
        Self {
            timezone: dto.timezone.clone(),
            event: IcsEventMapping::from(&dto.event),
            dummy: IcsDummyConfig::from(&dto.dummy),
            include_cancelled: dto.include_cancelled,
            max_events: dto.max_events,
            max_download_bytes: dto.max_download_bytes,
            max_decompressed_bytes: dto.max_decompressed_bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IcsEventMapping {
    pub title: String,
    pub description: String,
    pub include_location: bool,
    pub include_categories: bool,
}

impl From<&IcsEventMappingDto> for IcsEventMapping {
    fn from(dto: &IcsEventMappingDto) -> Self {
        Self {
            title: dto.title.clone(),
            description: dto.description.clone(),
            include_location: dto.include_location,
            include_categories: dto.include_categories,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IcsDummyConfig {
    pub enabled: bool,
    pub title: String,
    pub description: String,
    pub days_past: u16,
    pub days_future: u16,
    pub block_hours: u8,
    pub min_gap_minutes: u16,
}

impl From<&IcsDummyConfigDto> for IcsDummyConfig {
    fn from(dto: &IcsDummyConfigDto) -> Self {
        Self {
            enabled: dto.enabled,
            title: dto.title.clone(),
            description: dto.description.clone(),
            days_past: dto.days_past,
            days_future: dto.days_future,
            block_hours: dto.block_hours,
            min_gap_minutes: dto.min_gap_minutes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IcsDummyPolicy {
    pub timezone: String,
    pub config: IcsDummyConfig,
}

#[derive(Debug, Clone)]
pub struct EpgConfig {
    pub sources: Vec<EpgSource>,
    /// Original declarations, retained separately from resolved and deduplicated runtime sources.
    pub configured_sources: Option<Vec<EpgSourceEntryDto>>,
    /// Original `epg.auto` declaration, re-resolved when the input's credentials change.
    pub configured_auto: Option<InputAutoEpgDto>,
    /// The `epg_sources` entries the configured links pointed at when the config was loaded.
    pub linked_shared_sources: Vec<ConfigEpgSourceDto>,
    pub smart_match: Option<EpgSmartMatchConfig>,
}

macros::from_impl!(EpgConfig);
impl EpgConfig {
    /// Whether any configured source is provider-derived and so depends on the input's credentials.
    pub fn has_auto_source(&self) -> bool {
        self.configured_auto.as_ref().is_some_and(|auto| auto.enabled)
            || self
                .configured_sources
                .iter()
                .flatten()
                .filter_map(EpgSourceEntryDto::as_inline)
                .any(|source| source.source_type == EpgSourceTypeDto::Xmltv && source.url.eq_ignore_ascii_case("auto"))
    }
}

impl From<&EpgConfigDto> for EpgConfig {
    fn from(dto: &EpgConfigDto) -> Self {
        Self {
            sources: dto.t_sources.iter().map(EpgSource::from).collect(),
            configured_sources: dto.sources.clone(),
            configured_auto: dto.auto.clone(),
            linked_shared_sources: dto.t_linked_shared.clone(),
            smart_match: dto.smart_match.as_ref().map(EpgSmartMatchConfig::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{EpgSourceTypeDto, IcsEpgSourceConfigDto};

    #[test]
    fn runtime_epg_conversion_preserves_configured_source_origin() {
        let mut input = shared::model::ConfigInputDto {
            url: "http://provider.example".into(),
            username: Some("old-user".into()),
            password: Some("old-pass".into()),
            epg: Some(EpgConfigDto {
                sources: Some(vec![
                    EpgSourceDto { url: "AuTo".into(), priority: -2, logo_override: true, ..Default::default() }.into(),
                    EpgSourceDto {
                        url: "http://provider.example/xmltv.php?username=old-user&password=old-pass".into(),
                        priority: 4,
                        ..Default::default()
                    }
                    .into(),
                    EpgSourceDto {
                        source_type: EpgSourceTypeDto::Ics,
                        url: "https://calendar.example/events.ics".into(),
                        channel_id: Some("calendar".into()),
                        channel_title: Some("Events".into()),
                        match_names: vec!["Calendar".into()],
                        ics: Some(IcsEpgSourceConfigDto::default()),
                        ..Default::default()
                    }
                    .into(),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };
        input.prepare_epg(true).unwrap();
        let dto = input.epg.as_ref().unwrap();
        assert_eq!(dto.t_sources.len(), 2);
        let runtime = EpgConfig::from(dto);
        assert_eq!(runtime.configured_sources, dto.sources);
        assert_eq!(runtime.clone().configured_sources, dto.sources);
        assert_eq!(runtime.configured_sources.as_ref().unwrap().len(), 3);
        let mut runtime = crate::model::ConfigInput::from(&input);
        runtime.username = Some("new-user".into());
        runtime.refresh_auto_epg_sources().unwrap();
        let refreshed = runtime.epg.as_ref().unwrap();
        assert_eq!(refreshed.configured_sources, dto.sources);
        assert_eq!(refreshed.sources.len(), 3);
        assert!(refreshed.sources[0].url.contains("username=new-user"));
        assert_eq!(refreshed.sources[1].priority, 4);
        assert_eq!(refreshed.sources[2].channel_id.as_deref(), Some("calendar"));
    }

    #[test]
    fn auto_refresh_leaves_runtime_sources_without_origin_unchanged() {
        let source = EpgSource::from(&EpgSourceDto {
            url: "http://provider.example/xmltv.php?username=old-user&password=old-pass".into(),
            ..Default::default()
        });
        let mut input = crate::model::ConfigInput {
            username: Some("new-user".into()),
            epg: Some(EpgConfig {
                sources: vec![source.clone()],
                configured_sources: None,
                configured_auto: None,
                linked_shared_sources: Vec::new(),
                smart_match: None,
            }),
            ..Default::default()
        };
        input.refresh_auto_epg_sources().unwrap();
        assert_eq!(input.epg.as_ref().unwrap().sources[0].url, source.url);
    }

    #[test]
    fn epg_source_dto_type_xmltv_maps_to_runtime_xmltv() {
        let dto = EpgSourceDto {
            source_type: EpgSourceTypeDto::Xmltv,
            url: "https://example.com/xmltv.xml".to_string(),
            ..EpgSourceDto::default()
        };

        let source = EpgSource::from(&dto);

        assert_eq!(source.source_type, EpgSourceType::Xmltv);
        assert_eq!(source.url, "https://example.com/xmltv.xml");
    }

    #[test]
    fn epg_source_dto_type_ics_maps_channel_metadata() {
        let dto = EpgSourceDto {
            source_type: EpgSourceTypeDto::Ics,
            url: "https://example.com/f1.ics".to_string(),
            channel_id: Some("f1.calendar".to_string()),
            channel_title: Some("Formula 1".to_string()),
            match_names: vec!["F1".to_string(), "Formel 1".to_string()],
            ics: Some(IcsEpgSourceConfigDto::default()),
            ..EpgSourceDto::default()
        };

        let source = EpgSource::from(&dto);

        assert_eq!(source.source_type, EpgSourceType::Ics);
        assert_eq!(source.channel_id.as_deref(), Some("f1.calendar"));
        assert_eq!(source.channel_title.as_deref(), Some("Formula 1"));
        assert_eq!(source.match_names.iter().map(AsRef::as_ref).collect::<Vec<&str>>(), vec!["F1", "Formel 1"]);
        assert_eq!(source.ics.as_ref().map(|config| config.max_events), Some(50_000));
    }
}
