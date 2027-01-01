use super::{is_managed_channel_available, ManagedChannelsEditor};
mod clip_detection;
mod collection_groups;
mod common;
mod library;
mod m3u;
mod media_server;
mod radio;
pub(super) use media_server::media_server_flavor_label_key;
mod staged;
mod stalker;
mod tv_channel;
pub(crate) use tv_channel::TvChannelDialog;
mod xtream;

use self::{
    clip_detection::ClipDetectionForm,
    common::{InputOptionsForm, OptionsKind},
    library::LibraryInputForm,
    m3u::M3uInputForm,
    media_server::{MediaServerInputForm, MediaServerSettingsForm},
    radio::RadioInputForm,
    staged::StagedInputForm,
    stalker::{
        empty_device_form_state, stalker_options_fields, StalkerDeviceFormAction, StalkerDeviceFormState,
        StalkerDeviceInputForm, StalkerInputForm,
    },
    tv_channel::TvChannelInputForm,
    xtream::XtreamInputForm,
};
use crate::{
    app::{
        components::{
            config::HasFormData, AliasItemForm, BlockId, BlockInstance, Card, EditMode, EditorFormShell,
            EpgSmartMatchForm, EpgSourceItemForm, FormSection, IconButton, Panel, ProviderItemForm,
            SourceEditorContext, TextButton,
        },
        ConfigContext,
    },
    config_field_child, generate_form_reducer,
    hooks::use_service_context,
    html_if,
    i18n::use_translation,
};
use shared::{
    error::TuliproxError,
    model::{
        AccountDisableReason, ClipDetectionDto, ClipDetectionRuleDto, ConfigInputAliasDto, ConfigInputDto,
        ConfigInputOptionsDto, ConfigInputStagedDto, ConfigInputUpdateQualityDto, ConfigProviderDto,
        EpgSmartMatchConfigDto, EpgSourceDto, FlussonicHlsCatchup, InputFetchMethod, InputType,
        MediaServerInputConfigDto, MediaServerLibrarySelector, OnConnectErrorPolicy, PluginSummaryDto,
        ProviderUrlSelectionPolicy, StagedInputType, StalkerDeviceProfileDto, StalkerInputConfigDto,
    },
    utils::{Internable, BATCH_SCHEME_PREFIX},
};
use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    rc::Rc,
    str::FromStr,
    sync::Arc,
};
use web_sys::MouseEvent;
use yew::{
    component, html, platform::spawn_local, use_context, use_effect_with, use_mut_ref, use_reducer, use_state,
    Callback, Html, Properties, UseReducerHandle,
};

const MSG_INPUT_NAME_REQUIRED: &str = "MESSAGES.INPUT_NAME_REQUIRED";
const LABEL_NAME: &str = "LABEL.NAME";
const LABEL_DIRECTORIES: &str = "LABEL.DIRECTORIES";
const LABEL_FETCH_METHOD: &str = "LABEL.METHOD";
const LABEL_HEADERS: &str = "LABEL.HEADERS";
const LABEL_URL: &str = "LABEL.URL";
const LABEL_EPG_SOURCES: &str = "LABEL.EPG_SOURCES";
const LABEL_USERNAME: &str = "LABEL.USERNAME";
const LABEL_PASSWORD: &str = "LABEL.PASSWORD";
const LABEL_PERSIST: &str = "LABEL.PERSIST";
const LABEL_PLAYBACK_PROVIDER: &str = "LABEL.PLAYBACK_PROVIDER";
const LABEL_ENABLED: &str = "LABEL.ENABLED";
const LABEL_ACCOUNT_DISABLED: &str = "LABEL.ACCOUNT_DISABLED";
const LABEL_DISABLED: &str = "LABEL.DISABLED";
const LABEL_ALIASES: &str = "LABEL.ALIASES";
const LABEL_PRIORITY: &str = "LABEL.PRIORITY";
const LABEL_MAX_CONNECTIONS: &str = "LABEL.MAX_CONNECTIONS";
const LABEL_SEQUENTIAL_GROUP: &str = "LABEL.SEQUENTIAL_GROUP";
const LABEL_EXP_DATE: &str = "LABEL.EXP_DATE";
const LABEL_SELECTION_POLICY: &str = "LABEL.SELECTION_POLICY";
const LABEL_PROVIDER_URL_SELECTION_RESUME_LAST_WORKING: &str = "LABEL.PROVIDER_URL_SELECTION_RESUME_LAST_WORKING";
const LABEL_PROVIDER_URL_SELECTION_RESTART_FROM_FIRST: &str = "LABEL.PROVIDER_URL_SELECTION_RESTART_FROM_FIRST";
const LABEL_PROVIDER_DNS: &str = "LABEL.PROVIDER_DNS";
const LABEL_DNS_ON_CONNECT_ERROR: &str = "LABEL.DNS_ON_CONNECT_ERROR";
const LABEL_DNS_CONNECT_TRY_NEXT_IP: &str = "LABEL.DNS_CONNECT_TRY_NEXT_IP";
const LABEL_DNS_CONNECT_ROTATE_PROVIDER_URL: &str = "LABEL.DNS_CONNECT_ROTATE_PROVIDER_URL";
const LABEL_DNS_REFRESH_SECS: &str = "LABEL.DNS_REFRESH_SECS";
const LABEL_ADD_EPG_SOURCE: &str = "LABEL.ADD_EPG_SOURCE";
const LABEL_ADD_ALIAS: &str = "LABEL.ADD_ALIAS";
const LABEL_ADD_PROVIDER: &str = "LABEL.ADD_PROVIDER";
const LABEL_PROVIDERS: &str = "LABEL.PROVIDER";
const LABEL_SKIP: &str = "LABEL.SKIP";
const LABEL_LIVE: &str = "LABEL.LIVE";
const LABEL_VOD: &str = "LABEL.VOD";
const LABEL_SERIES: &str = "LABEL.SERIES";
const LABEL_XTREAM_LIVE_STREAM_USE_PREFIX: &str = "LABEL.LIVE_STREAM_USE_PREFIX";
const LABEL_XTREAM_LIVE_STREAM_WITHOUT_EXTENSION: &str = "LABEL.LIVE_STREAM_WITHOUT_EXTENSION";
const LABEL_DISABLE_HLS_STREAMING: &str = "LABEL.DISABLE_HLS_STREAMING";
const LABEL_USER_AGENT_STREAM_INDEX: &str = "LABEL.USER_AGENT_STREAM_INDEX";
const LABEL_FLUSSONIC_HLS_AUDIO_TRACKS: &str = "LABEL.FLUSSONIC_HLS_AUDIO_TRACKS";
const LABEL_PROVIDER_ACCOUNT: &str = "LABEL.PROVIDER_ACCOUNT";
const LABEL_ALIAS_ACCOUNT_CHECK: &str = "LABEL.ALIAS_ACCOUNT_CHECK";
const LABEL_AUTO_LOWER_MAX_CONNECTIONS: &str = "LABEL.AUTO_LOWER_MAX_CONNECTIONS";
const LABEL_RESOLVE_TMDB: &str = "LABEL.RESOLVE_TMDB";
const LABEL_RESOLVE: &str = "LABEL.RESOLVE";
const LABEL_PROBE: &str = "LABEL.PROBE";
const LABEL_RESOLVE_DELAY_SEC: &str = "LABEL.RESOLVE_DELAY_SEC";
const LABEL_PROBE_DELAY_SEC: &str = "LABEL.PROBE_DELAY_SEC";
const LABEL_RESOLVE_BACKGROUND: &str = "LABEL.RESOLVE_BACKGROUND";
const LABEL_RESOLVE_FILTER: &str = "LABEL.RESOLVE_FILTER";
const LABEL_PROBE_FILTER: &str = "LABEL.PROBE_FILTER";
const LABEL_PROBE_LIVE_INTERVAL_HOURS: &str = "LABEL.PROBE_LIVE_INTERVAL_HOURS";
const LABEL_PROBE_LIVE: &str = "LABEL.PROBE_LIVE";
const LABEL_PROBE_VOD: &str = "LABEL.PROBE_VOD";
const LABEL_PROBE_SERIES: &str = "LABEL.PROBE_SERIES";
const LABEL_CONTAINER_EXTENSION: &str = "LABEL.CONTAINER_EXTENSION";
const LABEL_CONTAINER_EXTENSION_SAMPLING: &str = "LABEL.CONTAINER_EXTENSION_SAMPLING";
const LABEL_CONTAINER_EXTENSION_SAMPLING_MAX_CALLS: &str = "LABEL.CONTAINER_EXTENSION_SAMPLING_MAX_CALLS";
const LABEL_CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL: &str = "LABEL.CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL";
const LABEL_CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS: &str =
    "LABEL.CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS";
const LABEL_REDIRECT_SIGNING: &str = "LABEL.REDIRECT_SIGNING";
const LABEL_REDIRECT_SIGNING_SCHEME: &str = "LABEL.REDIRECT_SIGNING_SCHEME";
const LABEL_REDIRECT_SIGNING_SECRET: &str = "LABEL.REDIRECT_SIGNING_SECRET";
const LABEL_REDIRECT_SIGNING_TTL_SECS: &str = "LABEL.REDIRECT_SIGNING_TTL_SECS";
const LABEL_REDIRECT_SIGNING_TOKEN_PARAM: &str = "LABEL.REDIRECT_SIGNING_TOKEN_PARAM";
const LABEL_REDIRECT_SIGNING_EXPIRES_PARAM: &str = "LABEL.REDIRECT_SIGNING_EXPIRES_PARAM";
const LABEL_REDIRECT_SIGNING_SIGNATURE_PARAM: &str = "LABEL.REDIRECT_SIGNING_SIGNATURE_PARAM";
const LABEL_REDIRECT_SIGNING_TEMPLATE: &str = "LABEL.REDIRECT_SIGNING_TEMPLATE";
const LABEL_REDIRECT_SIGNING_AUD: &str = "LABEL.REDIRECT_SIGNING_AUD";
const LABEL_REDIRECT_SIGNING_ISS: &str = "LABEL.REDIRECT_SIGNING_ISS";
const LABEL_REDIRECT_SIGNING_SUBJECT: &str = "LABEL.REDIRECT_SIGNING_SUBJECT";
const LABEL_REDIRECT_SIGNING_BIND_CLIENT_IP: &str = "LABEL.REDIRECT_SIGNING_BIND_CLIENT_IP";
const LABEL_RESOLVE_VOD: &str = "LABEL.RESOLVE_VOD";
const LABEL_RESOLVE_SERIES: &str = "LABEL.RESOLVE_SERIES";
const LABEL_METADATA: &str = "LABEL.METADATA";
const LABEL_UPDATE_QUALITY: &str = "LABEL.UPDATE_QUALITY";
const LABEL_CACHE_DURATION: &str = "LABEL.CACHE_DURATION";
const LABEL_MAIN: &str = "LABEL.MAIN_CONFIG";
const LABEL_OPTIONS: &str = "LABEL.OPTIONS";
const LABEL_CLIP_DETECTION: &str = "LABEL.CLIP_DETECTION";
const LABEL_EPG: &str = "LABEL.EPG";
const LABEL_ALIAS: &str = "LABEL.ALIAS";
const LABEL_MANAGED_CHANNELS: &str = "LABEL.MANAGED_CHANNELS";
const LABEL_TYPE: &str = "LABEL.TYPE";
const LABEL_CLUSTER: &str = "LABEL.CLUSTER";
const LABEL_MEDIA_SERVER: &str = "LABEL.MEDIA_SERVER";
const LABEL_LIBRARIES: &str = "LABEL.LIBRARIES";
const LABEL_COLLECTION_GROUPS: &str = "LABEL.COLLECTION_GROUPS";
const LABEL_TOKEN: &str = "LABEL.TOKEN";
const LABEL_API_KEY: &str = "LABEL.API_KEY";
const LABEL_USER_ID: &str = "LABEL.USER_ID";
const LABEL_ACCOUNT_TOKEN: &str = "LABEL.ACCOUNT_TOKEN";
const LABEL_SERVER_ID: &str = "LABEL.SERVER_ID";
const LABEL_SERVER_NAME: &str = "LABEL.SERVER_NAME";
const LABEL_PREFER_HTTPS: &str = "LABEL.PREFER_HTTPS";
const LABEL_ALLOW_RELAY: &str = "LABEL.ALLOW_RELAY";
const LABEL_CATALOG_OPTIONS: &str = "LABEL.CATALOG_OPTIONS";
const LABEL_PAGE_SIZE: &str = "LABEL.PAGE_SIZE";
const LABEL_REQUEST_DELAY_MS: &str = "LABEL.REQUEST_DELAY_MS";
const LABEL_INCLUDE_MEDIA_SOURCES: &str = "LABEL.INCLUDE_MEDIA_SOURCES";

fn input_persist_hint_key(staged_input: bool) -> &'static str {
    if staged_input {
        "INPUT_FORM.STAGED_PERSIST"
    } else {
        "INPUT_FORM.PERSIST"
    }
}

fn input_url_hint_key(simple_input: bool) -> &'static str {
    if simple_input {
        "INPUT_FORM.SIMPLE_INPUT.URL"
    } else {
        "INPUT_FORM.URL"
    }
}

fn staged_type_options() -> Rc<Vec<String>> {
    Rc::new(vec![StagedInputType::M3u.to_string(), StagedInputType::Xtream.to_string()])
}

fn staged_type_from_selection(selections: &[String]) -> StagedInputType {
    selections.first().and_then(|value| value.parse::<StagedInputType>().ok()).unwrap_or_default()
}

fn options_kind_for(input_type: InputType, staged_type: StagedInputType) -> OptionsKind {
    match input_type {
        InputType::Xtream | InputType::XtreamBatch => OptionsKind::Xtream,
        InputType::Stalker | InputType::StalkerBatch => OptionsKind::Stalker,
        InputType::Staged if staged_type == StagedInputType::Xtream => OptionsKind::Xtream,
        InputType::M3u | InputType::M3uBatch => OptionsKind::M3u,
        InputType::Staged if staged_type == StagedInputType::M3u => OptionsKind::M3u,
        InputType::Library
        | InputType::MusicLibrary
        | InputType::MusicRadio
        | InputType::TvChannel
        | InputType::Emby
        | InputType::Jellyfin
        | InputType::Silo
        | InputType::Plex
        | InputType::Staged
        | InputType::Plugin => OptionsKind::Basic,
    }
}

fn libraries_to_text(libraries: &[MediaServerLibrarySelector]) -> String {
    libraries
        .iter()
        .map(|library| match library {
            MediaServerLibrarySelector::Name(name) => name.as_str(),
            MediaServerLibrarySelector::Detailed(details) => details.name.as_deref().unwrap_or_default(),
        })
        .filter(|name| !name.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn libraries_from_text(value: &str, previous: &[MediaServerLibrarySelector]) -> Vec<MediaServerLibrarySelector> {
    value
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            previous
                .iter()
                .find(|library| match library {
                    MediaServerLibrarySelector::Name(existing) => existing.trim() == name,
                    MediaServerLibrarySelector::Detailed(details) => {
                        details.name.as_deref().is_some_and(|n| n.trim() == name)
                    }
                })
                .cloned()
                .unwrap_or_else(|| MediaServerLibrarySelector::Name(name.to_string()))
        })
        .collect()
}

fn mutate_media_server(
    current: &Option<MediaServerInputConfigDto>,
    change: impl FnOnce(&mut MediaServerInputConfigDto),
) -> Option<MediaServerInputConfigDto> {
    let mut media_server = current.clone().unwrap_or_default();
    change(&mut media_server);
    Some(media_server)
}

fn mutate_staged(
    current: &Option<ConfigInputStagedDto>,
    change: impl FnOnce(&mut ConfigInputStagedDto),
) -> Option<ConfigInputStagedDto> {
    let mut staged = current.clone().unwrap_or_default();
    change(&mut staged);
    Some(staged)
}

fn provider_url_selection_policy_label_key(policy: ProviderUrlSelectionPolicy) -> &'static str {
    match policy {
        ProviderUrlSelectionPolicy::ResumeLastWorking => LABEL_PROVIDER_URL_SELECTION_RESUME_LAST_WORKING,
        ProviderUrlSelectionPolicy::RestartFromFirst => LABEL_PROVIDER_URL_SELECTION_RESTART_FROM_FIRST,
    }
}

fn provider_dns_enabled_text(provider: &ConfigProviderDto) -> &'static str {
    if provider.dns.as_ref().is_some_and(|dns| dns.enabled) {
        LABEL_ENABLED
    } else {
        LABEL_DISABLED
    }
}

fn provider_on_connect_error_text(provider: &ConfigProviderDto) -> &'static str {
    provider.dns.as_ref().filter(|dns| dns.enabled).map_or("-", |dns| match dns.on_connect_error {
        OnConnectErrorPolicy::TryNextIp => LABEL_DNS_CONNECT_TRY_NEXT_IP,
        OnConnectErrorPolicy::RotateProviderUrl => LABEL_DNS_CONNECT_ROTATE_PROVIDER_URL,
    })
}

fn provider_refresh_secs_text(provider: &ConfigProviderDto) -> String {
    provider.dns.as_ref().filter(|dns| dns.enabled).map_or_else(|| "-".to_string(), |dns| dns.refresh_secs.to_string())
}

/// The providers shown for an input: its own providers first, with any missing global
/// providers appended; without input providers, the global list.
fn display_providers(
    input_providers: Option<&[ConfigProviderDto]>,
    global_providers: &[ConfigProviderDto],
) -> Vec<ConfigProviderDto> {
    let mut display_providers =
        input_providers.map_or_else(|| global_providers.to_vec(), <[ConfigProviderDto]>::to_vec);
    if input_providers.is_some() && !display_providers.is_empty() && !global_providers.is_empty() {
        let mut seen: HashSet<String> = display_providers.iter().map(|provider| provider.name.to_string()).collect();
        for provider in global_providers {
            if seen.insert(provider.name.to_string()) {
                display_providers.push(provider.clone());
            }
        }
    }
    display_providers
}

/// What a change of the global provider list may do: it refreshes the shown providers only
/// while the user has not edited them, so unapplied provider text survives a config change
/// that came from elsewhere.
fn providers_for_global_change(
    providers_dirty: bool,
    input_providers: Option<&[ConfigProviderDto]>,
    global_providers: &[ConfigProviderDto],
) -> Option<Vec<ConfigProviderDto>> {
    (!providers_dirty).then(|| display_providers(input_providers, global_providers))
}
const LABEL_PROVIDER: &str = "LABEL.PROVIDER";
const LABEL_LIVE_STREAMS: &str = "LABEL.LIVE_STREAMS";
const LABEL_EPG_SMART_MATCH: &str = "LABEL.EPG_SMART_MATCH";
const LABEL_EDIT_EPG_SMART_MATCH: &str = "LABEL.EDIT_EPG_SMART_MATCH";

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum InputFormPage {
    Main,
    Device,
    Options,
    ClipDetection,
    Libraries,
    Epg,
    Alias,
    Provider,
    ManagedChannels,
}

impl InputFormPage {
    const MAIN: &str = "Main";
    const DEVICE: &str = "Device";
    const OPTIONS: &str = "Options";
    const CLIP_DETECTION: &str = "ClipDetection";
    const LIBRARIES: &str = "Libraries";
    const EPG: &str = "Epg";
    const ALIAS: &str = "Alias";
    const PROVIDER: &str = "Provider";
    const MANAGED_CHANNELS: &str = "ManagedChannels";
}

impl FromStr for InputFormPage {
    type Err = TuliproxError;

    fn from_str(s: &str) -> Result<Self, TuliproxError> {
        match s {
            Self::MAIN => Ok(InputFormPage::Main),
            Self::DEVICE => Ok(InputFormPage::Device),
            Self::OPTIONS => Ok(InputFormPage::Options),
            Self::CLIP_DETECTION => Ok(InputFormPage::ClipDetection),
            Self::LIBRARIES => Ok(InputFormPage::Libraries),
            Self::EPG => Ok(InputFormPage::Epg),
            Self::ALIAS => Ok(InputFormPage::Alias),
            Self::PROVIDER => Ok(InputFormPage::Provider),
            Self::MANAGED_CHANNELS => Ok(InputFormPage::ManagedChannels),
            _ => Err(TuliproxError::Config(format!("Unknown input form page: {s}"))),
        }
    }
}

impl Display for InputFormPage {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match *self {
                InputFormPage::Main => Self::MAIN,
                InputFormPage::Device => Self::DEVICE,
                InputFormPage::Options => Self::OPTIONS,
                InputFormPage::ClipDetection => Self::CLIP_DETECTION,
                InputFormPage::Libraries => Self::LIBRARIES,
                InputFormPage::Epg => Self::EPG,
                InputFormPage::Alias => Self::ALIAS,
                InputFormPage::Provider => Self::PROVIDER,
                InputFormPage::ManagedChannels => Self::MANAGED_CHANNELS,
            }
        )
    }
}

impl Internable for InputFormPage {
    fn intern(self) -> Arc<str> {
        match self {
            Self::Main => Self::MAIN,
            Self::Device => Self::DEVICE,
            Self::Options => Self::OPTIONS,
            Self::ClipDetection => Self::CLIP_DETECTION,
            Self::Libraries => Self::LIBRARIES,
            Self::Epg => Self::EPG,
            Self::Alias => Self::ALIAS,
            Self::Provider => Self::PROVIDER,
            Self::ManagedChannels => Self::MANAGED_CHANNELS,
        }
        .intern()
    }
}

fn input_form_pages(input_type: shared::model::InputType) -> Vec<InputFormPage> {
    let mut pages = vec![InputFormPage::Main];
    if input_type.is_stalker() {
        pages.push(InputFormPage::Device);
    }
    if input_type.is_media_server() {
        pages.push(InputFormPage::Libraries);
    }
    let library_like = input_type.is_library() || input_type.is_music_radio() || input_type.is_tv_channel();
    if !library_like && !input_type.is_staged() && !input_type.is_media_server() {
        pages.push(InputFormPage::Alias);
    }
    if !library_like && !input_type.is_media_server() {
        pages.push(InputFormPage::Options);
        pages.push(InputFormPage::ClipDetection);
    }
    if !library_like && !input_type.is_staged() && !input_type.is_media_server() {
        pages.extend([InputFormPage::Epg, InputFormPage::Provider]);
    }
    if !input_type.is_staged() {
        pages.push(InputFormPage::ManagedChannels);
    }
    pages
}

fn normalize_optional_device_field(value: &mut Option<String>) {
    *value = value.take().and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    });
}

fn materialize_stalker_config(
    mut config: StalkerInputConfigDto,
    mut device: StalkerDeviceProfileDto,
) -> StalkerInputConfigDto {
    config.catalog_max_pages = config.catalog_max_pages.filter(|value| *value > 0);
    normalize_optional_device_field(&mut device.mac_address);
    normalize_optional_device_field(&mut device.device_profile);
    normalize_optional_device_field(&mut device.serial_number);
    normalize_optional_device_field(&mut device.device_id);
    normalize_optional_device_field(&mut device.device_id2);
    normalize_optional_device_field(&mut device.signature);
    normalize_optional_device_field(&mut device.timezone);
    normalize_optional_device_field(&mut device.locale);
    normalize_optional_device_field(&mut device.user_agent);
    normalize_optional_device_field(&mut device.x_user_agent);
    config.device = (!device.is_empty()).then_some(device);
    config
}

generate_form_reducer!(
    state: ConfigInputOptionsDtoFormState { form: ConfigInputOptionsDto },
    action_name: ConfigInputOptionsFormAction,
    fields {
      SkipLive => skip_live: bool,
      SkipVod => skip_vod: bool,
      SkipSeries => skip_series: bool,
      UpdateQuality => update_quality: ConfigInputUpdateQualityDto,
      XtreamLiveStreamUsePrefix => xtream_live_stream_use_prefix: bool,
      XtreamLiveStreamWithoutExtension => xtream_live_stream_without_extension: bool,
      DisableHlsStreaming => disable_hls_streaming: bool,
      FlussonicHlsCatchup => flussonic_hls_catchup: FlussonicHlsCatchup,
      FlussonicHlsCatchupMaxDurationSecs => flussonic_hls_catchup_max_duration_secs: u32,
      UserAgentStreamIndex => user_agent_stream_index: bool,
      FlussonicHlsAudioTracks => flussonic_hls_audio_tracks: bool,
      ResolveTmdb => resolve_tmdb: bool,
      ResolveBackground => resolve_background: bool,
      ResolveSeries => resolve_series: bool,
      ResolveVod => resolve_vod: bool,
      ResolveDelay => resolve_delay: u16,
      ProbeDelay => probe_delay: u16,
      ProbeLive => probe_live: bool,
      ProbeVod => probe_vod: bool,
      ProbeSeries => probe_series: bool,
      ProbeLiveIntervalHours => probe_live_interval_hours: u32,
      ResolveFilter => resolve_filter: Option<String>,
      ProbeFilter => probe_filter: Option<String>,
      StalkerBulkEpg => stalker_bulk_epg: bool,
      DefaultContainerExtension => default_container_extension: Option<String>,
      ContainerExtensionSampling => container_extension_sampling: shared::model::ContainerExtensionSamplingDto,
      SharedBurstSecs => shared_burst_secs: Option<u64>,
      RedirectSigning => redirect_signing: Option<shared::model::RedirectSigningDto>,
      AliasAccountCheck => alias_account_check: bool,
      AutoLowerMaxConnections => auto_lower_max_connections: bool,
    }
);

generate_form_reducer!(
    state: ConfigInputFormState { form: ConfigInputDto },
    action_name: ConfigInputFormAction,
    fields {
        InputType => input_type: shared::model::InputType,
        Name => name: String,
        ManagedChannels => managed_channels: Vec<shared::model::PluginRef>,
        Directories => directories: Vec<String>,
        Channels => channels: Option<Vec<shared::model::TvChannelDto>>,
        Radio => radio: Option<shared::model::RadioInputConfigDto>,
        Url => url: String,
        Username => username: Option<String>,
        Password => password: Option<String>,
        Persist => persist: Option<String>,
        PlaybackProvider => playback_provider: Option<String>,
        Enabled => enabled: bool,
        AccountDisabled => account_disabled: bool,
        Priority => priority: i16,
        MaxConnections => max_connections: u16,
        SequentialGroup => sequential_group: Option<u32>,
        Method => method: InputFetchMethod,
        StagedType => staged_type: StagedInputType,
        Staged => staged: Option<ConfigInputStagedDto>,
        MediaServer => media_server: Option<MediaServerInputConfigDto>,
        ExpDate => exp_date: Option<i64>,
        CacheDuration => cache_duration: Option<String>,
    }
);

fn apply_root_account_disabled_reason(original: Option<&ConfigInputDto>, edited: &mut ConfigInputDto) {
    let was_disabled = original.is_some_and(|input| input.account_disabled);
    edited.account_disabled_reason = AccountDisableReason::after_operator_edit(
        was_disabled,
        edited.account_disabled,
        edited.account_disabled_reason,
    );
}

#[derive(Properties, PartialEq, Clone)]
pub struct ConfigInputViewProps {
    #[prop_or_default]
    pub(crate) block_id: Option<BlockId>,
    pub(crate) input: Option<Rc<ConfigInputDto>>,
    #[prop_or(true)]
    pub(crate) allow_write: bool,
    #[prop_or_default]
    pub(crate) on_apply: Option<Callback<ConfigInputDto>>,
    #[prop_or_default]
    pub(crate) on_cancel: Option<Callback<()>>,
}

#[component]
pub fn ConfigInputView(props: &ConfigInputViewProps) -> Html {
    let translate = use_translation();
    let source_editor_ctx = use_context::<SourceEditorContext>();
    let config_ctx = use_context::<ConfigContext>();
    let global_providers = config_ctx
        .as_ref()
        .and_then(|ctx| ctx.config.as_ref())
        .and_then(|cfg| cfg.sources.provider.clone())
        .unwrap_or_default();
    // Latest global list for the reset effect, which must not depend on the whole config.
    let global_providers_latest = use_mut_ref(Vec::<ConfigProviderDto>::new);
    *global_providers_latest.borrow_mut() = global_providers.clone();
    let view_visible = use_state(|| InputFormPage::Main);

    let services = use_service_context();
    let plugins = use_state(Vec::<PluginSummaryDto>::new);
    {
        let plugins = plugins.clone();
        let services = services.clone();
        use_effect_with((), move |()| {
            spawn_local(async move {
                if let Ok(list) = services.plugins.list().await {
                    plugins.set(list);
                }
            });
        });
    }

    let handle_menu_click = {
        let active_menu = view_visible.clone();
        Callback::from(move |(name, _): (String, _)| {
            if let Ok(view_type) = InputFormPage::from_str(&name) {
                active_menu.set(view_type);
            }
        })
    };

    let input_form_state: UseReducerHandle<ConfigInputFormState> =
        use_reducer(|| ConfigInputFormState { form: ConfigInputDto::default(), modified: false });
    let input_options_state: UseReducerHandle<ConfigInputOptionsDtoFormState> =
        use_reducer(|| ConfigInputOptionsDtoFormState { form: ConfigInputOptionsDto::default(), modified: false });

    let is_staged = input_form_state.form.input_type == InputType::Staged || input_form_state.form.staged.is_some();
    let show_managed =
        !is_staged && is_managed_channel_available(&plugins, !input_form_state.form.managed_channels.is_empty());
    {
        let view_visible = view_visible.clone();
        use_effect_with(show_managed, move |show| {
            if !*show && *view_visible == InputFormPage::ManagedChannels {
                view_visible.set(InputFormPage::Main);
            }
        });
    }

    // State for EPG sources, Aliases, Headers, and Providers
    let epg_sources_state = use_state(Vec::<EpgSourceDto>::new);
    let aliases_state = use_state(Vec::<ConfigInputAliasDto>::new);
    let headers_state = use_state(HashMap::<String, String>::new);
    let clip_rules_state = use_state(Vec::<ClipDetectionRuleDto>::new);
    let providers_state = use_state(Vec::<ConfigProviderDto>::new);
    let providers_dirty_state = use_state(|| false);
    let apply_error = use_state(|| None::<&'static str>);
    let stalker_config_state = use_state(StalkerInputConfigDto::default);
    let stalker_device_state: UseReducerHandle<StalkerDeviceFormState> = use_reducer(empty_device_form_state);

    let epg_smart_match_state = use_state(|| None::<EpgSmartMatchConfigDto>);
    let show_smart_match_form_state = use_state(|| false);

    // State for showing item forms
    let show_epg_form_state = use_state(|| false);
    let show_alias_form_state = use_state(|| false);
    let show_provider_form_state = use_state(|| false);
    let edit_alias = use_state(|| None::<ConfigInputAliasDto>);
    let edit_provider = use_state(|| None::<ConfigProviderDto>);
    let edit_epg_source = use_state(|| None::<EpgSourceDto>);
    {
        let input_form_state = input_form_state.clone();
        let input_options_state = input_options_state.clone();
        let epg_sources_state = epg_sources_state.clone();
        let epg_smart_match_state = epg_smart_match_state.clone();
        let aliases_state = aliases_state.clone();
        let headers_state = headers_state.clone();
        let clip_rules_state = clip_rules_state.clone();
        let providers_state = providers_state.clone();
        let providers_dirty_state = providers_dirty_state.clone();
        let stalker_config_state = stalker_config_state.clone();
        let stalker_device_state = stalker_device_state.clone();
        let global_providers_latest = global_providers_latest.clone();
        // Not the whole config: a reload that changed something else must not drop text that is not applied yet.
        let deps = (props.block_id, props.input.clone());
        let view_visible = view_visible.clone();
        use_effect_with(deps, move |(_, cfg)| {
            let global_providers = global_providers_latest.borrow().clone();
            if let Some(input) = cfg {
                let current_page = *view_visible;
                if !input_form_pages(input.input_type).contains(&current_page) {
                    view_visible.set(InputFormPage::Main);
                }

                input_form_state.dispatch(ConfigInputFormAction::SetAll(input.as_ref().clone()));

                input_options_state.dispatch(ConfigInputOptionsFormAction::SetAll(
                    input.options.as_ref().map_or_else(ConfigInputOptionsDto::default, std::clone::Clone::clone),
                ));

                // Load headers
                headers_state.set(input.headers.clone());

                // Load EPG sources
                epg_sources_state.set(input.epg.as_ref().and_then(|epg| epg.sources.clone()).unwrap_or_default());

                // Load EPG smart match
                epg_smart_match_state.set(input.epg.as_ref().and_then(|epg| epg.smart_match.clone()));

                // Load aliases
                aliases_state.set(input.aliases.clone().unwrap_or_default());
                clip_rules_state.set(input.clip_detection.as_ref().map(|cfg| cfg.rules.clone()).unwrap_or_default());

                providers_state.set(display_providers(input.provider.as_deref(), &global_providers));
                providers_dirty_state.set(false);
                stalker_config_state.set(input.stalker.clone().unwrap_or_default());
                stalker_device_state.dispatch(StalkerDeviceFormAction::SetAll(
                    input.stalker.as_ref().and_then(|config| config.device.clone()).unwrap_or_default(),
                ));
            } else {
                input_form_state.dispatch(ConfigInputFormAction::SetAll(ConfigInputDto::default()));
                input_options_state.dispatch(ConfigInputOptionsFormAction::SetAll(ConfigInputOptionsDto::default()));
                headers_state.set(HashMap::new());
                epg_sources_state.set(Vec::new());
                epg_smart_match_state.set(None);
                aliases_state.set(Vec::new());
                clip_rules_state.set(Vec::new());
                providers_state.set(Vec::new());
                providers_dirty_state.set(false);
                stalker_config_state.set(StalkerInputConfigDto::default());
                stalker_device_state.dispatch(StalkerDeviceFormAction::SetAll(StalkerDeviceProfileDto::default()));
            }
            || ()
        });
    }

    // The global provider list in its own effect: a change there refreshes the shown
    // providers only while they were not edited (see providers_for_global_change).
    {
        let providers_state = providers_state.clone();
        let providers_dirty_state = providers_dirty_state.clone();
        let input_providers = props.input.as_ref().and_then(|input| input.provider.clone());
        use_effect_with(global_providers.clone(), move |global_providers| {
            if let Some(display) =
                providers_for_global_change(*providers_dirty_state, input_providers.as_deref(), global_providers)
            {
                providers_state.set(display);
            }
            || ()
        });
    }

    {
        let input_form_state = input_form_state.clone();
        use_effect_with(
            (
                input_form_state.form.url.clone(),
                input_form_state.form.username.clone(),
                input_form_state.form.password.clone(),
            ),
            move |(url, username, password)| {
                if url.starts_with(BATCH_SCHEME_PREFIX) {
                    if username.is_some() {
                        input_form_state.dispatch(ConfigInputFormAction::Username(None));
                    }
                    if password.is_some() {
                        input_form_state.dispatch(ConfigInputFormAction::Password(None));
                    }
                }
                || ()
            },
        );
    }

    let handle_add_epg_item = {
        let epg_sources = epg_sources_state.clone();
        let show_epg_form = show_epg_form_state.clone();
        let edit_epg_source = edit_epg_source.clone();
        Callback::from(move |source: EpgSourceDto| {
            let mut sources = (*epg_sources).clone();
            if let Some(existing) = edit_epg_source.as_ref() {
                if let Some(position) = sources.iter().position(|item| item == existing) {
                    if let Some(slot) = sources.get_mut(position) {
                        *slot = source;
                    }
                } else {
                    sources.push(source);
                }
                edit_epg_source.set(None);
            } else {
                sources.push(source);
            }
            epg_sources.set(sources);
            show_epg_form.set(false);
        })
    };

    let handle_close_add_epg_item = {
        let show_epg_form = show_epg_form_state.clone();
        let edit_epg_source = edit_epg_source.clone();
        Callback::from(move |()| {
            show_epg_form.set(false);
            edit_epg_source.set(None);
        })
    };

    let handle_show_add_epg_item = {
        let show_epg_form = show_epg_form_state.clone();
        let edit_epg_source = edit_epg_source.clone();
        Callback::from(move |_| {
            show_epg_form.set(true);
            edit_epg_source.set(None);
        })
    };

    let handle_edit_epg_source = {
        let epg_list = epg_sources_state.clone();
        let show_epg_form = show_epg_form_state.clone();
        let edit_epg_source = edit_epg_source.clone();
        Callback::from(move |(idx, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            if let Ok(index) = idx.parse::<usize>() {
                let items = (*epg_list).clone();
                if let Some(item) = items.get(index).cloned() {
                    edit_epg_source.set(Some(item));
                    show_epg_form.set(true);
                }
            }
        })
    };

    let handle_add_alias_item = {
        let aliases = aliases_state.clone();
        let show_alias_form = show_alias_form_state.clone();
        let edit_alias = edit_alias.clone();
        Callback::from(move |alias: ConfigInputAliasDto| {
            let mut items = (*aliases).clone();
            if let Some(e) = edit_alias.as_ref() {
                if let Some(pos) = items.iter().position(|x| x.name == e.name) {
                    if let Some(slot) = items.get_mut(pos) {
                        *slot = alias;
                    }
                } else {
                    items.push(alias);
                }
                edit_alias.set(None);
            } else {
                items.push(alias);
            }
            aliases.set(items);
            show_alias_form.set(false);
        })
    };

    let handle_close_add_alias_item = {
        let show_alias_form = show_alias_form_state.clone();
        let edit_alias = edit_alias.clone();
        Callback::from(move |()| {
            show_alias_form.set(false);
            edit_alias.set(None);
        })
    };

    let handle_show_add_alias_item = {
        let show_alias_form = show_alias_form_state.clone();
        let edit_alias = edit_alias.clone();
        Callback::from(move |_| {
            show_alias_form.set(true);
            edit_alias.set(None);
        })
    };

    let handle_remove_alias_list_item = {
        let alias_list = aliases_state.clone();
        Callback::from(move |(idx, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            if let Ok(index) = idx.parse::<usize>() {
                let mut items = (*alias_list).clone();
                if index < items.len() {
                    items.remove(index);
                    alias_list.set(items);
                }
            }
        })
    };

    let handle_edit_alias_list_item = {
        let alias_list = aliases_state.clone();
        let show_alias_form = show_alias_form_state.clone();
        let edit_alias = edit_alias.clone();

        Callback::from(move |(idx, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            if let Ok(index) = idx.parse::<usize>() {
                let items = (*alias_list).clone();
                if index < items.len() {
                    let item = items.get(index).cloned();
                    edit_alias.set(item);
                    show_alias_form.set(true);
                }
            }
        })
    };

    let handle_move_alias_up = {
        let alias_list = aliases_state.clone();
        Callback::from(move |(idx, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            if let Ok(index) = idx.parse::<usize>() {
                let mut items = (*alias_list).clone();
                if index > 0 && index < items.len() {
                    items.swap(index, index - 1);
                    alias_list.set(items);
                }
            }
        })
    };

    let handle_move_alias_down = {
        let alias_list = aliases_state.clone();
        Callback::from(move |(idx, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            if let Ok(index) = idx.parse::<usize>() {
                let mut items = (*alias_list).clone();
                if index + 1 < items.len() {
                    items.swap(index, index + 1);
                    alias_list.set(items);
                }
            }
        })
    };

    let handle_remove_epg_source = {
        let epg_list = epg_sources_state.clone();
        Callback::from(move |(idx, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            if let Ok(index) = idx.parse::<usize>() {
                let mut items = (*epg_list).clone();
                if index < items.len() {
                    items.remove(index);
                    epg_list.set(items);
                }
            }
        })
    };

    let handle_submit_smart_match = {
        let epg_smart_match_state = epg_smart_match_state.clone();
        let show_smart_match_form = show_smart_match_form_state.clone();
        Callback::from(move |cfg: EpgSmartMatchConfigDto| {
            epg_smart_match_state.set(Some(cfg));
            show_smart_match_form.set(false);
        })
    };

    let handle_close_smart_match_form = {
        let show_smart_match_form = show_smart_match_form_state.clone();
        Callback::from(move |()| show_smart_match_form.set(false))
    };

    let handle_show_smart_match_form = {
        let show_smart_match_form = show_smart_match_form_state.clone();
        Callback::from(move |_: String| show_smart_match_form.set(true))
    };

    let handle_edit_smart_match = {
        let show_smart_match_form = show_smart_match_form_state.clone();
        Callback::from(move |(_, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            show_smart_match_form.set(true);
        })
    };

    let handle_remove_smart_match = {
        let epg_smart_match_state = epg_smart_match_state.clone();
        Callback::from(move |(_, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            epg_smart_match_state.set(None);
        })
    };

    let handle_add_provider_item = {
        let providers = providers_state.clone();
        let providers_dirty_state = providers_dirty_state.clone();
        let show_provider_form = show_provider_form_state.clone();
        let edit_provider = edit_provider.clone();
        Callback::from(move |provider: ConfigProviderDto| {
            let mut items = (*providers).clone();
            if let Some(e) = edit_provider.as_ref() {
                if let Some(pos) = items.iter().position(|x| x.name == e.name) {
                    if let Some(slot) = items.get_mut(pos) {
                        *slot = provider;
                    }
                } else {
                    items.push(provider);
                }
                edit_provider.set(None);
            } else {
                items.push(provider);
            }
            providers.set(items);
            providers_dirty_state.set(true);
            show_provider_form.set(false);
        })
    };

    let handle_close_add_provider_item = {
        let show_provider_form = show_provider_form_state.clone();
        let edit_provider = edit_provider.clone();
        Callback::from(move |()| {
            show_provider_form.set(false);
            edit_provider.set(None);
        })
    };

    let handle_show_add_provider_item = {
        let show_provider_form = show_provider_form_state.clone();
        let edit_provider = edit_provider.clone();
        Callback::from(move |_| {
            show_provider_form.set(true);
            edit_provider.set(None);
        })
    };

    let handle_remove_provider_list_item = {
        let provider_list = providers_state.clone();
        let providers_dirty_state = providers_dirty_state.clone();
        Callback::from(move |(idx, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            if let Ok(index) = idx.parse::<usize>() {
                let mut items = (*provider_list).clone();
                if index < items.len() {
                    items.remove(index);
                    provider_list.set(items);
                    providers_dirty_state.set(true);
                }
            }
        })
    };

    let handle_edit_provider_list_item = {
        let provider_list = providers_state.clone();
        let show_provider_form = show_provider_form_state.clone();
        let edit_provider = edit_provider.clone();
        Callback::from(move |(idx, e): (String, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            if let Ok(index) = idx.parse::<usize>() {
                let items = (*provider_list).clone();
                if index < items.len() {
                    let item = items.get(index).cloned();
                    edit_provider.set(item);
                    show_provider_form.set(true);
                }
            }
        })
    };

    // Radio follows the library inputs: main form only, no alias,
    // options, EPG or provider pages.
    let library_input = input_form_state.form.input_type.is_library()
        || input_form_state.form.input_type.is_music_radio()
        || input_form_state.form.input_type.is_tv_channel();
    let media_server_input = input_form_state.form.input_type.is_media_server();
    let stalker_input = input_form_state.form.input_type.is_stalker();
    let staged_input = input_form_state.form.input_type.is_staged();
    let options_input = !library_input && !media_server_input;

    let render_main = || match input_form_state.form.input_type {
        // A plugin input has its own view (`PluginInputView`), chosen in `SourceEditorForm`; this
        // form only renders the built-in downloaders.
        shared::model::InputType::Plugin => html! {},
        shared::model::InputType::M3u | shared::model::InputType::M3uBatch => {
            html! {
                <M3uInputForm state={input_form_state.clone()} allow_write={props.allow_write} />
            }
        }
        shared::model::InputType::Xtream | shared::model::InputType::XtreamBatch => html! {
            <XtreamInputForm state={input_form_state.clone()} providers={(*providers_state).clone()} allow_write={props.allow_write} />
        },
        shared::model::InputType::Stalker | shared::model::InputType::StalkerBatch => html! {
            <StalkerInputForm state={input_form_state.clone()} config={stalker_config_state.clone()} allow_write={props.allow_write} />
        },
        shared::model::InputType::Staged => html! {
            <StagedInputForm state={input_form_state.clone()} allow_write={props.allow_write} />
        },
        shared::model::InputType::Emby
        | shared::model::InputType::Jellyfin
        | shared::model::InputType::Silo
        | shared::model::InputType::Plex => html! {
            <MediaServerInputForm state={input_form_state.clone()} allow_write={props.allow_write} />
        },
        shared::model::InputType::Library | shared::model::InputType::MusicLibrary => html! {
            <LibraryInputForm state={input_form_state.clone()} allow_write={props.allow_write} />
        },
        shared::model::InputType::TvChannel if crate::app::components::sidebar::TV_CHANNELS_ENABLED => html! {
            <TvChannelInputForm state={input_form_state.clone()} allow_write={props.allow_write} />
        },
        shared::model::InputType::TvChannel => html! {},
        shared::model::InputType::MusicRadio => html! {
            <RadioInputForm state={input_form_state.clone()} allow_write={props.allow_write} />
        },
    };

    let render_options = || {
        let kind = options_kind_for(input_form_state.form.input_type, input_form_state.form.staged_type);
        let extra = if stalker_input {
            stalker_options_fields(&stalker_config_state, props.allow_write, &translate)
        } else {
            Html::default()
        };
        html! {
            <InputOptionsForm state={input_options_state.clone()} headers={headers_state.clone()}
                allow_write={props.allow_write} kind={kind} {extra} />
        }
    };

    let render_alias = || {
        let aliases = aliases_state.clone();
        let show_alias_form = show_alias_form_state.clone();
        let edit_alias = edit_alias.clone();

        html! {
             <Card class="tp__config-view__card">
              if *show_alias_form {
                    <AliasItemForm
                        input_type={input_form_state.form.input_type}
                        stalker_auth_mode={stalker_config_state.auth_mode}
                        providers={(*providers_state).clone()}
                        initial={(*edit_alias).clone()}
                        on_submit={handle_add_alias_item}
                        on_cancel={handle_close_add_alias_item}
                        readonly={!props.allow_write}
                    />
              } else {
                  { config_field_child!(translate.t(LABEL_ALIASES), "INPUT_FORM.ALIASES", {
                      let aliases_list = aliases.clone();
                      let alias_count = aliases_list.len();
                      html! {
                        <div class="tp__form-list">
                            <div class="tp__form-list__items">
                            {
                                for (*aliases_list).iter().enumerate().map(|(idx, alias)| {
                                    html! {
                                        <div class="tp__form-list__item" key={format!("alias-{idx}")}>
                                            <div class="tp__form-list__item-toolbar">
                                                if props.allow_write && idx > 0 {
                                                    <IconButton
                                                        class="tp__form-list__item-arrow-btn"
                                                        name={idx.to_string()}
                                                        icon="ArrowUp"
                                                        onclick={handle_move_alias_up.clone()}
                                                    />
                                                } else if props.allow_write && alias_count > 2 {
                                                    <span class="tp__form-list__item-placeholder-btn"/>
                                                }
                                                if props.allow_write && idx + 1 < alias_count {
                                                    <IconButton
                                                        class="tp__form-list__item-arrow-btn"
                                                        name={idx.to_string()}
                                                        icon="ArrowDown"
                                                        onclick={handle_move_alias_down.clone()}
                                                    />
                                                } else if props.allow_write && alias_count > 2 {
                                                    <span class="tp__form-list__item-placeholder-btn"/>
                                                }
                                                <IconButton
                                                name={idx.to_string()}
                                                icon="Edit"
                                                onclick={handle_edit_alias_list_item.clone()}/>
                                                if props.allow_write {
                                                    <IconButton
                                                    name={idx.to_string()}
                                                    icon="Delete"
                                                    onclick={handle_remove_alias_list_item.clone()}/>
                                                }
                                            </div>
                                            <div class="tp__form-list__item-content">
                                                <span class={if alias.enabled {""} else {"inactive"}}>
                                                    {
                                                        if alias.name.is_empty() {
                                                            html! { alias.url.as_str() }
                                                        } else {
                                                            html! { <><strong>{alias.name.as_ref()}</strong>{" - "}{alias.url.as_str()}</> }
                                                        }
                                                    }
                                                </span>
                                            </div>
                                        </div>
                                    }
                                })
                            }
                            </div>
                            if props.allow_write {
                                <div class="tp__form-list__toolbar">
                                    <TextButton
                                        class="primary"
                                        name="add_alias"
                                        icon="Add"
                                        title={translate.t(LABEL_ADD_ALIAS)}
                                        onclick={handle_show_add_alias_item}
                                    />
                                </div>
                            }
                          </div>
                      }
                  })}
              }
            </Card>
        }
    };

    let render_provider = || {
        let providers = providers_state.clone();
        let show_provider_form = show_provider_form_state.clone();
        let edit_provider = edit_provider.clone();

        html! {
            <Card class="tp__config-view__card">
              if *show_provider_form {
                    <ProviderItemForm
                        initial={(*edit_provider).clone()}
                        on_submit={handle_add_provider_item.clone()}
                        on_cancel={handle_close_add_provider_item.clone()}
                        readonly={!props.allow_write}
                    />
              } else {
                  { config_field_child!(translate.t(LABEL_PROVIDERS), "INPUT_FORM.PROVIDERS", {
                      let provider_list = providers.clone();
                      html! {
                        <div class="tp__form-list">
                            <div class="tp__form-list__items">
                            {
                                for (*provider_list).iter().enumerate().map(|(idx, provider)| {
                                    html! {
                                        <div class="tp__form-list__item tp__provider-list-item" key={format!("provider-{idx}")}>
                                            <div class="tp__form-list__item-toolbar">
                                                <IconButton
                                                    name={idx.to_string()}
                                                    icon="Edit"
                                                    onclick={handle_edit_provider_list_item.clone()}
                                                />
                                                if props.allow_write {
                                                    <IconButton
                                                        name={idx.to_string()}
                                                        icon="Delete"
                                                        onclick={handle_remove_provider_list_item.clone()}
                                                    />
                                                }
                                            </div>
                                            <div class="tp__form-list__item-content">
                                                <span class="tp__provider-list-item__name">
                                                    <strong>{provider.name.as_ref()}</strong>
                                                </span>
                                                <div class="tp__provider-list-item__meta">
                                                    <div class="tp__provider-list-item__meta-row">
                                                        <span class="tp__provider-list-item__meta-label">{"URLs: "}</span>
                                                        <span class="tp__provider-list-item__meta-value">{provider.urls.len()}</span>
                                                    </div>
                                                    <div class="tp__provider-list-item__meta-row">
                                                        <span class="tp__provider-list-item__meta-label">{format!("{}: ", translate.t(LABEL_SELECTION_POLICY))}</span>
                                                        <span class="tp__provider-list-item__meta-value">
                                                            {translate.t(provider_url_selection_policy_label_key(provider.provider_url_selection_policy))}
                                                        </span>
                                                    </div>
                                                    <div class="tp__provider-list-item__meta-row">
                                                        <span class="tp__provider-list-item__meta-label">{format!("{}: ", translate.t(LABEL_PROVIDER_DNS))}</span>
                                                        <span class="tp__provider-list-item__meta-value">
                                                            {translate.t(provider_dns_enabled_text(provider))}
                                                        </span>
                                                    </div>
                                                    <div class="tp__provider-list-item__meta-row">
                                                        <span class="tp__provider-list-item__meta-label">{format!("{}: ", translate.t(LABEL_DNS_ON_CONNECT_ERROR))}</span>
                                                        <span class="tp__provider-list-item__meta-value">
                                                            {
                                                                if provider_on_connect_error_text(provider) == "-" {
                                                                    "-".into()
                                                                } else {
                                                                    translate.t(provider_on_connect_error_text(provider))
                                                                }
                                                            }
                                                        </span>
                                                    </div>
                                                    <div class="tp__provider-list-item__meta-row">
                                                        <span class="tp__provider-list-item__meta-label">{format!("{}: ", translate.t(LABEL_DNS_REFRESH_SECS))}</span>
                                                        <span class="tp__provider-list-item__meta-value">
                                                            {provider_refresh_secs_text(provider)}
                                                        </span>
                                                    </div>
                                                </div>
                                            </div>
                                        </div>
                                    }
                                })
                            }
                            </div>
                            if props.allow_write {
                                <div class="tp__form-list__toolbar">
                                    <TextButton
                                        class="primary"
                                        name="add_provider"
                                        icon="Add"
                                        title={translate.t(LABEL_ADD_PROVIDER)}
                                        onclick={handle_show_add_provider_item.clone()}
                                    />
                                </div>
                            }
                          </div>
                      }
                  })}
              }
            </Card>
        }
    };

    let render_epg = || {
        let epg_sources = epg_sources_state.clone();
        let epg_smart_match = epg_smart_match_state.clone();
        let show_epg_form = show_epg_form_state.clone();
        let show_smart_match_form = show_smart_match_form_state.clone();
        let edit_epg_source = edit_epg_source.clone();

        html! {
            <Card class="tp__config-view__card">
               if *show_epg_form {
                    <EpgSourceItemForm
                        on_submit={handle_add_epg_item}
                        on_cancel={handle_close_add_epg_item}
                        initial={(*edit_epg_source).clone()}
                        readonly={!props.allow_write}
                    />
               } else if *show_smart_match_form {
                    <EpgSmartMatchForm
                        on_submit={handle_submit_smart_match}
                        on_cancel={handle_close_smart_match_form}
                        initial={(*epg_smart_match).clone()}
                        readonly={!props.allow_write}
                    />
               } else  {
                  // EPG Sources Section
                  { config_field_child!(translate.t(LABEL_EPG_SOURCES), "INPUT_FORM.EPG_SOURCES", {
                      let epg_sources_list = epg_sources.clone();

                      html! {
                        <div class="tp__form-list">
                            <div class="tp__form-list__items">
                            {
                                for (*epg_sources_list).iter().enumerate().map(|(idx, source)| {
                                    html! {
                                        <div class="tp__form-list__item" key={format!("epg-{idx}")}>
                                            <div class="tp__form-list__item-toolbar">
                                                <IconButton
                                                    name={idx.to_string()}
                                                    icon="Edit"
                                                    onclick={handle_edit_epg_source.clone()} />
                                                if props.allow_write {
                                                    <IconButton
                                                        name={idx.to_string()}
                                                        icon="Delete"
                                                        onclick={handle_remove_epg_source.clone()} />
                                                }
                                            </div>
                                            <div class="tp__form-list__item-content">
                                                <span>
                                                    {source.link_name().unwrap_or(&source.url)}
                                                    {" ("}
                                                    {source.priority}
                                                    {", "}
                                                    {if source.logo_override { "logo_override" } else { "no_logo_override" }}
                                                    {")"}
                                                </span>
                                            </div>
                                        </div>
                                    }
                                })
                            }
                            </div>
                        if props.allow_write {
                            <TextButton
                                    class="primary"
                                    name="add_epg_source"
                                    icon="Add"
                                    title={translate.t(LABEL_ADD_EPG_SOURCE)}
                                    onclick={handle_show_add_epg_item}
                                />
                        }
                        </div>
                      }
                  })
                  }

                  // EPG Smart Match Section
                  { config_field_child!(translate.t(LABEL_EPG_SMART_MATCH), "INPUT_FORM.EPG_SMART_MATCH", {
                      let smart_match = epg_smart_match.clone();
                      let smart_match_entry = (*smart_match).clone();

                      html! {
                        <div class="tp__form-list">
                            if let Some(cfg) = smart_match_entry {
                                <div class="tp__form-list__items">
                                    <div class="tp__form-list__item" key={"epg-smart-match"}>
                                        <div class="tp__form-list__item-toolbar">
                                            <IconButton
                                                name={"edit_smart_match"}
                                                icon="Edit"
                                                onclick={handle_edit_smart_match.clone()}
                                            />
                                            if props.allow_write {
                                                <IconButton
                                                    name={"remove_smart_match"}
                                                    icon="Delete"
                                                    onclick={handle_remove_smart_match.clone()}
                                                />
                                            }
                                        </div>
                                        <div class="tp__form-list__item-content">
                                            <span>
                                                {if cfg.enabled { "enabled" } else { "disabled" }}
                                                {" | "}
                                                {if cfg.fuzzy_matching { "fuzzy" } else { "exact" }}
                                                {" | "}
                                                {cfg.match_threshold}
                                                {" / "}
                                                {cfg.best_match_threshold}
                                                {"%"}
                                            </span>
                                        </div>
                                    </div>
                                </div>
                            }
                            if props.allow_write {
                                <div class="tp__form-list__toolbar">
                                    <TextButton
                                        class="primary"
                                        name="edit_epg_smart_match"
                                        icon={if (*smart_match).is_some() { "Edit" } else { "Add" }}
                                        title={
                                            if (*smart_match).is_some() {
                                                translate.t(LABEL_EDIT_EPG_SMART_MATCH)
                                            } else {
                                                translate.t(LABEL_EPG_SMART_MATCH)
                                            }
                                        }
                                        onclick={handle_show_smart_match_form.clone()}
                                    />
                                </div>
                            }
                        </div>
                      }
                  })
               }}
              </Card>
        }
    };

    let handle_apply_input = {
        let on_apply = props.on_apply.clone();
        let block_id = props.block_id;
        let source_editor_ctx = source_editor_ctx.clone();
        let input_form_state = input_form_state.clone();
        let input_options_state = input_options_state.clone();
        let headers_state = headers_state.clone();
        let clip_rules_state = clip_rules_state.clone();
        let epg_sources_state = epg_sources_state.clone();
        let epg_smart_match_state = epg_smart_match_state.clone();
        let aliases_state = aliases_state.clone();
        let providers_state = providers_state.clone();
        let providers_dirty_state = providers_dirty_state.clone();
        let apply_error = apply_error.clone();
        let stalker_config_state = stalker_config_state.clone();
        let stalker_device_state = stalker_device_state.clone();
        let original_input = props.input.clone();

        Callback::from(move |_| {
            let mut input = input_form_state.data().clone();
            // Targets and EPG sources refer to the input by its name.
            if input.name.trim().is_empty() {
                apply_error.set(Some(MSG_INPUT_NAME_REQUIRED));
                return;
            }
            apply_root_account_disabled_reason(original_input.as_deref(), &mut input);

            let options = input_options_state.data();
            input.options = if options.is_empty() { None } else { Some(options.clone()) };

            if input.input_type.is_staged() {
                input.staged.get_or_insert_with(ConfigInputStagedDto::default);
                input.sequential_group = None;
            } else {
                input.staged = None;
            }
            if input.input_type.is_media_server() {
                input.media_server.get_or_insert_with(MediaServerInputConfigDto::default);
            } else {
                input.media_server = None;
            }

            // Handle Headers
            input.headers = (*headers_state).clone();

            // Handle EPG: update sources and smart_match
            let epg_sources = (*epg_sources_state).clone();
            let smart_match = (*epg_smart_match_state).clone();
            let sources_opt = if epg_sources.is_empty() { None } else { Some(epg_sources) };
            input.epg = if sources_opt.is_some() || smart_match.is_some() {
                let mut epg_cfg = input.epg.take().unwrap_or_default();
                epg_cfg.sources = sources_opt;
                epg_cfg.smart_match = smart_match;
                Some(epg_cfg)
            } else {
                None
            };

            // Handle Aliases
            let aliases = (*aliases_state).clone();
            input.aliases = if aliases.is_empty() { None } else { Some(aliases) };

            let clip_rules = (*clip_rules_state).clone();
            let clip_supported = !input.input_type.is_library()
                && !input.input_type.is_music_radio()
                && !input.input_type.is_tv_channel()
                && !input.input_type.is_media_server();
            input.clip_detection = if !clip_supported || clip_rules.is_empty() {
                None
            } else {
                Some(ClipDetectionDto { rules: clip_rules })
            };

            // Handle Providers
            if *providers_dirty_state {
                let providers = (*providers_state).clone();
                // Keep explicit empty overrides (Some(vec![])) so deleting the last provider
                // survives source-level fallback logic during save.
                input.provider = Some(providers);
            }

            if !input.input_type.is_music_radio() {
                input.radio = None;
            } else if input.radio.as_ref().is_none_or(|radio| radio.stations.is_empty()) {
                apply_error.set(Some("MESSAGES.RADIO_STATION_REQUIRED"));
                return;
            }
            apply_error.set(None);
            if !input.input_type.is_tv_channel() {
                input.channels = None;
            }

            if input.input_type.is_stalker() {
                input.stalker = Some(materialize_stalker_config(
                    (*stalker_config_state).clone(),
                    stalker_device_state.data().clone(),
                ));
            } else {
                input.stalker = None;
            }

            if let Some(on_apply) = &on_apply {
                on_apply.emit(input);
            } else if let (Some(ctx), Some(block_id)) = (&source_editor_ctx, block_id) {
                ctx.on_form_change.emit((block_id, BlockInstance::Input(Rc::new(input))));
                ctx.edit_mode.set(EditMode::Inactive);
            }
        })
    };
    let handle_cancel = {
        let source_editor_ctx = source_editor_ctx.clone();
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |_| {
            if let Some(on_cancel) = &on_cancel {
                on_cancel.emit(());
            } else if let Some(ctx) = &source_editor_ctx {
                ctx.edit_mode.set(EditMode::Inactive);
            }
        })
    };

    let render_managed = || {
        if input_form_state.form.input_type == InputType::Staged || input_form_state.form.staged.is_some() {
            return Html::default();
        }
        html! {<ManagedChannelsEditor target={false} allow_write={props.allow_write}
        bindings={input_form_state.form.managed_channels.iter().cloned().map(|plugin|shared::model::ManagedChannelBinding{plugin,stage:shared::model::ManagedChannelStage::AfterFilter}).collect::<Vec<_>>()}
        on_change={{let state=input_form_state.clone();Callback::from(move |bindings:Vec<shared::model::ManagedChannelBinding>|state.dispatch(ConfigInputFormAction::ManagedChannels(bindings.into_iter().map(|binding|binding.plugin).collect())))}}/>}
    };

    let render_edit_mode = || {
        html! {
            <>
                <Panel value={InputFormPage::Main.intern()} active={view_visible.intern()}>
                    {render_main()}
                </Panel>
                { html_if!(stalker_input, {
                    <Panel value={InputFormPage::Device.intern()} active={view_visible.intern()}>
                        <StalkerDeviceInputForm state={stalker_device_state.clone()} allow_write={props.allow_write} />
                    </Panel>
                })}
                { html_if!(media_server_input, {
                    <Panel value={InputFormPage::Libraries.intern()} active={view_visible.intern()}>
                    <MediaServerSettingsForm state={input_form_state.clone()} allow_write={props.allow_write} />
                    </Panel>
                })}
                { html_if!(!library_input && !staged_input && !media_server_input, {
                    <Panel value={InputFormPage::Alias.intern()} active={view_visible.intern()}>
                    {render_alias()}
                    </Panel>
                })}
                { html_if!(options_input, {
                 <>
                  <Panel value={InputFormPage::Options.intern()} active={view_visible.intern()}>
                   {render_options()}
                  </Panel>
                  <Panel value={InputFormPage::ClipDetection.intern()} active={view_visible.intern()}>
                   <ClipDetectionForm
                       rules={(*clip_rules_state).clone()}
                       allow_write={props.allow_write}
                       on_change={{
                           let clip_rules_state = clip_rules_state.clone();
                           Callback::from(move |rules: Vec<ClipDetectionRuleDto>| clip_rules_state.set(rules))
                       }}
                   />
                  </Panel>
                    </>
                })}
                { html_if!(!library_input && !staged_input && !media_server_input, {
                 <>
                  <Panel value={InputFormPage::Provider.intern()} active={view_visible.intern()}>
                   {render_provider()}
                   </Panel>
                  <Panel value={InputFormPage::Epg.intern()} active={view_visible.intern()}>
                   {render_epg()}
                  </Panel>
                    </>
                })}
                { html_if!(show_managed, {
                    <Panel value={InputFormPage::ManagedChannels.intern()} active={view_visible.intern()}>
                    {render_managed()}
                    </Panel>
                })}
            </>
        }
    };

    let button_disabled =
        *show_alias_form_state || *show_epg_form_state || *show_provider_form_state || *show_smart_match_form_state;

    let sections = {
        let section = |page: InputFormPage, label: &str, icon: &str| FormSection::new(page, translate.t(label), icon);
        let mut sections = vec![section(InputFormPage::Main, LABEL_MAIN, "Settings")];
        if stalker_input {
            sections.push(section(InputFormPage::Device, "LABEL.DEVICE", "Receiver"));
        }
        if media_server_input {
            sections.push(section(InputFormPage::Libraries, LABEL_MEDIA_SERVER, "VideoConfig"));
        }
        let has_accounts = !library_input && !staged_input && !media_server_input;
        if has_accounts {
            sections.push(section(InputFormPage::Alias, LABEL_ALIAS, "Alias"));
        }
        if options_input {
            sections.push(section(InputFormPage::Options, LABEL_OPTIONS, "Options"));
            sections.push(section(InputFormPage::ClipDetection, LABEL_CLIP_DETECTION, "Shield"));
        }
        if has_accounts {
            sections.push(section(InputFormPage::Epg, LABEL_EPG, "Epg"));
            sections.push(section(InputFormPage::Provider, LABEL_PROVIDER, "Dns"));
        }
        if show_managed {
            sections.push(section(InputFormPage::ManagedChannels, LABEL_MANAGED_CHANNELS, "Plugin"));
        }
        sections
    };
    let has_name = !input_form_state.data().name.trim().is_empty();
    let message = radio::visible_apply_error(
        apply_error.filter(|key| *key != MSG_INPUT_NAME_REQUIRED || !has_name),
        input_form_state.data().radio.as_ref().map_or(&[][..], |radio| radio.stations.as_slice()),
    )
    .map(|error_key| html! { <p class="tp__radio-station-dialog__error">{ translate.t(error_key) }</p> })
    .unwrap_or_default();

    html! {
        <EditorFormShell name="input" {sections} active={view_visible.to_string()} on_select={handle_menu_click}
            busy={button_disabled} allow_write={props.allow_write} {message}
            on_cancel={handle_cancel} on_apply={handle_apply_input}>
            { render_edit_mode() }
        </EditorFormShell>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{MediaServerLibraryKind, MediaServerLibrarySelectorDetailsDto, StalkerAuthMode};
    use yew::Reducible;

    #[test]
    fn media_server_libraries_page_round_trips() {
        assert_eq!(InputFormPage::from_str(InputFormPage::LIBRARIES).ok(), Some(InputFormPage::Libraries));
        assert_eq!(InputFormPage::Libraries.to_string(), InputFormPage::LIBRARIES);
    }

    #[test]
    fn clip_detection_page_round_trips_and_follows_options_visibility() {
        assert_eq!(InputFormPage::from_str(InputFormPage::CLIP_DETECTION).ok(), Some(InputFormPage::ClipDetection));
        assert_eq!(InputFormPage::ClipDetection.to_string(), InputFormPage::CLIP_DETECTION);
        for input_type in [InputType::Xtream, InputType::M3u, InputType::Stalker, InputType::Staged] {
            assert!(input_form_pages(input_type).contains(&InputFormPage::ClipDetection));
        }
        for input_type in [
            InputType::Library,
            InputType::MusicLibrary,
            InputType::MusicRadio,
            InputType::TvChannel,
            InputType::Emby,
            InputType::Plex,
        ] {
            assert!(!input_form_pages(input_type).contains(&InputFormPage::ClipDetection));
        }
    }

    #[test]
    fn radio_inputs_follow_the_library_pages() {
        let pages = input_form_pages(InputType::MusicRadio);
        assert_eq!(pages, input_form_pages(InputType::MusicLibrary));
        assert!(pages.contains(&InputFormPage::Main));
        assert!(!pages.contains(&InputFormPage::Alias));
        assert!(!pages.contains(&InputFormPage::Options));
        assert!(!pages.contains(&InputFormPage::Epg));
        assert!(!pages.contains(&InputFormPage::Provider));
    }

    #[test]
    fn managed_channels_page_round_trips() {
        assert_eq!(InputFormPage::from_str(InputFormPage::MANAGED_CHANNELS).ok(), Some(InputFormPage::ManagedChannels));
        assert_eq!(InputFormPage::ManagedChannels.to_string(), InputFormPage::MANAGED_CHANNELS);
        assert!(input_form_pages(shared::model::InputType::Xtream).contains(&InputFormPage::ManagedChannels));
        assert!(!input_form_pages(shared::model::InputType::Staged).contains(&InputFormPage::ManagedChannels));
    }

    #[test]
    fn stalker_device_page_is_directly_after_main() {
        assert_eq!(InputFormPage::from_str(InputFormPage::DEVICE).ok(), Some(InputFormPage::Device));
        assert_eq!(InputFormPage::Device.to_string(), InputFormPage::DEVICE);
        assert_eq!(
            input_form_pages(shared::model::InputType::Stalker)[..2],
            [InputFormPage::Main, InputFormPage::Device]
        );
        assert!(!input_form_pages(shared::model::InputType::Xtream).contains(&InputFormPage::Device));
    }

    #[test]
    fn stalker_materialization_normalizes_device_without_losing_settings() {
        let config = StalkerInputConfigDto {
            auth_mode: StalkerAuthMode::CredentialsOnly,
            size_caps: Some(shared::model::stalker::StalkerActionSizeCapDto::default()),
            catalog_max_pages: Some(0),
            ..Default::default()
        };
        let device = StalkerDeviceProfileDto {
            mac_address: Some("  ".to_string()),
            signature: Some(" signature ".to_string()),
            ..Default::default()
        };

        let materialized = materialize_stalker_config(config, device);

        assert_eq!(materialized.auth_mode, StalkerAuthMode::CredentialsOnly);
        assert!(materialized.size_caps.is_some());
        assert_eq!(materialized.catalog_max_pages, None);
        assert_eq!(materialized.device.as_ref().and_then(|value| value.mac_address.as_deref()), None);
        assert_eq!(materialized.device.and_then(|value| value.signature), Some("signature".to_string()));
        assert!(materialize_stalker_config(StalkerInputConfigDto::default(), StalkerDeviceProfileDto::default())
            .device
            .is_none());
    }

    #[test]
    fn applied_input_reason_follows_the_account_disabled_toggle() {
        let enabled = ConfigInputDto::default();
        let mut excluded = enabled.clone();
        excluded.account_disabled = true;
        apply_root_account_disabled_reason(Some(&enabled), &mut excluded);
        assert_eq!(excluded.account_disabled_reason, Some(AccountDisableReason::Manual));

        let manual = ConfigInputDto {
            account_disabled: true,
            account_disabled_reason: Some(AccountDisableReason::Manual),
            ..Default::default()
        };
        let mut re_enabled = manual.clone();
        re_enabled.account_disabled = false;
        apply_root_account_disabled_reason(Some(&manual), &mut re_enabled);
        assert_eq!(re_enabled.account_disabled_reason, None);

        let mut untouched_manual = manual.clone();
        apply_root_account_disabled_reason(Some(&manual), &mut untouched_manual);
        assert_eq!(untouched_manual.account_disabled_reason, Some(AccountDisableReason::Manual));

        let automatic = ConfigInputDto { account_disabled: true, ..Default::default() };
        let mut untouched_auto = automatic.clone();
        apply_root_account_disabled_reason(Some(&automatic), &mut untouched_auto);
        assert_eq!(untouched_auto.account_disabled_reason, None);

        let mut new_excluded = ConfigInputDto { account_disabled: true, ..Default::default() };
        apply_root_account_disabled_reason(None, &mut new_excluded);
        assert_eq!(new_excluded.account_disabled_reason, Some(AccountDisableReason::Manual));
    }

    #[test]
    fn simple_inputs_use_simple_url_hint() {
        assert_eq!(input_url_hint_key(true), "INPUT_FORM.SIMPLE_INPUT.URL");
        assert_eq!(input_url_hint_key(false), "INPUT_FORM.URL");
    }

    #[test]
    fn staged_inputs_use_staged_persist_hint() {
        assert_eq!(input_persist_hint_key(true), "INPUT_FORM.STAGED_PERSIST");
        assert_eq!(input_persist_hint_key(false), "INPUT_FORM.PERSIST");
    }

    #[test]
    fn m3u_update_quality_is_visible_only_for_cluster_capable_input_types() {
        let cases = [
            (InputType::Xtream, StagedInputType::M3u, true),
            (InputType::XtreamBatch, StagedInputType::M3u, true),
            (InputType::Stalker, StagedInputType::M3u, true),
            (InputType::StalkerBatch, StagedInputType::M3u, true),
            (InputType::Staged, StagedInputType::Xtream, true),
            (InputType::M3u, StagedInputType::M3u, true),
            (InputType::M3uBatch, StagedInputType::M3u, true),
            (InputType::Staged, StagedInputType::M3u, true),
            (InputType::Library, StagedInputType::M3u, false),
            (InputType::Emby, StagedInputType::M3u, false),
            (InputType::Jellyfin, StagedInputType::M3u, false),
            (InputType::Silo, StagedInputType::M3u, false),
            (InputType::Plex, StagedInputType::M3u, false),
        ];

        for (input_type, staged_type, expected) in cases {
            assert_eq!(options_kind_for(input_type, staged_type).supports_update_quality(), expected);
        }
    }

    #[test]
    fn container_extension_sampling_is_visible_only_for_stalker_inputs() {
        let cases = [
            (InputType::Stalker, StagedInputType::M3u, true),
            (InputType::StalkerBatch, StagedInputType::M3u, true),
            (InputType::Xtream, StagedInputType::M3u, false),
            (InputType::XtreamBatch, StagedInputType::M3u, false),
            (InputType::M3u, StagedInputType::M3u, false),
            (InputType::M3uBatch, StagedInputType::M3u, false),
            (InputType::Staged, StagedInputType::Xtream, false),
            (InputType::Staged, StagedInputType::M3u, false),
            (InputType::Library, StagedInputType::M3u, false),
            (InputType::Emby, StagedInputType::M3u, false),
            (InputType::Jellyfin, StagedInputType::M3u, false),
            (InputType::Silo, StagedInputType::M3u, false),
            (InputType::Plex, StagedInputType::M3u, false),
        ];

        for (input_type, staged_type, expected) in cases {
            assert_eq!(
                options_kind_for(input_type, staged_type).supports_container_extension_sampling(),
                expected,
                "unexpected sampling visibility for {input_type:?} / {staged_type:?}"
            );
        }
    }

    #[test]
    fn update_quality_reducer_preserves_loaded_and_applied_values() {
        let loaded = ConfigInputOptionsDto {
            update_quality: ConfigInputUpdateQualityDto { live: 91, vod: 82, series: 73 },
            ..ConfigInputOptionsDto::default()
        };
        let state = Rc::new(ConfigInputOptionsDtoFormState { form: ConfigInputOptionsDto::default(), modified: false })
            .reduce(ConfigInputOptionsFormAction::SetAll(loaded.clone()));
        assert_eq!(state.form, loaded);
        assert!(!state.modified());

        let updated = ConfigInputUpdateQualityDto { live: 95, vod: 90, series: 85 };
        let state = state.reduce(ConfigInputOptionsFormAction::UpdateQuality(updated));

        assert_eq!(state.form.update_quality, updated);
        assert!(state.modified());
        let applied = state.form.clone();
        assert_eq!(applied.update_quality, updated);
    }

    #[test]
    fn redirect_signing_reducer_keeps_the_loaded_block_when_other_fields_change() {
        let signing = shared::model::RedirectSigningDto {
            scheme: shared::model::RedirectSigningScheme::SecureLink,
            secret: "${env:TULIPROX_SIGNING_SECRET}".to_string(),
            ttl_secs: 300,
            bind_client_ip: true,
            ..Default::default()
        };
        let loaded =
            ConfigInputOptionsDto { redirect_signing: Some(signing.clone()), ..ConfigInputOptionsDto::default() };
        let state = Rc::new(ConfigInputOptionsDtoFormState { form: ConfigInputOptionsDto::default(), modified: false })
            .reduce(ConfigInputOptionsFormAction::SetAll(loaded.clone()));
        assert_eq!(state.form.redirect_signing, Some(signing.clone()));
        assert!(!state.modified());

        let state = state.reduce(ConfigInputOptionsFormAction::SkipLive(true));
        assert_eq!(state.form.redirect_signing, Some(signing));
        assert!(state.modified());
    }

    #[test]
    fn flussonic_catchup_reducer_loads_changes_and_serializes_select_values() -> Result<(), serde_json::Error> {
        let loaded = ConfigInputOptionsDto {
            flussonic_hls_catchup: FlussonicHlsCatchup::BoundedArchive,
            user_agent_stream_index: true,
            ..ConfigInputOptionsDto::default()
        };
        let state = Rc::new(ConfigInputOptionsDtoFormState { form: ConfigInputOptionsDto::default(), modified: false })
            .reduce(ConfigInputOptionsFormAction::SetAll(loaded.clone()));
        assert_eq!(state.form, loaded);
        assert!(!state.modified());
        let state = state.reduce(ConfigInputOptionsFormAction::FlussonicHlsCatchupMaxDurationSecs(1800));
        assert!(state.modified());
        for value in [FlussonicHlsCatchup::Native, FlussonicHlsCatchup::BoundedArchive] {
            let changed = state.clone().reduce(ConfigInputOptionsFormAction::FlussonicHlsCatchup(value));
            assert!(changed.modified());
            assert!(changed.form.user_agent_stream_index);
            let saved = serde_json::to_string(changed.data())?;
            let reloaded: ConfigInputOptionsDto = serde_json::from_str(&saved)?;
            assert_eq!(reloaded.flussonic_hls_catchup, value);
            assert_eq!(reloaded.flussonic_hls_catchup_max_duration_secs, 1800);
        }
        Ok(())
    }

    #[test]
    fn update_quality_translations_exist_in_every_frontend_locale() -> Result<(), serde_json::Error> {
        let locales = [
            ("en", include_str!("../../../../public/assets/i18n/en.json")),
            ("ru", include_str!("../../../../public/assets/i18n/ru.json")),
            ("ar", include_str!("../../../../public/assets/i18n/ar.json")),
        ];

        for (locale, source) in locales {
            let translations: serde_json::Value = serde_json::from_str(source)?;
            for pointer in ["/LABEL/UPDATE_QUALITY", "/EXPLANATION/INPUT_FORM/UPDATE_QUALITY"] {
                assert!(
                    translations
                        .pointer(pointer)
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|value| !value.is_empty()),
                    "missing {pointer} translation for {locale}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn libraries_from_text_preserves_existing_detailed_selector() {
        let detailed = MediaServerLibrarySelector::Detailed(MediaServerLibrarySelectorDetailsDto {
            id: Some("id-1".to_string()),
            key: Some("key-1".to_string()),
            name: Some("Movies".to_string()),
            kind: Some(MediaServerLibraryKind::Movies),
        });
        let previous = vec![detailed.clone()];

        let libraries = libraries_from_text("Movies, Kids", &previous);

        assert_eq!(libraries, vec![detailed, MediaServerLibrarySelector::Name("Kids".to_string())]);
    }

    fn provider(name: &str) -> ConfigProviderDto {
        ConfigProviderDto {
            name: name.intern(),
            urls: Vec::new(),
            provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
            dns: None,
        }
    }

    #[test]
    fn display_providers_prefers_input_providers_and_appends_missing_global_ones() {
        let input = vec![provider("a")];
        let global = vec![provider("a"), provider("b")];
        assert_eq!(display_providers(Some(&input), &global), vec![provider("a"), provider("b")]);
        assert_eq!(display_providers(None, &global), global);
        assert_eq!(display_providers(Some(&[]), &global), Vec::<ConfigProviderDto>::new());
    }

    #[test]
    fn a_global_provider_change_keeps_edited_providers() {
        let global = vec![provider("b")];
        assert_eq!(providers_for_global_change(true, None, &global), None);
        assert_eq!(providers_for_global_change(false, None, &global), Some(global));
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod browser_tests {
    use super::*;
    use crate::{hooks::IconContext, i18n::I18nProvider, provider::DialogProvider};
    use gloo_timers::future::TimeoutFuture;
    use std::{rc::Rc, sync::Arc};
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
    use web_sys::{HtmlElement, HtmlInputElement};
    use yew::{component, html, use_state, Callback, Html, Renderer};

    wasm_bindgen_test_configure!(run_in_browser);

    fn m3u_input(name: &str) -> ConfigInputDto {
        ConfigInputDto { name: Arc::<str>::from(name), input_type: shared::model::InputType::M3u, ..Default::default() }
    }

    #[component]
    fn M3uRefreshHarness() -> Html {
        let input = use_state(|| m3u_input("first"));
        let icons = use_state(|| IconContext::new(&vec![]));
        let on_switch = {
            let input = input.clone();
            Callback::from(move |_| input.set(m3u_input("second")))
        };

        html! {
            <yew::ContextProvider<yew::UseStateHandle<IconContext>> context={icons}>
                <DialogProvider>
                    <I18nProvider>
                        <button id="switch-m3u-input" onclick={on_switch}>{"switch"}</button>
                        <ConfigInputView input={Some(Rc::new((*input).clone()))} />
                    </I18nProvider>
                </DialogProvider>
            </yew::ContextProvider<yew::UseStateHandle<IconContext>>>
        }
    }

    async fn settle_render() {
        TimeoutFuture::new(0).await;
        TimeoutFuture::new(0).await;
    }

    fn rendered_name(root: &web_sys::Element) -> Option<String> {
        root.query_selector("input[name=\"name\"]")
            .ok()
            .flatten()
            .and_then(|element| element.dyn_into::<HtmlInputElement>().ok())
            .map(|input| input.value())
    }

    #[wasm_bindgen_test(async)]
    async fn m3u_form_refreshes_when_selected_input_changes() -> Result<(), wasm_bindgen::JsValue> {
        let document = gloo_utils::document();
        let body = document.body().ok_or_else(|| wasm_bindgen::JsValue::from_str("test document has no body"))?;
        let root = document.create_element("div")?;
        body.append_child(&root)?;
        let handle = Renderer::<M3uRefreshHarness>::with_root(root.clone()).render();
        settle_render().await;
        assert_eq!(rendered_name(&root).as_deref(), Some("first"));

        let switch = root
            .query_selector("#switch-m3u-input")?
            .ok_or_else(|| wasm_bindgen::JsValue::from_str("switch button was not rendered"))?
            .dyn_into::<HtmlElement>()
            .map_err(|_| wasm_bindgen::JsValue::from_str("switch button has the wrong element type"))?;
        switch.click();
        settle_render().await;

        assert_eq!(rendered_name(&root).as_deref(), Some("second"));
        // Unmount so providers rendered outside the root do not leak into later browser tests.
        handle.destroy();
        settle_render().await;
        root.remove();
        Ok(())
    }
}
