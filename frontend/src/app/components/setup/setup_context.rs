use super::setup_easy::KeptSourceFields;
use crate::{
    app::components::config::{ConfigForm, ConfigFormSlots, ConfigPage},
    i18n::YewI18n,
};
use shared::{
    model::{SourcesConfigDto, TargetUserDto},
    utils::Internable,
};
use std::{cell::RefCell, fmt, rc::Rc, sync::Arc};
use yew::UseStateHandle;

const WELCOME: &str = "welcome";
const API: &str = "api";
const WEB_UI: &str = "web_ui";
const MAIN: &str = "main";
const LOG: &str = "log";
const MESSAGING: &str = "messaging";
const REVERSE_PROXY: &str = "reverse_proxy";
const PROXY: &str = "proxy";
const IPCHECK: &str = "ipcheck";
const VIDEO: &str = "video";
const METADATA_UPDATE: &str = "metadata_update";
const HDHOMERUN: &str = "hdhomerun";
const LIBRARY: &str = "library";
const SUBSONIC: &str = "subsonic";
const MCP: &str = "mcp";
const SOURCES: &str = "sources";
const API_USERS: &str = "api_users";
const SCHEDULES: &str = "schedules";
const PLUGINS: &str = "plugins";
const FINISH: &str = "finish";
const EASY_SOURCE: &str = "easy_source";
const EASY_PLAYER: &str = "easy_player";

/// The wizard mode: the short Easy flow or the full Expert flow.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SetupMode {
    #[default]
    Easy,
    Expert,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum SetupStep {
    Welcome,
    /// Easy mode only: the short source form.
    EasySource,
    /// Easy mode only: the one player user and the player server address.
    EasyPlayer,
    Api,
    WebUi,
    Main,
    Log,
    Messaging,
    ReverseProxy,
    Proxy,
    IpCheck,
    Video,
    MetadataUpdate,
    HdHomerun,
    Library,
    Subsonic,
    Mcp,
    Sources,
    ApiUsers,
    Schedules,
    /// Shown only when a plugin contributes a `setup-wizard-step`.
    Plugins,
    Finish,
}

impl SetupStep {
    #[cfg(test)]
    pub const ALL_VARIANTS: [Self; 20] = [
        Self::Welcome,
        Self::Api,
        Self::WebUi,
        Self::Main,
        Self::Log,
        Self::Messaging,
        Self::ReverseProxy,
        Self::Proxy,
        Self::IpCheck,
        Self::Video,
        Self::MetadataUpdate,
        Self::HdHomerun,
        Self::Library,
        Self::Subsonic,
        Self::Mcp,
        Self::Sources,
        Self::ApiUsers,
        Self::Schedules,
        Self::Plugins,
        Self::Finish,
    ];

    pub const ORDER: [Self; 20] = [
        Self::Welcome,
        Self::Api,
        Self::WebUi,
        Self::Main,
        Self::Log,
        Self::Messaging,
        Self::ReverseProxy,
        Self::Proxy,
        Self::IpCheck,
        Self::Video,
        Self::MetadataUpdate,
        Self::HdHomerun,
        Self::Library,
        Self::Subsonic,
        Self::Mcp,
        Self::Sources,
        Self::ApiUsers,
        Self::Schedules,
        Self::Plugins,
        Self::Finish,
    ];

    /// The steps of the Easy mode, in order.
    pub const EASY_ORDER: [Self; 4] = [Self::Welcome, Self::EasySource, Self::EasyPlayer, Self::Finish];

    pub fn all() -> &'static [Self] { &Self::ORDER }

    /// The steps the wizard goes through in `mode`: the plugin step only when a plugin has one.
    pub fn visible(mode: SetupMode, plugin_step: bool) -> Vec<Self> {
        match mode {
            SetupMode::Easy => Self::EASY_ORDER.to_vec(),
            SetupMode::Expert => Self::ORDER.into_iter().filter(|step| plugin_step || *step != Self::Plugins).collect(),
        }
    }

    /// The step after this one in `mode`, skipping the plugin step when there is none.
    pub fn next_visible(self, mode: SetupMode, plugin_step: bool) -> Option<Self> {
        let steps = Self::visible(mode, plugin_step);
        let index = steps.iter().position(|step| *step == self)?;
        steps.get(index + 1).copied()
    }

    /// The step before this one in `mode`, skipping the plugin step when there is none.
    pub fn prev_visible(self, mode: SetupMode, plugin_step: bool) -> Option<Self> {
        let steps = Self::visible(mode, plugin_step);
        let index = steps.iter().position(|step| *step == self)?;
        index.checked_sub(1).and_then(|previous| steps.get(previous).copied())
    }

    /// The counterpart of this step in the Expert mode.
    pub fn to_expert_step(self) -> Self {
        match self {
            Self::EasySource => Self::Sources,
            Self::EasyPlayer => Self::ApiUsers,
            step => step,
        }
    }

    /// The counterpart of this step in the Easy mode. A step without a counterpart
    /// goes to the nearest earlier Easy step.
    pub fn to_easy_step(self) -> Self {
        match self {
            Self::Welcome | Self::EasySource | Self::EasyPlayer => self,
            Self::Sources => Self::EasySource,
            Self::ApiUsers | Self::Schedules | Self::Plugins => Self::EasyPlayer,
            Self::Finish => Self::Finish,
            step if step.index() < Self::Sources.index() => Self::Welcome,
            _ => Self::EasyPlayer,
        }
    }

    /// Position in the Expert order. The Easy steps take the position of their Expert counterpart,
    /// so unlock comparisons stay monotonic in both modes.
    pub fn index(self) -> usize {
        Self::all()
            .iter()
            .position(|step| *step == self.to_expert_step())
            .expect("SetupStep::ORDER must include all Expert variants")
    }

    pub const fn title_key(self) -> &'static str {
        match self {
            Self::Welcome => "SETUP.LABEL.WELCOME",
            Self::EasySource => "SETUP.LABEL.EASY_SOURCE",
            Self::EasyPlayer => "SETUP.LABEL.PLAYER_ACCESS",
            Self::Api => "SETUP.LABEL.API",
            Self::WebUi => "SETUP.LABEL.WEB_UI",
            Self::Main => "SETUP.LABEL.MAIN",
            Self::Log => "SETUP.LABEL.LOG",
            Self::Messaging => "SETUP.LABEL.MESSAGING",
            Self::ReverseProxy => "SETUP.LABEL.REVERSE_PROXY",
            Self::Proxy => "SETUP.LABEL.PROXY",
            Self::IpCheck => "SETUP.LABEL.IP_CHECK",
            Self::Video => "SETUP.LABEL.VIDEO",
            Self::MetadataUpdate => "SETUP.LABEL.METADATA_UPDATE",
            Self::HdHomerun => "SETUP.LABEL.HDHOMERUN",
            Self::Library => "SETUP.LABEL.LIBRARY",
            Self::Subsonic => "SETUP.LABEL.SUBSONIC",
            Self::Mcp => "SETUP.LABEL.MCP",
            Self::Sources => "SETUP.LABEL.SOURCES",
            Self::ApiUsers => "SETUP.LABEL.API_USERS",
            Self::Schedules => "SETUP.LABEL.SCHEDULES",
            Self::Plugins => "SETUP.LABEL.PLUGINS",
            Self::Finish => "SETUP.LABEL.FINISH",
        }
    }

    pub const fn description_key(self) -> &'static str {
        match self {
            Self::Welcome => "SETUP.DESC.WELCOME",
            Self::EasySource => "SETUP.DESC.EASY_SOURCE",
            Self::EasyPlayer => "SETUP.DESC.PLAYER_ACCESS",
            Self::Api => "SETUP.DESC.API",
            Self::WebUi => "SETUP.DESC.WEB_UI",
            Self::Main => "SETUP.DESC.MAIN",
            Self::Log => "SETUP.DESC.LOG",
            Self::Messaging => "SETUP.DESC.MESSAGING",
            Self::ReverseProxy => "SETUP.DESC.REVERSE_PROXY",
            Self::Proxy => "SETUP.DESC.PROXY",
            Self::IpCheck => "SETUP.DESC.IP_CHECK",
            Self::Video => "SETUP.DESC.VIDEO",
            Self::MetadataUpdate => "SETUP.DESC.METADATA_UPDATE",
            Self::HdHomerun => "SETUP.DESC.HDHOMERUN",
            Self::Library => "SETUP.DESC.LIBRARY",
            Self::Subsonic => "SETUP.DESC.SUBSONIC",
            Self::Mcp => "SETUP.DESC.MCP",
            Self::Sources => "SETUP.DESC.SOURCES",
            Self::ApiUsers => "SETUP.DESC.API_USERS",
            Self::Schedules => "SETUP.DESC.SCHEDULES",
            Self::Plugins => "SETUP.DESC.PLUGINS",
            Self::Finish => "SETUP.DESC.FINISH",
        }
    }

    pub fn config_page(self) -> Option<ConfigPage> {
        match self {
            Self::Api => Some(ConfigPage::Api),
            Self::WebUi => Some(ConfigPage::WebUi),
            Self::Main => Some(ConfigPage::Main),
            Self::Log => Some(ConfigPage::Log),
            Self::Messaging => Some(ConfigPage::Messaging),
            Self::ReverseProxy => Some(ConfigPage::ReverseProxy),
            Self::Proxy => Some(ConfigPage::Proxy),
            Self::IpCheck => Some(ConfigPage::IpCheck),
            Self::Video => Some(ConfigPage::Recording),
            Self::MetadataUpdate => Some(ConfigPage::MetadataUpdate),
            Self::HdHomerun => Some(ConfigPage::HdHomerun),
            Self::Library => Some(ConfigPage::Library),
            Self::Subsonic => Some(ConfigPage::Subsonic),
            Self::Mcp => Some(ConfigPage::Mcp),
            Self::Schedules => Some(ConfigPage::Schedules),
            Self::Welcome
            | Self::EasySource
            | Self::EasyPlayer
            | Self::Sources
            | Self::ApiUsers
            | Self::Plugins
            | Self::Finish => None,
        }
    }
}

impl SetupStep {
    pub fn as_str(&self) -> &'static str {
        match self {
            SetupStep::Welcome => WELCOME,
            SetupStep::EasySource => EASY_SOURCE,
            SetupStep::EasyPlayer => EASY_PLAYER,
            SetupStep::Api => API,
            SetupStep::WebUi => WEB_UI,
            SetupStep::Main => MAIN,
            SetupStep::Log => LOG,
            SetupStep::Messaging => MESSAGING,
            SetupStep::ReverseProxy => REVERSE_PROXY,
            SetupStep::Proxy => PROXY,
            SetupStep::IpCheck => IPCHECK,
            SetupStep::Video => VIDEO,
            SetupStep::MetadataUpdate => METADATA_UPDATE,
            SetupStep::HdHomerun => HDHOMERUN,
            SetupStep::Library => LIBRARY,
            SetupStep::Subsonic => SUBSONIC,
            SetupStep::Mcp => MCP,
            SetupStep::Sources => SOURCES,
            SetupStep::ApiUsers => API_USERS,
            SetupStep::Schedules => SCHEDULES,
            SetupStep::Plugins => PLUGINS,
            SetupStep::Finish => FINISH,
        }
    }
}

impl fmt::Display for SetupStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = self.as_str();
        write!(f, "{value}")
    }
}

impl Internable for SetupStep {
    fn intern(self) -> Arc<str> { self.as_str().intern() }
}

#[derive(Default, Debug, Clone, PartialEq)]
pub struct SetupConfigFormState {
    pub slots: ConfigFormSlots,
}

impl SetupConfigFormState {
    pub fn update_form(&mut self, form: ConfigForm) { self.slots.update_form(form); }

    pub fn collect_modified_forms(&self) -> Vec<ConfigForm> { self.slots.collect_modified_forms() }
}

#[derive(Clone)]
pub struct SetupContext {
    pub mode: UseStateHandle<SetupMode>,
    pub active_step: UseStateHandle<SetupStep>,
    pub max_unlocked_step: UseStateHandle<SetupStep>,
    pub setup_username: UseStateHandle<String>,
    pub setup_password: UseStateHandle<String>,
    pub setup_password_repeat: UseStateHandle<String>,
    pub config_forms: UseStateHandle<SetupConfigFormState>,
    pub sources: UseStateHandle<SourcesConfigDto>,
    pub api_users: UseStateHandle<Vec<TargetUserDto>>,
    /// A plugin contributes a wizard step, so the plugin step is part of the wizard.
    pub plugin_step: bool,
    pub is_submitting: UseStateHandle<bool>,
    pub is_completed: UseStateHandle<bool>,
    pub submit_error: UseStateHandle<Option<String>>,
    /// Not shown anywhere, so a change needs no new render.
    pub kept_source_fields: Rc<RefCell<KeptSourceFields>>,
}

impl SetupContext {
    /// The 1-based position of a step among the steps the wizard shows in its mode.
    pub fn step_position(&self, step: SetupStep) -> usize {
        SetupStep::visible(*self.mode, self.plugin_step)
            .iter()
            .position(|visible| *visible == step)
            .map_or(0, |index| index + 1)
    }

    /// The number of steps the wizard shows in its mode.
    pub fn step_total(&self) -> usize { SetupStep::visible(*self.mode, self.plugin_step).len() }

    /// "Step 3/19: ..." with the description of the step.
    pub fn step_message(&self, translate: &YewI18n, step: SetupStep) -> String {
        format!(
            "{} {}/{}: {}",
            translate.t("SETUP.LABEL.STEP"),
            self.step_position(step),
            self.step_total(),
            translate.t(step.description_key())
        )
    }

    /// Title of the button that leads to the step after `step`.
    pub fn next_title(&self, translate: &YewI18n, step: SetupStep) -> String {
        let next = translate.t("SETUP.LABEL.NEXT");
        match self.next_step(step) {
            Some(step) => format!("{next}: {}", translate.t(step.title_key())),
            None => next,
        }
    }

    pub fn next_step(&self, step: SetupStep) -> Option<SetupStep> { step.next_visible(*self.mode, self.plugin_step) }
}

impl PartialEq for SetupContext {
    fn eq(&self, _other: &Self) -> bool { false }
}

#[cfg(test)]
mod tests {
    use super::{ConfigPage, SetupMode, SetupStep};
    use std::collections::BTreeSet;

    #[test]
    fn setup_step_order_matches_all_variants_exactly_once() {
        assert_eq!(SetupStep::ORDER.len(), SetupStep::ALL_VARIANTS.len());

        let order_set: BTreeSet<SetupStep> = SetupStep::ORDER.into_iter().collect();
        let all_variants_set: BTreeSet<SetupStep> = SetupStep::ALL_VARIANTS.into_iter().collect();

        assert_eq!(order_set, all_variants_set);
        assert_eq!(order_set.len(), SetupStep::ORDER.len());
    }

    #[test]
    fn the_plugin_step_sits_between_schedules_and_finish_and_is_skipped_without_plugins() {
        assert_eq!(SetupStep::Plugins.next_visible(SetupMode::Expert, true), Some(SetupStep::Finish));
        assert_eq!(SetupStep::Plugins.prev_visible(SetupMode::Expert, true), Some(SetupStep::Schedules));

        assert_eq!(SetupStep::Schedules.next_visible(SetupMode::Expert, true), Some(SetupStep::Plugins));
        assert_eq!(SetupStep::Schedules.next_visible(SetupMode::Expert, false), Some(SetupStep::Finish));
        assert_eq!(SetupStep::Finish.prev_visible(SetupMode::Expert, true), Some(SetupStep::Plugins));
        assert_eq!(SetupStep::Finish.prev_visible(SetupMode::Expert, false), Some(SetupStep::Schedules));
        assert_eq!(SetupStep::Finish.next_visible(SetupMode::Expert, true), None);
        assert_eq!(SetupStep::Welcome.prev_visible(SetupMode::Expert, false), None);
    }

    #[test]
    fn the_subsonic_step_sits_between_library_and_mcp() {
        assert_eq!(SetupStep::Library.next_visible(SetupMode::Expert, false), Some(SetupStep::Subsonic));
        assert_eq!(SetupStep::Subsonic.prev_visible(SetupMode::Expert, false), Some(SetupStep::Library));
        assert_eq!(SetupStep::Subsonic.next_visible(SetupMode::Expert, false), Some(SetupStep::Mcp));
        assert_eq!(SetupStep::Library.next_visible(SetupMode::Expert, true), Some(SetupStep::Subsonic));
        assert_eq!(SetupStep::Subsonic.next_visible(SetupMode::Expert, true), Some(SetupStep::Mcp));
        assert_eq!(SetupStep::Mcp.prev_visible(SetupMode::Expert, false), Some(SetupStep::Subsonic));
    }

    #[test]
    fn the_subsonic_step_has_exact_position_keys_and_config_page() {
        assert_eq!(SetupStep::ORDER.len(), 20);
        assert_eq!(SetupStep::ALL_VARIANTS.len(), 20);
        assert_eq!(SetupStep::Library.index(), 12);
        assert_eq!(SetupStep::Subsonic.index(), 13);
        assert_eq!(SetupStep::Mcp.index(), 14);
        assert_eq!(SetupStep::Finish.index(), 19);
        assert_eq!(SetupStep::Subsonic.as_str(), "subsonic");
        assert_eq!(SetupStep::Subsonic.title_key(), "SETUP.LABEL.SUBSONIC");
        assert_eq!(SetupStep::Subsonic.description_key(), "SETUP.DESC.SUBSONIC");
        assert_eq!(SetupStep::Subsonic.config_page(), Some(ConfigPage::Subsonic));
        assert_eq!(SetupStep::visible(SetupMode::Expert, false).len(), 19);
        assert_eq!(SetupStep::visible(SetupMode::Expert, true).len(), 20);
        assert!(SetupStep::visible(SetupMode::Expert, false).contains(&SetupStep::Subsonic));
    }

    #[test]
    fn the_visible_steps_drop_the_plugin_step_only_when_there_is_none() {
        assert_eq!(SetupStep::visible(SetupMode::Expert, true).len(), SetupStep::ORDER.len());
        assert_eq!(SetupStep::visible(SetupMode::Expert, false).len(), SetupStep::ORDER.len() - 1);
        assert!(!SetupStep::visible(SetupMode::Expert, false).contains(&SetupStep::Plugins));
        assert_eq!(SetupStep::visible(SetupMode::Expert, false).last(), Some(&SetupStep::Finish));
    }

    #[test]
    fn the_easy_mode_shows_its_four_steps_in_order() {
        assert_eq!(
            SetupStep::visible(SetupMode::Easy, true),
            vec![SetupStep::Welcome, SetupStep::EasySource, SetupStep::EasyPlayer, SetupStep::Finish]
        );
        assert_eq!(SetupStep::visible(SetupMode::Easy, false), SetupStep::visible(SetupMode::Easy, true));
        assert_eq!(SetupStep::EASY_ORDER.len(), 4);
    }

    #[test]
    fn next_and_prev_visit_every_visible_pair_in_both_modes() {
        for mode in [SetupMode::Easy, SetupMode::Expert] {
            for plugin_step in [false, true] {
                if mode == SetupMode::Easy && plugin_step {
                    continue;
                }
                let steps = SetupStep::visible(mode, plugin_step);
                assert_eq!(steps.first().and_then(|step| step.prev_visible(mode, plugin_step)), None);
                assert_eq!(steps.last().and_then(|step| step.next_visible(mode, plugin_step)), None);
                for pair in steps.windows(2) {
                    assert_eq!(pair[0].next_visible(mode, plugin_step), Some(pair[1]));
                    assert_eq!(pair[1].prev_visible(mode, plugin_step), Some(pair[0]));
                }
            }
        }
    }

    #[test]
    fn steps_map_between_modes_with_nearest_earlier_easy_step() {
        assert_eq!(SetupStep::Welcome.to_expert_step(), SetupStep::Welcome);
        assert_eq!(SetupStep::EasySource.to_expert_step(), SetupStep::Sources);
        assert_eq!(SetupStep::EasyPlayer.to_expert_step(), SetupStep::ApiUsers);
        assert_eq!(SetupStep::Finish.to_expert_step(), SetupStep::Finish);
        assert_eq!(SetupStep::Sources.to_expert_step(), SetupStep::Sources);

        assert_eq!(SetupStep::Welcome.to_easy_step(), SetupStep::Welcome);
        assert_eq!(SetupStep::EasySource.to_easy_step(), SetupStep::EasySource);
        assert_eq!(SetupStep::Sources.to_easy_step(), SetupStep::EasySource);
        assert_eq!(SetupStep::ApiUsers.to_easy_step(), SetupStep::EasyPlayer);
        assert_eq!(SetupStep::Finish.to_easy_step(), SetupStep::Finish);
        assert_eq!(SetupStep::Api.to_easy_step(), SetupStep::Welcome);
        assert_eq!(SetupStep::Mcp.to_easy_step(), SetupStep::Welcome);
        assert_eq!(SetupStep::Schedules.to_easy_step(), SetupStep::EasyPlayer);
        assert_eq!(SetupStep::Plugins.to_easy_step(), SetupStep::EasyPlayer);
    }

    #[test]
    fn the_easy_steps_take_the_index_of_their_expert_counterpart() {
        assert_eq!(SetupStep::EasySource.index(), SetupStep::Sources.index());
        assert_eq!(SetupStep::EasyPlayer.index(), SetupStep::ApiUsers.index());
        assert_eq!(SetupStep::EasySource.as_str(), "easy_source");
        assert_eq!(SetupStep::EasyPlayer.as_str(), "easy_player");
        assert_eq!(SetupStep::EasySource.title_key(), "SETUP.LABEL.EASY_SOURCE");
        assert_eq!(SetupStep::EasyPlayer.title_key(), "SETUP.LABEL.PLAYER_ACCESS");
        assert_eq!(SetupStep::EasySource.description_key(), "SETUP.DESC.EASY_SOURCE");
        assert_eq!(SetupStep::EasyPlayer.description_key(), "SETUP.DESC.PLAYER_ACCESS");
        assert_eq!(SetupStep::EasySource.config_page(), None);
        assert_eq!(SetupStep::EasyPlayer.config_page(), None);
    }
}
