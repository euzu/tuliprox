use crate::{
    defaults::{
        default_as_true, default_probe_delay_secs, default_probe_live_interval, default_resolve_background,
        default_resolve_delay_secs, default_xtream_live_stream_use_prefix, is_default_probe_delay_secs,
        is_default_probe_live_interval, is_default_resolve_delay_secs, is_false, is_true,
    },
    error::TuliproxError,
    foundation::{get_filter, Filter},
    model::{ConfigInputUpdateQualityDto, PatternTemplate, Prepare},
    utils::{is_blank_optional_string, normalize_container_extension},
};

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    serde::Serialize,
    serde::Deserialize,
    PartialEq,
    Eq,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum FlussonicHlsCatchup {
    #[default]
    Native,
    BoundedArchive,
}

impl FlussonicHlsCatchup {
    pub fn is_native(value: &Self) -> bool { matches!(value, Self::Native) }
}

pub const fn default_flussonic_hls_catchup_max_duration_secs() -> u32 { 4 * 60 * 60 }

fn is_default_flussonic_hls_catchup_max_duration_secs(value: &u32) -> bool {
    *value == default_flussonic_hls_catchup_max_duration_secs()
}

pub const DEFAULT_CONTAINER_EXTENSION_SAMPLING_MAX_CALLS: u16 = 20;
pub const MAX_CONTAINER_EXTENSION_SAMPLING_CALLS: u16 = 200;
pub const DEFAULT_CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL_SECS: u16 = 3;
pub const DEFAULT_CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS: u8 = 2;

const fn default_container_extension_sampling_max_calls() -> u16 { DEFAULT_CONTAINER_EXTENSION_SAMPLING_MAX_CALLS }

fn is_default_container_extension_sampling_max_calls(value: &u16) -> bool {
    *value == DEFAULT_CONTAINER_EXTENSION_SAMPLING_MAX_CALLS
}

const fn default_container_extension_sampling_min_interval_secs() -> u16 {
    DEFAULT_CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL_SECS
}

fn is_default_container_extension_sampling_min_interval_secs(value: &u16) -> bool {
    *value == DEFAULT_CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL_SECS
}

const fn default_container_extension_sampling_stop_after_refusals() -> u8 {
    DEFAULT_CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS
}

fn is_default_container_extension_sampling_stop_after_refusals(value: &u8) -> bool {
    *value == DEFAULT_CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS
}

/// Opt-in, budgeted sampling of the provider's `create_link` answer for Stalker VOD items.
///
/// A Stalker portal states a movie's container only in the playback answer, so learning it costs a
/// portal request. The limits keep that cost bounded: every playlist update samples at most
/// `max_calls_per_update` items, waits `min_interval_secs` between calls, and stops the run after
/// `stop_after_refusals` consecutive auth or rate refusals (401/403/429).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContainerExtensionSamplingDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(
        default = "default_container_extension_sampling_max_calls",
        skip_serializing_if = "is_default_container_extension_sampling_max_calls"
    )]
    pub max_calls_per_update: u16,
    #[serde(
        default = "default_container_extension_sampling_min_interval_secs",
        skip_serializing_if = "is_default_container_extension_sampling_min_interval_secs"
    )]
    pub min_interval_secs: u16,
    #[serde(
        default = "default_container_extension_sampling_stop_after_refusals",
        skip_serializing_if = "is_default_container_extension_sampling_stop_after_refusals"
    )]
    pub stop_after_refusals: u8,
}

impl Default for ContainerExtensionSamplingDto {
    fn default() -> Self {
        Self {
            enabled: false,
            max_calls_per_update: DEFAULT_CONTAINER_EXTENSION_SAMPLING_MAX_CALLS,
            min_interval_secs: DEFAULT_CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL_SECS,
            stop_after_refusals: DEFAULT_CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS,
        }
    }
}

impl ContainerExtensionSamplingDto {
    /// `true` when the block holds nothing but defaults, so it is omitted from the document.
    pub fn is_disabled(&self) -> bool { *self == Self::default() }

    pub fn clean(&mut self) { *self = Self::default(); }

    fn validate(&self) -> Result<(), TuliproxError> {
        if !(1..=MAX_CONTAINER_EXTENSION_SAMPLING_CALLS).contains(&self.max_calls_per_update) {
            return Err(TuliproxError::ConfigInput(format!(
                "options.container_extension_sampling.max_calls_per_update must be between 1 and \
                 {MAX_CONTAINER_EXTENSION_SAMPLING_CALLS}"
            )));
        }
        if self.min_interval_secs == 0 {
            return Err(TuliproxError::ConfigInput(
                "options.container_extension_sampling.min_interval_secs must be at least 1".to_string(),
            ));
        }
        if self.stop_after_refusals == 0 {
            return Err(TuliproxError::ConfigInput(
                "options.container_extension_sampling.stop_after_refusals must be at least 1".to_string(),
            ));
        }
        Ok(())
    }
}

pub const DEFAULT_REDIRECT_SIGNING_TTL_SECS: u64 = 120;
pub const MIN_REDIRECT_SIGNING_TTL_SECS: u64 = 10;
pub const MAX_REDIRECT_SIGNING_TTL_SECS: u64 = 86_400;

const fn default_redirect_signing_ttl_secs() -> u64 { DEFAULT_REDIRECT_SIGNING_TTL_SECS }

fn is_default_redirect_signing_ttl_secs(value: &u64) -> bool { *value == DEFAULT_REDIRECT_SIGNING_TTL_SECS }

fn is_blank_string(value: &str) -> bool { value.chars().all(char::is_whitespace) }

/// Scheme of a signed redirect to an operator origin or CDN.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RedirectSigningScheme {
    /// JSON Web Token with HS256.
    #[default]
    Jwt,
    /// nginx `secure_link` compatible MD5 signature.
    SecureLink,
    /// HMAC-SHA256 over the request path and expiry.
    HmacSha256,
}

impl RedirectSigningScheme {
    pub fn is_jwt(self) -> bool { matches!(self, Self::Jwt) }

    pub fn is_default(value: &RedirectSigningScheme) -> bool { *value == Self::Jwt }
}

/// Value written into the JWT `sub` claim.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedirectSigningSubject {
    /// Stable opaque HMAC-SHA256 of the user name, hex encoded.
    #[default]
    Opaque,
    /// The plain user name.
    Username,
}

impl RedirectSigningSubject {
    pub fn is_opaque(value: &RedirectSigningSubject) -> bool { matches!(value, Self::Opaque) }
}

/// Whether the whole option equals an `${env:VAR}` reference, which holds no secret itself.
pub fn is_env_reference(value: &str) -> bool {
    let Some(inner) = value.trim().strip_prefix("${env:").and_then(|rest| rest.strip_suffix('}')) else {
        return false;
    };
    !inner.is_empty()
        && inner.bytes().next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && inner.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn valid_param_name(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'&' | b'=' | b'?' | b'#' | b'%'))
}

const REDIRECT_TEMPLATE_PLACEHOLDERS: [&str; 9] =
    ["url", "path", "stream_id", "stream", "token", "signature", "expires", "sub", "remote_addr"];

/// Signed redirect configuration of one input.
///
/// The secret is written as an `${env:VAR}` reference or as the path of a file that holds the
/// secret. A literal value loads as well, but the API masks it wherever other secrets are masked.
#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedirectSigningDto {
    #[serde(default, skip_serializing_if = "RedirectSigningScheme::is_default")]
    pub scheme: RedirectSigningScheme,
    #[serde(default, skip_serializing_if = "is_blank_string")]
    pub secret: String,
    #[serde(
        default = "default_redirect_signing_ttl_secs",
        skip_serializing_if = "is_default_redirect_signing_ttl_secs"
    )]
    pub ttl_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_param: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_param: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_param: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aud: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
    #[serde(default, skip_serializing_if = "RedirectSigningSubject::is_opaque")]
    pub subject: RedirectSigningSubject,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bind_client_ip: bool,
}

impl std::fmt::Debug for RedirectSigningDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedirectSigningDto")
            .field("scheme", &self.scheme)
            .field("secret", &if self.secret.trim().is_empty() { "" } else { "[redacted]" })
            .field("ttl_secs", &self.ttl_secs)
            .field("token_param", &self.token_param)
            .field("expires_param", &self.expires_param)
            .field("signature_param", &self.signature_param)
            .field("template", &self.template)
            .field("aud", &self.aud)
            .field("iss", &self.iss)
            .field("subject", &self.subject)
            .field("bind_client_ip", &self.bind_client_ip)
            .finish()
    }
}

impl Default for RedirectSigningDto {
    fn default() -> Self {
        Self {
            scheme: RedirectSigningScheme::Jwt,
            secret: String::new(),
            ttl_secs: DEFAULT_REDIRECT_SIGNING_TTL_SECS,
            token_param: None,
            expires_param: None,
            signature_param: None,
            template: None,
            aud: None,
            iss: None,
            subject: RedirectSigningSubject::Opaque,
            bind_client_ip: false,
        }
    }
}

impl RedirectSigningDto {
    /// `true` when the block holds nothing but defaults, so it is omitted from the document.
    pub fn is_disabled(&self) -> bool { *self == Self::default() }

    pub fn clean(&mut self) { *self = Self::default(); }

    /// Replace a literal secret with the redaction mask. An `${env:VAR}` reference stays visible.
    pub fn redact_secret(&mut self) {
        if !self.secret.trim().is_empty() && !is_env_reference(&self.secret) {
            self.secret = crate::model::REDACTED_SECRET.to_string();
        }
    }

    /// Like [`Self::redact_secret`], with a tag behind the mask that tells which secret it stands for.
    /// `tag_of` gets the secret and must return hex digits that do not reveal it.
    pub fn redact_secret_with_tag(&mut self, tag_of: impl FnOnce(&str) -> String) {
        let tag = tag_of(&self.secret);
        self.redact_secret();
        if self.secret_is_redacted() {
            self.secret = format!("{}:{tag}", crate::model::REDACTED_SECRET);
        }
    }

    /// Put back the stored secret when the client returned the mask unchanged.
    pub fn restore_secret(&mut self, stored: &str) {
        if self.secret_is_redacted() {
            self.secret = stored.to_string();
        }
    }

    pub fn secret_is_redacted(&self) -> bool {
        self.secret.trim() == crate::model::REDACTED_SECRET || self.redaction_tag().is_some()
    }

    /// The tag of a mask written by [`Self::redact_secret_with_tag`].
    pub fn redaction_tag(&self) -> Option<&str> {
        self.secret
            .trim()
            .strip_prefix(crate::model::REDACTED_SECRET)?
            .strip_prefix(':')
            .filter(|tag| !tag.is_empty() && tag.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }

    fn validate(&mut self) -> Result<(), TuliproxError> {
        if is_blank_string(&self.secret) {
            return Err(TuliproxError::ConfigInput(
                "options.redirect_signing.secret must not be empty; use an ${env:VAR} reference or a secret file path"
                    .to_string(),
            ));
        }
        self.ttl_secs = self.ttl_secs.clamp(MIN_REDIRECT_SIGNING_TTL_SECS, MAX_REDIRECT_SIGNING_TTL_SECS);
        for (field, value) in [
            ("token_param", &self.token_param),
            ("expires_param", &self.expires_param),
            ("signature_param", &self.signature_param),
        ] {
            if let Some(name) = value {
                if !valid_param_name(name.trim()) {
                    return Err(TuliproxError::ConfigInput(format!(
                        "options.redirect_signing.{field} '{name}' is not a valid query parameter name"
                    )));
                }
            }
        }
        if !self.scheme.is_jwt() && (self.aud.is_some() || self.iss.is_some()) {
            return Err(TuliproxError::ConfigInput(
                "options.redirect_signing.aud and iss only apply to the jwt scheme".to_string(),
            ));
        }
        if let Some(template) = &self.template {
            if is_blank_string(template) {
                return Err(TuliproxError::ConfigInput(
                    "options.redirect_signing.template must not be empty".to_string(),
                ));
            }
            let required = if self.scheme.is_jwt() { "{token}" } else { "{signature}" };
            if !template.contains(required) {
                return Err(TuliproxError::ConfigInput(format!(
                    "options.redirect_signing.template must contain the {required} placeholder"
                )));
            }
            let mut rest = template.as_str();
            while let Some(open) = rest.find('{') {
                let Some(close) = rest[open + 1..].find('}') else {
                    return Err(TuliproxError::ConfigInput(
                        "options.redirect_signing.template has an unclosed placeholder".to_string(),
                    ));
                };
                let name = &rest[open + 1..open + 1 + close];
                if !REDIRECT_TEMPLATE_PLACEHOLDERS.contains(&name) {
                    return Err(TuliproxError::ConfigInput(format!(
                        "options.redirect_signing.template uses unknown placeholder {{{name}}}"
                    )));
                }
                rest = &rest[open + 1 + close + 1..];
            }
        }
        Ok(())
    }
}

/// How a multi-account input picks the next account for a new stream.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderPoolStrategy {
    /// Rotate through the accounts of each priority group.
    #[default]
    RoundRobin,
    /// Prefer the account with the lowest share of its connection limit in use.
    LeastConnections,
    /// Prefer the account that expires soonest, so trial accounts drain first.
    EarliestExpiryFirst,
}

impl ProviderPoolStrategy {
    #[inline]
    pub fn is_default(value: &ProviderPoolStrategy) -> bool { *value == Self::RoundRobin }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigInputOptionsDto {
    #[serde(default, skip_serializing_if = "ProviderPoolStrategy::is_default")]
    pub pool_strategy: ProviderPoolStrategy,
    #[serde(default, alias = "xtream_skip_live", alias = "stalker_skip_live", skip_serializing_if = "is_false")]
    pub skip_live: bool,
    #[serde(default, alias = "xtream_skip_vod", alias = "stalker_skip_vod", skip_serializing_if = "is_false")]
    pub skip_vod: bool,
    #[serde(default, alias = "xtream_skip_series", alias = "stalker_skip_series", skip_serializing_if = "is_false")]
    pub skip_series: bool,
    #[serde(default, skip_serializing_if = "ConfigInputUpdateQualityDto::is_disabled")]
    pub update_quality: ConfigInputUpdateQualityDto,
    #[serde(default = "default_xtream_live_stream_use_prefix", skip_serializing_if = "is_true")]
    pub xtream_live_stream_use_prefix: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub xtream_live_stream_without_extension: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disable_hls_streaming: bool,
    #[serde(default, skip_serializing_if = "FlussonicHlsCatchup::is_native")]
    pub flussonic_hls_catchup: FlussonicHlsCatchup,
    #[serde(
        default = "default_flussonic_hls_catchup_max_duration_secs",
        skip_serializing_if = "is_default_flussonic_hls_catchup_max_duration_secs"
    )]
    pub flussonic_hls_catchup_max_duration_secs: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub user_agent_stream_index: bool,
    /// Labels fragmented-MP4 objects below Flussonic `tracks-a<N>` paths as `audio/mp4` when the
    /// provider sends no specific Content-Type.
    #[serde(default, skip_serializing_if = "is_false")]
    pub flussonic_hls_audio_tracks: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resolve_tmdb: bool,
    #[serde(default = "default_resolve_background", skip_serializing_if = "is_true")]
    pub resolve_background: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resolve_series: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resolve_vod: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub probe_series: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub probe_vod: bool,
    #[serde(default = "default_resolve_delay_secs", skip_serializing_if = "is_default_resolve_delay_secs")]
    pub resolve_delay: u16,
    #[serde(default = "default_probe_delay_secs", skip_serializing_if = "is_default_probe_delay_secs")]
    pub probe_delay: u16,
    #[serde(default, alias = "resolve_live", skip_serializing_if = "is_false")]
    pub probe_live: bool,
    #[serde(
        default = "default_probe_live_interval",
        alias = "resolve_live_interval_hours",
        skip_serializing_if = "is_default_probe_live_interval"
    )]
    pub probe_live_interval_hours: u32,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub resolve_filter: Option<String>,
    #[serde(skip)]
    pub t_resolve_filter: Option<Filter>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub probe_filter: Option<String>,
    #[serde(skip)]
    pub t_probe_filter: Option<Filter>,
    /// Bulk-fetch EPG for live channels during playlist processing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stalker_bulk_epg: bool,
    /// Container extension published for movies and series episodes when neither the provider nor the
    /// stream URL states one. Unset means the built-in default `mp4`. Applied at delivery only: it
    /// fills a blank field in the Xtream response and never overrides a provider value.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub default_container_extension: Option<String>,
    /// Opt-in sampling of the provider's playback answer for Stalker VOD container extensions.
    #[serde(default, skip_serializing_if = "ContainerExtensionSamplingDto::is_disabled")]
    pub container_extension_sampling: ContainerExtensionSamplingDto,
    /// `reverse_proxy.stream.shared_burst_secs` for shared streams of this input; unset uses the global value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_burst_secs: Option<u64>,
    /// Signed redirects to an operator origin or CDN for this input. Aliases inherit the block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_signing: Option<RedirectSigningDto>,
    /// Opt-in daily status and limit check for Xtream aliases.
    #[serde(default, skip_serializing_if = "is_false")]
    pub alias_account_check: bool,
    /// Clamp effective connection limits downward when provider reports a lower positive max.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_lower_max_connections: bool,
}

impl Default for ConfigInputOptionsDto {
    fn default() -> Self {
        ConfigInputOptionsDto {
            pool_strategy: ProviderPoolStrategy::default(),
            skip_live: false,
            skip_vod: false,
            skip_series: false,
            update_quality: ConfigInputUpdateQualityDto::default(),
            xtream_live_stream_use_prefix: default_xtream_live_stream_use_prefix(),
            xtream_live_stream_without_extension: false,
            disable_hls_streaming: false,
            flussonic_hls_catchup: FlussonicHlsCatchup::Native,
            flussonic_hls_catchup_max_duration_secs: default_flussonic_hls_catchup_max_duration_secs(),
            user_agent_stream_index: false,
            flussonic_hls_audio_tracks: false,
            resolve_tmdb: false,
            resolve_background: default_resolve_background(),
            resolve_series: false,
            resolve_vod: false,
            probe_series: false,
            probe_vod: false,
            resolve_delay: default_resolve_delay_secs(),
            probe_delay: default_probe_delay_secs(),
            probe_live: false,
            probe_live_interval_hours: default_probe_live_interval(),
            resolve_filter: None,
            t_resolve_filter: None,
            probe_filter: None,
            t_probe_filter: None,
            stalker_bulk_epg: false,
            default_container_extension: None,
            container_extension_sampling: ContainerExtensionSamplingDto::default(),
            shared_burst_secs: None,
            redirect_signing: None,
            alias_account_check: false,
            auto_lower_max_connections: false,
        }
    }
}

impl ConfigInputOptionsDto {
    pub fn is_empty(&self) -> bool {
        !self.skip_live
            && !self.skip_vod
            && !self.skip_series
            && self.update_quality.is_empty()
            && self.pool_strategy == ProviderPoolStrategy::default()
            && self.xtream_live_stream_use_prefix
            && !self.xtream_live_stream_without_extension
            && !self.disable_hls_streaming
            && FlussonicHlsCatchup::is_native(&self.flussonic_hls_catchup)
            && is_default_flussonic_hls_catchup_max_duration_secs(&self.flussonic_hls_catchup_max_duration_secs)
            && !self.user_agent_stream_index
            && !self.flussonic_hls_audio_tracks
            && !self.resolve_tmdb
            && self.resolve_background
            && !self.resolve_series
            && !self.resolve_vod
            && !self.probe_series
            && !self.probe_vod
            && is_default_resolve_delay_secs(&self.resolve_delay)
            && is_default_probe_delay_secs(&self.probe_delay)
            && !self.probe_live
            && is_default_probe_live_interval(&self.probe_live_interval_hours)
            && self.resolve_filter.as_ref().is_none_or(|s| s.trim().is_empty())
            && self.probe_filter.as_ref().is_none_or(|s| s.trim().is_empty())
            && !self.stalker_bulk_epg
            && self.default_container_extension.as_ref().is_none_or(|s| s.trim().is_empty())
            && self.container_extension_sampling.is_disabled()
            && self.shared_burst_secs.is_none()
            && self.redirect_signing.is_none()
            && !self.alias_account_check
            && !self.auto_lower_max_connections
    }

    pub fn clean(&mut self) {
        self.skip_live = false;
        self.skip_vod = false;
        self.skip_series = false;
        self.update_quality.clean();
        self.xtream_live_stream_use_prefix = default_as_true();
        self.xtream_live_stream_without_extension = false;
        self.disable_hls_streaming = false;
        self.flussonic_hls_catchup = FlussonicHlsCatchup::Native;
        self.flussonic_hls_catchup_max_duration_secs = default_flussonic_hls_catchup_max_duration_secs();
        self.user_agent_stream_index = false;
        self.flussonic_hls_audio_tracks = false;
        self.resolve_tmdb = false;
        self.resolve_background = default_as_true();
        self.resolve_series = false;
        self.resolve_vod = false;
        self.probe_series = false;
        self.probe_vod = false;
        self.resolve_delay = default_resolve_delay_secs();
        self.probe_delay = default_probe_delay_secs();
        self.probe_live = false;
        self.probe_live_interval_hours = default_probe_live_interval();
        self.resolve_filter = None;
        self.t_resolve_filter = None;
        self.probe_filter = None;
        self.t_probe_filter = None;
        self.stalker_bulk_epg = false;
        self.default_container_extension = None;
        self.container_extension_sampling.clean();
        self.shared_burst_secs = None;
        self.redirect_signing = None;
        self.alias_account_check = false;
        self.auto_lower_max_connections = false;
    }
}

impl Prepare for ConfigInputOptionsDto {
    type Ctx<'a> = Option<&'a [PatternTemplate]>;

    fn prepare(&mut self, templates: Self::Ctx<'_>) -> Result<(), TuliproxError> {
        self.update_quality.prepare(())?;
        if !(1..=7 * 24 * 60 * 60).contains(&self.flussonic_hls_catchup_max_duration_secs) {
            return Err(TuliproxError::ConfigInput(
                "flussonic_hls_catchup_max_duration_secs must be between 1 and 604800 seconds".to_string(),
            ));
        }
        if let Some(raw_filter) = &self.resolve_filter {
            self.t_resolve_filter = Some(get_filter(raw_filter, templates)?);
        }
        if let Some(raw_filter) = &self.probe_filter {
            self.t_probe_filter = Some(get_filter(raw_filter, templates)?);
        }
        self.container_extension_sampling.validate()?;
        if let Some(signing) = self.redirect_signing.as_mut() {
            signing.validate()?;
        }
        if let Some(raw_extension) = self.default_container_extension.as_deref() {
            if raw_extension.trim().is_empty() {
                self.default_container_extension = None;
            } else {
                let Some(normalized) = normalize_container_extension(raw_extension) else {
                    return Err(TuliproxError::ConfigInput(format!(
                        "options.default_container_extension '{raw_extension}' is not a container extension; use a short \
                         alphanumeric token such as mp4 or mkv"
                    )));
                };
                self.default_container_extension = Some(normalized.into_owned());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod pool_strategy_tests {
    use super::*;

    #[test]
    fn a_non_default_pool_strategy_makes_options_non_empty() {
        let mut options = ConfigInputOptionsDto::default();
        assert!(options.is_empty());
        options.pool_strategy = ProviderPoolStrategy::EarliestExpiryFirst;
        assert!(!options.is_empty());
    }

    #[test]
    fn redirect_signing_defaults_to_absent_and_serializes_without_default_fields() {
        let mut options = ConfigInputOptionsDto::default();
        assert!(options.is_empty());
        options.redirect_signing =
            Some(RedirectSigningDto { secret: "s3cr3t-value".to_string(), ..Default::default() });
        assert!(!options.is_empty());

        let serialized = serde_json::to_string(&options).expect("serializes");
        assert!(!serialized.contains("ttl_secs"), "default ttl stays out: {serialized}");
        assert!(!serialized.contains("scheme"), "default scheme stays out: {serialized}");
        assert!(serialized.contains("redirect_signing"), "{serialized}");

        let restored: ConfigInputOptionsDto = serde_json::from_str(&serialized).expect("parses");
        assert_eq!(restored, options);
    }

    #[test]
    fn redirect_signing_debug_never_shows_the_secret() {
        let dto = RedirectSigningDto { secret: "s3cr3t-value".to_string(), ..Default::default() };
        let rendered = format!("{dto:?}");
        assert!(!rendered.contains("s3cr3t-value"), "{rendered}");
        assert!(rendered.contains("[redacted]"), "{rendered}");
    }

    #[test]
    fn redirect_signing_prepare_clamps_ttl_and_rejects_missing_secret() {
        let mut dto = RedirectSigningDto { secret: "s3cr3t-value".to_string(), ttl_secs: 5, ..Default::default() };
        dto.validate().expect("valid");
        assert_eq!(dto.ttl_secs, MIN_REDIRECT_SIGNING_TTL_SECS);

        let mut dto =
            RedirectSigningDto { secret: "s3cr3t-value".to_string(), ttl_secs: 999_999, ..Default::default() };
        dto.validate().expect("valid");
        assert_eq!(dto.ttl_secs, MAX_REDIRECT_SIGNING_TTL_SECS);

        let mut dto = RedirectSigningDto::default();
        let err = dto.validate().expect_err("missing secret must fail");
        assert!(err.to_string().contains("secret"), "{err}");
    }

    #[test]
    fn redirect_signing_prepare_rejects_bad_template_and_params() {
        let mut dto = RedirectSigningDto {
            secret: "s3cr3t-value".to_string(),
            template: Some("https://cdn.example{path}".to_string()),
            ..Default::default()
        };
        assert!(dto.validate().is_err(), "jwt template without token placeholder must fail");

        let mut dto = RedirectSigningDto {
            secret: "s3cr3t-value".to_string(),
            template: Some("https://cdn.example/{token}/{bogus}".to_string()),
            ..Default::default()
        };
        assert!(dto.validate().is_err(), "unknown placeholder must fail");

        let mut dto = RedirectSigningDto {
            secret: "s3cr3t-value".to_string(),
            token_param: Some("a&b".to_string()),
            ..Default::default()
        };
        assert!(dto.validate().is_err(), "invalid parameter name must fail");

        let mut dto = RedirectSigningDto {
            scheme: RedirectSigningScheme::SecureLink,
            secret: "s3cr3t-value".to_string(),
            aud: Some("api".to_string()),
            ..Default::default()
        };
        assert!(dto.validate().is_err(), "aud outside jwt must fail");
    }

    #[test]
    fn redirect_signing_secret_redaction_keeps_env_references() {
        let mut dto = RedirectSigningDto { secret: "s3cr3t-value".to_string(), ..Default::default() };
        dto.redact_secret();
        assert!(dto.secret_is_redacted());
        dto.restore_secret("s3cr3t-value");
        assert_eq!(dto.secret, "s3cr3t-value");

        let mut dto = RedirectSigningDto { secret: "${env:TULIPROX_SIGNING_SECRET}".to_string(), ..Default::default() };
        dto.redact_secret();
        assert_eq!(dto.secret, "${env:TULIPROX_SIGNING_SECRET}");
    }

    #[test]
    fn provider_account_limit_options_default_false_and_round_trip() {
        let defaults = ConfigInputOptionsDto::default();
        assert!(!defaults.alias_account_check);
        assert!(!defaults.auto_lower_max_connections);
        assert!(defaults.is_empty());

        let serialized_default = serde_json::to_string(&defaults).expect("serializes");
        assert!(!serialized_default.contains("alias_account_check"), "{serialized_default}");
        assert!(!serialized_default.contains("auto_lower_max_connections"), "{serialized_default}");

        let from_empty: ConfigInputOptionsDto = serde_json::from_str("{}").expect("parses empty json");
        assert!(!from_empty.alias_account_check);
        assert!(!from_empty.auto_lower_max_connections);

        let mut enabled = ConfigInputOptionsDto {
            alias_account_check: true,
            auto_lower_max_connections: true,
            ..ConfigInputOptionsDto::default()
        };
        assert!(!enabled.is_empty());

        let serialized_enabled = serde_json::to_string(&enabled).expect("serializes enabled");
        assert!(serialized_enabled.contains("\"alias_account_check\":true"), "{serialized_enabled}");
        assert!(serialized_enabled.contains("\"auto_lower_max_connections\":true"), "{serialized_enabled}");

        let restored: ConfigInputOptionsDto = serde_json::from_str(&serialized_enabled).expect("round-trips");
        assert!(restored.alias_account_check);
        assert!(restored.auto_lower_max_connections);

        enabled.clean();
        assert!(!enabled.alias_account_check);
        assert!(!enabled.auto_lower_max_connections);
    }
}
