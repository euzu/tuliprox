use crate::{defaults::is_false, model::EpgSmartMatchConfigDto, utils::is_blank_optional_string};

const AUTO_URL: &str = "auto";

#[derive(Debug, Copy, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum EpgSourceTypeDto {
    #[default]
    Xmltv,
    Ics,
    /// Built from the channel names, there is nothing to download.
    Generated,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EpgSourceDto {
    #[serde(default, rename = "type")]
    pub source_type: EpgSourceTypeDto,
    /// Name of an entry in `epg_sources`. Such a link has no settings of its own except `priority` and
    /// `logo_override`.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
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
    /// How long a downloaded guide is reused. Without a value the `cache_duration` of the input applies.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub cache_duration: Option<String>,
    #[serde(skip)]
    pub cache_duration_seconds: Option<u64>,
    /// The name of the `epg_sources` entry these settings come from.
    #[serde(skip)]
    pub t_name: Option<String>,
    /// The input whose account builds the address of a linked `auto` source.
    #[serde(skip)]
    pub t_input: Option<String>,
    /// The settings of a linked generated source.
    #[serde(skip)]
    pub t_generated: Option<GeneratedEpgSourceDto>,
}

/// An EPG source that several inputs can link by name.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct NamedEpgSourceDto {
    pub name: String,
    #[serde(default, rename = "type")]
    pub source_type: EpgSourceTypeDto,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// The input whose account builds the address. Set exactly when `url` is `auto`.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub channel_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ics: Option<IcsEpgSourceConfigDto>,
    /// How long a downloaded guide is reused. Without a value the `cache_duration` of the linking input applies.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub cache_duration: Option<String>,
    /// Only for `type: generated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<GeneratedEpgSourceDto>,
    /// The address of an `auto` source, built from the account of `input`.
    #[serde(skip)]
    pub t_url: Option<String>,
}

impl Default for EpgSourceDto {
    fn default() -> Self {
        Self {
            source_type: EpgSourceTypeDto::Xmltv,
            source: None,
            url: String::new(),
            priority: 0,
            logo_override: false,
            channel_id: None,
            channel_title: None,
            match_names: Vec::new(),
            ics: None,
            cache_duration: None,
            cache_duration_seconds: None,
            t_name: None,
            t_input: None,
            t_generated: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct EpgConfigDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<EpgSourceDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_match: Option<EpgSmartMatchConfigDto>,
    /// `sources` with every link replaced by the settings of the named source. `auto` stays unresolved.
    #[serde(skip)]
    pub t_declared: Vec<EpgSourceDto>,
    #[serde(skip)]
    pub t_sources: Vec<EpgSourceDto>,
}

#[cfg(test)]
mod tests;

mod generated;
mod ics;
mod move_sources;
mod prepare;
pub use generated::{
    guide_template_parts, ChannelNameStrategyDto, Compiled, EpgNameFieldDto, EpgStrategyDto, GapFillStrategyDto,
    GeneratedEpgSourceDto, GuideTemplatePart, NamePatternStrategyDto,
};
pub use ics::{IcsDummyConfigDto, IcsEpgSourceConfigDto, IcsEventMappingDto};
