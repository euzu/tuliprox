use crate::{
    model::{macros, ConfigInputUpdateQuality, ConfigProvider, EpgConfig, PanelApiConfig},
    utils::get_csv_file_path,
};
use chrono::Utc;
use log::warn;
use shared::{
    apply_flags, check_input_connections, check_input_credentials, concat_string, create_bitset,
    error::TuliproxError,
    foundation::Filter,
    model::{
        AccountDisableReason, ClipConditionDto, ClipDetectionDto, ClipDetectionRuleDto, ClipPayload, ClusterFlags,
        ConfigInputAliasDto, ConfigInputDto, ConfigInputOptionsDto, ConfigInputStagedDto,
        ContainerExtensionSamplingDto, EpgConfigDto, FlussonicHlsCatchup, InputFetchMethod, InputPersistence,
        InputType, MediaServerCatalogConfigDto, MediaServerCollectionGroupDto, MediaServerCommonsValidation,
        MediaServerInputConfigDto, MediaServerLibrarySelector, MediaServerSpecificValidation, NamedEpgSourceDto,
        PluginHook, PluginHost, ProviderAccountIdentity, ProviderPoolStrategy, RadioFormat, RadioIdle,
        RadioInputConfigDto, RadioOrder, RadioStationDto, RedirectSigningDto, RedirectSigningScheme,
        RedirectSigningSubject, StagedInputType, StalkerAuthMode, StalkerDeviceProfileDto, StalkerEndpointPreference,
        StalkerInputConfigDto, StalkerMagPreset, TvChannelDto, TvFillerDto, TvHwaccel, TvIdle, TvOrder, TvProfileDto,
        TvResolution, TvScheduleItemDto, TvScheduleModeDto, TvScheduleModeSimple, TvScheduleStartDto,
        TvScheduleStartSimple, TvSlate, REGEX_CACHE,
    },
    utils::{
        get_credentials_from_url, get_credentials_from_url_str, is_non_blank_optional_string,
        parse_provider_scheme_url_parts, sanitize_sensitive_info, Internable, BATCH_SCHEME_PREFIX,
        PROVIDER_SCHEME_PREFIX,
    },
    write_if_some,
};
use std::{
    borrow::Cow,
    collections::HashMap,
    fmt,
    path::PathBuf,
    sync::{Arc, LazyLock},
};
use tuliprox_media_server::{
    emby::{client::EmbyClientSettings, EmbyCatalogClient},
    jellyfin::JellyfinCatalogClient,
    plex::client::{PlexCatalogClient, PlexClientSettings},
    silo::SiloCatalogClient,
    AnyMediaServerCatalogClient, MediaServerError, MediaServerErrorKind, MediaServerHttpClient,
};
use url::Url;

create_bitset!(
    u32,
    ConfigInputFlags,
    SkipLive,
    SkipVod,
    SkipSeries,
    XtreamLiveStreamUsePrefix,
    XtreamLiveStreamWithoutExtension,
    DisableHlsStreaming,
    UserAgentStreamIndex,
    FlussonicHlsAudioTracks,
    ResolveTmdb,
    ResolveBackground,
    ResolveSeries,
    ResolveVod,
    ProbeSeries,
    ProbeVod,
    ProbeLive,
    StalkerBulkEpg,
    AliasAccountCheck,
    AutoLowerMaxConnections
);

#[derive(Debug, Clone)]
pub struct ConfigInputOptions {
    pub flags: ConfigInputFlagsSet,
    pub update_quality: ConfigInputUpdateQuality,
    pub flussonic_hls_catchup: FlussonicHlsCatchup,
    pub flussonic_hls_catchup_max_duration_secs: u32,
    pub resolve_delay: u16,
    pub probe_delay: u16,
    pub probe_live_interval_hours: u32,
    pub resolve_filter: Option<Filter>,
    pub probe_filter: Option<Filter>,
    /// Container extension published for movies and series episodes when neither the provider nor the
    /// stream URL states one. `None` means the built-in default applies. Applied at delivery, never
    /// persisted into a playlist item.
    pub default_container_extension: Option<String>,
    /// Opt-in sampling of the provider's `create_link` answer for Stalker VOD items that carry no
    /// container extension. Runs in the background after a playlist update; see
    /// `ConfigInput::container_extension_sampling`.
    pub container_extension_sampling: ContainerExtensionSamplingDto,
    /// Account choice for a multi-account input's new streams. See [`ProviderPoolStrategy`].
    pub pool_strategy: ProviderPoolStrategy,
    /// Overrides the global `shared_burst_secs` for shared streams of this input.
    pub shared_burst_secs: Option<u64>,
    /// Signed redirects to an operator origin or CDN for this input.
    pub redirect_signing: Option<RedirectSigningConfig>,
}

/// Resolved signed-redirect configuration of one input. The secret holds the resolved value and
/// stays out of `Debug` output.
#[derive(Clone)]
pub struct RedirectSigningConfig {
    pub scheme: RedirectSigningScheme,
    pub secret: String,
    pub ttl_secs: u64,
    pub token_param: String,
    pub expires_param: String,
    pub signature_param: String,
    pub template: Option<String>,
    pub aud: Option<String>,
    pub iss: Option<String>,
    pub subject: RedirectSigningSubject,
    pub bind_client_ip: bool,
}

impl fmt::Debug for RedirectSigningConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedirectSigningConfig")
            .field("scheme", &self.scheme)
            .field("secret", &if self.secret.is_empty() { "" } else { "[redacted]" })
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

/// Resolves the configured secret value: an `${env:VAR}` reference through the environment, an
/// absolute or existing file path through the file content, anything else as a literal value. An
/// unresolved reference or an unreadable file resolves to an empty secret, which fails closed at
/// signing time.
fn resolve_signing_secret(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if shared::model::is_env_reference(raw) {
        let resolved = crate::utils::resolve_env_var(raw);
        return if shared::model::is_env_reference(&resolved) { String::new() } else { resolved };
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() || path.is_file() {
        return std::fs::read_to_string(&path).map_or_else(|_| String::new(), |content| content.trim().to_string());
    }
    crate::utils::resolve_env_var(raw)
}

impl From<&RedirectSigningDto> for RedirectSigningConfig {
    fn from(dto: &RedirectSigningDto) -> Self {
        let name = |value: &Option<String>, default: &str| {
            value.as_deref().map(str::trim).filter(|v| !v.is_empty()).unwrap_or(default).to_string()
        };
        let token_param = name(&dto.token_param, "token");
        let expires_param = name(&dto.expires_param, "expires");
        let default_signature = if dto.scheme == RedirectSigningScheme::SecureLink { "md5" } else { "sig" };
        let signature_param = name(&dto.signature_param, default_signature);
        Self {
            scheme: dto.scheme,
            secret: resolve_signing_secret(&dto.secret),
            ttl_secs: dto
                .ttl_secs
                .clamp(shared::model::MIN_REDIRECT_SIGNING_TTL_SECS, shared::model::MAX_REDIRECT_SIGNING_TTL_SECS),
            token_param,
            expires_param,
            signature_param,
            template: dto.template.clone().filter(|v| !v.trim().is_empty()),
            aud: dto.aud.clone().filter(|v| !v.trim().is_empty()),
            iss: dto.iss.clone().filter(|v| !v.trim().is_empty()),
            subject: dto.subject,
            bind_client_ip: dto.bind_client_ip,
        }
    }
}

impl From<RedirectSigningDto> for RedirectSigningConfig {
    fn from(dto: RedirectSigningDto) -> Self { Self::from(&dto) }
}

macros::from_impl!(ConfigInputOptions);
impl ConfigInputOptions {
    #[inline]
    pub fn has_flag(&self, flag: ConfigInputFlags) -> bool { self.flags.contains(flag) }

    #[inline]
    pub fn has_any_flags(&self, flags: ConfigInputFlagsSet) -> bool { self.flags.contains_any(&flags) }

    #[inline]
    pub fn has_all_flags(&self, flags: ConfigInputFlagsSet) -> bool { self.flags.contains_all(&flags) }

    #[inline]
    pub fn defaults() -> &'static Self { &DEFAULT_CONFIG_INPUT_OPTIONS }
}
impl From<&ConfigInputOptionsDto> for ConfigInputOptions {
    fn from(dto: &ConfigInputOptionsDto) -> Self {
        let mut flags = ConfigInputFlagsSet::new();
        apply_flags!(
            dto, flags, ConfigInputFlags;
            (skip_live, SkipLive),
            (skip_vod, SkipVod),
            (skip_series, SkipSeries),
            (xtream_live_stream_use_prefix, XtreamLiveStreamUsePrefix),
            (xtream_live_stream_without_extension, XtreamLiveStreamWithoutExtension),
            (disable_hls_streaming, DisableHlsStreaming),
            (user_agent_stream_index, UserAgentStreamIndex),
            (flussonic_hls_audio_tracks, FlussonicHlsAudioTracks),
            (resolve_tmdb, ResolveTmdb),
            (resolve_background, ResolveBackground),
            (resolve_series, ResolveSeries),
            (resolve_vod, ResolveVod),
            (probe_series, ProbeSeries),
            (probe_vod, ProbeVod),
            (probe_live, ProbeLive),
            (stalker_bulk_epg, StalkerBulkEpg),
            (alias_account_check, AliasAccountCheck),
            (auto_lower_max_connections, AutoLowerMaxConnections),
        );

        Self {
            flags,
            update_quality: ConfigInputUpdateQuality::from(&dto.update_quality),
            flussonic_hls_catchup: dto.flussonic_hls_catchup,
            flussonic_hls_catchup_max_duration_secs: dto.flussonic_hls_catchup_max_duration_secs,
            resolve_delay: dto.resolve_delay,
            probe_delay: dto.probe_delay,
            probe_live_interval_hours: dto.probe_live_interval_hours,
            resolve_filter: dto.t_resolve_filter.clone(),
            probe_filter: dto.t_probe_filter.clone(),
            default_container_extension: dto.default_container_extension.clone(),
            container_extension_sampling: dto.container_extension_sampling,
            pool_strategy: dto.pool_strategy,
            shared_burst_secs: dto.shared_burst_secs,
            redirect_signing: dto.redirect_signing.as_ref().map(RedirectSigningConfig::from),
        }
    }
}

static DEFAULT_CONFIG_INPUT_OPTIONS: LazyLock<ConfigInputOptions> =
    LazyLock::new(|| ConfigInputOptions::from(&ConfigInputOptionsDto::default()));

#[derive(Debug, Clone)]
pub struct MediaServerInputConfig {
    pub libraries: Vec<MediaServerLibrarySelector>,
    pub catalog: MediaServerCatalogConfigDto,
    pub collection_groups: Vec<MediaServerCollectionGroupDto>,
    pub token: Option<String>,
    pub api_key: Option<String>,
    pub user_id: Option<String>,
    pub account_token: Option<String>,
    pub server_id: Option<String>,
    pub server_name: Option<String>,
    pub prefer_https: bool,
    pub allow_relay: bool,
}

impl MediaServerInputConfig {
    /// The subset of this configuration a Plex catalog client actually needs.
    ///
    /// The adapter lives here rather than in `media_server` so that the
    /// media-server module never names the application's configuration model.
    pub fn plex_client_settings(&self) -> PlexClientSettings {
        PlexClientSettings {
            token: self.token.clone(),
            account_token: self.account_token.clone(),
            server_id: self.server_id.clone(),
            server_name: self.server_name.clone(),
            prefer_https: self.prefer_https,
            allow_relay: self.allow_relay,
            libraries: self.libraries.clone(),
        }
    }
}

/// Resolves the `auto` guide addresses again in every input that uses the account of a `changed` input.
pub fn refresh_auto_epg_sources(inputs: &mut [Arc<ConfigInput>], changed: &[Arc<str>]) -> Result<(), TuliproxError> {
    if !inputs.iter().any(|input| input.uses_auto_epg_of(changed)) {
        return Ok(());
    }
    let accounts = inputs.to_vec();
    for input in inputs.iter_mut().filter(|input| input.uses_auto_epg_of(changed)) {
        Arc::make_mut(input).refresh_auto_epg_sources(&accounts, changed)?;
    }
    Ok(())
}

impl ConfigInput {
    /// Signed-redirect configuration of this input, when configured. Aliases carry the options of
    /// their input, so they answer with the same configuration.
    #[inline]
    pub fn redirect_signing(&self) -> Option<&RedirectSigningConfig> {
        self.options.as_ref()?.redirect_signing.as_ref()
    }

    /// Configured `options.default_container_extension`, when the input publishes one.
    ///
    /// The value is applied while a playlist document is built and never stored, so it stays the
    /// single place where a missing VOD/series container is filled from configuration.
    #[inline]
    pub fn default_container_extension(&self) -> Option<&str> {
        self.options.as_ref()?.default_container_extension.as_deref()
    }

    /// Container-extension sampling limits, when the input opted in.
    ///
    /// The sampler reads this per run, so enabling or tuning it applies to the next update without a
    /// restart. Disabled and absent are the same answer: no portal request is ever made.
    #[inline]
    pub fn container_extension_sampling(&self) -> Option<&ContainerExtensionSamplingDto> {
        self.options.as_ref().map(|options| &options.container_extension_sampling).filter(|sampling| sampling.enabled)
    }

    /// The part of the configuration that the guide address of an account is built from.
    fn epg_account(&self) -> ConfigInputDto {
        ConfigInputDto {
            name: Arc::clone(&self.name),
            input_type: self.input_type,
            url: self.url.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            aliases: self.aliases.as_ref().map(|aliases| {
                aliases
                    .iter()
                    .map(|alias| ConfigInputAliasDto {
                        id: alias.id,
                        name: Arc::clone(&alias.name),
                        url: alias.url.clone(),
                        username: alias.username.clone(),
                        password: alias.password.clone(),
                        priority: alias.priority,
                        max_connections: alias.max_connections,
                        exp_date: alias.exp_date,
                        enabled: alias.enabled,
                        account_disabled_reason: alias.account_disabled_reason,
                        stalker: None,
                    })
                    .collect()
            }),
            ..Default::default()
        }
    }

    /// Whether the guide address of one of the `accounts` is used here, by an own or a linked `auto` source.
    fn uses_auto_epg_of(&self, accounts: &[Arc<str>]) -> bool {
        self.auto_epg_accounts().any(|account| accounts.iter().any(|name| name.as_ref() == account))
    }

    fn auto_epg_accounts(&self) -> impl Iterator<Item = &str> {
        let sources = self.epg.iter().flat_map(|epg| epg.configured_sources.iter().flatten());
        sources.filter(|source| source.is_auto()).map(|source| source.t_input.as_deref().unwrap_or(&self.name))
    }

    /// Resolves the declared `auto` sources of the `changed` accounts again, the others keep their address. `inputs`
    /// provides the accounts of linked sources.
    fn refresh_auto_epg_sources(&mut self, inputs: &[Arc<Self>], changed: &[Arc<str>]) -> Result<(), TuliproxError> {
        let Some(epg) = self.epg.as_ref() else { return Ok(()) };
        let Some(mut sources) = epg.configured_sources.clone() else { return Ok(()) };
        let is_changed = |account: &str| changed.iter().any(|name| name.as_ref() == account);
        let known_url = |name: Option<&str>, account: &str| {
            let is_same = |source: &&crate::model::EpgSource| {
                source.name.as_deref() == name && source.account_input.as_deref() == Some(account)
            };
            epg.sources.iter().find(is_same).filter(|_| !is_changed(account)).map(|source| source.url.clone())
        };
        let mut addresses = Vec::new();
        for source in sources.iter_mut().filter(|source| source.is_auto()) {
            let (Some(name), Some(account)) = (source.t_name.as_ref(), source.t_input.as_deref()) else {
                if let Some(url) = known_url(None, &self.name) {
                    source.url = url;
                    source.t_input = Some(self.name.to_string());
                }
                continue;
            };
            let url = known_url(Some(name), account).map_or_else(
                || {
                    inputs
                        .iter()
                        .find(|input| input.name.as_ref() == account)
                        .ok_or_else(|| format!("input '{account}' is not defined"))
                        .and_then(|input| input.epg_account().generate_auto_epg_url())
                        .map_err(|err| TuliproxError::ConfigEpg(format!("EPG source '{name}': {err}")))
                },
                Ok,
            )?;
            addresses.push(NamedEpgSourceDto { name: name.clone(), t_url: Some(url), ..Default::default() });
        }
        let mut input = self.epg_account();
        input.epg = Some(EpgConfigDto { sources: Some(sources), ..Default::default() });
        // The declared sources hold no links any more, see `EpgConfigDto::t_declared`.
        input.prepare_epg(true, &addresses)?;
        if let (Some(epg), Some(prepared)) = (self.epg.as_mut(), input.epg) {
            epg.sources = prepared.t_sources.iter().map(crate::model::EpgSource::from).collect();
        }
        Ok(())
    }

    /// The `media_server` block of this input, or a discovery error naming `provider`.
    fn media_server_config(&self, provider: &'static str) -> Result<&MediaServerInputConfig, MediaServerError> {
        self.media_server.as_ref().ok_or_else(|| {
            MediaServerError::new(MediaServerErrorKind::MediaServerDiscoveryFailed)
                .provider(provider)
                .detail("media-server input is missing media_server configuration")
        })
    }

    fn plex_client(&self, media_server: &MediaServerInputConfig, http: MediaServerHttpClient) -> PlexCatalogClient {
        PlexCatalogClient::new(self.name.clone(), self.url.as_str(), &media_server.plex_client_settings(), http)
    }

    /// The subset of this input an Emby/Jellyfin catalog client actually needs: server credentials from
    /// the `media_server` block, login credentials from the input's own `username`/`password`.
    pub fn emby_client_settings(&self, media_server: &MediaServerInputConfig) -> EmbyClientSettings {
        EmbyClientSettings {
            token: media_server.token.clone(),
            api_key: media_server.api_key.clone(),
            user_id: media_server.user_id.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            include_media_sources: media_server.catalog.include_media_sources,
            libraries: media_server.libraries.clone(),
        }
    }

    /// Builds the catalog client for whichever media-server kind this input is.
    pub fn media_server_catalog_client(
        &self,
        http: MediaServerHttpClient,
    ) -> Result<AnyMediaServerCatalogClient, MediaServerError> {
        match self.input_type {
            InputType::Plex => {
                let media_server = self.media_server_config("plex")?;
                Ok(AnyMediaServerCatalogClient::Plex(self.plex_client(media_server, http)))
            }
            InputType::Emby => {
                let settings = self.emby_client_settings(self.media_server_config("emby")?);
                Ok(AnyMediaServerCatalogClient::Emby(EmbyCatalogClient::new(
                    self.name.clone(),
                    self.url.as_str(),
                    &settings,
                    http,
                )?))
            }
            InputType::Jellyfin => {
                let settings = self.emby_client_settings(self.media_server_config("jellyfin")?);
                Ok(AnyMediaServerCatalogClient::Jellyfin(JellyfinCatalogClient::new(
                    self.name.clone(),
                    self.url.as_str(),
                    &settings,
                    http,
                )?))
            }
            InputType::Silo => {
                let settings = self.emby_client_settings(self.media_server_config("silo")?);
                Ok(AnyMediaServerCatalogClient::Silo(SiloCatalogClient::new(
                    self.name.clone(),
                    self.url.as_str(),
                    &settings,
                    http,
                )?))
            }
            _ => Err(MediaServerError::new(MediaServerErrorKind::MediaServerDiscoveryFailed)
                .detail("input is not a media-server input")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConfigInputStaged {
    pub for_input: Option<Arc<str>>,
    pub clusters: ClusterFlags,
}

impl From<&ConfigInputStagedDto> for ConfigInputStaged {
    fn from(dto: &ConfigInputStagedDto) -> Self { Self { for_input: dto.for_input.clone(), clusters: dto.clusters } }
}

impl From<&MediaServerInputConfigDto> for MediaServerInputConfig {
    fn from(dto: &MediaServerInputConfigDto) -> Self {
        let mut normalized = dto.clone();
        normalized.normalize();
        Self {
            libraries: normalized.libraries,
            catalog: normalized.catalog,
            collection_groups: normalized.collection_groups,
            token: normalized.token,
            api_key: normalized.api_key,
            user_id: normalized.user_id,
            account_token: normalized.account_token,
            server_id: normalized.server_id,
            server_name: normalized.server_name,
            prefer_https: normalized.prefer_https,
            allow_relay: normalized.allow_relay,
        }
    }
}

impl MediaServerInputConfig {
    pub fn has_any_emby_jellyfin_auth(&self) -> bool {
        is_non_blank_optional_string(&self.token) || is_non_blank_optional_string(&self.api_key)
    }

    pub fn has_any_plex_token(&self) -> bool {
        is_non_blank_optional_string(&self.account_token) || is_non_blank_optional_string(&self.token)
    }

    pub fn has_plex_server_selector(&self) -> bool {
        is_non_blank_optional_string(&self.server_id) || is_non_blank_optional_string(&self.server_name)
    }
}

pub struct InputUserInfo {
    pub base_url: String,
    pub username: String,
    pub password: String,
}

impl InputUserInfo {
    pub fn new(input_type: InputType, username: Option<&str>, password: Option<&str>, input_url: &str) -> Option<Self> {
        if input_type == InputType::Xtream {
            if let (Some(username), Some(password)) = (username, password) {
                return Some(Self {
                    base_url: input_url.to_string(),
                    username: username.to_owned(),
                    password: password.to_owned(),
                });
            }
        } else if let Ok(url) = Url::parse(input_url) {
            let base_url = url.origin().ascii_serialization();
            let (username, password) = get_credentials_from_url(&url);
            if username.is_some() || password.is_some() {
                if let (Some(username), Some(password)) = (username.as_ref(), password.as_ref()) {
                    return Some(Self { base_url, username: username.to_owned(), password: password.to_owned() });
                }
            }
        }
        None
    }
}

/// Resolved Stalker device identity.
///
/// `serial_number`, `device_id`, `device_id2`, `signature` and `device_profile`
/// go to the portal with `get_profile` when they are set. An empty value is
/// not sent and never derived. The runtime never reaches into the raw DTO.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StalkerDeviceProfile {
    pub mac_address: Option<String>,
    pub device_profile: Option<String>,
    pub serial_number: Option<String>,
    pub device_id: Option<String>,
    pub device_id2: Option<String>,
    pub signature: Option<String>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub user_agent: Option<String>,
    pub x_user_agent: Option<String>,
}

impl StalkerDeviceProfile {
    pub fn mac(&self) -> Option<&str> { self.mac_address.as_deref().map(str::trim).filter(|s| !s.is_empty()) }

    /// Lets the set values of an alias win. An alias with a MAC address of its own is another box, so it takes no serial
    /// number, device ID or signature from the parent: a portal could bind its MAC address to the wrong box.
    fn with_alias_overrides(mut self, alias: Self) -> Self {
        let other_box =
            alias.mac().is_some_and(|mac| !self.mac().is_some_and(|parent_mac| parent_mac.eq_ignore_ascii_case(mac)));
        if other_box {
            self.serial_number = None;
            self.device_id = None;
            self.device_id2 = None;
            self.signature = None;
        }
        Self {
            mac_address: alias.mac_address.or(self.mac_address),
            device_profile: alias.device_profile.or(self.device_profile),
            serial_number: alias.serial_number.or(self.serial_number),
            device_id: alias.device_id.or(self.device_id),
            device_id2: alias.device_id2.or(self.device_id2),
            signature: alias.signature.or(self.signature),
            timezone: alias.timezone.or(self.timezone),
            locale: alias.locale.or(self.locale),
            user_agent: alias.user_agent.or(self.user_agent),
            x_user_agent: alias.x_user_agent.or(self.x_user_agent),
        }
    }
}

impl From<&StalkerDeviceProfileDto> for StalkerDeviceProfile {
    fn from(dto: &StalkerDeviceProfileDto) -> Self {
        Self {
            mac_address: dto.mac_address.clone(),
            device_profile: dto.device_profile.clone(),
            serial_number: dto.serial_number.clone(),
            device_id: dto.device_id.clone(),
            device_id2: dto.device_id2.clone(),
            signature: dto.signature.clone(),
            timezone: dto.timezone.clone(),
            locale: dto.locale.clone(),
            user_agent: dto.user_agent.clone(),
            x_user_agent: dto.x_user_agent.clone(),
        }
    }
}

/// Resolved Stalker input configuration. Holds the device profile, the
/// negotiated auth mode, the preferred MAG preset, the body-size caps and
/// the portal account credentials (copied from the owning input/alias so
/// the network layer never has to reach back into `ConfigInput`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct StalkerInputConfig {
    pub device: Option<StalkerDeviceProfile>,
    pub auth_mode: StalkerAuthMode,
    pub mag_preset: StalkerMagPreset,
    pub endpoint_preference: StalkerEndpointPreference,
    /// Presets an alias set on purpose, so that an explicit default still overrides a non-default parent.
    pub explicit_presets: shared::model::StalkerExplicitPresetsDto,
    pub size_caps: Option<StalkerSizeCaps>,
    pub catalog_max_pages: Option<u32>,
    /// Portal account username (from the input/alias `username` field).
    pub username: Option<String>,
    /// Portal account password (from the input/alias `password` field).
    pub password: Option<String>,
}

impl StalkerInputConfig {
    fn with_alias_overrides(self, alias: Self) -> Self {
        let device = match (self.device, alias.device) {
            (Some(parent), Some(alias)) => Some(parent.with_alias_overrides(alias)),
            (parent, alias) => alias.or(parent),
        };
        // Enum fields are serde-defaulted, so an alias that does not set them carries the default.
        // An alias value overrides the parent's choice when it is non-default or was set explicitly.
        let explicit = alias.explicit_presets;
        Self {
            device,
            auth_mode: if explicit.auth_mode || !StalkerAuthMode::is_default(&alias.auth_mode) {
                alias.auth_mode
            } else {
                self.auth_mode
            },
            mag_preset: if explicit.mag_preset || !StalkerMagPreset::is_default(&alias.mag_preset) {
                alias.mag_preset
            } else {
                self.mag_preset
            },
            endpoint_preference: if explicit.endpoint_preference
                || !StalkerEndpointPreference::is_default(&alias.endpoint_preference)
            {
                alias.endpoint_preference
            } else {
                self.endpoint_preference
            },
            explicit_presets: self.explicit_presets,
            size_caps: alias.size_caps.or(self.size_caps),
            catalog_max_pages: alias.catalog_max_pages.or(self.catalog_max_pages),
            username: alias.username.or(self.username),
            password: alias.password.or(self.password),
        }
    }
}

/// Masks the separator of the fingerprint. A value without it stays as it is.
fn escape_separator(value: &str) -> Cow<'_, str> {
    if value.contains([':', '\\']) {
        Cow::Owned(value.replace('\\', "\\\\").replace(':', "\\:"))
    } else {
        Cow::Borrowed(value)
    }
}

fn merge_stalker_config(
    parent: Option<StalkerInputConfig>,
    alias: Option<StalkerInputConfig>,
) -> Option<StalkerInputConfig> {
    match (parent, alias) {
        (Some(parent), Some(alias)) => Some(parent.with_alias_overrides(alias)),
        (parent, alias) => alias.or(parent),
    }
}

impl std::fmt::Debug for StalkerInputConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StalkerInputConfig")
            .field("device", &self.device.as_ref().map(|_| "[redacted]"))
            .field("auth_mode", &self.auth_mode)
            .field("mag_preset", &self.mag_preset)
            .field("endpoint_preference", &self.endpoint_preference)
            .field("explicit_presets", &self.explicit_presets)
            .field("size_caps", &self.size_caps)
            .field("catalog_max_pages", &self.catalog_max_pages)
            .field("username", &self.username.as_ref().map(|_| "[redacted]"))
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

impl StalkerInputConfig {
    /// Copy account credentials from the owning input/alias onto the
    /// stalker config so the network layer can authenticate with them.
    fn with_credentials(mut self, username: Option<&String>, password: Option<&String>) -> Self {
        self.username = username.cloned();
        self.password = password.cloned();
        self
    }

    /// Identifies the account. It is stored with the catalog, so another format makes every stored catalog unknown.
    pub fn identity_fingerprint(&self, portal_url: &str) -> u64 {
        use std::fmt::Write;
        let mut identity = String::with_capacity(256);
        let _ = write!(
            identity,
            "{portal_url}|auth={:?}|preset={:?}|endpoint={:?}|pages={:?}",
            self.auth_mode, self.mag_preset, self.endpoint_preference, self.catalog_max_pages
        );
        if let Some(caps) = self.size_caps.as_ref() {
            let _ = write!(identity, "|caps={}:{}:{}", caps.create_link_kb, caps.ordered_list_mb, caps.get_epg_mb);
        }
        if let Some(device) = self.device.as_ref() {
            let _ = write!(
                identity,
                "|dev={}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
                device.mac_address.as_deref().unwrap_or_default(),
                escape_separator(device.device_profile.as_deref().unwrap_or_default()),
                escape_separator(device.serial_number.as_deref().unwrap_or_default()),
                escape_separator(device.device_id.as_deref().unwrap_or_default()),
                escape_separator(device.device_id2.as_deref().unwrap_or_default()),
                escape_separator(device.signature.as_deref().unwrap_or_default()),
                device.timezone.as_deref().unwrap_or_default(),
                device.locale.as_deref().unwrap_or_default(),
                device.user_agent.as_deref().unwrap_or_default(),
                device.x_user_agent.as_deref().unwrap_or_default(),
            );
        }
        let credentials = format!(
            "{}\n{}",
            self.username.as_deref().unwrap_or_default(),
            self.password.as_deref().unwrap_or_default()
        );
        let _ = write!(identity, "|credentials={}", shared::utils::short_hash(&credentials));
        u64::from_str_radix(&shared::utils::short_hash(&identity), 16).unwrap_or_default()
    }
}

/// Simple body-size cap struct used at runtime (DTO has the same fields but
/// uses u32 to allow unbounded `None`; runtime uses concrete limits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StalkerSizeCaps {
    pub create_link_kb: u32,
    pub ordered_list_mb: u32,
    pub get_epg_mb: u32,
}

impl Default for StalkerSizeCaps {
    fn default() -> Self { Self { create_link_kb: 64, ordered_list_mb: 8, get_epg_mb: 64 } }
}

impl From<&StalkerInputConfigDto> for StalkerInputConfig {
    fn from(dto: &StalkerInputConfigDto) -> Self {
        Self {
            device: dto.device.as_ref().map(StalkerDeviceProfile::from),
            auth_mode: dto.auth_mode,
            mag_preset: dto.mag_preset,
            endpoint_preference: dto.endpoint_preference,
            explicit_presets: dto.explicit_presets,
            size_caps: dto.size_caps.as_ref().map(|caps| StalkerSizeCaps {
                create_link_kb: caps.create_link_kb,
                ordered_list_mb: caps.ordered_list_mb,
                get_epg_mb: caps.get_epg_mb,
            }),
            catalog_max_pages: dto.catalog_max_pages.filter(|value| *value > 0),
            // Credentials live on the input/alias DTO, not on the stalker
            // block — they are filled by the owning conversion via
            // `with_credentials`.
            username: None,
            password: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConfigInputAlias {
    pub id: u16,
    pub name: Arc<str>,
    pub url: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub priority: i16,
    pub max_connections: u16,
    pub exp_date: Option<i64>,
    pub enabled: bool,
    pub account_disabled_reason: Option<AccountDisableReason>,
    pub stalker: Option<StalkerInputConfig>,
}

macros::from_impl!(ConfigInputAlias);
impl ConfigInputAlias {
    pub fn account_identity(&self) -> ProviderAccountIdentity {
        ProviderAccountIdentity::new(&self.url, self.username.as_deref(), self.password.as_deref())
    }

    #[must_use]
    pub const fn is_manually_disabled(&self) -> bool {
        !self.enabled && matches!(self.account_disabled_reason, Some(AccountDisableReason::Manual))
    }
}

impl From<&ConfigInputAliasDto> for ConfigInputAlias {
    fn from(dto: &ConfigInputAliasDto) -> Self {
        Self {
            id: dto.id,
            name: dto.name.clone(),
            url: dto.url.clone(),
            username: dto.username.clone(),
            password: dto.password.clone(),
            priority: dto.priority,
            max_connections: dto.max_connections,
            exp_date: dto.exp_date,
            enabled: dto.enabled,
            account_disabled_reason: dto.account_disabled_reason,
            stalker: dto
                .stalker
                .as_ref()
                .map(|s| StalkerInputConfig::from(s).with_credentials(dto.username.as_ref(), dto.password.as_ref())),
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default)]
pub struct ConfigInput {
    pub id: u16,
    pub name: Arc<str>,
    pub input_type: InputType,
    pub headers: HashMap<String, String>,
    pub url: String,
    pub epg: Option<EpgConfig>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub persist: Option<String>,
    pub enabled: bool,
    pub account_disabled: bool,
    pub account_disabled_reason: Option<AccountDisableReason>,
    /// The input was switched off while loading because its accounts had expired. `enabled` alone cannot tell that
    /// from an input the operator switched off.
    pub disabled_by_expiry: bool,
    pub sequential_group: Option<u32>,
    pub options: Option<ConfigInputOptions>,
    pub media_server: Option<MediaServerInputConfig>,
    pub aliases: Option<Vec<ConfigInputAlias>>,
    pub priority: i16,
    pub max_connections: u16,
    pub method: InputFetchMethod,
    pub staged_type: StagedInputType,
    pub staged: Option<ConfigInputStaged>,
    pub exp_date: Option<i64>,
    pub t_batch_url: Option<String>,
    /// A configured batch without a CSV, after conversion to its download type.
    pub inline_batch: bool,
    /// Name of the alias a batch promotion folded into the root account. The account keeps that
    /// identity, so a proxy assignment for the alias still applies to it.
    pub batch_promoted_alias: Option<Arc<str>>,
    /// Stalker config of a batch input before promotion folded the first alias into the root.
    /// Later aliases inherit presets from this config, not from the promoted alias's merged config.
    pub batch_stalker_parent: Option<StalkerInputConfig>,
    pub panel_api: Option<PanelApiConfig>,
    pub cache_duration_seconds: u64,
    pub provider_configs: Option<Vec<Arc<ConfigProvider>>>,
    pub playback_provider: Option<String>,
    /// Resolved Stalker device identity + portal hints.
    pub stalker: Option<StalkerInputConfig>,
    /// Id of the providing plugin; `Some` exactly for `InputType::Plugin`.
    pub plugin: Option<Arc<str>>,
    /// The plugin's settings for this input, flattened to the `options` pairs of
    /// `input-request`. Empty unless `InputType::Plugin`.
    pub plugin_options: Vec<(String, String)>,
    pub managed_channels: Vec<shared::model::PluginRef>,
    /// Scan directory names this input reads (`library` and
    /// `music_library` only). Empty means every scan directory.
    pub directories: Vec<Arc<str>>,
    /// Radio stations of a `music_radio` input; `None` for every
    /// other input type.
    pub radio: Option<RadioInputConfig>,
    /// TV channels of a `tv_channel` input; `None` for every other
    /// input type.
    pub channels: Option<TvInputConfig>,
    /// Opt-in clip detection rules evaluated when opening Live failover group members.
    pub clip_detection: Option<ClipDetectionConfig>,
    /// Where this input comes from; a request-built input is not part of the loaded sources.
    pub origin: InputOrigin,
}

#[derive(Debug, Clone)]
pub enum ClipHeaderMatcher {
    Exact(String),
    Regex(Arc<regex::Regex>),
    Present(bool),
    Uncompiled,
}

#[derive(Debug, Clone)]
pub enum ClipCondition {
    ContentLength { min: Option<u64>, max: Option<u64> },
    Header { name: String, matcher: ClipHeaderMatcher },
    Payload(ClipPayload),
}

impl ClipCondition {
    fn matches(&self, content_length: Option<u64>, headers: &[(String, String)], payload: ClipPayload) -> bool {
        match self {
            Self::ContentLength { min, max } => {
                let Some(len) = content_length else {
                    return false;
                };
                if min.is_none() && max.is_none() {
                    return false;
                }
                min.is_none_or(|m| len >= m) && max.is_none_or(|m| len <= m)
            }
            Self::Header { name, matcher } => match matcher {
                ClipHeaderMatcher::Exact(expected) => headers.iter().any(|(key, value)| {
                    key.eq_ignore_ascii_case(name) && value.trim().eq_ignore_ascii_case(expected.trim())
                }),
                ClipHeaderMatcher::Regex(regex) => {
                    headers.iter().any(|(key, value)| key.eq_ignore_ascii_case(name) && regex.is_match(value.trim()))
                }
                ClipHeaderMatcher::Present(expected) => {
                    headers.iter().any(|(key, _)| key.eq_ignore_ascii_case(name)) == *expected
                }
                ClipHeaderMatcher::Uncompiled => false,
            },
            Self::Payload(expected) => payload == *expected,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClipDetectionRule {
    pub filter: Option<Arc<Filter>>,
    pub conditions: Vec<ClipCondition>,
}

#[derive(Debug, Clone, Default)]
pub struct ClipDetectionConfig {
    pub rules: Vec<ClipDetectionRule>,
}

impl From<&ClipConditionDto> for ClipCondition {
    fn from(dto: &ClipConditionDto) -> Self {
        match dto {
            ClipConditionDto::ContentLength(cl) => Self::ContentLength {
                min: cl
                    .t_min
                    .map(shared::model::Bytes::get)
                    .or_else(|| cl.min.as_ref().and_then(|s| s.parse_bytes().ok().map(shared::model::Bytes::get))),
                max: cl
                    .t_max
                    .map(shared::model::Bytes::get)
                    .or_else(|| cl.max.as_ref().and_then(|s| s.parse_bytes().ok().map(shared::model::Bytes::get))),
            },
            ClipConditionDto::Header(hdr) => {
                let name = hdr.name.trim().to_string();
                let matcher = if let Some(value) = hdr.value.as_ref() {
                    ClipHeaderMatcher::Exact(value.clone())
                } else if let Some(regex) = hdr.t_regex.as_ref() {
                    ClipHeaderMatcher::Regex(Arc::clone(regex))
                } else if let Some(pattern) = hdr.regex.as_deref() {
                    REGEX_CACHE.get_or_compile(pattern).map_or(ClipHeaderMatcher::Uncompiled, ClipHeaderMatcher::Regex)
                } else {
                    ClipHeaderMatcher::Present(hdr.present.unwrap_or(false))
                };
                Self::Header { name, matcher }
            }
            ClipConditionDto::Payload(payload) => Self::Payload(*payload),
        }
    }
}

impl From<&ClipDetectionRuleDto> for ClipDetectionRule {
    fn from(dto: &ClipDetectionRuleDto) -> Self {
        let filter = dto
            .t_filter
            .clone()
            .or_else(|| {
                dto.filter
                    .as_deref()
                    .map(str::trim)
                    .filter(|raw| !raw.is_empty())
                    .and_then(|raw| shared::foundation::get_filter(raw, None).ok())
            })
            .map(Arc::new);
        Self { filter, conditions: dto.conditions.iter().map(ClipCondition::from).collect() }
    }
}

impl From<&ClipDetectionDto> for ClipDetectionConfig {
    fn from(dto: &ClipDetectionDto) -> Self { Self { rules: dto.rules.iter().map(ClipDetectionRule::from).collect() } }
}

impl From<ClipDetectionDto> for ClipDetectionConfig {
    fn from(dto: ClipDetectionDto) -> Self { Self::from(&dto) }
}

fn parse_content_length(headers: &[(String, String)]) -> Option<u64> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<u64>().ok())
}

/// Evaluates clip detection `rules` against `channel`, response `headers`, and probed `payload`.
///
/// Returns `true` when at least one rule matches (OR). Within a rule, its optional `filter`
/// and every condition must match (AND). Callers invoke this only for Live failover members.
#[must_use]
pub fn is_clip(
    rules: &[ClipDetectionRule],
    channel: &shared::model::StreamChannel,
    headers: &[(String, String)],
    payload: ClipPayload,
) -> bool {
    if rules.is_empty() {
        return false;
    }
    let mut channel_item: Option<shared::model::PlaylistItem> = None;
    let content_length = parse_content_length(headers);
    rules.iter().any(|rule| {
        if rule.conditions.is_empty() {
            return false;
        }
        if let Some(filter) = rule.filter.as_ref() {
            let item = channel_item.get_or_insert_with(|| channel.to_playlist_item());
            let provider = shared::foundation::ValueProvider { pli: item, match_as_ascii: false };
            if !filter.filter(&provider) {
                return false;
            }
        }
        rule.conditions.iter().all(|condition| condition.matches(content_length, headers, payload))
    })
}

/// One radio station of a `music_radio` input.
#[derive(Debug, Clone, Default, Eq)]
pub struct RadioStation {
    pub name: Arc<str>,
    pub logo: Option<Arc<str>>,
    pub filter: Option<String>,
    pub t_filter: Option<Filter>,
    pub order: RadioOrder,
    pub format: RadioFormat,
    pub bitrate_kbps: u16,
    pub idle: RadioIdle,
}

impl PartialEq for RadioStation {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.logo == other.logo
            && self.filter == other.filter
            && self.t_filter.as_ref().map(ToString::to_string) == other.t_filter.as_ref().map(ToString::to_string)
            && self.order == other.order
            && self.format == other.format
            && self.bitrate_kbps == other.bitrate_kbps
            && self.idle == other.idle
    }
}

impl From<&RadioStationDto> for RadioStation {
    fn from(dto: &RadioStationDto) -> Self {
        Self {
            name: dto.name.clone(),
            logo: dto.logo.as_deref().map(Internable::intern),
            filter: dto.filter.clone(),
            t_filter: dto.t_filter.clone(),
            order: dto.order,
            format: dto.format,
            bitrate_kbps: dto.bitrate_kbps,
            idle: dto.idle,
        }
    }
}

/// The radio stations of one `music_radio` input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadioInputConfig {
    pub stations: Vec<RadioStation>,
}

impl From<&RadioInputConfigDto> for RadioInputConfig {
    fn from(dto: &RadioInputConfigDto) -> Self {
        Self { stations: dto.stations.iter().map(RadioStation::from).collect() }
    }
}

/// How many items one schedule block plays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TvMode {
    #[default]
    One,
    Multiple(u32),
    /// Block length in minutes.
    Duration(u32),
    Flood,
}

impl From<&TvScheduleModeDto> for TvMode {
    fn from(dto: &TvScheduleModeDto) -> Self {
        match dto {
            TvScheduleModeDto::Multiple { multiple } => Self::Multiple(*multiple),
            TvScheduleModeDto::Duration { duration } => Self::Duration(*duration),
            TvScheduleModeDto::Simple(TvScheduleModeSimple::One) => Self::One,
            TvScheduleModeDto::Simple(TvScheduleModeSimple::Flood) => Self::Flood,
        }
    }
}

/// When one schedule block starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TvStart {
    #[default]
    Dynamic,
    Fixed {
        hour: u32,
        minute: u32,
    },
}

impl From<&TvScheduleStartDto> for TvStart {
    fn from(dto: &TvScheduleStartDto) -> Self {
        match dto {
            TvScheduleStartDto::Fixed { fixed } => shared::model::parse_tv_fixed_start(fixed)
                .map_or(Self::Dynamic, |(hour, minute)| Self::Fixed { hour, minute }),
            TvScheduleStartDto::Simple(TvScheduleStartSimple::Dynamic) => Self::Dynamic,
        }
    }
}

/// One ordered schedule item of a TV channel.
#[derive(Debug, Clone, Default, Eq)]
pub struct TvScheduleItem {
    pub filter: Option<String>,
    pub t_filter: Option<Filter>,
    pub order: TvOrder,
    pub mode: TvMode,
    pub start: TvStart,
}

impl PartialEq for TvScheduleItem {
    fn eq(&self, other: &Self) -> bool {
        self.filter == other.filter
            && self.t_filter.as_ref().map(ToString::to_string) == other.t_filter.as_ref().map(ToString::to_string)
            && self.order == other.order
            && self.mode == other.mode
            && self.start == other.start
    }
}

impl From<&TvScheduleItemDto> for TvScheduleItem {
    fn from(dto: &TvScheduleItemDto) -> Self {
        Self {
            filter: dto.collection.filter.clone(),
            t_filter: dto.collection.t_filter.clone(),
            order: dto.order,
            mode: TvMode::from(&dto.mode),
            start: TvStart::from(&dto.start),
        }
    }
}

/// Gap filling of one TV channel.
#[derive(Debug, Clone, Default, Eq)]
pub struct TvFiller {
    pub filter: Option<String>,
    pub t_filter: Option<Filter>,
    pub slate: TvSlate,
}

impl PartialEq for TvFiller {
    fn eq(&self, other: &Self) -> bool {
        self.filter == other.filter
            && self.t_filter.as_ref().map(ToString::to_string) == other.t_filter.as_ref().map(ToString::to_string)
            && self.slate == other.slate
    }
}

impl From<&TvFillerDto> for TvFiller {
    fn from(dto: &TvFillerDto) -> Self {
        Self { filter: dto.filter.clone(), t_filter: dto.t_filter.clone(), slate: dto.slate }
    }
}

/// Output profile of one TV channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvProfile {
    pub resolution: TvResolution,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
}

impl From<&TvProfileDto> for TvProfile {
    fn from(dto: &TvProfileDto) -> Self {
        Self {
            resolution: dto.resolution,
            video_bitrate_kbps: dto.video_bitrate_kbps,
            audio_bitrate_kbps: dto.audio_bitrate_kbps,
        }
    }
}

/// One TV channel of a `tv_channel` input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TvChannel {
    pub name: Arc<str>,
    pub number: Option<u32>,
    pub logo: Option<Arc<str>>,
    pub time_zone: Option<Arc<str>>,
    pub schedule: Vec<TvScheduleItem>,
    pub filler: Option<TvFiller>,
    pub idle: TvIdle,
    pub profile: Option<TvProfile>,
    pub hwaccel: TvHwaccel,
}

impl From<&TvChannelDto> for TvChannel {
    fn from(dto: &TvChannelDto) -> Self {
        Self {
            name: dto.name.clone(),
            number: dto.number,
            logo: dto.logo.as_deref().map(Internable::intern),
            time_zone: dto.time_zone.as_deref().map(Internable::intern),
            schedule: dto.schedule.iter().map(TvScheduleItem::from).collect(),
            filler: dto.filler.as_ref().map(TvFiller::from),
            idle: dto.idle,
            profile: dto.profile.as_ref().map(TvProfile::from),
            hwaccel: dto.hwaccel,
        }
    }
}

/// The TV channels of one `tv_channel` input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TvInputConfig {
    pub channels: Vec<TvChannel>,
}

/// Where a [`ConfigInput`] comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InputOrigin {
    /// Part of the loaded sources. A reload that removed it makes requests for it fail closed.
    #[default]
    Configured,
    /// Built for one request from a client-supplied url. It is never part of the sources and takes
    /// the global route.
    Request,
}

impl InputOrigin {
    #[must_use]
    pub const fn is_request(&self) -> bool { matches!(self, Self::Request) }
}

/// Storage layout override of a `type: plugin` input served by a media catalog provider:
/// it is stored like the core media-server inputs. `None` keeps the input type's own layout.
pub fn plugin_persistence_override<P: PluginHost>(plugins: &P, input: &ConfigInput) -> Option<InputPersistence> {
    (input.input_type == InputType::Plugin
        && input.plugin.as_deref().is_some_and(|plugin| plugins.provides(PluginHook::MediaFetch, plugin)))
    .then_some(InputPersistence::MediaServer)
}

/// Whether `url` carries the credentials of an account, in its userinfo, its query or its path
/// (`.../username/password/...`). A URL without credentials carries none.
fn url_carries_credentials(url: &Url, username: Option<&str>, password: Option<&str>) -> bool {
    let (Some(username), Some(password)) = (username, password) else {
        return false;
    };
    if url.username() == username && url.password() == Some(password) {
        return true;
    }
    let mut query_username = false;
    let mut query_password = false;
    for (key, value) in url.query_pairs() {
        if key.eq_ignore_ascii_case("username") {
            query_username = value == username;
        } else if key.eq_ignore_ascii_case("password") {
            query_password = value == password;
        }
    }
    if query_username && query_password {
        return true;
    }
    url.path_segments().is_some_and(|segments| {
        let segments: Vec<&str> = segments.collect();
        let encoded_username = path_segment_form(username);
        let encoded_password = path_segment_form(password);
        let matches = |segment: &str, credential: &str, encoded: &str| segment == credential || segment == encoded;
        segments.windows(2).any(|pair| {
            pair.first().is_some_and(|segment| matches(segment, username, &encoded_username))
                && pair.get(1).is_some_and(|segment| matches(segment, password, &encoded_password))
        })
    })
}

/// Whether `url` carries `username` and `password`, in its userinfo, its query or its path
/// (`.../username/password/...`). Path segments are compared in the form the url stores them, so a
/// credential with characters that the path encodes matches as well. A URL without credentials
/// carries none.
#[must_use]
pub fn url_carries_account_credentials(url: &str, username: Option<&str>, password: Option<&str>) -> bool {
    Url::parse(url).is_ok_and(|parsed| url_carries_credentials(&parsed, username, password))
}

/// The text `url` stores for `credential` in one path segment. A credential that the path already
/// accepts is kept (`%41` stays `%41`), everything else takes its percent-encoded form (`p q`).
fn path_segment_form(credential: &str) -> String {
    let Ok(mut url) = Url::parse("http://invalid.invalid/") else {
        return credential.to_string();
    };
    url.set_path(&format!("/{credential}"));
    url.path().trim_start_matches('/').to_string()
}

/// Whether `url` is served under `base`, either as a raw prefix or on the same origin and path
/// while carrying the account credentials. The second form covers an automatic EPG url, which is
/// built from the account base without the query that the stored alias url may carry.
fn url_is_under_account_base(
    url: &str,
    base: &str,
    parsed: Option<&Url>,
    username: Option<&str>,
    password: Option<&str>,
) -> bool {
    if url.starts_with(base) {
        return true;
    }
    let (Some(parsed), Ok(base_url)) = (parsed, Url::parse(base)) else {
        return false;
    };
    parsed.scheme() == base_url.scheme()
        && parsed.host_str() == base_url.host_str()
        && parsed.port_or_known_default() == base_url.port_or_known_default()
        && path_starts_with_base(parsed.path(), base_url.path())
        && url_carries_credentials(parsed, username, password)
}

fn path_starts_with_base(path: &str, base: &str) -> bool {
    if base.is_empty() || base == "/" {
        return true;
    }
    path.strip_prefix(base).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl ConfigInput {
    /// Resolved persistence of the input, taking media-provider plugins into account.
    #[must_use]
    pub fn persistence_with_plugins<P: PluginHost>(&self, plugins: &P) -> InputPersistence {
        plugin_persistence_override(plugins, self).unwrap_or_else(|| self.get_download_input_type().persistence())
    }

    /// `true` for a core media-server input or a plugin input backed by a media catalog provider.
    #[must_use]
    pub fn is_media_server_with_plugins<P: PluginHost>(&self, plugins: &P) -> bool {
        self.input_type.is_media_server() || plugin_persistence_override(plugins, self).is_some()
    }

    #[must_use]
    pub fn playlist_update_input_type(&self) -> InputType {
        match (self.input_type, self.inline_batch || self.t_batch_url.is_some()) {
            (_, _) if self.staged.is_some() => InputType::Staged,
            (InputType::M3u, true) => InputType::M3uBatch,
            (InputType::Xtream, true) => InputType::XtreamBatch,
            (InputType::Stalker, true) => InputType::StalkerBatch,
            (kind, _) => kind,
        }
    }

    /// The plugin hook this input needs, for the check against the loaded
    /// plugins right after plugin load (core does not validate it, plugins load
    /// after the config). `None` for a disabled input, which never runs.
    #[must_use]
    pub fn plugin_ref(&self) -> Option<(PluginHook, &str)> {
        if !self.enabled || !self.input_type.is_plugin() {
            return None;
        }
        self.plugin.as_deref().map(|plugin| (PluginHook::FetchInput, plugin))
    }

    fn resolve_provider_config(
        url: &str,
        provider_configs: &[Arc<ConfigProvider>],
    ) -> Result<Arc<ConfigProvider>, TuliproxError> {
        let (host, _path) = parse_provider_scheme_url_parts(url).map_err(|err| {
            TuliproxError::ConfigInput(format!(
                "Malformed provider URL {}: {}",
                sanitize_sensitive_info(url),
                sanitize_sensitive_info(&err.to_string())
            ))
        })?;

        provider_configs.iter().find(|p| p.name.as_ref() == host).cloned().ok_or_else(|| {
            TuliproxError::ConfigInput(format!(
                "Failed to resolve provider config for {}",
                sanitize_sensitive_info(url)
            ))
        })
    }

    fn prepare_aliases(
        &mut self,
        provider_configs: &[Arc<ConfigProvider>],
        used_provider_configs: &mut Vec<Arc<ConfigProvider>>,
    ) -> Result<(), TuliproxError> {
        if let Some(aliases) = &mut self.aliases {
            for alias in aliases {
                if is_input_expired(alias.exp_date) {
                    warn!(
                        "Account {} expired for provider: {}",
                        alias.username.as_ref().map_or("?", |s| s.as_str()),
                        alias.name
                    );
                    alias.enabled = false;
                }

                if alias.url.starts_with(PROVIDER_SCHEME_PREFIX) {
                    let provider_cfg = Self::resolve_provider_config(&alias.url, provider_configs)?;
                    if !used_provider_configs.iter().any(|p| p.name == provider_cfg.name) {
                        used_provider_configs.push(provider_cfg);
                    }
                }
            }
        }

        Ok(())
    }

    fn apply_expiration(&mut self) {
        if is_input_expired(self.exp_date) {
            warn!("Account {} expired for provider: {}", self.username.as_ref().map_or("?", |s| s.as_str()), self.name);
            // Expiry stays derived from `exp_date`, so a fetched renewal unblocks without reload.
            let usable_alias =
                self.aliases.iter().flatten().any(|alias| alias.enabled && !is_input_expired(alias.exp_date));
            if !usable_alias && std::mem::replace(&mut self.enabled, false) {
                self.disabled_by_expiry = true;
            }
        }
    }

    #[inline]
    pub fn get_download_input_type(&self) -> InputType { self.input_type }

    pub fn resolve_staged_download_type(&mut self) {
        self.input_type = self.staged_type.input_type();

        // For m3u inputs credentials may live in the URL itself.
        let (username, password) = get_credentials_from_url_str(&self.url);
        if username.is_some() {
            self.username = username;
        }
        if password.is_some() {
            self.password = password;
        }
    }

    #[inline]
    pub fn has_flag(&self, flag: ConfigInputFlags) -> bool { self.has_flag_or(flag, false) }

    #[inline]
    /// Returns `default` when `self.options` is `None`; unlike `has_flag`, which returns
    /// `false` for missing options. For `ConfigInput::default()` without `prepare()`, use
    /// this `_or` variant when an explicit fallback is required.
    pub fn has_flag_or(&self, flag: ConfigInputFlags, default: bool) -> bool {
        self.options.as_ref().map_or(default, |o| o.has_flag(flag))
    }

    #[inline]
    pub fn has_any_flags(&self, flags: ConfigInputFlagsSet) -> bool { self.has_any_flags_or(flags, false) }

    #[inline]
    /// Returns `default` when `self.options` is `None`; unlike `has_any_flags`, which returns
    /// `false` for missing options. For `ConfigInput::default()` without `prepare()`, use
    /// this `_or` variant when an explicit fallback is required.
    pub fn has_any_flags_or(&self, flags: ConfigInputFlagsSet, default: bool) -> bool {
        self.options.as_ref().map_or(default, |o| o.has_any_flags(flags))
    }

    #[inline]
    pub fn has_all_flags(&self, flags: ConfigInputFlagsSet) -> bool { self.has_all_flags_or(flags, false) }

    #[inline]
    /// Returns `default` when `self.options` is `None`; unlike `has_all_flags`, which returns
    /// `false` for missing options. For `ConfigInput::default()` without `prepare()`,
    /// prefer this `_or` variant when an explicit fallback is required.
    pub fn has_all_flags_or(&self, flags: ConfigInputFlagsSet, default: bool) -> bool {
        self.options.as_ref().map_or(default, |o| o.has_all_flags(flags))
    }

    fn prepare_media_server_input(&self) -> Result<(), TuliproxError> {
        if !self.input_type.is_media_server() {
            return Ok(());
        }

        let trimmed_url = self.url.trim();
        MediaServerCommonsValidation {
            trimmed_url,
            name: &self.name,
            has_aliases: self.aliases.as_ref().is_some_and(|aliases| !aliases.is_empty()),
            has_epg: self.epg.is_some(),
            has_panel_api: self.panel_api.is_some(),
            has_provider_definitions: self.provider_configs.as_ref().is_some_and(|providers| !providers.is_empty()),
        }
        .validate()?;
        let Some(media_server) = self.media_server.as_ref() else {
            return Err(TuliproxError::ConfigInput(format!(
                "media_server configuration is mandatory for input type {} (input: {})",
                self.input_type, self.name
            )));
        };
        if media_server.libraries.is_empty() {
            return Err(TuliproxError::ConfigInput(format!(
                "media-server input requires at least one selected library (input: {})",
                self.name
            )));
        }
        if media_server.libraries.iter().any(MediaServerLibrarySelector::is_empty) {
            return Err(TuliproxError::ConfigInput(format!(
                "media_server library selectors must not be empty (input: {})",
                self.name
            )));
        }
        if media_server.catalog.page_size == 0 {
            return Err(TuliproxError::ConfigInput(format!(
                "media server catalog page_size must be greater than zero (input: {})",
                self.name
            )));
        }
        MediaServerSpecificValidation {
            input_type: self.input_type,
            name: &self.name,
            trimmed_url,
            has_login: self.username.as_ref().is_some_and(|u| !u.trim().is_empty())
                && self.password.as_ref().is_some_and(|p| !p.trim().is_empty()),
            has_emby_jellyfin_auth: media_server.has_any_emby_jellyfin_auth(),
            has_plex_account_token: is_non_blank_optional_string(&media_server.account_token),
            has_plex_server_selector: media_server.has_plex_server_selector(),
            has_plex_token: is_non_blank_optional_string(&media_server.token),
        }
        .validate()?;

        Ok(())
    }

    /// No main URL or credentials, only aliases: the first enabled alias becomes the main account.
    fn is_inline_batch(&self) -> bool {
        self.url.trim().is_empty()
            && self.username.as_deref().is_none_or(|value| value.trim().is_empty())
            && self.password.as_deref().is_none_or(|value| value.trim().is_empty())
            && self.aliases.as_ref().is_some_and(|aliases| !aliases.is_empty())
    }

    pub fn prepare(&mut self, provider_configs: &[Arc<ConfigProvider>]) -> Result<Option<PathBuf>, TuliproxError> {
        // Defensive fallback: From<&ConfigInputDto> for ConfigInput sets options, but ConfigInput can
        // still be built via Default::default(), batch/internal/test paths, so prepare() normalizes
        // missing options with ConfigInputOptions::defaults().
        if self.options.is_none() {
            self.options = Some(ConfigInputOptions::defaults().clone());
        }
        if !self.account_disabled {
            self.account_disabled_reason = None;
        }
        if let Some(aliases) = self.aliases.as_mut() {
            for alias in aliases {
                if alias.enabled {
                    alias.account_disabled_reason = None;
                }
            }
        }

        // For batch definitions, validate root URL/credentials before alias promotion in prepare_batch().
        // An inline batch (no main URL, aliases only) has no root account to validate.
        if self.enabled && self.input_type.is_batch() && !self.is_inline_batch() {
            check_input_credentials!(self, self.input_type, false, false);
            check_input_connections!(self, self.input_type, false);
        }

        let mut used_provider_configs: Vec<Arc<ConfigProvider>> = vec![];
        let batch_file_path = self.prepare_batch();
        self.name = self.name.trim().intern();

        if self.enabled {
            self.prepare_media_server_input()?;
        }

        if self.url.starts_with(PROVIDER_SCHEME_PREFIX) {
            let provider_cfg = Self::resolve_provider_config(&self.url, provider_configs)?;
            used_provider_configs.push(provider_cfg);
        }

        if let Some(name) = self.playback_provider.as_deref() {
            let provider_cfg = provider_configs.iter().find(|p| p.name.as_ref() == name).cloned().ok_or_else(|| {
                TuliproxError::ConfigInput(format!("playback_provider '{name}' is not defined (input: {})", self.name))
            })?;
            if !used_provider_configs.iter().any(|p| p.name == provider_cfg.name) {
                used_provider_configs.push(provider_cfg);
            }
        }

        if self.enabled {
            check_input_credentials!(self, self.input_type, false, false);
            check_input_connections!(self, self.input_type, false);
            self.apply_expiration();
            self.prepare_aliases(provider_configs, &mut used_provider_configs)?;

            if !used_provider_configs.is_empty() {
                self.provider_configs = Some(used_provider_configs);
            }

            if let Some(panel_api) = &mut self.panel_api {
                panel_api.prepare()?;
            }
        }
        Ok(batch_file_path)
    }

    pub fn get_user_info(&self) -> Option<InputUserInfo> {
        InputUserInfo::new(self.input_type, self.username.as_deref(), self.password.as_deref(), &self.url)
    }

    /// The account of this input that `url` requests: `Some(Some(name))` for an alias,
    /// `Some(None)` for the root account and `None` for a URL that matches no account.
    ///
    /// Accounts can share a base URL and differ only in their credentials, so the account whose
    /// credentials the URL carries wins over a longer or shorter base shared with another account.
    #[allow(clippy::option_option)]
    pub fn matched_account_by_url<'a>(&'a self, url: &str) -> Option<Option<&'a str>> {
        let parsed = Url::parse(url).ok();
        let mut best: Option<(bool, usize, Option<&'a str>)> = None;
        let mut consider = |base: &str, username: Option<&String>, password: Option<&String>, name: Option<&'a str>| {
            if !url_is_under_account_base(
                url,
                base,
                parsed.as_ref(),
                username.map(String::as_str),
                password.map(String::as_str),
            ) {
                return;
            }
            let carries_credentials = parsed.as_ref().is_some_and(|parsed| {
                url_carries_credentials(parsed, username.map(String::as_str), password.map(String::as_str))
            });
            let candidate = (carries_credentials, base.len(), name);
            if best.is_none_or(|best| (candidate.0, candidate.1) > (best.0, best.1)) {
                best = Some(candidate);
            }
        };
        consider(&self.url, self.username.as_ref(), self.password.as_ref(), None);
        for alias in self.aliases.iter().flatten() {
            consider(&alias.url, alias.username.as_ref(), alias.password.as_ref(), Some(alias.name.as_ref()));
        }
        best.map(|(_, _, name)| name)
    }

    /// The alias of this input whose account `url` requests, or `None` for the root account and for
    /// a URL that matches no account.
    pub fn account_name_of_url<'a>(&'a self, url: &str) -> Option<&'a str> {
        self.matched_account_by_url(url).flatten()
    }

    pub fn get_matched_config_by_url<'a>(
        &'a self,
        url: &str,
    ) -> Option<(&'a str, Option<&'a String>, Option<&'a String>)> {
        match self.matched_account_by_url(url)? {
            None => Some((&self.url, self.username.as_ref(), self.password.as_ref())),
            Some(name) => {
                let alias = self.aliases.iter().flatten().find(|alias| alias.name.as_ref() == name)?;
                Some((&alias.url, alias.username.as_ref(), alias.password.as_ref()))
            }
        }
    }

    fn prepare_batch(&mut self) -> Option<PathBuf> {
        if self.input_type.is_batch() {
            let input_type = if self.input_type == InputType::M3uBatch {
                InputType::M3u
            } else if self.input_type == InputType::XtreamBatch {
                InputType::Xtream
            } else {
                InputType::Stalker
            };

            // Only a `batch://` CSV owns its accounts; an inline batch keeps them in the source file.
            self.t_batch_url = self.url.starts_with(BATCH_SCHEME_PREFIX).then(|| self.url.clone());
            self.inline_batch = self.t_batch_url.is_none();
            let file_path = self.t_batch_url.as_deref().and_then(|url| get_csv_file_path(url).ok());
            if self.enabled {
                if let Some(aliases) = self.aliases.as_mut() {
                    if !aliases.is_empty() {
                        let mut expired = false;
                        for alias in aliases.iter_mut() {
                            if is_input_expired(alias.exp_date) {
                                alias.enabled = false;
                                expired |= !alias.is_manually_disabled();
                                warn!(
                                    "Alias-Account {} expired for provider: {}",
                                    alias.username.as_ref().map_or("?", |s| s.as_str()),
                                    alias.name
                                );
                            }
                        }

                        if let Some(index) = aliases.iter().position(|alias| alias.enabled) {
                            let mut first = aliases.remove(index);
                            self.batch_promoted_alias = Some(Arc::clone(&first.name));
                            self.batch_stalker_parent = self.stalker.clone();
                            let stalker = merge_stalker_config(self.stalker.take(), first.stalker.take());
                            self.id = first.id;
                            self.username = first.username.take();
                            self.password = first.password.take();
                            self.url = first.url.trim().to_string();
                            self.max_connections = first.max_connections;
                            self.priority = first.priority;
                            self.enabled = first.enabled;
                            self.exp_date = first.exp_date;
                            self.stalker =
                                stalker.map(|cfg| cfg.with_credentials(self.username.as_ref(), self.password.as_ref()));
                            if self.name.is_empty() {
                                self.name.clone_from(&first.name);
                            }
                        } else {
                            self.enabled = false;
                            self.disabled_by_expiry = expired;
                        }
                    }
                }
            }

            self.input_type = input_type;
            file_path
        } else {
            None
        }
    }

    pub fn as_input(&self, alias: &ConfigInputAlias) -> ConfigInput {
        // After batch promotion the root carries the promoted alias's merged config. Later aliases
        // still inherit from the batch input's own config, kept apart in `batch_stalker_parent`.
        let stalker_parent =
            if self.batch_promoted_alias.is_some() { self.batch_stalker_parent.clone() } else { self.stalker.clone() };
        ConfigInput {
            id: alias.id,
            name: alias.name.clone(),
            input_type: self.input_type,
            headers: self.headers.clone(),
            url: alias.url.clone(),
            epg: self.epg.clone(),
            username: alias.username.clone(),
            password: alias.password.clone(),
            persist: self.persist.clone(),
            playback_provider: self.playback_provider.clone(),
            enabled: self.enabled,
            account_disabled: !alias.enabled,
            account_disabled_reason: alias.account_disabled_reason,
            disabled_by_expiry: false,
            sequential_group: self.sequential_group,
            options: self.options.clone(),
            media_server: self.media_server.clone(),
            aliases: None,
            priority: alias.priority,
            max_connections: alias.max_connections,
            method: self.method,
            staged_type: self.staged_type,
            staged: None,
            exp_date: alias.exp_date,
            t_batch_url: None,
            inline_batch: false,
            batch_promoted_alias: None,
            batch_stalker_parent: None,
            panel_api: self.panel_api.clone(),
            cache_duration_seconds: self.cache_duration_seconds,
            provider_configs: self.provider_configs.clone(),
            stalker: merge_stalker_config(stalker_parent, alias.stalker.clone()).map(|cfg| {
                // The alias' own credentials take precedence; fall back to
                // whatever the inherited config already carries.
                let username = alias.username.clone().or_else(|| cfg.username.clone());
                let password = alias.password.clone().or_else(|| cfg.password.clone());
                StalkerInputConfig { username, password, ..cfg }
            }),
            plugin: self.plugin.clone(),
            plugin_options: self.plugin_options.clone(),
            managed_channels: Vec::new(),
            directories: self.directories.clone(),
            radio: self.radio.clone(),
            channels: self.channels.clone(),
            clip_detection: self.clip_detection.clone(),
            origin: self.origin,
        }
    }

    pub fn account_identity(&self) -> ProviderAccountIdentity {
        ProviderAccountIdentity::new(&self.url, self.username.as_deref(), self.password.as_deref())
    }

    #[must_use]
    pub const fn is_manually_disabled(&self) -> bool {
        self.account_disabled && matches!(self.account_disabled_reason, Some(AccountDisableReason::Manual))
    }

    /// Every account of this input (root first, then aliases), with its effective enabled state.
    pub fn account_slots(&self) -> impl Iterator<Item = shared::model::InputAccountSlotDto<'_>> {
        let input_enabled = self.enabled;
        let root_account_enabled = !self.account_disabled;
        let root = shared::model::InputAccountSlotDto {
            id: self.id,
            name: &self.name,
            url: &self.url,
            username: self.username.as_deref(),
            password: self.password.as_deref(),
            priority: self.priority,
            max_connections: self.max_connections,
            exp_date: self.exp_date,
            account_enabled: root_account_enabled,
            input_enabled,
            enabled: input_enabled && root_account_enabled,
            is_root: true,
            manually_disabled: self.is_manually_disabled(),
        };
        let aliases = self.aliases.iter().flatten().map(move |alias| shared::model::InputAccountSlotDto {
            id: alias.id,
            name: &alias.name,
            url: &alias.url,
            username: alias.username.as_deref(),
            password: alias.password.as_deref(),
            priority: alias.priority,
            max_connections: alias.max_connections,
            exp_date: alias.exp_date,
            account_enabled: alias.enabled,
            input_enabled,
            enabled: input_enabled && alias.enabled,
            is_root: false,
            manually_disabled: alias.is_manually_disabled(),
        });
        std::iter::once(root).chain(aliases)
    }

    /// Expiry of the account that stays valid longest. Disabled and expired accounts and accounts
    /// without a date do not count.
    pub fn latest_valid_exp_date(&self) -> Option<i64> {
        self.account_slots()
            .filter(|slot| slot.enabled && !is_input_expired(slot.exp_date))
            .filter_map(|slot| slot.exp_date)
            .max()
    }

    /// Account used for playlist downloads: the root, or the first usable alias
    /// when the root is excluded or expired.
    pub fn playlist_account(&self) -> Option<Cow<'_, ConfigInput>> { self.playlist_accounts().next() }

    /// Accounts usable for playlist downloads, in the order they are tried: the root unless it is excluded or
    /// expired, then every enabled alias that has not expired.
    pub fn playlist_accounts(&self) -> impl Iterator<Item = Cow<'_, ConfigInput>> {
        self.account_slots().filter(|slot| slot.account_enabled && !is_input_expired(slot.exp_date)).filter_map(
            |slot| {
                if slot.is_root {
                    Some(Cow::Borrowed(self))
                } else {
                    self.alias_by_name(slot.name).map(|alias| Cow::Owned(self.as_input(alias)))
                }
            },
        )
    }

    /// The alias with the given name, enabled or not.
    pub fn alias_by_name(&self, name: &str) -> Option<&ConfigInputAlias> {
        self.aliases.iter().flatten().find(|alias| alias.name.as_ref() == name)
    }

    pub fn has_enabled_aliases(&self) -> bool {
        self.aliases.as_ref().is_some_and(|aliases| aliases.iter().any(|a| a.enabled))
    }

    pub fn get_enabled_aliases(&self) -> Option<Vec<&ConfigInputAlias>> {
        self.aliases.as_ref().and_then(|aliases| {
            let result: Vec<_> = aliases.iter().filter(|alias| alias.enabled).collect();
            if result.is_empty() {
                None
            } else {
                Some(result)
            }
        })
    }

    pub fn resolve_url<'a>(&self, url: &'a str) -> Result<Cow<'a, str>, TuliproxError> {
        if !url.starts_with(PROVIDER_SCHEME_PREFIX) {
            return Ok(Cow::Borrowed(url));
        }

        let (host, _path) = parse_provider_scheme_url_parts(url)?;

        let provider_config = self
            .provider_configs
            .as_ref()
            .and_then(|configs| configs.iter().find(|p| p.name.as_ref() == host))
            .cloned();

        if let Some(provider) = provider_config {
            let (_, resolved) = resolve_provider_scheme_url_with_provider(url, Some(provider))?;
            Ok(resolved)
        } else {
            Err(TuliproxError::ConfigInput(format!(
                "Provider config for '{}' not found in input '{}'",
                host, self.name
            )))
        }
    }

    pub fn resolve(&self) -> Result<Cow<'_, str>, TuliproxError> { self.resolve_url(&self.url) }

    pub fn get_resolve_provider(&self, url: &str) -> Option<Arc<ConfigProvider>> {
        if !url.starts_with(PROVIDER_SCHEME_PREFIX) {
            return None;
        }
        if let Some(provider) = self.provider_configs.as_ref() {
            if let Ok((host, _path)) = parse_provider_scheme_url_parts(url) {
                return provider.iter().find(|pc| pc.name.as_ref() == host).cloned();
            }
        }
        None
    }
}

macros::from_impl!(ConfigInput);
impl From<&ConfigInputDto> for ConfigInput {
    fn from(dto: &ConfigInputDto) -> Self {
        let options =
            dto.options.as_ref().map_or_else(|| ConfigInputOptions::defaults().clone(), ConfigInputOptions::from);
        Self {
            id: dto.id,
            name: dto.name.clone(),
            input_type: dto.input_type,
            headers: dto.headers.clone(),
            url: dto.url.clone(),
            epg: dto.epg.as_ref().map(EpgConfig::from),
            username: dto.username.clone(),
            password: dto.password.clone(),
            persist: dto.persist.clone(),
            enabled: dto.enabled,
            account_disabled: dto.account_disabled,
            account_disabled_reason: dto.account_disabled_reason,
            disabled_by_expiry: false,
            sequential_group: dto.sequential_group,
            options: Some(options),
            media_server: dto.media_server.as_ref().map(MediaServerInputConfig::from),
            aliases: dto.aliases.as_ref().map(|list| list.iter().map(ConfigInputAlias::from).collect()),
            priority: dto.priority,
            max_connections: dto.max_connections,
            method: dto.method,
            staged_type: dto.staged_type,
            exp_date: dto.exp_date,
            staged: dto.staged.as_ref().map(ConfigInputStaged::from),
            t_batch_url: None,
            inline_batch: false,
            batch_promoted_alias: None,
            batch_stalker_parent: None,
            panel_api: dto.panel_api.as_ref().map(PanelApiConfig::from),
            cache_duration_seconds: dto.cache_duration_seconds,
            provider_configs: None,
            playback_provider: dto.playback_provider.clone(),
            stalker: dto
                .stalker
                .as_ref()
                .map(|s| StalkerInputConfig::from(s).with_credentials(dto.username.as_ref(), dto.password.as_ref())),
            plugin: dto.plugin.clone(),
            plugin_options: shared::model::plugin_options(&dto.plugin_config),
            managed_channels: dto.managed_channels.clone(),
            directories: dto.directories.iter().map(|name| name.as_str().intern()).collect(),
            radio: dto.radio.as_ref().map(RadioInputConfig::from),
            channels: dto
                .channels
                .as_ref()
                .map(|list| TvInputConfig { channels: list.iter().map(TvChannel::from).collect() }),
            clip_detection: dto.clip_detection.as_ref().filter(|cfg| !cfg.is_empty()).map(ClipDetectionConfig::from),
            origin: InputOrigin::Configured,
        }
    }
}

impl fmt::Display for ConfigInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ConfigInput: {{")?;
        write!(f, "  id: {}", self.id)?;
        write!(f, ", name: {}", self.name)?;
        write!(f, ", input_type: {:?}", self.input_type)?;
        write!(f, ", url: {}", self.url)?;
        write!(f, ", enabled: {}", self.enabled)?;
        write!(f, ", priority: {}", self.priority)?;
        write!(f, ", max_connections: {}", self.max_connections)?;
        write!(f, ", method: {:?}", self.method)?;

        // headers, epg etc. unchanged

        write_if_some!(f, self,
            ", username: " => username,
            ", password: " => password,
            ", persist: " => persist
        );
        write!(f, " }}")?;

        Ok(())
    }
}

pub fn is_input_expired(exp_date: Option<i64>) -> bool {
    let now = Utc::now().timestamp();
    u64::try_from(now).map_or_else(|_| exp_date.is_some(), |now| is_input_expired_at(exp_date, now))
}

pub fn is_input_expired_at(exp_date: Option<i64>, now: u64) -> bool {
    exp_date.is_some_and(|timestamp| u64::try_from(timestamp).map_or(true, |timestamp| timestamp <= now))
}

/// Resolves a custom "provider://" URL using a pre-provided provider configuration.
/// If the URL does not use the custom scheme, it returns the original URL.
pub fn resolve_provider_scheme_url_with_provider(
    stream_url: &str,
    provider_config: Option<Arc<ConfigProvider>>,
) -> Result<(Option<Arc<ConfigProvider>>, Cow<'_, str>), TuliproxError> {
    resolve_provider_scheme_url_with_provider_index(stream_url, provider_config, 0)
}

pub fn resolve_provider_scheme_url_with_provider_index(
    stream_url: &str,
    provider_config: Option<Arc<ConfigProvider>>,
    provider_url_index: usize,
) -> Result<(Option<Arc<ConfigProvider>>, Cow<'_, str>), TuliproxError> {
    if !stream_url.starts_with(PROVIDER_SCHEME_PREFIX) {
        return Ok((None, Cow::Borrowed(stream_url)));
    }

    let (_host, path_and_query) = parse_provider_scheme_url_parts(stream_url)?;

    let provider = provider_config.ok_or_else(|| {
        TuliproxError::ConfigInput(format!(
            "Provider config missing for resolution of: '{}'",
            sanitize_sensitive_info(stream_url)
        ))
    })?;

    let final_url = assemble_provider_url_at_index(&provider, path_and_query, provider_url_index)?;
    Ok((Some(provider), Cow::Owned(final_url)))
}

fn assemble_provider_url_at_index(
    provider: &ConfigProvider,
    path_and_query: &str,
    provider_url_index: usize,
) -> Result<String, TuliproxError> {
    let base = provider
        .urls
        .get(provider_url_index)
        .or_else(|| provider.urls.first())
        .ok_or_else(|| TuliproxError::ConfigInput(format!("Provider '{}' has no URLs available", provider.name)))?;

    // Add http:// scheme if no scheme is present
    let base_with_scheme = if base.contains("://") { base.to_string() } else { concat_string!("http://", base) };

    let mut final_url = base_with_scheme.trim_end_matches('/').to_string();
    if !path_and_query.is_empty() {
        final_url.push_str(path_and_query);
    }
    Ok(final_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_secret_file_never_becomes_the_secret() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("signing-secret");
        let path = file.to_string_lossy().into_owned();
        assert_eq!(resolve_signing_secret(&path), "");
        std::fs::write(&file, "from-file\n").expect("write secret file");
        assert_eq!(resolve_signing_secret(&path), "from-file");
        assert_eq!(resolve_signing_secret("literal"), "literal");
    }

    #[test]
    fn plugin_input_carries_its_plugin_and_names_the_fetch_hook() {
        let mut dto = ConfigInputDto {
            name: "from-plugin".intern(),
            input_type: InputType::Plugin,
            plugin: Some("my-plugin".intern()),
            ..ConfigInputDto::default()
        };
        dto.prepare(0, false, &std::collections::HashSet::new(), None).unwrap();
        let input = ConfigInput::from(&dto);

        assert_eq!(input.input_type, InputType::Plugin);
        assert_eq!(input.plugin.as_deref(), Some("my-plugin"));
        assert_eq!(input.plugin_ref(), Some((PluginHook::FetchInput, "my-plugin")));

        let disabled = ConfigInput { enabled: false, ..input.clone() };
        assert_eq!(disabled.plugin_ref(), None, "a disabled input never runs, so it needs no plugin");
        let built_in = ConfigInput { input_type: InputType::M3u, plugin: None, ..input };
        assert_eq!(built_in.plugin_ref(), None);
    }
    #[test]
    fn a_plugin_input_flattens_its_plugin_config_into_the_request_options() {
        let mut dto = ConfigInputDto {
            name: "from-plugin".intern(),
            input_type: InputType::Plugin,
            plugin: Some("youtube-input".intern()),
            plugin_config: serde_json::Map::from_iter([
                ("mode".to_string(), serde_json::json!("live_only")),
                ("max_uploads".to_string(), serde_json::json!(5)),
                ("flag".to_string(), serde_json::json!(true)),
                ("nested".to_string(), serde_json::json!({"a": "b"})),
            ]),
            ..ConfigInputDto::default()
        };
        dto.prepare(0, false, &std::collections::HashSet::new(), None).unwrap();
        let input = ConfigInput::from(&dto);

        let mut options = input.plugin_options.clone();
        options.sort();
        assert_eq!(
            options,
            [
                ("flag".to_string(), "true".to_string()),
                ("max_uploads".to_string(), "5".to_string()),
                ("mode".to_string(), "live_only".to_string()),
                ("nested.a".to_string(), "b".to_string()),
            ],
            "a string keeps its text, anything else its JSON text, an object flattens with dots"
        );
    }

    use crate::model::ConfigProvider;
    use shared::model::{
        ConfigInputUpdateQualityDto, ConfigProviderDto, MediaServerInputConfigDto, MediaServerLibrarySelector,
        ProviderUrlSelectionPolicy, XtreamCluster,
    };
    use std::{borrow::Cow, sync::Arc};

    fn media_server_config_with_library() -> MediaServerInputConfig {
        MediaServerInputConfig::from(&MediaServerInputConfigDto {
            libraries: vec![MediaServerLibrarySelector::Name("Movies".to_string())],
            ..MediaServerInputConfigDto::default()
        })
    }

    fn media_server_input(
        input_type: InputType,
        url: &str,
        media_server: Option<MediaServerInputConfig>,
    ) -> ConfigInput {
        ConfigInput {
            name: "ms".into(),
            input_type,
            url: url.to_string(),
            media_server,
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn media_server_catalog_client_builds_each_kind() {
        let http = || MediaServerHttpClient::new(reqwest::Client::new());
        let with = |token: Option<&str>, api_key: Option<&str>| {
            Some(MediaServerInputConfig {
                token: token.map(str::to_string),
                api_key: api_key.map(str::to_string),
                ..media_server_config_with_library()
            })
        };

        let plex = media_server_input(InputType::Plex, "http://plex.example.invalid:32400", with(Some("t"), None));
        assert!(matches!(plex.media_server_catalog_client(http()), Ok(AnyMediaServerCatalogClient::Plex(_))));

        let emby = media_server_input(InputType::Emby, "http://emby.example.invalid:8096", with(Some("t"), None));
        assert!(matches!(emby.media_server_catalog_client(http()), Ok(AnyMediaServerCatalogClient::Emby(_))));

        let jellyfin =
            media_server_input(InputType::Jellyfin, "http://jf.example.invalid:8096", with(None, Some("key")));
        assert!(matches!(jellyfin.media_server_catalog_client(http()), Ok(AnyMediaServerCatalogClient::Jellyfin(_))));

        let silo = media_server_input(InputType::Silo, "http://silo.example.invalid:8096", with(None, Some("key")));
        assert!(matches!(silo.media_server_catalog_client(http()), Ok(AnyMediaServerCatalogClient::Silo(_))));
    }

    #[test]
    fn media_server_catalog_client_rejects_non_media_server_input() {
        let input = media_server_input(InputType::M3u, "http://example.invalid/list.m3u", None);

        let err = input
            .media_server_catalog_client(MediaServerHttpClient::new(reqwest::Client::new()))
            .err()
            .expect("m3u input must be rejected");

        assert_eq!(err.kind, MediaServerErrorKind::MediaServerDiscoveryFailed);
        assert!(err.to_string().contains("input is not a media-server input"), "{err}");
    }

    #[test]
    fn media_server_catalog_client_requires_media_server_block() {
        for (input_type, provider) in [
            (InputType::Plex, "plex"),
            (InputType::Emby, "emby"),
            (InputType::Jellyfin, "jellyfin"),
            (InputType::Silo, "silo"),
        ] {
            let input = media_server_input(input_type, "http://ms.example.invalid", None);

            let err = input
                .media_server_catalog_client(MediaServerHttpClient::new(reqwest::Client::new()))
                .err()
                .expect("missing media_server block must be rejected");

            assert_eq!(err.kind, MediaServerErrorKind::MediaServerDiscoveryFailed);
            assert_eq!(err.provider, Some(provider));
            assert!(err.to_string().contains("media-server input is missing media_server configuration"), "{err}");
        }
    }

    #[test]
    fn emby_client_settings_copies_login_credentials_and_media_source_flag() {
        let media_server = MediaServerInputConfig {
            token: Some("token".to_string()),
            api_key: Some("api-key".to_string()),
            user_id: Some("user-id".to_string()),
            ..media_server_config_with_library()
        };
        let mut input = media_server_input(InputType::Emby, "http://emby.example.invalid", Some(media_server.clone()));
        input.username = Some("login".to_string());
        input.password = Some("secret".to_string());

        let settings = input.emby_client_settings(&media_server);

        assert_eq!(settings.token.as_deref(), Some("token"));
        assert_eq!(settings.api_key.as_deref(), Some("api-key"));
        assert_eq!(settings.user_id.as_deref(), Some("user-id"));
        assert_eq!(settings.username.as_deref(), Some("login"));
        assert_eq!(settings.password.as_deref(), Some("secret"));
        assert_eq!(settings.libraries, media_server.libraries);
        assert!(settings.include_media_sources);

        let mut no_sources = media_server;
        no_sources.catalog.include_media_sources = false;
        assert!(!input.emby_client_settings(&no_sources).include_media_sources);
    }

    #[test]
    fn input_container_extension_sampling_is_opt_in() {
        let sampling = ContainerExtensionSamplingDto {
            enabled: true,
            max_calls_per_update: 7,
            min_interval_secs: 4,
            stop_after_refusals: 1,
        };
        let enabled = ConfigInput {
            options: Some(ConfigInputOptions {
                container_extension_sampling: sampling,
                ..ConfigInputOptions::defaults().clone()
            }),
            ..ConfigInput::default()
        };
        let configured = enabled.container_extension_sampling().expect("an enabled block is exposed");
        assert_eq!(configured.max_calls_per_update, 7);
        assert_eq!(configured.min_interval_secs, 4);
        assert_eq!(configured.stop_after_refusals, 1);

        let disabled = ConfigInput {
            options: Some(ConfigInputOptions {
                container_extension_sampling: ContainerExtensionSamplingDto::default(),
                ..ConfigInputOptions::defaults().clone()
            }),
            ..ConfigInput::default()
        };
        assert!(disabled.container_extension_sampling().is_none(), "the default block never samples");
        assert!(ConfigInput::default().container_extension_sampling().is_none(), "no options means no sampling");
    }

    #[test]
    fn input_options_conversion_carries_container_extension_sampling() {
        let dto = ConfigInputOptionsDto {
            container_extension_sampling: ContainerExtensionSamplingDto {
                enabled: true,
                max_calls_per_update: 9,
                ..ContainerExtensionSamplingDto::default()
            },
            ..ConfigInputOptionsDto::default()
        };

        assert_eq!(ConfigInputOptions::from(&dto).container_extension_sampling.max_calls_per_update, 9);
        assert!(!ConfigInputOptions::defaults().container_extension_sampling.enabled);
    }

    #[test]
    fn input_options_conversion_sets_disable_hls_streaming_flag() {
        let dto = ConfigInputOptionsDto {
            disable_hls_streaming: true,
            update_quality: ConfigInputUpdateQualityDto { live: 95, vod: 90, series: 85 },
            ..ConfigInputOptionsDto::default()
        };

        let options = ConfigInputOptions::from(&dto);

        assert!(options.has_flag(ConfigInputFlags::DisableHlsStreaming));
        assert_eq!(options.update_quality.threshold(XtreamCluster::Live), 95);
        assert_eq!(options.update_quality.threshold(XtreamCluster::Video), 90);
        assert_eq!(options.update_quality.threshold(XtreamCluster::Series), 85);
    }

    fn quality_options_dto() -> ConfigInputOptionsDto {
        ConfigInputOptionsDto {
            update_quality: ConfigInputUpdateQualityDto { live: 95, vod: 90, series: 85 },
            ..ConfigInputOptionsDto::default()
        }
    }

    fn assert_update_quality_is_preserved(input: &ConfigInput) {
        let options = input.options.as_ref().expect("runtime input options");
        assert_eq!(options.update_quality.threshold(XtreamCluster::Live), 95);
        assert_eq!(options.update_quality.threshold(XtreamCluster::Video), 90);
        assert_eq!(options.update_quality.threshold(XtreamCluster::Series), 85);
    }

    #[test]
    fn alias_conversion_inherits_update_quality() {
        let dto = ConfigInputDto {
            input_type: InputType::Xtream,
            options: Some(quality_options_dto()),
            aliases: Some(vec![ConfigInputAliasDto {
                name: "alias".into(),
                url: "https://alias.example.invalid".to_string(),
                ..ConfigInputAliasDto::default()
            }]),
            ..ConfigInputDto::default()
        };
        let input = ConfigInput::from(&dto);
        let alias = input.aliases.as_ref().and_then(|aliases| aliases.first()).expect("runtime alias");

        let alias_input = input.as_input(alias);

        assert_update_quality_is_preserved(&alias_input);
    }

    #[test]
    fn batch_conversion_preserves_update_quality_when_promoting_alias() {
        let mut input = ConfigInput::from(&ConfigInputDto {
            input_type: InputType::XtreamBatch,
            url: "batch:///tmp/aliases.csv".to_string(),
            enabled: true,
            options: Some(quality_options_dto()),
            aliases: Some(vec![ConfigInputAliasDto {
                name: "alias".into(),
                url: "https://alias.example.invalid".to_string(),
                username: Some("user".to_string()),
                password: Some("password".to_string()),
                enabled: true,
                ..ConfigInputAliasDto::default()
            }]),
            ..ConfigInputDto::default()
        });

        let _ = input.prepare_batch();

        assert_eq!(input.input_type, InputType::Xtream);
        assert_update_quality_is_preserved(&input);
    }

    #[test]
    fn staged_xtream_conversion_preserves_update_quality() {
        let mut input = ConfigInput::from(&ConfigInputDto {
            input_type: InputType::Staged,
            staged_type: StagedInputType::Xtream,
            options: Some(quality_options_dto()),
            staged: Some(ConfigInputStagedDto { for_input: Some("provider".into()), clusters: ClusterFlags::all() }),
            ..ConfigInputDto::default()
        });

        input.resolve_staged_download_type();

        assert_eq!(input.input_type, InputType::Xtream);
        assert_update_quality_is_preserved(&input);
    }

    #[test]
    fn input_options_conversion_sets_user_agent_stream_index_flag() {
        let dto = ConfigInputOptionsDto { user_agent_stream_index: true, ..ConfigInputOptionsDto::default() };

        let options = ConfigInputOptions::from(&dto);

        assert!(options.has_flag(ConfigInputFlags::UserAgentStreamIndex));
    }

    #[test]
    fn input_options_conversion_sets_flussonic_hls_audio_tracks_flag() {
        let dto = ConfigInputOptionsDto { flussonic_hls_audio_tracks: true, ..ConfigInputOptionsDto::default() };

        assert!(ConfigInputOptions::from(&dto).has_flag(ConfigInputFlags::FlussonicHlsAudioTracks));
        assert!(!ConfigInputOptions::defaults().has_flag(ConfigInputFlags::FlussonicHlsAudioTracks));
    }

    #[test]
    fn input_options_conversion_sets_provider_account_limit_flags() {
        assert!(!ConfigInputOptions::defaults().has_flag(ConfigInputFlags::AliasAccountCheck));
        assert!(!ConfigInputOptions::defaults().has_flag(ConfigInputFlags::AutoLowerMaxConnections));

        let dto = ConfigInputOptionsDto {
            alias_account_check: true,
            auto_lower_max_connections: true,
            ..ConfigInputOptionsDto::default()
        };
        let options = ConfigInputOptions::from(&dto);
        assert!(options.has_flag(ConfigInputFlags::AliasAccountCheck));
        assert!(options.has_flag(ConfigInputFlags::AutoLowerMaxConnections));
    }

    #[test]
    fn media_server_runtime_mapping_preserves_safe_defaults() {
        let dto = ConfigInputDto {
            name: "emby_media_server".into(),
            input_type: InputType::Emby,
            url: "https://media.example.invalid".to_string(),
            media_server: Some(MediaServerInputConfigDto {
                token: Some(" token ".to_string()),
                api_key: Some(" api-key ".to_string()),
                user_id: Some(" user ".to_string()),
                account_token: Some(" account-token ".to_string()),
                server_id: Some(" server ".to_string()),
                server_name: Some(" server-name ".to_string()),
                ..MediaServerInputConfigDto {
                    libraries: vec![MediaServerLibrarySelector::Name(" Movies ".to_string())],
                    ..MediaServerInputConfigDto::default()
                }
            }),
            ..ConfigInputDto::default()
        };

        let input = ConfigInput::from(&dto);
        let media_server = input.media_server.expect("media_server config should map to runtime");

        assert_eq!(media_server.libraries, vec![MediaServerLibrarySelector::Name("Movies".to_string())]);
        assert_eq!(media_server.catalog.page_size, 100);
        assert_eq!(media_server.token.as_deref(), Some("token"));
        assert_eq!(media_server.api_key.as_deref(), Some("api-key"));
        assert_eq!(media_server.user_id.as_deref(), Some("user"));
        assert_eq!(media_server.account_token.as_deref(), Some("account-token"));
        assert_eq!(media_server.server_id.as_deref(), Some("server"));
        assert_eq!(media_server.server_name.as_deref(), Some("server-name"));
    }

    #[test]
    fn prepare_accepts_plex_media_server_without_input_url() {
        let mut input = ConfigInput {
            name: "plex_media_server".into(),
            input_type: InputType::Plex,
            media_server: Some(MediaServerInputConfig {
                account_token: Some("token".to_string()),
                server_id: Some("server".to_string()),
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };

        input.prepare(&[]).expect("plex discovery config should prepare without input.url");
    }

    #[test]
    fn prepare_accepts_plex_media_server_with_direct_url_without_selector() {
        let mut input = ConfigInput {
            name: "plex_media_server".into(),
            input_type: InputType::Plex,
            url: "https://plex.example.invalid".to_string(),
            media_server: Some(MediaServerInputConfig {
                token: Some("token".to_string()),
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };

        input.prepare(&[]).expect("direct Plex URL should not require MyPlex server selector");
    }

    #[test]
    fn prepare_rejects_plex_direct_url_without_server_token() {
        let mut input = ConfigInput {
            name: "plex_media_server".into(),
            input_type: InputType::Plex,
            url: "https://plex.example.invalid".to_string(),
            media_server: Some(MediaServerInputConfig {
                account_token: Some("account-token".to_string()),
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };

        let err = input.prepare(&[]).expect_err("direct Plex URL requires the PMS server token");
        assert!(err.to_string().contains("requires media_server.token"));
    }

    #[test]
    fn prepare_rejects_plex_discovery_without_account_token() {
        let mut input = ConfigInput {
            name: "plex_media_server".into(),
            input_type: InputType::Plex,
            media_server: Some(MediaServerInputConfig {
                token: Some("server-token".to_string()),
                server_id: Some("server".to_string()),
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };

        let err = input.prepare(&[]).expect_err("Plex discovery requires the MyPlex account token");
        assert!(err.to_string().contains("requires media_server.account_token"));
    }

    #[test]
    fn prepare_rejects_emby_media_server_without_input_url() {
        let mut input = ConfigInput {
            name: "emby_media_server".into(),
            input_type: InputType::Emby,
            media_server: Some(MediaServerInputConfig {
                token: Some("token".to_string()),
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };

        let err = input.prepare(&[]).expect_err("emby media_server input should require a direct server URL");
        assert!(err.to_string().contains("url is mandatory for input type emby"));
    }

    #[test]
    fn prepare_rejects_blank_media_server_credentials_and_selectors() {
        let mut emby = ConfigInput {
            name: "emby_media_server".into(),
            input_type: InputType::Emby,
            url: "https://media.example.invalid".to_string(),
            media_server: Some(MediaServerInputConfig {
                token: Some("   ".to_string()),
                api_key: Some(String::new()),
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };
        let err = emby.prepare(&[]).expect_err("blank token/api_key should be rejected");
        assert!(err.to_string().contains("requires media_server token/api_key"));

        let mut plex = ConfigInput {
            name: "plex_media_server".into(),
            input_type: InputType::Plex,
            media_server: Some(MediaServerInputConfig {
                account_token: Some("   ".to_string()),
                server_id: Some("   ".to_string()),
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };
        let err = plex.prepare(&[]).expect_err("blank plex token should be rejected");
        assert!(err.to_string().contains("requires media_server.account_token"));
    }

    #[test]
    fn prepare_rejects_blank_media_server_library_selector() {
        let mut input = ConfigInput {
            name: "emby_media_server".into(),
            input_type: InputType::Emby,
            url: "https://media.example.invalid".to_string(),
            media_server: Some(MediaServerInputConfig {
                token: Some("token".to_string()),
                libraries: vec![MediaServerLibrarySelector::Name("   ".to_string())],
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };

        let err = input.prepare(&[]).expect_err("blank library selector should be rejected");
        assert!(err.to_string().contains("media_server library selectors must not be empty"));
    }

    #[test]
    fn prepare_accepts_media_server_max_connections_as_stream_limit() {
        let mut input = ConfigInput {
            name: "emby_media_server".into(),
            input_type: InputType::Emby,
            url: "https://media.example.invalid".to_string(),
            media_server: Some(MediaServerInputConfig {
                token: Some("token".to_string()),
                ..media_server_config_with_library()
            }),
            max_connections: 1,
            enabled: true,
            ..Default::default()
        };

        input.prepare(&[]).expect("media_server inputs reuse max_connections stream-limit semantics");
    }

    #[test]
    fn prepare_rejects_media_server_provider_url() {
        let mut input = ConfigInput {
            name: "emby_media_server".into(),
            input_type: InputType::Emby,
            url: " provider://media-server ".to_string(),
            media_server: Some(MediaServerInputConfig {
                token: Some("token".to_string()),
                ..media_server_config_with_library()
            }),
            enabled: true,
            ..Default::default()
        };

        let err = input.prepare(&[]).expect_err("media_server provider URLs should be rejected");
        assert!(err.to_string().contains("does not support batch:// or provider://"));
    }

    #[test]
    fn test_resolve_url_normal() {
        let input = ConfigInput { url: "http://example.com/stream".to_string(), ..Default::default() };
        let resolved = input.resolve_url("http://example.com/stream").unwrap();
        assert_eq!(resolved, "http://example.com/stream");
        assert!(matches!(resolved, Cow::Borrowed(_)));
    }

    #[test]
    fn test_resolve_url_provider() {
        let provider = ConfigProvider::from(&ConfigProviderDto {
            name: "myprovider".into(),
            urls: vec!["http://provider.com".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::ResumeLastWorking,
            dns: None,
        });
        let input = ConfigInput {
            name: "test_input".into(),
            provider_configs: Some(vec![Arc::new(provider)]),
            ..Default::default()
        };

        let resolved = input.resolve_url("provider://myprovider/stream").unwrap();
        assert_eq!(resolved, "http://provider.com/stream");
        assert!(matches!(resolved, Cow::Owned(_)));
    }

    #[test]
    fn test_resolve_url_provider_stream_path_requires_provider_name() {
        let provider = ConfigProvider::from(&ConfigProviderDto {
            name: "myprovider".into(),
            urls: vec!["http://provider.com".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::ResumeLastWorking,
            dns: None,
        });
        let input = ConfigInput {
            name: "test_input".into(),
            provider_configs: Some(vec![Arc::new(provider)]),
            ..Default::default()
        };

        let err = input.resolve_url("provider://live/user/pass/813294.ts").unwrap_err();

        assert!(err.to_string().contains("Provider config for 'live' not found"));
    }

    #[test]
    fn test_resolve_provider_scheme_url_starts_from_first_url_for_new_resolution() {
        let provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
            name: "myprovider".into(),
            urls: vec!["http://provider-a.example".into(), "http://provider-b.example".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::ResumeLastWorking,
            dns: None,
        }));
        let _ = provider.rotate_to_next_url_with_cycle_check(0);
        assert_eq!(provider.get_current_index(), 1);

        let (_provider, resolved) =
            resolve_provider_scheme_url_with_provider("provider://myprovider/stream", Some(Arc::clone(&provider)))
                .expect("provider url should resolve");

        assert_eq!(resolved, "http://provider-a.example/stream");
    }

    #[test]
    fn test_resolve_url_provider_missing() {
        let input = ConfigInput { name: "test_input".into(), provider_configs: Some(vec![]), ..Default::default() };

        let err = input.resolve_url("provider://myprovider/stream").unwrap_err();
        assert!(err.to_string().contains("Provider config for 'myprovider' not found"));
    }

    #[test]
    fn test_resolve_default() {
        let input = ConfigInput { url: "http://example.com/stream".to_string(), ..Default::default() };
        let resolved = input.resolve().unwrap();
        assert_eq!(resolved, "http://example.com/stream");
    }

    #[test]
    fn test_prepare_fails_on_malformed_provider_url_in_main_input() {
        let mut input = ConfigInput {
            name: "test_input".into(),
            input_type: InputType::M3u,
            url: "provider:///bad".to_string(),
            enabled: false,
            ..Default::default()
        };

        let err = input.prepare(&[]).unwrap_err();
        assert!(err.to_string().contains("Malformed provider URL"));
    }

    #[test]
    fn test_prepare_binds_playback_provider_for_non_provider_url_input() {
        let provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
            name: "cdn".into(),
            urls: vec!["http://cdn.example.com".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::ResumeLastWorking,
            dns: None,
        }));
        let mut input = ConfigInput {
            name: "test_input".into(),
            input_type: InputType::M3u,
            url: "http://playlist.example.com/list.m3u".to_string(),
            enabled: true,
            playback_provider: Some("cdn".to_string()),
            ..Default::default()
        };

        input.prepare(&[Arc::clone(&provider)]).unwrap();

        let resolved = input.resolve_url("provider://cdn/ChannelA/mono.m3u8").unwrap();
        assert_eq!(resolved, "http://cdn.example.com/ChannelA/mono.m3u8");
        assert!(input.get_resolve_provider("provider://cdn/x").is_some());
    }

    #[test]
    fn test_prepare_fails_on_unknown_playback_provider() {
        let mut input = ConfigInput {
            name: "test_input".into(),
            input_type: InputType::M3u,
            url: "http://playlist.example.com/list.m3u".to_string(),
            enabled: true,
            playback_provider: Some("cdn".to_string()),
            ..Default::default()
        };

        let err = input.prepare(&[]).unwrap_err();
        assert!(err.to_string().contains("playback_provider 'cdn' is not defined"));
    }

    #[test]
    fn test_prepare_fails_on_malformed_provider_url_in_alias() {
        let mut input = ConfigInput {
            name: "test_input".into(),
            input_type: InputType::M3u,
            url: "http://example.com/playlist.m3u".to_string(),
            enabled: true,
            aliases: Some(vec![ConfigInputAlias {
                id: 1,
                name: "alias".into(),
                url: "provider:///bad".to_string(),
                username: None,
                password: None,
                priority: 0,
                max_connections: 0,
                exp_date: None,
                enabled: true,
                stalker: None,
                account_disabled_reason: None,
            }]),
            ..Default::default()
        };

        let err = input.prepare(&[]).unwrap_err();
        assert!(err.to_string().contains("Malformed provider URL"));
    }

    #[test]
    fn alias_input_keeps_its_own_expiry_and_slots_list_root_first() {
        let alias = ConfigInputAlias {
            id: 7,
            name: "alias".into(),
            url: "http://alias.example.com/playlist.m3u".to_string(),
            username: Some("u".to_string()),
            password: Some("p".to_string()),
            priority: 3,
            max_connections: 2,
            exp_date: Some(4_102_444_800),
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        };
        let input = ConfigInput {
            id: 1,
            name: "root".into(),
            input_type: InputType::M3u,
            url: "http://example.com/playlist.m3u".to_string(),
            enabled: true,
            exp_date: Some(1),
            aliases: Some(vec![alias.clone()]),
            ..Default::default()
        };

        let as_alias = input.as_input(&alias);
        assert_eq!(as_alias.exp_date, Some(4_102_444_800), "alias expiry must not be dropped");
        assert!(!as_alias.account_disabled);

        let slots: Vec<_> = input.account_slots().collect();
        assert_eq!(slots.len(), 2);
        assert!(slots[0].is_root);
        assert_eq!(slots[1].name.as_ref(), "alias");
        assert!(!slots[1].is_root && slots[1].enabled);
        assert_eq!(slots[1].exp_date, Some(4_102_444_800));
    }

    #[test]
    fn playlist_account_falls_back_to_first_usable_alias() {
        let alias = |id, name: &str, enabled| ConfigInputAlias {
            id,
            name: name.into(),
            url: format!("http://{name}.example.com/playlist.m3u"),
            username: None,
            password: None,
            priority: 0,
            max_connections: 0,
            exp_date: None,
            enabled,
            stalker: None,
            account_disabled_reason: None,
        };
        let mut input = ConfigInput {
            name: "root".into(),
            input_type: InputType::M3u,
            url: "http://example.com/playlist.m3u".to_string(),
            enabled: true,
            aliases: Some(vec![alias(1, "disabled", false), alias(2, "usable", true)]),
            ..Default::default()
        };
        assert!(matches!(input.playlist_account(), Some(Cow::Borrowed(_))));
        input.exp_date = Some(1);
        assert_eq!(input.playlist_account().map(|account| account.name.to_string()).as_deref(), Some("usable"));
        input.exp_date = None;
        input.account_disabled = true;
        input.aliases = Some(vec![alias(1, "disabled", false)]);
        assert!(input.playlist_account().is_none());
    }

    #[test]
    fn playlist_accounts_follow_each_account_flag_not_the_input_flag() {
        let alias = ConfigInputAlias {
            id: 2,
            name: "alias".into(),
            url: "http://alias.example.com/playlist.m3u".to_string(),
            username: None,
            password: None,
            priority: 0,
            max_connections: 0,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        };
        let input = ConfigInput {
            name: "root".into(),
            input_type: InputType::M3u,
            url: "http://example.com/playlist.m3u".to_string(),
            enabled: false,
            aliases: Some(vec![alias]),
            ..Default::default()
        };
        // Pinned behavior: a disabled input does not hide its own accounts from playlist downloads.
        let names: Vec<_> = input.playlist_accounts().map(|account| account.name.to_string()).collect();
        assert_eq!(names, vec!["root", "alias"]);
    }

    #[test]
    fn playlist_accounts_list_the_root_then_every_usable_alias_in_order() {
        let alias = |id, name: &str, enabled, exp_date| ConfigInputAlias {
            id,
            name: name.into(),
            url: format!("http://{name}.example.com"),
            username: None,
            password: None,
            priority: 0,
            max_connections: 0,
            exp_date,
            enabled,
            stalker: None,
            account_disabled_reason: None,
        };
        let mut input = ConfigInput {
            name: "root".into(),
            input_type: InputType::Xtream,
            url: "http://example.com".to_string(),
            enabled: true,
            aliases: Some(vec![
                alias(1, "first", true, None),
                alias(2, "disabled", false, None),
                alias(3, "expired", true, Some(1)),
                alias(4, "second", true, None),
            ]),
            ..Default::default()
        };
        let names =
            |input: &ConfigInput| input.playlist_accounts().map(|account| account.name.to_string()).collect::<Vec<_>>();
        assert_eq!(names(&input), ["root", "first", "second"]);
        input.account_disabled = true;
        assert_eq!(names(&input), ["first", "second"]);
        input.account_disabled = false;
        input.exp_date = Some(1);
        assert_eq!(names(&input), ["first", "second"]);
    }

    #[test]
    fn latest_valid_exp_date_ignores_disabled_expired_and_undated_accounts() {
        let alias = |id, enabled, exp_date| ConfigInputAlias {
            exp_date,
            enabled,
            ..alias_account(id, &format!("alias-{id}"), "http://example.com", "user", "pass")
        };
        let mut input = ConfigInput {
            enabled: true,
            exp_date: Some(4_000_000_000),
            aliases: Some(vec![
                alias(1, true, Some(4_000_000_100)),
                alias(2, false, Some(4_000_000_200)),
                alias(3, true, None),
                alias(4, true, Some(1)),
            ]),
            ..ConfigInput::default()
        };
        assert_eq!(input.latest_valid_exp_date(), Some(4_000_000_100));

        input.aliases = None;
        assert_eq!(input.latest_valid_exp_date(), Some(4_000_000_000));
        input.exp_date = Some(1);
        assert_eq!(input.latest_valid_exp_date(), None, "an expired account has no valid date");
        input.exp_date = Some(4_000_000_000);
        input.enabled = false;
        assert_eq!(input.latest_valid_exp_date(), None, "a disabled input does not count");
    }

    fn alias_account(id: u16, name: &str, url: &str, username: &str, password: &str) -> ConfigInputAlias {
        ConfigInputAlias {
            id,
            name: name.into(),
            url: url.to_string(),
            username: Some(username.to_string()),
            password: Some(password.to_string()),
            priority: 0,
            max_connections: 0,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }
    }

    #[test]
    fn an_alias_credential_with_encoded_characters_selects_the_alias() {
        let input = ConfigInput {
            name: "root".into(),
            url: "http://provider.example".to_string(),
            username: Some("root".to_string()),
            password: Some("root-pw".to_string()),
            aliases: Some(vec![alias_account(2, "alias", "http://provider.example", "sub 2", "p q")]),
            ..Default::default()
        };

        let url = "http://provider.example/movie/sub 2/p q/1.mp4";
        assert_eq!(
            input.account_name_of_url(url),
            Some("alias"),
            "a url whose encoded path segments carry the alias credentials belongs to the alias"
        );
    }

    #[test]
    fn an_auto_epg_url_of_an_alias_with_a_stored_query_selects_the_alias() {
        let input = ConfigInput {
            name: "root".into(),
            url: "http://root.example".to_string(),
            username: Some("root".to_string()),
            password: Some("root-pw".to_string()),
            aliases: Some(vec![alias_account(2, "alias", "http://alias.example?username=b&password=q", "b", "q")]),
            ..Default::default()
        };

        let url = "http://alias.example/xmltv.php?username=b&password=q";
        assert_eq!(
            input.account_name_of_url(url),
            Some("alias"),
            "the automatic EPG url drops the stored query, so the account base has to match without it"
        );
    }

    #[test]
    fn expired_root_with_aliases_is_not_persistently_disabled() -> Result<(), TuliproxError> {
        let mut input = ConfigInput {
            name: "root".into(),
            input_type: InputType::M3u,
            url: "http://example.com/playlist.m3u".to_string(),
            enabled: true,
            exp_date: Some(1),
            aliases: Some(vec![ConfigInputAlias {
                id: 1,
                name: "alias".into(),
                url: "http://alias.example.com/playlist.m3u".to_string(),
                username: None,
                password: None,
                priority: 0,
                max_connections: 0,
                exp_date: None,
                enabled: true,
                stalker: None,
                account_disabled_reason: None,
            }]),
            ..Default::default()
        };

        input.prepare(&[])?;
        assert!(input.enabled);
        assert!(!input.account_disabled);
        Ok(())
    }

    #[test]
    fn a_batch_notes_when_its_accounts_expired() {
        for (reason, exp_date, noted) in [
            (None, Some(1), true),
            (Some(AccountDisableReason::Manual), Some(1), false),
            (Some(AccountDisableReason::Manual), None, false),
        ] {
            let mut input = ConfigInput {
                input_type: InputType::M3uBatch,
                enabled: true,
                aliases: Some(vec![ConfigInputAlias {
                    id: 1,
                    name: Arc::from("alias"),
                    url: "http://alias.example".to_string(),
                    username: None,
                    password: None,
                    priority: 0,
                    max_connections: 0,
                    exp_date,
                    enabled: reason.is_none(),
                    stalker: None,
                    account_disabled_reason: reason,
                }]),
                ..ConfigInput::default()
            };
            let _ = input.prepare_batch();
            assert!(!input.enabled);
            assert_eq!(input.disabled_by_expiry, noted, "{reason:?} {exp_date:?}");
        }
    }

    #[test]
    fn expired_root_requires_a_usable_alias() {
        for (enabled, exp_date, usable) in
            [(true, Some(1), false), (false, None, false), (true, None, true), (true, Some(i64::MAX), true)]
        {
            let mut input = ConfigInput {
                enabled: true,
                exp_date: Some(1),
                aliases: Some(vec![ConfigInputAlias {
                    id: 1,
                    name: Arc::from("alias"),
                    url: "http://alias.example".to_string(),
                    username: None,
                    password: None,
                    priority: 0,
                    max_connections: 0,
                    exp_date,
                    enabled,
                    stalker: None,
                    account_disabled_reason: None,
                }]),
                ..ConfigInput::default()
            };
            input.apply_expiration();
            assert_eq!(input.enabled, usable);
            assert_eq!(input.disabled_by_expiry, !usable);
            assert!(!input.account_disabled);
        }
    }

    #[test]
    fn test_get_download_input_type_returns_input_type() {
        let input = ConfigInput { input_type: InputType::Xtream, ..Default::default() };
        assert_eq!(input.get_download_input_type(), InputType::Xtream);
    }

    #[test]
    fn test_resolve_staged_download_type_does_not_inherit_provider_connection_profile() {
        let mut staged = ConfigInput {
            name: "staged_a".into(),
            input_type: InputType::Staged,
            url: "http://staged.example".to_string(),
            ..Default::default()
        };

        staged.resolve_staged_download_type();

        assert_eq!(staged.input_type, InputType::M3u);
        assert_eq!(staged.username, None);
        assert_eq!(staged.password, None);
        assert!(staged.headers.is_empty());
        assert!(InputFetchMethod::is_default(&staged.method));
        assert_eq!(staged.url, "http://staged.example");
    }

    #[test]
    fn test_resolve_staged_download_type_preserves_xtream_staged_type() {
        let mut staged = ConfigInput {
            name: "staged_a".into(),
            input_type: InputType::Staged,
            staged_type: StagedInputType::Xtream,
            url: "http://staged.example".to_string(),
            ..Default::default()
        };

        staged.resolve_staged_download_type();

        assert_eq!(staged.input_type, InputType::Xtream);
    }

    #[test]
    fn test_resolve_staged_download_type_keeps_own_credentials() {
        let mut staged = ConfigInput {
            name: "staged_a".into(),
            input_type: InputType::Staged,
            url: "http://staged.example".to_string(),
            username: Some("own_user".to_string()),
            password: Some("own_pass".to_string()),
            ..Default::default()
        };

        staged.resolve_staged_download_type();

        assert_eq!(staged.username.as_deref(), Some("own_user"));
        assert_eq!(staged.password.as_deref(), Some("own_pass"));
    }

    #[test]
    fn test_resolve_staged_download_type_m3u_extracts_url_credentials() {
        let mut staged = ConfigInput {
            name: "staged_a".into(),
            input_type: InputType::Staged,
            url: "http://staged.example/get.php?username=urluser&password=urlpass".to_string(),
            ..Default::default()
        };

        staged.resolve_staged_download_type();

        assert_eq!(staged.input_type, InputType::M3u);
        assert_eq!(staged.username.as_deref(), Some("urluser"));
        assert_eq!(staged.password.as_deref(), Some("urlpass"));
    }

    #[test]
    fn test_prepare_inline_xtream_batch_promotes_first_alias() {
        let mut input = ConfigInput {
            name: "xtream_batch_missing_root_url".into(),
            input_type: InputType::XtreamBatch,
            url: String::new(),
            enabled: true,
            aliases: Some(vec![ConfigInputAlias {
                id: 1,
                name: "alias".into(),
                url: "http://alias.example".to_string(),
                username: Some("alias_user".to_string()),
                password: Some("alias_pass".to_string()),
                priority: 0,
                max_connections: 0,
                exp_date: None,
                enabled: true,
                stalker: None,
                account_disabled_reason: None,
            }]),
            ..Default::default()
        };

        // No main URL or credentials: an inline batch whose first enabled alias becomes the main account.
        let batch_file = input.prepare(&[]).expect("an inline batch prepares from its aliases");
        assert!(batch_file.is_none());
        assert!(input.t_batch_url.is_none(), "inline batch accounts live in the source file, not in a CSV");
        assert_eq!(input.playlist_update_input_type(), InputType::XtreamBatch);
        assert_eq!(input.url, "http://alias.example");
        assert_eq!(input.username.as_deref(), Some("alias_user"));
        assert_eq!(input.password.as_deref(), Some("alias_pass"));
    }

    #[test]
    fn test_prepare_xtream_batch_requires_root_credentials_for_non_batch_url() {
        let mut input = ConfigInput {
            name: "xtream_batch_missing_root_creds".into(),
            input_type: InputType::XtreamBatch,
            url: "http://root.example".to_string(),
            enabled: true,
            aliases: Some(vec![ConfigInputAlias {
                id: 1,
                name: "alias".into(),
                url: "http://alias.example".to_string(),
                username: Some("alias_user".to_string()),
                password: Some("alias_pass".to_string()),
                priority: 0,
                max_connections: 0,
                exp_date: None,
                enabled: true,
                stalker: None,
                account_disabled_reason: None,
            }]),
            ..Default::default()
        };

        let err = input.prepare(&[]).expect_err("prepare must require root credentials for non-batch xtream-batch URL");
        assert!(err.to_string().contains("xtream-batch without batch:// URL"), "Error: {err}");
        assert!(err.to_string().contains("xtream_batch_missing_root_creds"), "Error: {err}");
    }

    #[test]
    fn test_prepare_xtream_batch_rejects_root_credentials_for_batch_url() {
        let mut input = ConfigInput {
            name: "xtream_batch_root_creds_not_allowed".into(),
            input_type: InputType::XtreamBatch,
            url: "batch:///tmp/aliases.csv".to_string(),
            username: Some("root_user".to_string()),
            password: Some("root_pass".to_string()),
            enabled: true,
            ..Default::default()
        };

        let err = input.prepare(&[]).expect_err("prepare must reject root credentials for batch:// xtream-batch URL");
        assert!(err.to_string().contains("with batch:// URL should not define username or password"), "Error: {err}");
        assert!(err.to_string().contains("xtream_batch_root_creds_not_allowed"), "Error: {err}");
    }

    #[test]
    fn stalker_alias_explicit_default_preset_overrides_a_non_default_parent() {
        let parent = ConfigInput {
            input_type: InputType::StalkerBatch,
            stalker: Some(StalkerInputConfig { mag_preset: StalkerMagPreset::MinistraModern, ..Default::default() }),
            ..Default::default()
        };
        let alias = ConfigInputAlias {
            id: 1,
            name: "alias".into(),
            url: "http://portal.example".to_string(),
            username: Some("user".to_string()),
            password: Some("password".to_string()),
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            account_disabled_reason: None,
            stalker: Some(StalkerInputConfig {
                mag_preset: StalkerMagPreset::default(),
                explicit_presets: shared::model::StalkerExplicitPresetsDto { mag_preset: true, ..Default::default() },
                ..Default::default()
            }),
        };
        let stalker = parent.as_input(&alias).stalker.expect("stalker config");
        assert_eq!(stalker.mag_preset, StalkerMagPreset::default(), "explicit default wins over the parent");
    }

    #[test]
    fn stalker_yaml_alias_explicit_default_mag_preset_overrides_parent() {
        let dto: ConfigInputAliasDto = shared::utils::yaml_from_str(
            "name: alias\nurl: http://portal.example\nusername: user\npassword: password\nstalker:\n  mag_preset: generic_safe\n",
        )
        .expect("alias yaml");
        let alias = ConfigInputAlias::from(&dto);
        let parent = ConfigInput {
            input_type: InputType::StalkerBatch,
            stalker: Some(StalkerInputConfig { mag_preset: StalkerMagPreset::Mag254Strict, ..Default::default() }),
            ..Default::default()
        };
        let stalker = parent.as_input(&alias).stalker.expect("stalker config");
        assert_eq!(stalker.mag_preset, StalkerMagPreset::GenericSafe, "explicit default wins over the parent");
    }

    #[test]
    fn stalker_batch_second_alias_inherits_batch_preset_not_promoted_alias() {
        let alias = |id: u16, name: &str, stalker: Option<StalkerInputConfig>| ConfigInputAlias {
            id,
            name: name.into(),
            url: "http://portal.example".to_string(),
            username: Some("user".to_string()),
            password: Some("password".to_string()),
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker,
            account_disabled_reason: None,
        };
        let mut input = ConfigInput {
            input_type: InputType::StalkerBatch,
            url: "batch:///tmp/stalker.csv".to_string(),
            enabled: true,
            stalker: Some(StalkerInputConfig { auth_mode: StalkerAuthMode::MacOnly, ..Default::default() }),
            aliases: Some(vec![
                alias(
                    1,
                    "first",
                    Some(StalkerInputConfig { auth_mode: StalkerAuthMode::CredentialsOnly, ..Default::default() }),
                ),
                alias(
                    2,
                    "second",
                    Some(StalkerInputConfig {
                        device: Some(StalkerDeviceProfile {
                            mac_address: Some("00:1A:79:00:00:02".to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                ),
            ]),
            ..Default::default()
        };

        let _ = input.prepare_batch();

        let promoted = input.stalker.as_ref().expect("promoted stalker config");
        assert_eq!(promoted.auth_mode, StalkerAuthMode::CredentialsOnly, "promoted alias keeps its own preset");
        let second = input.aliases.as_ref().expect("remaining aliases")[0].clone();
        let stalker = input.as_input(&second).stalker.expect("second alias stalker config");
        assert_eq!(stalker.auth_mode, StalkerAuthMode::MacOnly, "second alias inherits the batch preset");
        assert_eq!(stalker.device.and_then(|device| device.mac_address), Some("00:1A:79:00:00:02".to_string()));
    }

    #[test]
    fn stalker_alias_with_only_a_device_keeps_parent_presets() {
        let parent = ConfigInput {
            input_type: InputType::StalkerBatch,
            stalker: Some(StalkerInputConfig {
                auth_mode: StalkerAuthMode::MacOnly,
                mag_preset: StalkerMagPreset::MinistraModern,
                ..Default::default()
            }),
            ..Default::default()
        };
        let alias = ConfigInputAlias {
            id: 1,
            name: "alias".into(),
            url: "http://portal.example".to_string(),
            username: Some("user".to_string()),
            password: Some("password".to_string()),
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            account_disabled_reason: None,
            stalker: Some(StalkerInputConfig {
                device: Some(StalkerDeviceProfile {
                    mac_address: Some("00:1A:79:00:00:01".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        let stalker = parent.as_input(&alias).stalker.expect("stalker config");
        assert_eq!(stalker.auth_mode, StalkerAuthMode::MacOnly, "alias left auth_mode at default");
        assert_eq!(stalker.mag_preset, StalkerMagPreset::MinistraModern, "alias left mag_preset at default");
        assert_eq!(stalker.device.and_then(|d| d.mac_address), Some("00:1A:79:00:00:01".to_string()));
    }

    #[test]
    fn stalker_alias_configuration_overrides_parent() {
        let parent = ConfigInput {
            input_type: InputType::StalkerBatch,
            stalker: Some(StalkerInputConfig {
                auth_mode: StalkerAuthMode::MacOnly,
                size_caps: Some(StalkerSizeCaps { create_link_kb: 96, ..Default::default() }),
                catalog_max_pages: Some(200),
                ..Default::default()
            }),
            ..Default::default()
        };
        let alias = ConfigInputAlias {
            id: 1,
            name: "alias".into(),
            url: "http://portal.example".to_string(),
            username: Some("user".to_string()),
            password: Some("password".to_string()),
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            account_disabled_reason: None,
            stalker: Some(StalkerInputConfig { auth_mode: StalkerAuthMode::CredentialsOnly, ..Default::default() }),
        };

        let stalker = parent.as_input(&alias).stalker.expect("stalker config");
        assert_eq!(stalker.auth_mode, StalkerAuthMode::CredentialsOnly);
        assert_eq!(stalker.size_caps.map(|caps| caps.create_link_kb), Some(96));
        assert_eq!(stalker.catalog_max_pages, Some(200));
    }

    #[test]
    fn stalker_batch_promotes_first_alias_configuration() -> Result<(), TuliproxError> {
        let mut input = ConfigInput {
            input_type: InputType::StalkerBatch,
            url: "batch:///tmp/stalker.csv".to_string(),
            enabled: true,
            stalker: Some(StalkerInputConfig {
                auth_mode: StalkerAuthMode::MacOnly,
                device: Some(StalkerDeviceProfile { locale: Some("de_DE".to_string()), ..Default::default() }),
                size_caps: Some(StalkerSizeCaps { create_link_kb: 96, ..Default::default() }),
                catalog_max_pages: Some(200),
                ..Default::default()
            }),
            aliases: Some(vec![ConfigInputAlias {
                id: 7,
                name: "alias".into(),
                url: "http://portal.example/c/".to_string(),
                username: Some("user".to_string()),
                password: Some("password".to_string()),
                priority: 0,
                max_connections: 1,
                exp_date: None,
                enabled: true,
                account_disabled_reason: None,
                stalker: Some(StalkerInputConfig {
                    auth_mode: StalkerAuthMode::CredentialsOnly,
                    device: Some(StalkerDeviceProfile {
                        mac_address: Some("00:1a:79:12:34:56".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            }]),
            ..Default::default()
        };

        let _ = input.prepare_batch();

        let stalker = input
            .stalker
            .ok_or_else(|| TuliproxError::ConfigInput("missing promoted Stalker configuration".to_string()))?;
        assert_eq!(stalker.auth_mode, StalkerAuthMode::CredentialsOnly);
        assert_eq!(stalker.username.as_deref(), Some("user"));
        assert_eq!(stalker.password.as_deref(), Some("password"));
        assert_eq!(stalker.size_caps.map(|caps| caps.create_link_kb), Some(96));
        assert_eq!(stalker.catalog_max_pages, Some(200));
        let device =
            stalker.device.ok_or_else(|| TuliproxError::ConfigInput("missing merged Stalker device".to_string()))?;
        assert_eq!(device.mac_address.as_deref(), Some("00:1a:79:12:34:56"));
        assert_eq!(device.locale.as_deref(), Some("de_DE"));
        Ok(())
    }

    #[test]
    fn stalker_alias_inherits_parent_config_and_carries_alias_credentials() {
        let parent = ConfigInput {
            input_type: InputType::StalkerBatch,
            username: Some("parent_user".to_string()),
            password: Some("parent_pass".to_string()),
            stalker: Some(StalkerInputConfig {
                auth_mode: StalkerAuthMode::MacPlusCredentials,
                username: Some("parent_user".to_string()),
                password: Some("parent_pass".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let alias = ConfigInputAlias {
            id: 1,
            name: "alias".into(),
            url: "http://portal.example".to_string(),
            username: Some("alias_user".to_string()),
            password: Some("alias_pass".to_string()),
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        };

        let merged = parent.as_input(&alias).stalker.expect("inherited stalker config");
        assert_eq!(merged.auth_mode, StalkerAuthMode::MacPlusCredentials);
        assert_eq!(merged.username.as_deref(), Some("alias_user"));
        assert_eq!(merged.password.as_deref(), Some("alias_pass"));
    }

    fn device(mac: Option<&str>, serial: Option<&str>) -> StalkerDeviceProfile {
        StalkerDeviceProfile {
            mac_address: mac.map(ToString::to_string),
            serial_number: serial.map(ToString::to_string),
            ..StalkerDeviceProfile::default()
        }
    }

    #[test]
    fn stalker_alias_with_its_own_mac_does_not_take_the_identity_of_the_parent() {
        let parent = StalkerDeviceProfile {
            device_profile: Some("MAG254".to_string()),
            device_id: Some("ID1".to_string()),
            device_id2: Some("ID2".to_string()),
            signature: Some("SIG".to_string()),
            locale: Some("de_DE".to_string()),
            ..device(Some("00:1A:79:00:00:01"), Some("SN1"))
        };

        let own_mac = parent.clone().with_alias_overrides(device(Some("00:1A:79:00:00:02"), Some("SN2")));
        assert_eq!(
            own_mac,
            StalkerDeviceProfile {
                device_profile: Some("MAG254".to_string()),
                locale: Some("de_DE".to_string()),
                ..device(Some("00:1A:79:00:00:02"), Some("SN2"))
            }
        );

        let same_mac = parent.clone().with_alias_overrides(device(Some(" 00:1a:79:00:00:01 "), None));
        assert_eq!(same_mac.serial_number.as_deref(), Some("SN1"));
        assert_eq!(same_mac.signature.as_deref(), Some("SIG"));

        let no_mac = parent.clone().with_alias_overrides(device(None, None));
        assert_eq!(no_mac, parent);
    }

    #[test]
    fn stalker_fingerprint_tells_shifted_device_values_apart() {
        let config = |device_id: &str, device_id2: &str| StalkerInputConfig {
            device: Some(StalkerDeviceProfile {
                device_id: Some(device_id.to_string()),
                device_id2: Some(device_id2.to_string()),
                ..StalkerDeviceProfile::default()
            }),
            ..StalkerInputConfig::default()
        };
        let portal = "http://portal.example";
        assert_ne!(config("a:b", "c").identity_fingerprint(portal), config("a", "b:c").identity_fingerprint(portal));
        // Values without a separator keep the fingerprint their stored catalog has.
        let config = config("a", "b");
        let stored = format!(
            "{portal}|auth={:?}|preset={:?}|endpoint={:?}|pages=None|dev=:::a:b:::::|credentials={}",
            config.auth_mode,
            config.mag_preset,
            config.endpoint_preference,
            shared::utils::short_hash("\n")
        );
        assert_eq!(format!("{:016X}", config.identity_fingerprint(portal)), shared::utils::short_hash(&stored));
    }

    #[test]
    fn is_clip_matrix_evaluates_conditions_filters_and_logic() {
        let make_channel = |group: &str, title: &str| shared::model::StreamChannel {
            input_name: "provider_a".intern(),
            item_type: shared::model::PlaylistItemType::Live,
            cluster: shared::model::XtreamCluster::Live,
            group: group.intern(),
            title: title.intern(),
            url: "http://example.com/live/1.ts".intern(),
            ..Default::default()
        };
        let compile = |yaml: &str| -> ClipDetectionConfig {
            let mut dto: ConfigInputDto = serde_saphyr::from_str(yaml).expect("deserializes");
            dto.prepare(0, false, &std::collections::HashSet::new(), None).expect("prepares");
            ConfigInput::from(&dto).clip_detection.expect("clip_detection")
        };

        let ch = make_channel("Sports", "Match HD");
        let base_headers = vec![
            ("Content-Length".to_string(), "1048576".to_string()),
            ("Content-Type".to_string(), "Video/MP2T".to_string()),
            ("Server".to_string(), "nginx/1.24".to_string()),
            ("Accept-Ranges".to_string(), "bytes".to_string()),
        ];

        // Empty rules -> false
        assert!(!is_clip(&[], &ch, &base_headers, ClipPayload::Ts));

        // Content-Length max / min / missing
        let cl_cfg = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - conditions:\n        - content_length: { min: 1KB, max: 2MB }\n",
        );
        assert!(is_clip(&cl_cfg.rules, &ch, &base_headers, ClipPayload::Ts));
        assert!(is_clip(&cl_cfg.rules, &ch, &[("content-length".to_string(), "1024".to_string())], ClipPayload::Ts));
        assert!(is_clip(&cl_cfg.rules, &ch, &[("content-length".to_string(), "2097152".to_string())], ClipPayload::Ts));
        assert!(!is_clip(&cl_cfg.rules, &ch, &[("content-length".to_string(), "1023".to_string())], ClipPayload::Ts));
        assert!(!is_clip(
            &cl_cfg.rules,
            &ch,
            &[("content-length".to_string(), "2097153".to_string())],
            ClipPayload::Ts
        ));
        assert!(!is_clip(&cl_cfg.rules, &ch, &[], ClipPayload::Ts), "missing Content-Length must not match");

        // Header exact (case-insensitive name and value)
        let hdr_exact = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - conditions:\n        - header: { name: CONTENT-TYPE, value: 'video/mp2t' }\n",
        );
        assert!(is_clip(&hdr_exact.rules, &ch, &base_headers, ClipPayload::Ts));
        assert!(!is_clip(
            &hdr_exact.rules,
            &ch,
            &[("Content-Type".to_string(), "video/mp4".to_string())],
            ClipPayload::Ts
        ));

        // Header regex
        let hdr_regex = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - conditions:\n        - header: { name: server, regex: '^nginx' }\n",
        );
        assert!(is_clip(&hdr_regex.rules, &ch, &base_headers, ClipPayload::Ts));
        assert!(!is_clip(&hdr_regex.rules, &ch, &[("Server".to_string(), "apache".to_string())], ClipPayload::Ts));

        // Header present / absent
        let hdr_present = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - conditions:\n        - header: { name: accept-ranges, present: true }\n",
        );
        assert!(is_clip(&hdr_present.rules, &ch, &base_headers, ClipPayload::Ts));
        assert!(!is_clip(&hdr_present.rules, &ch, &[], ClipPayload::Ts));

        let hdr_absent = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - conditions:\n        - header: { name: x-live, present: false }\n",
        );
        assert!(is_clip(&hdr_absent.rules, &ch, &base_headers, ClipPayload::Ts));
        assert!(!is_clip(&hdr_absent.rules, &ch, &[("X-Live".to_string(), "1".to_string())], ClipPayload::Ts));

        // Payload isolated
        let payload_hls = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - conditions:\n        - payload: hls\n",
        );
        assert!(is_clip(&payload_hls.rules, &ch, &base_headers, ClipPayload::Hls));
        assert!(!is_clip(&payload_hls.rules, &ch, &base_headers, ClipPayload::Ts));
        assert!(!is_clip(&payload_hls.rules, &ch, &base_headers, ClipPayload::Other));

        // AND within one rule
        let and_cfg = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - conditions:\n        - content_length: { max: 2MB }\n        - payload: ts\n",
        );
        assert!(is_clip(&and_cfg.rules, &ch, &base_headers, ClipPayload::Ts));
        assert!(!is_clip(&and_cfg.rules, &ch, &base_headers, ClipPayload::Hls));
        assert!(!is_clip(
            &and_cfg.rules,
            &ch,
            &[("Content-Length".to_string(), "2097153".to_string())],
            ClipPayload::Ts
        ));
        assert!(!is_clip(&and_cfg.rules, &ch, &[], ClipPayload::Ts));

        // OR across rules
        let or_cfg = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - conditions:\n        - payload: hls\n    - conditions:\n        - header: { name: server, regex: '^nginx' }\n",
        );
        assert!(is_clip(&or_cfg.rules, &ch, &base_headers, ClipPayload::Ts));
        assert!(is_clip(&or_cfg.rules, &ch, &[], ClipPayload::Hls));
        assert!(!is_clip(&or_cfg.rules, &ch, &[], ClipPayload::Ts));

        // Filter match / no match
        let filter_cfg = compile(
            "name: a\ntype: m3u\nurl: http://x\nclip_detection:\n  rules:\n    - filter: 'Group ~ \"Sports\"'\n      conditions:\n        - payload: ts\n",
        );
        assert!(is_clip(&filter_cfg.rules, &ch, &base_headers, ClipPayload::Ts));
        let news_ch = make_channel("News", "Daily");
        assert!(!is_clip(&filter_cfg.rules, &news_ch, &base_headers, ClipPayload::Ts));
    }
}
