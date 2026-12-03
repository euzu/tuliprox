use crate::{
    defaults::{default_as_true, is_false, is_true, is_zero_i16},
    model::{EpgSmartMatchConfigDto, InputFetchMethod},
    utils::{arc_str_serde, is_blank_optional_string},
};
use std::{collections::HashMap, sync::Arc};

const AUTO_URL: &str = "auto";

/// How long programmes before `now` stay in a parsed EPG store when a source sets no `past_retention`.
///
/// Seven days, so catchup archives (commonly up to a week) still find their guide entries.
pub const DEFAULT_EPG_PAST_RETENTION_SECS: u64 = 7 * 86_400;
/// How far ahead of `now` programmes stay in a parsed EPG store when a source sets no `future_retention`.
pub const DEFAULT_EPG_FUTURE_RETENTION_SECS: u64 = 14 * 86_400;

#[derive(Debug, Copy, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum EpgSourceTypeDto {
    #[default]
    Xmltv,
    Ics,
}

impl EpgSourceTypeDto {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::Xmltv) }
}

/// An EPG source declared inline under `inputs[].epg.sources` (the original form).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EpgSourceDto {
    #[serde(default, rename = "type")]
    pub source_type: EpgSourceTypeDto,
    pub url: String,
    #[serde(default)]
    pub priority: i16,
    #[serde(default, skip_serializing_if = "is_false")]
    pub logo_override: bool,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub channel_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ics: Option<IcsEpgSourceConfigDto>,
}

impl Default for EpgSourceDto {
    fn default() -> Self {
        Self {
            source_type: EpgSourceTypeDto::Xmltv,
            url: String::new(),
            priority: 0,
            logo_override: false,
            channel_id: None,
            channel_title: None,
            match_names: Vec::new(),
            ics: None,
        }
    }
}

/// Thresholds a freshly parsed EPG must meet before it replaces the last known good store.
///
/// The percentage checks compare against the previous good ingest and are skipped on the first one.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfigEpgQualityDto {
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default = "default_epg_quality_min_channels")]
    pub min_channels: u32,
    #[serde(default = "default_epg_quality_percent")]
    pub min_channels_percent: u8,
    #[serde(default = "default_epg_quality_percent")]
    pub min_programmes_percent: u8,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub require_future_programmes: bool,
}

const fn default_epg_quality_min_channels() -> u32 { 1 }
const fn default_epg_quality_percent() -> u8 { 50 }

impl Default for ConfigEpgQualityDto {
    fn default() -> Self {
        Self {
            enabled: true,
            min_channels: default_epg_quality_min_channels(),
            min_channels_percent: default_epg_quality_percent(),
            min_programmes_percent: default_epg_quality_percent(),
            require_future_programmes: true,
        }
    }
}

/// A reusable EPG source declared once under the top-level `epg_sources` of `source.yml`.
///
/// Inputs reference it by `name` from `inputs[].epg.sources`. It owns its HTTP headers, cache TTL,
/// retention window and quality gate, so a source shared by several inputs is fetched and parsed once.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigEpgSourceDto {
    #[serde(with = "arc_str_serde")]
    pub name: Arc<str>,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default, rename = "type", skip_serializing_if = "EpgSourceTypeDto::is_default")]
    pub source_type: EpgSourceTypeDto,
    pub url: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub cache_duration: Option<String>,
    #[serde(skip)]
    pub cache_duration_seconds: u64,
    /// A fixed correction applied when reading the store, e.g. `+1` or `-2:30`.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub time_shift: Option<String>,
    #[serde(skip)]
    pub time_shift_minutes: i32,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub past_retention: Option<String>,
    #[serde(skip)]
    pub past_retention_seconds: u64,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub future_retention: Option<String>,
    #[serde(skip)]
    pub future_retention_seconds: u64,
    #[serde(default, skip_serializing_if = "is_zero_i16")]
    pub priority: i16,
    #[serde(default, skip_serializing_if = "is_false")]
    pub logo_override: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<InputFetchMethod>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<ConfigEpgQualityDto>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub channel_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ics: Option<IcsEpgSourceConfigDto>,
}

impl Default for ConfigEpgSourceDto {
    fn default() -> Self {
        Self {
            name: Arc::from(""),
            enabled: true,
            source_type: EpgSourceTypeDto::Xmltv,
            url: String::new(),
            cache_duration: None,
            cache_duration_seconds: 0,
            time_shift: None,
            time_shift_minutes: 0,
            past_retention: None,
            past_retention_seconds: DEFAULT_EPG_PAST_RETENTION_SECS,
            future_retention: None,
            future_retention_seconds: DEFAULT_EPG_FUTURE_RETENTION_SECS,
            priority: 0,
            logo_override: false,
            headers: HashMap::new(),
            method: None,
            quality: None,
            channel_id: None,
            channel_title: None,
            match_names: Vec::new(),
            ics: None,
        }
    }
}

/// Provider-derived (`xmltv.php`) EPG for one Xtream input, configured under `inputs[].epg.auto`.
///
/// It stays input-scoped because the URL embeds that input's credentials.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InputAutoEpgDto {
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub cache_duration: Option<String>,
    #[serde(skip)]
    pub cache_duration_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub time_shift: Option<String>,
    #[serde(skip)]
    pub time_shift_minutes: i32,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub past_retention: Option<String>,
    #[serde(skip)]
    pub past_retention_seconds: u64,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub future_retention: Option<String>,
    #[serde(skip)]
    pub future_retention_seconds: u64,
    #[serde(default, skip_serializing_if = "is_zero_i16")]
    pub priority: i16,
    #[serde(default, skip_serializing_if = "is_false")]
    pub logo_override: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<ConfigEpgQualityDto>,
}

impl Default for InputAutoEpgDto {
    fn default() -> Self {
        Self {
            enabled: true,
            cache_duration: None,
            cache_duration_seconds: None,
            time_shift: None,
            time_shift_minutes: 0,
            past_retention: None,
            past_retention_seconds: DEFAULT_EPG_PAST_RETENTION_SECS,
            future_retention: None,
            future_retention_seconds: DEFAULT_EPG_FUTURE_RETENTION_SECS,
            priority: 0,
            logo_override: false,
            quality: None,
        }
    }
}

/// A reference from an input to a named top-level `epg_sources` entry, with optional per-input overrides.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EpgSourceLinkDto {
    #[serde(with = "arc_str_serde")]
    pub source: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo_override: Option<bool>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub time_shift: Option<String>,
}

impl EpgSourceLinkDto {
    pub fn new(source: impl Into<Arc<str>>) -> Self {
        Self { source: source.into(), priority: None, logo_override: None, time_shift: None }
    }

    pub fn has_overrides(&self) -> bool {
        self.priority.is_some() || self.logo_override.is_some() || self.time_shift.is_some()
    }
}

/// One entry of `inputs[].epg.sources`.
///
/// - a bare string names a top-level `epg_sources` entry,
/// - a map with `source` links one with per-input overrides,
/// - a map with `url` is a legacy inline source.
///
/// Legacy entries are read as they are and written back unchanged; nothing rewrites them silently.
#[derive(Debug, Clone, PartialEq)]
pub enum EpgSourceEntryDto {
    Link(EpgSourceLinkDto),
    Shorthand(Arc<str>),
    LegacyInline(Box<EpgSourceDto>),
}

impl EpgSourceEntryDto {
    /// The referenced `epg_sources` name, for links and shorthands.
    pub fn link_name(&self) -> Option<&str> {
        match self {
            Self::Link(link) => Some(link.source.as_ref()),
            Self::Shorthand(name) => Some(name.as_ref()),
            Self::LegacyInline(_) => None,
        }
    }

    pub fn as_inline(&self) -> Option<&EpgSourceDto> {
        match self {
            Self::LegacyInline(source) => Some(source),
            Self::Link(_) | Self::Shorthand(_) => None,
        }
    }

    /// The link form of a reference entry, expanding a shorthand.
    pub fn as_link(&self) -> Option<EpgSourceLinkDto> {
        match self {
            Self::Link(link) => Some(link.clone()),
            Self::Shorthand(name) => Some(EpgSourceLinkDto::new(Arc::clone(name))),
            Self::LegacyInline(_) => None,
        }
    }
}

impl From<EpgSourceDto> for EpgSourceEntryDto {
    fn from(value: EpgSourceDto) -> Self { Self::LegacyInline(Box::new(value)) }
}

impl From<EpgSourceLinkDto> for EpgSourceEntryDto {
    fn from(value: EpgSourceLinkDto) -> Self { Self::Link(value) }
}

/// Where a resolved runtime EPG source came from; decides its store location and status owner.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EpgSourceOriginDto {
    /// A legacy inline `inputs[].epg.sources` entry, stored under the input.
    #[default]
    Inline,
    /// The provider `xmltv.php` of the input (`epg.auto` or legacy `url: auto`), stored under the input.
    Auto,
    /// A top-level `epg_sources` entry, stored once under `{storage_dir}/epg_sources/{store_dir_name}`.
    Shared { name: Arc<str>, store_dir_name: String },
}

impl EpgSourceOriginDto {
    pub fn shared_name(&self) -> Option<&str> {
        match self {
            Self::Shared { name, .. } => Some(name.as_ref()),
            Self::Inline | Self::Auto => None,
        }
    }
}

/// A runtime EPG source after links, shorthands, `auto` and legacy entries are resolved.
///
/// Dereferences to the effective [`EpgSourceDto`] (URL, type, effective priority/logo override, ICS fields).
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedEpgSourceDto {
    pub source: EpgSourceDto,
    pub origin: EpgSourceOriginDto,
    /// `None` falls back to the input's `cache_duration` (legacy behaviour for inline and `auto` sources).
    pub cache_duration_seconds: Option<u64>,
    pub time_shift_minutes: i32,
    pub past_retention_seconds: u64,
    pub future_retention_seconds: u64,
    pub quality: Option<ConfigEpgQualityDto>,
    /// Request headers owned by a shared source; empty for input-scoped sources (they use the input's).
    pub headers: HashMap<String, String>,
    pub method: Option<InputFetchMethod>,
}

impl From<EpgSourceDto> for ResolvedEpgSourceDto {
    fn from(source: EpgSourceDto) -> Self {
        Self {
            source,
            origin: EpgSourceOriginDto::Inline,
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

impl std::ops::Deref for ResolvedEpgSourceDto {
    type Target = EpgSourceDto;

    fn deref(&self) -> &Self::Target { &self.source }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct EpgConfigDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<EpgSourceEntryDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<InputAutoEpgDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_match: Option<EpgSmartMatchConfigDto>,
    #[serde(skip)]
    pub t_sources: Vec<ResolvedEpgSourceDto>,
    /// The `epg_sources` entries this input links, as they were when resolved. Lets the runtime re-resolve
    /// `auto` after a credential change without the whole `source.yml`.
    #[serde(skip)]
    pub t_linked_shared: Vec<ConfigEpgSourceDto>,
}

impl EpgConfigDto {
    /// The legacy inline entries of `sources`.
    pub fn inline_sources(&self) -> impl Iterator<Item = &EpgSourceDto> {
        self.sources.iter().flatten().filter_map(EpgSourceEntryDto::as_inline)
    }

    /// The `epg_sources` names this input links to.
    pub fn linked_source_names(&self) -> impl Iterator<Item = &str> {
        self.sources.iter().flatten().filter_map(EpgSourceEntryDto::link_name)
    }
}

#[cfg(test)]
mod tests;

mod entry_serde;
mod ics;
mod prepare;
mod shared_source;
pub use ics::{IcsDummyConfigDto, IcsEpgSourceConfigDto, IcsEventMappingDto};
pub use prepare::parse_epg_time_shift_minutes;
