use super::PanelApiConfigDto;
use crate::{
    defaults::{default_as_true, is_true, is_zero_i16, is_zero_u16},
    error::TuliproxError,
    model::{config::media_server_catalog::MediaServerInputConfigDto, EpgConfigDto, StalkerInputConfigDto},
    utils::{
        arc_str_option_serde, arc_str_serde, deserialize_timestamp, is_blank_optional_arc_str,
        is_blank_optional_string, Internable,
    },
};
use serde_json::{Map, Value};
use std::{collections::HashMap, sync::Arc};

#[macro_export]
macro_rules! apply_batch_aliases {
    ($source:expr, $batch_aliases:expr, $index:expr) => {{
        if $batch_aliases.is_empty() {
            $source.aliases = None;
            None
        } else {
            if let Some(aliases) = $source.aliases.as_mut() {
                let mut names = aliases.iter().map(|a| a.name.clone()).collect::<std::collections::HashSet<Arc<str>>>();
                names.insert($source.name.clone());

                for alias in $batch_aliases.into_iter() {
                    if !names.contains(&alias.name) {
                        aliases.push(alias)
                    }
                }
            } else {
                $source.aliases = Some($batch_aliases);
            }
            if let Some(index) = $index {
                let mut idx = index + 1;
                // set to the same id as the first alias, because the first alias is copied into this input
                $source.id = idx;
                if let Some(aliases) = $source.aliases.as_mut() {
                    for alias in aliases {
                        idx += 1;
                        alias.id = idx;
                    }
                }
                Some(idx)
            } else {
                None
            }
        }
    }};
}

#[macro_export]
macro_rules! check_provider_scheme_url {
    ($url:expr, $provider_names:expr) => {
        if $url.starts_with(PROVIDER_SCHEME_PREFIX) {
            let (host, _path) = match parse_provider_scheme_url_parts(&$url) {
                Ok(parts) => parts,
                Err(err) => {
                    return Err(TuliproxError::ConfigInput(format!(
                        "Malformed provider URL {}: {}",
                        sanitize_sensitive_info(&$url),
                        sanitize_sensitive_info(&err.to_string())
                    )));
                }
            };
            if !$provider_names.contains(host) {
                return Err(TuliproxError::ConfigInput(format!("Provider name {host} is not defined")));
            }
        }
    };
}

/// Why an account is excluded: set by Tuliprox itself (`Auto`) or kept out of the pool by the operator (`Manual`).
/// A missing reason on an excluded account means `Auto`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountDisableReason {
    #[default]
    Auto,
    Manual,
}

impl AccountDisableReason {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }

    /// Reason after an operator edit: a newly excluded account is manual, an enabled
    /// account has none, and an untouched exclusion keeps its loaded reason.
    #[must_use]
    pub const fn after_operator_edit(was_disabled: bool, is_disabled: bool, current: Option<Self>) -> Option<Self> {
        match (was_disabled, is_disabled) {
            (_, false) => None,
            (true, true) => current,
            (false, true) => Some(Self::Manual),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigInputDto {
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub id: u16,
    #[serde(with = "arc_str_serde")]
    pub name: Arc<str>,
    #[serde(default, rename = "type")]
    pub input_type: InputType,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg: Option<EpgConfigDto>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub persist: Option<String>,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Excludes the root account while keeping enabled aliases available.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub account_disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_disabled_reason: Option<AccountDisableReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequential_group: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<ConfigInputOptionsDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_server: Option<MediaServerInputConfigDto>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub cache_duration: Option<String>,
    #[serde(skip)]
    pub cache_duration_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<ConfigInputAliasDto>>,
    #[serde(default, skip_serializing_if = "is_zero_i16")]
    pub priority: i16,
    #[serde(default)]
    pub max_connections: u16,
    #[serde(default, skip_serializing_if = "InputFetchMethod::is_default")]
    pub method: InputFetchMethod,
    #[serde(default, skip_serializing_if = "StagedInputType::is_default")]
    pub staged_type: StagedInputType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<ConfigInputStagedDto>,
    #[serde(default, deserialize_with = "deserialize_timestamp", skip_serializing_if = "Option::is_none")]
    pub exp_date: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_api: Option<PanelApiConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Vec<ConfigProviderDto>>,
    /// Name of a global `provider` profile bound to this input for `provider://` playback URLs
    /// produced by mappings, when neither the input nor an alias URL uses `provider://`.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub playback_provider: Option<String>,
    /// Stalker/Ministra portal configuration. Required when `input_type`
    /// is `Stalker` or `StalkerBatch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalker: Option<StalkerInputConfigDto>,
    /// Id of the plugin that provides this input. Set if and only if
    /// `input_type` is `Plugin` (checked in `prepare`). For a plugin input
    /// `url`, `username` and `password` are optional and are handed to the
    /// plugin as they are.
    #[serde(default, skip_serializing_if = "is_blank_optional_arc_str", with = "arc_str_option_serde")]
    pub plugin: Option<Arc<str>>,
    /// The plugin's settings for this input only, as the plugin's
    /// `ui.input_form` schemas describe them. Handed to the plugin as
    /// `input-request.options` (see [`plugin_options`](crate::model::plugin_options)).
    /// Set if and only if `input_type` is `Plugin`.
    #[serde(default, skip_serializing_if = "is_empty_map")]
    pub plugin_config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed_channels: Vec<crate::model::PluginRef>,
    /// Scan directory names this input reads. Only valid for `library`
    /// and `music_library` inputs; empty means every scan directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directories: Vec<String>,
    /// Radio stations of a `music_radio` input. Set if and only if
    /// `input_type` is `MusicRadio` (checked in `prepare`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radio: Option<RadioInputConfigDto>,
    /// TV channels of a `tv_channel` input. Set if and only if
    /// `input_type` is `TvChannel` (checked in `prepare`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<Vec<TvChannelDto>>,
    /// Opt-in clip detection rules evaluated when opening Live failover group members.
    #[serde(default, skip_serializing_if = "ClipDetectionDto::is_none_or_empty")]
    pub clip_detection: Option<ClipDetectionDto>,
}

/// `true` when `map` has no entries; a `skip_serializing_if` helper.
fn is_empty_map(map: &Map<String, Value>) -> bool { map.is_empty() }

impl Default for ConfigInputDto {
    fn default() -> Self {
        ConfigInputDto {
            id: 0,
            name: "".intern(),
            input_type: InputType::default(),
            headers: HashMap::new(),
            url: String::new(),
            epg: None,
            username: None,
            password: None,
            persist: None,
            enabled: default_as_true(),
            account_disabled: false,
            account_disabled_reason: None,
            sequential_group: None,
            options: None,
            media_server: None,
            cache_duration: None,
            cache_duration_seconds: 0,
            aliases: None,
            priority: 0,
            max_connections: 0,
            method: InputFetchMethod::default(),
            staged_type: StagedInputType::default(),
            staged: None,
            exp_date: None,
            panel_api: None,
            provider: None,
            playback_provider: None,
            stalker: None,
            plugin: None,
            plugin_config: Map::new(),
            managed_channels: Vec::new(),
            directories: Vec::new(),
            radio: None,
            channels: None,
            clip_detection: None,
        }
    }
}

impl ConfigInputDto {
    /// Whether the operator excluded the root account, as opposed to an automatic exclusion.
    #[must_use]
    pub const fn is_manually_disabled(&self) -> bool {
        self.account_disabled && matches!(self.account_disabled_reason, Some(AccountDisableReason::Manual))
    }

    pub fn new_with_type(input_type: InputType) -> Self {
        let stalker = input_type.is_stalker().then(StalkerInputConfigDto::default);
        Self {
            input_type,
            media_server: input_type.is_media_server().then(MediaServerInputConfigDto::default),
            stalker,
            ..Self::default()
        }
    }

    /// Validate and normalize the `stalker` sub-struct.
    ///
    /// Stalker/Ministra portals require *some* identity anchor — a MAC address
    /// or account credentials. The derived fields (`device_id`, `signature`,
    /// `device_id2`) are filled by the network layer at runtime; we only
    /// verify the user-supplied inputs here.
    pub fn prepare_stalker_input(&mut self) -> Result<(), TuliproxError> {
        prepare_stalker_config(
            &self.name,
            &self.input_type,
            &mut self.stalker,
            false,
            self.username.as_deref(),
            self.password.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests;

mod account_slot;
mod aliases;
mod clip_detection;
mod kind;
mod options;
mod prepare;
mod provider;
pub use self::prepare::{MediaServerCommonsValidation, MediaServerSpecificValidation};
pub mod radio;
mod stalker;
pub mod tv;

/// Percent-encodes every byte outside the unreserved set, so the
/// result never holds a colon, a slash or a space.
pub(super) fn encode_id_part(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            out.push('%');
            let _ = write!(out, "{byte:02X}");
        }
    }
    out
}

/// Decodes one encoded id part. An escape needs two ASCII hex
/// digits; `u8::from_str_radix` alone would accept a leading `+`.
pub(super) fn decode_id_part(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}
pub use account_slot::InputAccountSlotDto;
pub use aliases::ConfigInputAliasDto;
pub use clip_detection::{
    ClipConditionDto, ClipContentLengthDto, ClipDetectionDto, ClipDetectionRuleDto, ClipHeaderConditionDto, ClipPayload,
};
pub use kind::{
    ConfigInputStagedDto, InputCapabilities, InputFetchMethod, InputPersistence, InputType, StagedInputType,
};
pub use options::{
    default_flussonic_hls_catchup_max_duration_secs, is_env_reference, ConfigInputOptionsDto,
    ContainerExtensionSamplingDto, FlussonicHlsCatchup, ProviderPoolStrategy, RedirectSigningDto,
    RedirectSigningScheme, RedirectSigningSubject, DEFAULT_CONTAINER_EXTENSION_SAMPLING_MAX_CALLS,
    DEFAULT_CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL_SECS, DEFAULT_CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS,
    DEFAULT_REDIRECT_SIGNING_TTL_SECS, MAX_CONTAINER_EXTENSION_SAMPLING_CALLS, MAX_REDIRECT_SIGNING_TTL_SECS,
    MIN_REDIRECT_SIGNING_TTL_SECS,
};
pub use provider::{
    default_provider_dns_refresh_secs, is_default_dns_prefer, is_default_on_connect_error, is_default_on_resolve_error,
    is_default_provider_dns_refresh_secs, is_default_provider_url_selection_policy, ConfigProviderDto, DnsPrefer,
    DnsScheme, OnConnectErrorPolicy, OnResolveErrorPolicy, ProviderDnsDto, ProviderUrlSelectionPolicy,
};
pub use radio::{
    default_radio_bitrate_kbps, parse_radio_station_id, radio_station_id, radio_station_id_from_url, radio_station_url,
    RadioFormat, RadioIdle, RadioInputConfigDto, RadioOrder, RadioStationDto, RADIO_BITRATE_MAX_KBPS,
    RADIO_BITRATE_MIN_KBPS, RADIO_MP3_BITRATES_KBPS,
};
use stalker::prepare_stalker_config;
pub use tv::{
    default_tv_audio_bitrate_kbps, default_tv_video_bitrate_kbps, is_valid_tv_time_zone, parse_tv_channel_id,
    parse_tv_fixed_start, tv_channel_id, tv_channel_id_from_url, tv_channel_url, tv_epg_channel_id, TvChannelDto,
    TvCollectionDto, TvFillerDto, TvHwaccel, TvIdle, TvOrder, TvProfileDto, TvResolution, TvScheduleItemDto,
    TvScheduleModeDto, TvScheduleModeSimple, TvScheduleStartDto, TvScheduleStartSimple, TvSlate, TV_CHANNEL_NUMBER_MAX,
};
