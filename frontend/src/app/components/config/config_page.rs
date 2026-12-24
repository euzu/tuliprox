use shared::{
    error::TuliproxError,
    model::{
        ApiProxyConfigDto, ConfigApiDto, FailoverGroupsConfig, HdHomeRunConfigDto, IpCheckConfigDto, JobsConfigDto,
        LibraryConfigDto, LogConfigDto, MainConfigDto, McpConfigDto, MessagingConfigDto, MetadataUpdateConfigDto,
        NamedProxyConfigDto, ProxyConfigDto, ReverseProxyConfigDto, SchedulesConfigDto, SourcesConfigDto,
        SubsonicConfigDto, VideoConfigDto, WebPlayerConfigDto, WebUiConfigDto,
    },
};
use std::{fmt, str::FromStr};

const MAIN_PAGE: &str = "main";
const API_PAGE: &str = "api";
const LOG_PAGE: &str = "log";
const SCHEDULES_PAGE: &str = "schedules";
const MESSAGING_PAGE: &str = "messaging";
const WEBUI_PAGE: &str = "webui";
const REVERSE_PROXY_PAGE: &str = "reverse_proxy";
const HDHOMERUN_PAGE: &str = "hdhomerun";
const PROXY_PAGE: &str = "proxy";
const IPCHECK_PAGE: &str = "ipcheck";
const MCP_PAGE: &str = "mcp";
const RECORDING_PAGE: &str = "recording";
const METADATA_UPDATE_PAGE: &str = "metadata_update";
const PANEL_PAGE: &str = "panel";
const LIBRARY_PAGE: &str = "library";
const FAILOVER_GROUPS_PAGE: &str = "failover_groups";
const JOBS_PAGE: &str = "jobs";
const SUBSONIC_PAGE: &str = "subsonic";
const WEB_PLAYER_PAGE: &str = "web_player";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub enum ConfigPage {
    Main,
    Api,
    Log,
    Schedules,
    Recording,
    MetadataUpdate,
    Messaging,
    WebUi,
    ReverseProxy,
    HdHomerun,
    Proxy,
    IpCheck,
    Mcp,
    Panel,
    Library,
    Subsonic,
    WebPlayer,
    FailoverGroups,
    Jobs,
}

impl ConfigPage {
    /// All pages in tab order.
    pub const ALL: [ConfigPage; 19] = [
        ConfigPage::Main,
        ConfigPage::Api,
        ConfigPage::Log,
        ConfigPage::Schedules,
        ConfigPage::Messaging,
        ConfigPage::WebUi,
        ConfigPage::ReverseProxy,
        ConfigPage::HdHomerun,
        ConfigPage::Proxy,
        ConfigPage::IpCheck,
        ConfigPage::Mcp,
        ConfigPage::Panel,
        ConfigPage::Recording,
        ConfigPage::MetadataUpdate,
        ConfigPage::Library,
        ConfigPage::Subsonic,
        ConfigPage::WebPlayer,
        ConfigPage::FailoverGroups,
        ConfigPage::Jobs,
    ];

    pub const fn title_key(self) -> &'static str {
        match self {
            ConfigPage::Main => "LABEL.MAIN_CONFIG",
            ConfigPage::Api => "LABEL.API_CONFIG",
            ConfigPage::Log => "LABEL.LOG_CONFIG",
            ConfigPage::Schedules => "LABEL.SCHEDULES_CONFIG",
            ConfigPage::Recording => "LABEL.RECORDING_CONFIG",
            ConfigPage::MetadataUpdate => "LABEL.METADATA_UPDATE_CONFIG",
            ConfigPage::Messaging => "LABEL.MESSAGING_CONFIG",
            ConfigPage::WebUi => "LABEL.WEB_UI_CONFIG",
            ConfigPage::ReverseProxy => "LABEL.REVERSE_PROXY_CONFIG",
            ConfigPage::HdHomerun => "LABEL.HDHOMERUN_CONFIG",
            ConfigPage::Proxy => "LABEL.PROXY_CONFIG",
            ConfigPage::IpCheck => "LABEL.IP_CHECK_CONFIG",
            ConfigPage::Mcp => "LABEL.MCP_CONFIG",
            ConfigPage::Panel => "LABEL.PANEL_CONFIG",
            ConfigPage::Library => "LABEL.LIBRARY_CONFIG",
            ConfigPage::Subsonic => "LABEL.SUBSONIC_CONFIG",
            ConfigPage::WebPlayer => "LABEL.WEB_PLAYER_CONFIG",
            ConfigPage::FailoverGroups => "LABEL.FAILOVER_GROUPS_CONFIG",
            ConfigPage::Jobs => "LABEL.JOBS_CONFIG",
        }
    }

    pub const fn icon(self) -> &'static str {
        match self {
            ConfigPage::Main => "MainConfig",
            ConfigPage::Api => "ApiConfig",
            ConfigPage::Log => "Log",
            ConfigPage::Schedules => "SchedulesConfig",
            ConfigPage::Recording => "Record",
            ConfigPage::MetadataUpdate => "Metadata",
            ConfigPage::Messaging => "MessagingConfig",
            ConfigPage::WebUi => "WebUiConfig",
            ConfigPage::ReverseProxy => "ReverseProxyConfig",
            ConfigPage::HdHomerun => "HdHomerunConfig",
            ConfigPage::Proxy => "ProxyConfig",
            ConfigPage::IpCheck => "IpCheckConfig",
            ConfigPage::Mcp => "MCP",
            ConfigPage::Panel => "Settings",
            ConfigPage::Library => "VideoLibrary",
            ConfigPage::Subsonic => "Headphones",
            ConfigPage::WebPlayer => "PlayCircle",
            ConfigPage::FailoverGroups => "Failover",
            ConfigPage::Jobs => "Hourglass",
        }
    }
}

impl FromStr for ConfigPage {
    type Err = TuliproxError;

    fn from_str(s: &str) -> Result<Self, TuliproxError> {
        match s.to_lowercase().as_str() {
            MAIN_PAGE => Ok(ConfigPage::Main),
            API_PAGE => Ok(ConfigPage::Api),
            LOG_PAGE => Ok(ConfigPage::Log),
            SCHEDULES_PAGE => Ok(ConfigPage::Schedules),
            RECORDING_PAGE | "video" => Ok(ConfigPage::Recording),
            METADATA_UPDATE_PAGE => Ok(ConfigPage::MetadataUpdate),
            MESSAGING_PAGE => Ok(ConfigPage::Messaging),
            WEBUI_PAGE => Ok(ConfigPage::WebUi),
            REVERSE_PROXY_PAGE => Ok(ConfigPage::ReverseProxy),
            HDHOMERUN_PAGE => Ok(ConfigPage::HdHomerun),
            PROXY_PAGE => Ok(ConfigPage::Proxy),
            IPCHECK_PAGE => Ok(ConfigPage::IpCheck),
            MCP_PAGE => Ok(ConfigPage::Mcp),
            PANEL_PAGE => Ok(ConfigPage::Panel),
            LIBRARY_PAGE => Ok(ConfigPage::Library),
            SUBSONIC_PAGE => Ok(ConfigPage::Subsonic),
            WEB_PLAYER_PAGE => Ok(ConfigPage::WebPlayer),
            FAILOVER_GROUPS_PAGE => Ok(ConfigPage::FailoverGroups),
            JOBS_PAGE => Ok(ConfigPage::Jobs),
            _ => Err(TuliproxError::Config(format!("Unknown config page: {s}"))),
        }
    }
}

impl fmt::Display for ConfigPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            ConfigPage::Main => MAIN_PAGE,
            ConfigPage::Api => API_PAGE,
            ConfigPage::Log => LOG_PAGE,
            ConfigPage::Schedules => SCHEDULES_PAGE,
            ConfigPage::Recording => RECORDING_PAGE,
            ConfigPage::MetadataUpdate => METADATA_UPDATE_PAGE,
            ConfigPage::Messaging => MESSAGING_PAGE,
            ConfigPage::WebUi => WEBUI_PAGE,
            ConfigPage::ReverseProxy => REVERSE_PROXY_PAGE,
            ConfigPage::HdHomerun => HDHOMERUN_PAGE,
            ConfigPage::Proxy => PROXY_PAGE,
            ConfigPage::IpCheck => IPCHECK_PAGE,
            ConfigPage::Mcp => MCP_PAGE,
            ConfigPage::Panel => PANEL_PAGE,
            ConfigPage::Library => LIBRARY_PAGE,
            ConfigPage::Subsonic => SUBSONIC_PAGE,
            ConfigPage::WebPlayer => WEB_PLAYER_PAGE,
            ConfigPage::FailoverGroups => FAILOVER_GROUPS_PAGE,
            ConfigPage::Jobs => JOBS_PAGE,
        };
        write!(f, "{s}")
    }
}

#[derive(Debug, Clone, PartialEq)]
// `MessagingConfigDto` is the largest variant: eight channel configs, each
// with its own templates map and routing block. Boxing it would shrink the
// enum, but this type is moved once per form submit and never in a hot
// path, so the indirection buys nothing real.
#[allow(clippy::large_enum_variant)]
pub enum ConfigForm {
    Main(bool, MainConfigDto),
    Api(bool, ConfigApiDto),
    ApiProxy(bool, ApiProxyConfigDto),
    Log(bool, LogConfigDto),
    Schedules(bool, SchedulesConfigDto),
    Recording(bool, VideoConfigDto),
    MetadataUpdate(bool, MetadataUpdateConfigDto),
    Messaging(bool, MessagingConfigDto),
    WebUi(bool, WebUiConfigDto),
    ReverseProxy(bool, ReverseProxyConfigDto),
    HdHomerun(bool, HdHomeRunConfigDto),
    Proxy(bool, ProxyConfigDto),
    Proxies(bool, Vec<NamedProxyConfigDto>),
    IpCheck(bool, IpCheckConfigDto),
    Mcp(bool, McpConfigDto),
    Panel(bool, SourcesConfigDto, Option<String>),
    Library(bool, LibraryConfigDto),
    Subsonic(bool, SubsonicConfigDto),
    WebPlayer(bool, WebPlayerConfigDto),
    FailoverGroups(bool, FailoverGroupsConfig),
    Jobs(bool, JobsConfigDto),
}

impl ConfigForm {
    /// The config page (tab) this form belongs to.
    pub(crate) const fn page(&self) -> ConfigPage {
        match self {
            ConfigForm::Main(..) => ConfigPage::Main,
            ConfigForm::Api(..) | ConfigForm::ApiProxy(..) => ConfigPage::Api,
            ConfigForm::Log(..) => ConfigPage::Log,
            ConfigForm::Schedules(..) => ConfigPage::Schedules,
            ConfigForm::Recording(..) => ConfigPage::Recording,
            ConfigForm::MetadataUpdate(..) => ConfigPage::MetadataUpdate,
            ConfigForm::Messaging(..) => ConfigPage::Messaging,
            ConfigForm::WebUi(..) => ConfigPage::WebUi,
            ConfigForm::ReverseProxy(..) => ConfigPage::ReverseProxy,
            ConfigForm::HdHomerun(..) => ConfigPage::HdHomerun,
            ConfigForm::Proxy(..) | ConfigForm::Proxies(..) => ConfigPage::Proxy,
            ConfigForm::IpCheck(..) => ConfigPage::IpCheck,
            ConfigForm::Mcp(..) => ConfigPage::Mcp,
            ConfigForm::Panel(..) => ConfigPage::Panel,
            ConfigForm::Library(..) => ConfigPage::Library,
            ConfigForm::Subsonic(..) => ConfigPage::Subsonic,
            ConfigForm::WebPlayer(..) => ConfigPage::WebPlayer,
            ConfigForm::FailoverGroups(..) => ConfigPage::FailoverGroups,
            ConfigForm::Jobs(..) => ConfigPage::Jobs,
        }
    }

    pub(crate) fn is_modified(&self) -> bool {
        matches!(
            self,
            ConfigForm::Main(true, _)
                | ConfigForm::Api(true, _)
                | ConfigForm::ApiProxy(true, _)
                | ConfigForm::Log(true, _)
                | ConfigForm::Schedules(true, _)
                | ConfigForm::Recording(true, _)
                | ConfigForm::MetadataUpdate(true, _)
                | ConfigForm::Messaging(true, _)
                | ConfigForm::WebUi(true, _)
                | ConfigForm::ReverseProxy(true, _)
                | ConfigForm::HdHomerun(true, _)
                | ConfigForm::Proxy(true, _)
                | ConfigForm::Proxies(true, _)
                | ConfigForm::IpCheck(true, _)
                | ConfigForm::Mcp(true, _)
                | ConfigForm::Panel(true, ..)
                | ConfigForm::Library(true, _)
                | ConfigForm::Subsonic(true, _)
                | ConfigForm::WebPlayer(true, _)
                | ConfigForm::FailoverGroups(true, _)
                | ConfigForm::Jobs(true, _)
        )
    }
}

#[derive(Default, Debug, Clone, PartialEq)]
pub struct ConfigFormSlots {
    pub main: Option<ConfigForm>,
    pub api: Option<ConfigForm>,
    pub api_proxy: Option<ConfigForm>,
    pub log: Option<ConfigForm>,
    pub schedules: Option<ConfigForm>,
    pub recording: Option<ConfigForm>,
    pub metadata_update: Option<ConfigForm>,
    pub messaging: Option<ConfigForm>,
    pub web_ui: Option<ConfigForm>,
    pub reverse_proxy: Option<ConfigForm>,
    pub hd_homerun: Option<ConfigForm>,
    pub proxy: Option<ConfigForm>,
    pub proxies: Option<ConfigForm>,
    pub ipcheck: Option<ConfigForm>,
    pub mcp: Option<ConfigForm>,
    pub panel: Option<ConfigForm>,
    pub library: Option<ConfigForm>,
    pub subsonic: Option<ConfigForm>,
    pub web_player: Option<ConfigForm>,
    pub failover_groups: Option<ConfigForm>,
    pub jobs: Option<ConfigForm>,
}

impl ConfigFormSlots {
    fn set_form_slot(slot: &mut Option<ConfigForm>, form: ConfigForm) { *slot = Some(form); }

    pub fn update_form(&mut self, form: ConfigForm) {
        match form {
            ConfigForm::Main(_, _) => Self::set_form_slot(&mut self.main, form),
            ConfigForm::Api(_, _) => Self::set_form_slot(&mut self.api, form),
            ConfigForm::ApiProxy(_, _) => Self::set_form_slot(&mut self.api_proxy, form),
            ConfigForm::Log(_, _) => Self::set_form_slot(&mut self.log, form),
            ConfigForm::Schedules(_, _) => Self::set_form_slot(&mut self.schedules, form),
            ConfigForm::Recording(_, _) => Self::set_form_slot(&mut self.recording, form),
            ConfigForm::MetadataUpdate(_, _) => Self::set_form_slot(&mut self.metadata_update, form),
            ConfigForm::Messaging(_, _) => Self::set_form_slot(&mut self.messaging, form),
            ConfigForm::WebUi(_, _) => Self::set_form_slot(&mut self.web_ui, form),
            ConfigForm::ReverseProxy(_, _) => Self::set_form_slot(&mut self.reverse_proxy, form),
            ConfigForm::HdHomerun(_, _) => Self::set_form_slot(&mut self.hd_homerun, form),
            ConfigForm::Proxy(_, _) => Self::set_form_slot(&mut self.proxy, form),
            ConfigForm::Proxies(_, _) => Self::set_form_slot(&mut self.proxies, form),
            ConfigForm::IpCheck(_, _) => Self::set_form_slot(&mut self.ipcheck, form),
            ConfigForm::Mcp(_, _) => Self::set_form_slot(&mut self.mcp, form),
            ConfigForm::Panel(..) => Self::set_form_slot(&mut self.panel, form),
            ConfigForm::Library(_, _) => Self::set_form_slot(&mut self.library, form),
            ConfigForm::Subsonic(_, _) => Self::set_form_slot(&mut self.subsonic, form),
            ConfigForm::WebPlayer(_, _) => Self::set_form_slot(&mut self.web_player, form),
            ConfigForm::FailoverGroups(_, _) => Self::set_form_slot(&mut self.failover_groups, form),
            ConfigForm::Jobs(_, _) => Self::set_form_slot(&mut self.jobs, form),
        }
    }

    pub fn all_slots(&self) -> [&Option<ConfigForm>; 21] {
        [
            &self.main,
            &self.api,
            &self.api_proxy,
            &self.log,
            &self.schedules,
            &self.recording,
            &self.metadata_update,
            &self.messaging,
            &self.web_ui,
            &self.reverse_proxy,
            &self.hd_homerun,
            &self.proxy,
            &self.proxies,
            &self.ipcheck,
            &self.mcp,
            &self.panel,
            &self.library,
            &self.subsonic,
            &self.web_player,
            &self.failover_groups,
            &self.jobs,
        ]
    }

    pub fn collect_modified_forms(&self) -> Vec<ConfigForm> {
        self.all_slots().into_iter().flatten().filter(|form| form.is_modified()).cloned().collect()
    }
}
