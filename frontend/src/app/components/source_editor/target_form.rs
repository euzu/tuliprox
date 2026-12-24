use super::{
    add_mapping_id, delete_at, failover_groups_form::TargetFailoverGroupsView, is_managed_channel_available,
    list_to_option, mapping_display_label, move_down, move_up, ManagedChannelsEditor, TargetFavouritesEditor,
    TargetRenameEditor, TargetSortEditor, WatchEntriesEditor,
};
use crate::{
    app::{
        components::{
            build_options, config::HasFormData, dto_field_id, failover_groups::FailoverGroupsPreselect, select::Select,
            selection_first, selection_parse_first, AppIcon, BlockId, BlockInstance, Card, ClusterFlagsInput,
            ClusterFlagsInputMode, DropDownOption, DropDownSelection, EditMode, EditorFormShell, FilterInput,
            FormSection, IconButton, Panel, SourceEditorContext, TextButton, ToggleSwitch,
        },
        context::{ConfigContext, FailoverGroupsNavigation},
    },
    config_field, config_field_bool, config_field_child, edit_field_bool, edit_field_list_option, edit_field_text,
    generate_form_reducer,
    hooks::use_service_context,
    html_if,
    i18n::use_translation,
    services::TargetBouquetService,
};
use shared::{
    error::TuliproxError,
    model::{
        permission::Permission, ClusterFlags, ConfigFavouritesDto, ConfigRenameDto, ConfigSortDto, ConfigTargetDto,
        ConfigTargetFilterDto, ConfigTargetOptions, ConfigWatchDto, CurationCatalogSelection, CurationConfigDto,
        DeduplicateConfig, DeduplicateKeep, DeduplicateMatchBy, FailoverGroupsTargetConfig, PluginRef,
        PluginSummaryDto, ProcessingOrder, TargetBouquetMode, TargetBouquetStatusDto,
    },
    utils::Internable,
};
use std::{fmt::Display, rc::Rc, str::FromStr, sync::Arc};
use yew::{
    component, html, platform::spawn_local, use_context, use_effect_with, use_memo, use_mut_ref, use_reducer,
    use_state, Callback, Html, MouseEvent, Properties, UseReducerHandle,
};

const LABEL_ENABLED: &str = "LABEL.ENABLED";
const LABEL_NAME: &str = "LABEL.NAME";
const LABEL_FILTER: &str = "LABEL.FILTER";
const LABEL_PERSIST_FILTER: &str = "LABEL.PERSIST_FILTER";
const LABEL_MAPPING: &str = "LABEL.MAPPING";
const LABEL_RENAME: &str = "LABEL.RENAME";
const LABEL_WATCH: &str = "LABEL.WATCH";
const LABEL_ADD_MAPPING: &str = "LABEL.ADD_MAPPING";
const LABEL_USE_MEMORY_CACHE: &str = "LABEL.USE_MEMORY_CACHE";
const LABEL_PROCESSING_ORDER: &str = "LABEL.PROCESSING_ORDER";
const LABEL_IGNORE_LOGO: &str = "LABEL.IGNORE_LOGO";
const LABEL_CLEAR_INVALID_EPG_IDS: &str = "LABEL.CLEAR_INVALID_EPG_IDS";
const LABEL_SHARE_LIVE_STREAMS: &str = "LABEL.SHARE_LIVE_STREAMS";
const LABEL_HLS: &str = "LABEL.HLS";
const LABEL_MPEG_TS: &str = "LABEL.MPEG_TS";
const LABEL_REMOVE_DUPLICATES: &str = "LABEL.REMOVE_DUPLICATES";
const LABEL_FORCE_REDIRECT: &str = "LABEL.FORCE_REDIRECT";
const LABEL_EPG_OUTPUT: &str = "LABEL.EPG_OUTPUT";
const LABEL_ADOPT_GUIDE_EPG_ID_CASE: &str = "LABEL.ADOPT_GUIDE_EPG_ID_CASE";
const LABEL_LOWERCASE_EPG_IDS: &str = "LABEL.LOWERCASE_EPG_IDS";
const LABEL_LOWERCASE_XMLTV_DISPLAY_NAMES: &str = "LABEL.LOWERCASE_XMLTV_DISPLAY_NAMES";
const LABEL_MAIN: &str = "LABEL.MAIN_CONFIG";
const LABEL_OPTIONS: &str = "LABEL.OPTIONS";
const LABEL_BOUQUETS: &str = "LABEL.BOUQUETS";
const LABEL_FAILOVER: &str = "LABEL.FAILOVER";
const LABEL_FAILOVER_GROUPS: &str = "LABEL.FAILOVER_GROUPS";
const LABEL_MANAGED_CHANNELS: &str = "LABEL.MANAGED_CHANNELS";
const LABEL_SORT: &str = "LABEL.SORT";
const LABEL_FAVOURITES: &str = "LABEL.FAVOURITES";
const LABEL_DEDUPLICATE: &str = "LABEL.DEDUPLICATE";
const LABEL_DEDUPLICATE_MATCH_BY: &str = "LABEL.DEDUPLICATE_MATCH_BY";
const LABEL_DEDUPLICATE_KEEP: &str = "LABEL.DEDUPLICATE_KEEP";
const LABEL_MATCH_AS_ASCII: &str = "LABEL.MATCH_AS_ASCII";
const LABEL_CURATION_CATALOG_SELECTION_FULL: &str = "LABEL.TRAKT_CATALOG_SELECTION_FULL";
const LABEL_CURATION_CATALOG_SELECTION_CURATED: &str = "LABEL.TRAKT_CATALOG_SELECTION_CURATED";

#[derive(Clone, PartialEq)]
enum BouquetStatus {
    Loading,
    Ready(Option<TargetBouquetStatusDto>),
    Unavailable,
}

fn curation_catalog_selection_label_key(selection: CurationCatalogSelection) -> &'static str {
    match selection {
        CurationCatalogSelection::Full => LABEL_CURATION_CATALOG_SELECTION_FULL,
        CurationCatalogSelection::Curated => LABEL_CURATION_CATALOG_SELECTION_CURATED,
    }
}

fn curation_summary(curation: &CurationConfigDto, catalog_selection: &str) -> String {
    format!(
        "{catalog_selection} · Trakt: {} · TMDB: {}",
        curation.trakt.as_ref().map_or(0, |source| source.lists.len() + source.charts.len()),
        curation.tmdb.as_ref().map_or(0, |source| source.trending.len())
    )
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum TargetFormPage {
    Main,
    Options,
    FailoverGroups,
    Mapping,
    Rename,
    Watch,
    ManagedChannels,
    Sort,
    Favourites,
}

impl TargetFormPage {
    const MAIN: &str = "Main";
    const OPTIONS: &str = "Options";
    const FAILOVER_GROUPS: &str = "FailoverGroups";
    const MAPPING: &str = "Mapping";
    const RENAME: &str = "Rename";
    const WATCH: &str = "Watch";
    const MANAGED_CHANNELS: &str = "ManagedChannels";
    const SORT: &str = "Sort";
    const FAVOURITES: &str = "Favourites";
}

impl FromStr for TargetFormPage {
    type Err = TuliproxError;

    fn from_str(s: &str) -> Result<Self, TuliproxError> {
        match s {
            Self::MAIN => Ok(TargetFormPage::Main),
            Self::OPTIONS => Ok(TargetFormPage::Options),
            Self::FAILOVER_GROUPS => Ok(TargetFormPage::FailoverGroups),
            Self::MAPPING => Ok(TargetFormPage::Mapping),
            Self::RENAME => Ok(TargetFormPage::Rename),
            Self::WATCH => Ok(TargetFormPage::Watch),
            Self::MANAGED_CHANNELS => Ok(TargetFormPage::ManagedChannels),
            Self::SORT => Ok(TargetFormPage::Sort),
            Self::FAVOURITES => Ok(TargetFormPage::Favourites),
            _ => Err(TuliproxError::Config(format!("Unknown target form page: {s}"))),
        }
    }
}

impl Display for TargetFormPage {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match *self {
            TargetFormPage::Main => write!(f, "{}", TargetFormPage::MAIN),
            TargetFormPage::Options => write!(f, "{}", TargetFormPage::OPTIONS),
            TargetFormPage::FailoverGroups => write!(f, "{}", TargetFormPage::FAILOVER_GROUPS),
            TargetFormPage::Mapping => write!(f, "{}", TargetFormPage::MAPPING),
            TargetFormPage::Rename => write!(f, "{}", TargetFormPage::RENAME),
            TargetFormPage::Watch => write!(f, "{}", TargetFormPage::WATCH),
            TargetFormPage::ManagedChannels => write!(f, "{}", TargetFormPage::MANAGED_CHANNELS),
            TargetFormPage::Sort => write!(f, "{}", TargetFormPage::SORT),
            TargetFormPage::Favourites => write!(f, "{}", TargetFormPage::FAVOURITES),
        }
    }
}

impl Internable for TargetFormPage {
    fn intern(self) -> Arc<str> {
        match self {
            Self::Main => TargetFormPage::MAIN,
            Self::Options => TargetFormPage::OPTIONS,
            Self::FailoverGroups => TargetFormPage::FAILOVER_GROUPS,
            Self::Mapping => TargetFormPage::MAPPING,
            Self::Rename => TargetFormPage::RENAME,
            Self::Watch => TargetFormPage::WATCH,
            Self::ManagedChannels => TargetFormPage::MANAGED_CHANNELS,
            Self::Sort => TargetFormPage::SORT,
            Self::Favourites => TargetFormPage::FAVOURITES,
        }
        .intern()
    }
}

/// The `keep` choices the options page offers: the two built-in values,
/// plus the plugin when the saved config names one or the user just
/// switched away from it in this form.
pub fn deduplicate_keep_options(
    current: &DeduplicateKeep,
    remembered_plugin: Option<&PluginRef>,
) -> Vec<DeduplicateKeep> {
    let mut options = vec![DeduplicateKeep::BestQuality, DeduplicateKeep::First];
    if let Some(plugin) = current.plugin().or(remembered_plugin) {
        options.push(DeduplicateKeep::Plugin(plugin.clone()));
    }
    options
}

/// The plugin to remember after a config was shown. A built-in choice keeps the plugin remembered before it.
pub fn remember_plugin(keep: &DeduplicateKeep, remembered: Option<&PluginRef>) -> Option<PluginRef> {
    keep.plugin().or(remembered).cloned()
}

/// The `deduplicate` value after the on/off switch changes. Switching on
/// restores the whole config shown earlier in this form, if any.
pub fn toggled_deduplicate(
    current: &Option<DeduplicateConfig>,
    enabled: bool,
    remembered: Option<&DeduplicateConfig>,
) -> Option<DeduplicateConfig> {
    if !enabled {
        return None;
    }
    Some(current.clone().unwrap_or_else(|| remembered.cloned().unwrap_or_default()))
}

fn deduplicate_match_by_from_value(value: &str) -> Option<DeduplicateMatchBy> {
    match value {
        "caption" => Some(DeduplicateMatchBy::Caption),
        "name" => Some(DeduplicateMatchBy::Name),
        "title" => Some(DeduplicateMatchBy::Title),
        "tmdb" => Some(DeduplicateMatchBy::Tmdb),
        "tmdb_then_caption" => Some(DeduplicateMatchBy::TmdbThenCaption),
        _ => None,
    }
}

fn deduplicate_keep_from_value(value: &str) -> Option<DeduplicateKeep> {
    match value {
        "best_quality" => Some(DeduplicateKeep::BestQuality),
        "first" => Some(DeduplicateKeep::First),
        other => PluginRef::from_str(other).ok().map(DeduplicateKeep::Plugin),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigTargetOptionsFormState {
    pub form: ConfigTargetOptions,
    modified: bool,
}

impl HasFormData for ConfigTargetOptionsFormState {
    type Data = ConfigTargetOptions;

    fn data(&self) -> &Self::Data { &self.form }

    fn modified(&self) -> bool { self.modified }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum ConfigTargetOptionsFormAction {
    IgnoreLogo(bool),
    ClearInvalidEpgIds(bool),
    ShareLiveStreamsHls(bool),
    ShareLiveStreamsMpegTs(bool),
    RemoveDuplicates(bool),
    AdoptGuideEpgIdCase(bool),
    LowercaseEpgIds(bool),
    LowercaseXmltvDisplayNames(bool),
    ForceRedirect(Option<ClusterFlags>),
    FailoverGroups(Option<FailoverGroupsTargetConfig>),
    Deduplicate(Option<DeduplicateConfig>),
    SetAll(ConfigTargetOptions),
}

impl yew::prelude::Reducible for ConfigTargetOptionsFormState {
    type Action = ConfigTargetOptionsFormAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        let mut form = self.form.clone();
        let modified;

        match action {
            ConfigTargetOptionsFormAction::IgnoreLogo(value) => {
                form.ignore_logo = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::ClearInvalidEpgIds(value) => {
                form.epg_output.clear_invalid_ids = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::ShareLiveStreamsHls(value) => {
                form.share_live_streams.hls = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::ShareLiveStreamsMpegTs(value) => {
                form.share_live_streams.mpeg_ts = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::RemoveDuplicates(value) => {
                form.remove_duplicates = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::AdoptGuideEpgIdCase(value) => {
                form.epg_output.adopt_guide_id_case = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::LowercaseEpgIds(value) => {
                form.epg_output.lowercase_ids = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::LowercaseXmltvDisplayNames(value) => {
                form.epg_output.lowercase_xmltv_display_names = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::ForceRedirect(value) => {
                form.force_redirect = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::FailoverGroups(value) => {
                form.failover_groups = value;
                modified = true;
            }
            ConfigTargetOptionsFormAction::Deduplicate(value) => {
                modified = self.modified || form.deduplicate != value;
                form.deduplicate = value;
            }
            ConfigTargetOptionsFormAction::SetAll(value) => {
                form = value;
                modified = false;
            }
        }

        Self { form, modified }.into()
    }
}

generate_form_reducer!(
    state: ConfigTargetFormState { form: ConfigTargetDto },
    action_name: ConfigTargetFormAction,
    fields {
        Enabled => enabled: bool,
        Name => name: String,
        ProcessingOrder => processing_order: ProcessingOrder,
        Filter => filter: ConfigTargetFilterDto,
        Mapping => mapping: Option<Vec<String>>,
        Rename => rename: Option<Vec<ConfigRenameDto>>,
        Watch => watch: Option<Vec<ConfigWatchDto>>,
        UseMemoryCache => use_memory_cache: bool,
        ManagedChannels => managed_channels: Vec<shared::model::ManagedChannelBinding>,
        Sort => sort: Option<ConfigSortDto>,
        Favourites => favourites: Option<Vec<ConfigFavouritesDto>>,
    }
);

#[derive(Properties, PartialEq, Clone)]
pub struct ConfigTargetViewProps {
    pub(crate) block_id: BlockId,
    pub(crate) target: Option<Rc<ConfigTargetDto>>,
    #[prop_or(true)]
    pub(crate) allow_write: bool,
    /// The edited target reads music inputs only: IPTV-only settings
    /// and pages stay hidden then.
    #[prop_or_default]
    pub(crate) music_only: bool,
}

/// Pages a music-only target never shows. Mapping, Rename, Watch and
/// the bouquet filter still apply to music-only targets, so their
/// pages stay available to inspect and edit. Rename applies because
/// the target pipe runs its rename stage for library and music
/// inputs too, under the same processing order.
fn music_only_hides_page(page: TargetFormPage, music_only: bool, has_managed_bindings: bool) -> bool {
    // Existing managed bindings stay accessible on a music-only
    // target; only the failover page and an unused managed page hide.
    music_only
        && (page == TargetFormPage::FailoverGroups
            || (page == TargetFormPage::ManagedChannels && !has_managed_bindings))
}

/// Whether the Managed Channels page is shown: existing bindings
/// always keep it reachable; a plugin makes it available, except
/// that a music-only target without bindings cannot create new ones.
fn managed_page_visible(music_only: bool, has_bindings: bool, plugin_available: bool) -> bool {
    has_bindings || (!music_only && plugin_available)
}

/// Whether the bouquet restriction control is shown. The bouquet
/// filter applies to music-only targets too, so only the read
/// permission gates it.
fn bouquet_input_visible(can_read_bouquets: bool) -> bool { can_read_bouquets }

#[component]
pub fn ConfigTargetView(props: &ConfigTargetViewProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let source_editor_ctx = use_context::<SourceEditorContext>().expect("SourceEditorContext not found");
    let failover_navigation = use_context::<FailoverGroupsNavigation>();
    let config_ctx = use_context::<ConfigContext>();
    let available_mapping_ids: Vec<String> = config_ctx
        .as_ref()
        .and_then(|context| context.config.as_ref())
        .and_then(|config| config.mappings.as_ref())
        .map_or_else(Vec::new, |mappings| mappings.mappings.mapping.iter().map(|mapping| mapping.id.clone()).collect());
    let rename_templates = config_ctx.as_ref().and_then(|context| context.config.as_ref()).and_then(|config| {
        config
            .templates
            .as_ref()
            .map(|definition| definition.templates.clone())
            .or_else(|| config.sources.templates.clone())
    });

    let target_form_state: UseReducerHandle<ConfigTargetFormState> =
        use_reducer(|| ConfigTargetFormState { form: ConfigTargetDto::default(), modified: false });
    let target_options_state: UseReducerHandle<ConfigTargetOptionsFormState> =
        use_reducer(|| ConfigTargetOptionsFormState { form: ConfigTargetOptions::default(), modified: false });
    // The deduplicate config last shown, so switching deduplicate off and
    // back on in this form restores it instead of the defaults.
    let remembered_deduplicate = use_mut_ref(|| None::<DeduplicateConfig>);
    // The plugin choice stays remembered apart from that config, so a built-in choice cannot drop it.
    let remembered_plugin = use_mut_ref(|| None::<PluginRef>);
    let remembered_block_id = use_mut_ref(|| None::<BlockId>);
    // Another block starts without the config of the block before it.
    if remembered_block_id.replace(Some(props.block_id)) != Some(props.block_id) {
        *remembered_deduplicate.borrow_mut() = None;
        *remembered_plugin.borrow_mut() = None;
    }

    let view_visible = use_state(|| TargetFormPage::Main);
    let bouquet_status = use_state(|| BouquetStatus::Loading);
    let bouquet_target_name = props.target.as_ref().map_or_else(String::new, |target| target.name.clone());
    let can_read_bouquets = services.auth.has_permission(Permission::PlaylistRead);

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

    let show_managed = managed_page_visible(
        props.music_only,
        !target_form_state.form.managed_channels.is_empty(),
        is_managed_channel_available(&plugins, false),
    );
    {
        let view_visible = view_visible.clone();
        let target_form_state = target_form_state.clone();
        use_effect_with(props.music_only, move |music_only| {
            if music_only_hides_page(*view_visible, *music_only, !target_form_state.form.managed_channels.is_empty()) {
                view_visible.set(TargetFormPage::Main);
            }
        });
    }
    {
        let view_visible = view_visible.clone();
        use_effect_with(show_managed, move |show| {
            if !*show && *view_visible == TargetFormPage::ManagedChannels {
                view_visible.set(TargetFormPage::Main);
            }
        });
    }

    {
        let bouquet_status = bouquet_status.clone();
        let target_name = bouquet_target_name.clone();
        let reload = source_editor_ctx.bouquet_revision;
        let request_generation = use_state(|| 0_u64);
        use_effect_with((target_name, reload, can_read_bouquets), move |(target_name, _, can_read)| {
            if !can_read || target_name.is_empty() {
                bouquet_status.set(BouquetStatus::Ready(None));
                return;
            }
            bouquet_status.set(BouquetStatus::Loading);
            let target_name = target_name.clone();
            let my_generation = {
                let next = *request_generation + 1;
                request_generation.set(next);
                next
            };
            let request_generation = request_generation.clone();
            spawn_local(async move {
                let result = TargetBouquetService::fetch_target_status(&target_name).await;
                if *request_generation != my_generation {
                    return;
                }
                match result {
                    Ok(target) => bouquet_status.set(BouquetStatus::Ready(Some(target))),
                    Err(crate::error::Error::NotFound) => bouquet_status.set(BouquetStatus::Ready(None)),
                    Err(_) => bouquet_status.set(BouquetStatus::Unavailable),
                }
            });
        });
    }

    let handle_menu_click = {
        let active_menu = view_visible.clone();
        Callback::from(move |(name, _): (String, _)| {
            if let Ok(view_type) = TargetFormPage::from_str(&name) {
                active_menu.set(view_type);
            }
        })
    };

    let processing_orders = use_memo((*target_form_state).clone(), |target_state: &ConfigTargetFormState| {
        let default_po = target_state.form.processing_order;
        build_options(
            [
                ProcessingOrder::Frm,
                ProcessingOrder::Fmr,
                ProcessingOrder::Rfm,
                ProcessingOrder::Rmf,
                ProcessingOrder::Mfr,
                ProcessingOrder::Mrf,
            ],
            &default_po,
            |value| html! { value.to_string() },
        )
    });

    {
        let target_form_state = target_form_state.clone();
        let target_options_state = target_options_state.clone();

        let config_target = props.target.clone();

        use_effect_with(config_target, move |cfg| {
            if let Some(target) = cfg {
                target_form_state.dispatch(ConfigTargetFormAction::SetAll(target.as_ref().clone()));
                target_options_state.dispatch(ConfigTargetOptionsFormAction::SetAll(
                    target.options.as_ref().map_or_else(ConfigTargetOptions::default, std::clone::Clone::clone),
                ));
            } else {
                target_form_state.dispatch(ConfigTargetFormAction::SetAll(ConfigTargetDto::default()));
                target_options_state.dispatch(ConfigTargetOptionsFormAction::SetAll(ConfigTargetOptions::default()));
            }
            || ()
        });
    }

    let render_options = || {
        let target_options_state_1 = target_options_state.clone();
        let target_option_toggle =
            |label: String, field_id: &str, value: bool, readonly: bool, on_change: Callback<bool>| {
                html! {
                    <div class="tp__form-field tp__form-field__bool tp__target-options__toggle-row">
                        <ToggleSwitch value={value} readonly={readonly} on_change={on_change} />
                        <crate::app::components::FieldLabel
                            label={label}
                            field_id={field_id.to_string()}
                        />
                    </div>
                }
            };
        let epg_output_on_change = |action: fn(bool) -> ConfigTargetOptionsFormAction| {
            let target_options_state = target_options_state.clone();
            Callback::from(move |value| target_options_state.dispatch(action(value)))
        };
        let render_epg_output = |readonly: bool| {
            let epg_output = &target_options_state.form.epg_output;
            html! {
                <div class="tp__target-options__group">
                    <div class="tp__target-options__heading">
                        <span class="tp__form-field__label">{ translate.t(LABEL_EPG_OUTPUT) }</span>
                    </div>
                    <div class="tp__target-options__children">
                        { target_option_toggle(
                            translate.t(LABEL_CLEAR_INVALID_EPG_IDS),
                            "EPG_OUTPUT_OPTIONS.CLEAR_INVALID_IDS",
                            epg_output.clear_invalid_ids,
                            readonly,
                            epg_output_on_change(ConfigTargetOptionsFormAction::ClearInvalidEpgIds),
                        ) }
                        { target_option_toggle(
                            translate.t(LABEL_ADOPT_GUIDE_EPG_ID_CASE),
                            "EPG_OUTPUT_OPTIONS.ADOPT_GUIDE_ID_CASE",
                            epg_output.adopt_guide_id_case,
                            readonly,
                            epg_output_on_change(ConfigTargetOptionsFormAction::AdoptGuideEpgIdCase),
                        ) }
                        { target_option_toggle(
                            translate.t(LABEL_LOWERCASE_EPG_IDS),
                            "EPG_OUTPUT_OPTIONS.LOWERCASE_IDS",
                            epg_output.lowercase_ids,
                            readonly,
                            epg_output_on_change(ConfigTargetOptionsFormAction::LowercaseEpgIds),
                        ) }
                        { target_option_toggle(
                            translate.t(LABEL_LOWERCASE_XMLTV_DISPLAY_NAMES),
                            "EPG_OUTPUT_OPTIONS.LOWERCASE_XMLTV_DISPLAY_NAMES",
                            epg_output.lowercase_xmltv_display_names,
                            readonly,
                            epg_output_on_change(ConfigTargetOptionsFormAction::LowercaseXmltvDisplayNames),
                        ) }
                    </div>
                </div>
            }
        };
        let render_deduplicate = |readonly: bool| {
            let deduplicate = target_options_state.form.deduplicate.clone();
            if let Some(config) = &deduplicate {
                *remembered_deduplicate.borrow_mut() = Some(config.clone());
                let remembered = remember_plugin(&config.keep, remembered_plugin.borrow().as_ref());
                *remembered_plugin.borrow_mut() = remembered;
            }
            let enabled = deduplicate.is_some();
            if readonly {
                let values = deduplicate.as_ref().map(|config| {
                    let match_by = match config.match_by {
                        DeduplicateMatchBy::Caption => "caption",
                        DeduplicateMatchBy::Name => "name",
                        DeduplicateMatchBy::Title => "title",
                        DeduplicateMatchBy::Tmdb => "tmdb",
                        DeduplicateMatchBy::TmdbThenCaption => "tmdb_then_caption",
                    };
                    html! {
                        <>
                            { config_field_child!(translate.t(LABEL_DEDUPLICATE_MATCH_BY), "CONFIG_TARGET_OPTIONS.DEDUPLICATE_MATCH_BY", "TARGET_FORM.DEDUPLICATE_MATCH_BY", {
                                html! { <span class="tp__form-field__value">{ match_by }</span> }
                            }) }
                            { config_field_child!(translate.t(LABEL_DEDUPLICATE_KEEP), "CONFIG_TARGET_OPTIONS.DEDUPLICATE_KEEP", "TARGET_FORM.DEDUPLICATE_KEEP", {
                                html! { <span class="tp__form-field__value">{ config.keep.to_string() }</span> }
                            }) }
                            { target_option_toggle(
                                translate.t(LABEL_MATCH_AS_ASCII),
                                "CONFIG_TARGET_OPTIONS.DEDUPLICATE_MATCH_AS_ASCII",
                                config.match_as_ascii,
                                true,
                                Callback::noop(),
                            ) }
                        </>
                    }
                });
                return html! {
                    <div class="tp__target-options__group">
                        <div class="tp__target-options__heading">
                            <span class="tp__form-field__label">{ translate.t(LABEL_DEDUPLICATE) }</span>
                        </div>
                        <div class="tp__target-options__children">
                            { target_option_toggle(
                                translate.t(LABEL_DEDUPLICATE),
                                "CONFIG_TARGET_OPTIONS.DEDUPLICATE",
                                enabled,
                                true,
                                Callback::noop(),
                            ) }
                            { values }
                        </div>
                    </div>
                };
            }
            let plugin_remembered = { remembered_plugin.borrow().clone() };
            let on_toggle = {
                let state = target_options_state.clone();
                let current = deduplicate.clone();
                let remembered = remembered_deduplicate.clone();
                Callback::from(move |value: bool| {
                    let next = {
                        let remembered = remembered.borrow();
                        toggled_deduplicate(&current, value, remembered.as_ref())
                    };
                    state.dispatch(ConfigTargetOptionsFormAction::Deduplicate(next));
                })
            };
            let mut children = html! {
                <div class="tp__form-field tp__form-field__bool">
                    <ToggleSwitch value={enabled} readonly={false} on_change={on_toggle} />
                    <crate::app::components::FieldLabel
                        label={translate.t(LABEL_DEDUPLICATE)}
                        field_id={"CONFIG_TARGET_OPTIONS.DEDUPLICATE".to_string()}
                        hint_key={Some("TARGET_FORM.DEDUPLICATE".to_string())}
                    />
                </div>
            };
            if let Some(config) = &deduplicate {
                let match_by_options = Rc::new(
                    [
                        (DeduplicateMatchBy::Caption, "caption", "LABEL.DEDUPLICATE_MATCH_BY_CAPTION"),
                        (DeduplicateMatchBy::Name, "name", "LABEL.DEDUPLICATE_MATCH_BY_NAME"),
                        (DeduplicateMatchBy::Title, "title", "LABEL.DEDUPLICATE_MATCH_BY_TITLE"),
                        (DeduplicateMatchBy::Tmdb, "tmdb", "LABEL.DEDUPLICATE_MATCH_BY_TMDB"),
                        (
                            DeduplicateMatchBy::TmdbThenCaption,
                            "tmdb_then_caption",
                            "LABEL.DEDUPLICATE_MATCH_BY_TMDB_THEN_CAPTION",
                        ),
                    ]
                    .into_iter()
                    .map(|(value, id, key)| {
                        DropDownOption::new(id, html! { translate.t(key) }, config.match_by == value)
                    })
                    .collect::<Vec<_>>(),
                );
                let keep_options = Rc::new(
                    deduplicate_keep_options(&config.keep, plugin_remembered.as_ref())
                        .iter()
                        .map(|keep| {
                            let (id, label) = match keep {
                                DeduplicateKeep::BestQuality => {
                                    ("best_quality".to_string(), translate.t("LABEL.DEDUPLICATE_KEEP_BEST_QUALITY"))
                                }
                                DeduplicateKeep::First => {
                                    ("first".to_string(), translate.t("LABEL.DEDUPLICATE_KEEP_FIRST"))
                                }
                                DeduplicateKeep::Plugin(plugin) => (plugin.to_string(), plugin.to_string()),
                            };
                            DropDownOption::new(&id, html! { label }, *keep == config.keep)
                        })
                        .collect::<Vec<_>>(),
                );
                let on_match_by = {
                    let state = target_options_state.clone();
                    let config = config.clone();
                    Callback::from(move |(_name, selection): (String, DropDownSelection)| {
                        if let Some(value) = selection_first(&selection) {
                            if let Some(match_by) = deduplicate_match_by_from_value(value) {
                                let mut updated = config.clone();
                                updated.match_by = match_by;
                                state.dispatch(ConfigTargetOptionsFormAction::Deduplicate(Some(updated)));
                            }
                        }
                    })
                };
                let on_keep = {
                    let state = target_options_state.clone();
                    let config = config.clone();
                    Callback::from(move |(_name, selection): (String, DropDownSelection)| {
                        if let Some(value) = selection_first(&selection) {
                            if let Some(keep) = deduplicate_keep_from_value(value) {
                                let mut updated = config.clone();
                                updated.keep = keep;
                                state.dispatch(ConfigTargetOptionsFormAction::Deduplicate(Some(updated)));
                            }
                        }
                    })
                };
                let on_match_as_ascii = {
                    let state = target_options_state.clone();
                    let config = config.clone();
                    Callback::from(move |value: bool| {
                        let mut updated = config.clone();
                        updated.match_as_ascii = value;
                        state.dispatch(ConfigTargetOptionsFormAction::Deduplicate(Some(updated)));
                    })
                };
                children = html! {
                    <>
                        { children }
                        { config_field_child!(translate.t(LABEL_DEDUPLICATE_MATCH_BY), "CONFIG_TARGET_OPTIONS.DEDUPLICATE_MATCH_BY", "TARGET_FORM.DEDUPLICATE_MATCH_BY", {
                            html! {
                                <Select
                                    name={"deduplicate_match_by"} aria_label={Some(translate.t(LABEL_DEDUPLICATE_MATCH_BY))}
                                    multi_select={false}
                                    options={match_by_options}
                                    on_select={on_match_by}
                                />
                            }
                        }) }
                        { config_field_child!(translate.t(LABEL_DEDUPLICATE_KEEP), "CONFIG_TARGET_OPTIONS.DEDUPLICATE_KEEP", "TARGET_FORM.DEDUPLICATE_KEEP", {
                            html! {
                                <Select
                                    name={"deduplicate_keep"} aria_label={Some(translate.t(LABEL_DEDUPLICATE_KEEP))}
                                    multi_select={false}
                                    options={keep_options}
                                    on_select={on_keep}
                                />
                            }
                        }) }
                        <div class="tp__form-field tp__form-field__bool">
                            <ToggleSwitch value={config.match_as_ascii} readonly={false} on_change={on_match_as_ascii} />
                            <crate::app::components::FieldLabel
                                label={translate.t(LABEL_MATCH_AS_ASCII)}
                                field_id={"CONFIG_TARGET_OPTIONS.DEDUPLICATE_MATCH_AS_ASCII".to_string()}
                                hint_key={Some("TARGET_FORM.DEDUPLICATE_MATCH_AS_ASCII".to_string())}
                            />
                        </div>
                    </>
                };
            }
            html! {
                <div class="tp__target-options__group">
                    <div class="tp__target-options__heading">
                        <span class="tp__form-field__label">{ translate.t(LABEL_DEDUPLICATE) }</span>
                    </div>
                    <div class="tp__target-options__children">
                        { children }
                    </div>
                </div>
            }
        };
        if props.allow_write {
            let share_live_hls_on_change = {
                let target_options_state = target_options_state.clone();
                Callback::from(move |value| {
                    target_options_state.dispatch(ConfigTargetOptionsFormAction::ShareLiveStreamsHls(value));
                })
            };
            let share_live_mpeg_ts_on_change = {
                let target_options_state = target_options_state.clone();
                Callback::from(move |value| {
                    target_options_state.dispatch(ConfigTargetOptionsFormAction::ShareLiveStreamsMpegTs(value));
                })
            };
            html! {
                <Card class="tp__config-view__card">
                <div class="tp__target-options">
                    { html_if!(!props.music_only, {
                        edit_field_bool!(target_options_state, translate.t(LABEL_IGNORE_LOGO), ignore_logo,  ConfigTargetOptionsFormAction::IgnoreLogo)
                    }) }
                    { edit_field_bool!(target_options_state, translate.t(LABEL_REMOVE_DUPLICATES), remove_duplicates, ConfigTargetOptionsFormAction::RemoveDuplicates) }
                    { render_deduplicate(false) }
                    { html_if!(!props.music_only, {
                    <div class="tp__target-options__group">
                        <div class="tp__target-options__heading">
                            <span class="tp__form-field__label">{ translate.t(LABEL_SHARE_LIVE_STREAMS) }</span>
                        </div>
                        <div class="tp__target-options__children">
                            { target_option_toggle(
                                translate.t(LABEL_HLS),
                                "CONFIG_TARGET_SHARE_LIVE_STREAMS.HLS",
                                target_options_state.form.share_live_hls_enabled(),
                                false,
                                share_live_hls_on_change,
                            ) }
                            { target_option_toggle(
                                translate.t(LABEL_MPEG_TS),
                                "CONFIG_TARGET_SHARE_LIVE_STREAMS.MPEG_TS",
                                target_options_state.form.share_live_mpeg_ts_enabled(),
                                false,
                                share_live_mpeg_ts_on_change,
                            ) }
                        </div>
                    </div>
                    }) }
                    { html_if!(!props.music_only, { render_epg_output(false) }) }
                    { html_if!(!props.music_only, {
                    <div class="tp__target-options__group">
                        <div class="tp__target-options__heading">
                            <span class="tp__form-field__label">{ translate.t(LABEL_FORCE_REDIRECT) }</span>
                        </div>
                        <div class="tp__target-options__children">
                            <div class="tp__target-options__child-content">
                                <ClusterFlagsInput
                                    name="force_redirect"
                                    value={target_options_state.form.force_redirect}
                                    mode={ClusterFlagsInputMode::NoneIsNone}
                                    on_change={Callback::from(move |(_name, flags):(String, Option<ClusterFlags>)| {
                                        target_options_state_1.dispatch(ConfigTargetOptionsFormAction::ForceRedirect(flags));
                                    })}
                                />
                            </div>
                        </div>
                    </div>
                    }) }
                </div>
                </Card>
            }
        } else {
            html! {
                <Card class="tp__config-view__card">
                    <div class="tp__target-options">
                        { html_if!(!props.music_only, {
                            config_field_bool!(target_options_state.form, translate.t(LABEL_IGNORE_LOGO), ignore_logo)
                        }) }
                        { config_field_bool!(target_options_state.form, translate.t(LABEL_REMOVE_DUPLICATES), remove_duplicates) }
                        { render_deduplicate(true) }
                        { html_if!(!props.music_only, {
                        <div class="tp__target-options__group">
                            <div class="tp__target-options__heading">
                                <span class="tp__form-field__label">{ translate.t(LABEL_SHARE_LIVE_STREAMS) }</span>
                            </div>
                            <div class="tp__target-options__children">
                                { target_option_toggle(
                                    translate.t(LABEL_HLS),
                                    "CONFIG_TARGET_SHARE_LIVE_STREAMS.HLS",
                                    target_options_state.form.share_live_hls_enabled(),
                                    true,
                                    Callback::noop(),
                                ) }
                                { target_option_toggle(
                                    translate.t(LABEL_MPEG_TS),
                                    "CONFIG_TARGET_SHARE_LIVE_STREAMS.MPEG_TS",
                                    target_options_state.form.share_live_mpeg_ts_enabled(),
                                    true,
                                    Callback::noop(),
                                ) }
                            </div>
                        </div>
                        }) }
                        { html_if!(!props.music_only, { render_epg_output(true) }) }
                        { html_if!(!props.music_only, {
                        <div class="tp__target-options__group">
                            <div class="tp__target-options__heading">
                                <span class="tp__form-field__label">{ translate.t(LABEL_FORCE_REDIRECT) }</span>
                            </div>
                            <div class="tp__target-options__children">
                                <div class="tp__target-options__child-content">
                                    <span class="tp__form-field__value">
                                        { target_options_state.form.force_redirect.map_or_else(String::new, |flags| flags.to_string()) }
                                    </span>
                                </div>
                            </div>
                        </div>
                        }) }
                    </div>
                </Card>
            }
        }
    };

    let render_bouquet_input = || {
        if !bouquet_input_visible(can_read_bouquets) {
            return html! {};
        }
        let status = match &*bouquet_status {
            BouquetStatus::Loading => translate.t("LABEL.LOADING"),
            BouquetStatus::Unavailable => translate.t("MESSAGES.TARGET_BOUQUET.STATUS_UNAVAILABLE"),
            BouquetStatus::Ready(Some(summary)) if summary.channel_count > 0 => translate
                .t("MESSAGES.TARGET_BOUQUET.STATUS_CHANNELS")
                .replace("{count}", &summary.group_count.to_string())
                .replace("{channels}", &summary.channel_count.to_string()),
            BouquetStatus::Ready(Some(summary)) => match summary.mode {
                Some(TargetBouquetMode::Whitelist) => translate
                    .t("MESSAGES.TARGET_BOUQUET.STATUS_WHITELIST")
                    .replace("{count}", &summary.group_count.to_string()),
                Some(TargetBouquetMode::Blacklist) => translate
                    .t("MESSAGES.TARGET_BOUQUET.STATUS_BLACKLIST")
                    .replace("{count}", &summary.group_count.to_string()),
                None => translate.t("MESSAGES.TARGET_BOUQUET.NO_FILTER"),
            },
            BouquetStatus::Ready(None) => translate.t("MESSAGES.TARGET_BOUQUET.SAVE_TARGET_FIRST"),
        };
        let can_open = matches!(&*bouquet_status, BouquetStatus::Ready(Some(_)));
        let on_open = {
            let open_target_bouquet = source_editor_ctx.open_target_bouquet.clone();
            let target_name = bouquet_target_name.clone();
            Callback::from(move |event: MouseEvent| {
                event.prevent_default();
                event.stop_propagation();
                if can_open {
                    open_target_bouquet.emit(target_name.clone());
                }
            })
        };
        html! {
            { config_field_child!(translate.t(LABEL_BOUQUETS), "TARGET_FORM.BOUQUETS", {
                html! {
                    <button
                        type="button"
                        class="tp__filter-input tp__target-bouquet-input tp__input"
                        disabled={!can_open}
                        onclick={on_open}
                    >
                        <span class="tp__input-wrapper">
                            <span class="tp__filter-input__preview">{ status }</span>
                            <AppIcon name="Edit" />
                        </span>
                    </button>
                }
            }) }
        }
    };

    let render_failover_groups_link = || {
        let enabled = target_options_state.form.failover_groups.is_some_and(|config| config.enabled);
        if props.music_only || !can_read_bouquets || !enabled || bouquet_target_name.is_empty() {
            return html! {};
        }
        let on_open = {
            let navigation = failover_navigation.clone();
            let target_name = bouquet_target_name.clone();
            Callback::from(move |_: String| {
                if let Some(navigation) = navigation.as_ref() {
                    navigation.open(FailoverGroupsPreselect::for_target(&target_name));
                }
            })
        };
        html! {
            { config_field_child!(translate.t(LABEL_FAILOVER_GROUPS), "TARGET_FORM.FAILOVER_GROUPS_LINK", {
                html! {
                    <TextButton name="open_failover_groups" icon="Failover" class="tertiary"
                        title={translate.t(LABEL_FAILOVER_GROUPS)} onclick={on_open}/>
                }
            }) }
        }
    };

    let render_managed = || {
        let state = target_form_state.clone();
        html! { <ManagedChannelsEditor target={true} allow_write={props.allow_write}
        bindings={target_form_state.form.managed_channels.clone()}
        on_change={Callback::from(move |bindings|state.dispatch(ConfigTargetFormAction::ManagedChannels(bindings)))}/> }
    };

    let render_target = || {
        let target_form_state_1 = target_form_state.clone();
        let target_form_state_2 = target_form_state.clone();
        let target_form_state_3 = target_form_state.clone();
        if props.allow_write {
            html! {
                <Card class="tp__config-view__card">
                <div class="tp__config-view__cols-2">
                { edit_field_bool!(target_form_state, translate.t(LABEL_ENABLED), enabled,  ConfigTargetFormAction::Enabled) }
                { edit_field_bool!(target_form_state, translate.t(LABEL_USE_MEMORY_CACHE), use_memory_cache,  ConfigTargetFormAction::UseMemoryCache) }
                </div>
                { edit_field_text!(target_form_state, translate.t(LABEL_NAME), name, ConfigTargetFormAction::Name) }
                { config_field_child!(translate.t(LABEL_FILTER), "TARGET_FORM.FILTER", {
                       html! {
                            <FilterInput filter={target_form_state_2.form.filter.processing.clone()} on_change={Callback::from(move |new_filter: Option<String>| {
                                let mut filter = target_form_state_2.form.filter.clone();
                                filter.processing = new_filter.filter(|value| !value.is_empty());
                                target_form_state_2.dispatch(ConfigTargetFormAction::Filter(filter));
                            })} />
                       }
                })}
                { render_bouquet_input() }
                { render_failover_groups_link() }
                { config_field_child!(translate.t(LABEL_PERSIST_FILTER), "TARGET_FORM.PERSIST_FILTER", {
                       html! {
                            <FilterInput filter={target_form_state_3.form.filter.persist.clone()} on_change={Callback::from(move |new_filter: Option<String>| {
                                let mut filter = target_form_state_3.form.filter.clone();
                                filter.persist = new_filter.filter(|value| !value.is_empty());
                                target_form_state_3.dispatch(ConfigTargetFormAction::Filter(filter));
                            })} />
                       }
                }) }

                { config_field_child!(translate.t(LABEL_PROCESSING_ORDER), "TARGET_FORM.PROCESSING_ORDER", {
                       html! {
                           <Select
                            name={"processing_order"} aria_label={Some(translate.t(LABEL_PROCESSING_ORDER))}
                            multi_select={false}
                            on_select={Callback::from(move |(_, selections):(String, DropDownSelection)| {
                                let processing_order =
                                    selection_parse_first::<ProcessingOrder>(&selections).unwrap_or(ProcessingOrder::Frm);
                                target_form_state_1
                                    .dispatch(ConfigTargetFormAction::ProcessingOrder(processing_order));
                            })}
                            options={processing_orders.clone()}
                        />
                   }}) }
                </Card>
            }
        } else {
            html! {
                <Card class="tp__config-view__card">
                    <div class="tp__config-view__cols-2">
                        { config_field_bool!(target_form_state.form, translate.t(LABEL_ENABLED), enabled) }
                        { config_field_bool!(target_form_state.form, translate.t(LABEL_USE_MEMORY_CACHE), use_memory_cache) }
                    </div>
                    { config_field!(target_form_state.form, translate.t(LABEL_NAME), name) }
                    { config_field_child!(
                        translate.t(LABEL_FILTER),
                        "TARGET_FORM.FILTER",
                        { html! { <span class="tp__form-field__value">{target_form_state.form.filter.processing.clone().unwrap_or_default()}</span> } }
                    ) }
                    { config_field_child!(
                        translate.t(LABEL_PERSIST_FILTER),
                        "TARGET_FORM.PERSIST_FILTER",
                        { html! { <span class="tp__form-field__value">{target_form_state.form.filter.persist.clone().unwrap_or_default()}</span> } }
                    ) }
                    { render_bouquet_input() }
                    { render_failover_groups_link() }
                    { config_field_child!(
                        translate.t(LABEL_PROCESSING_ORDER),
                        "TARGET_FORM.PROCESSING_ORDER",
                        { html! { <span class="tp__form-field__value">{target_form_state.form.processing_order.to_string()}</span> } }
                    ) }
                </Card>
            }
        }
    };

    let render_failover_groups = || {
        let on_change = {
            let target_options_state = target_options_state.clone();
            Callback::from(move |value| {
                target_options_state.dispatch(ConfigTargetOptionsFormAction::FailoverGroups(value));
            })
        };
        html! {
            <Card class="tp__config-view__card">
                { config_field_child!(translate.t(LABEL_FAILOVER), dto_field_id(&target_options_state.form, "failover_groups"), {
                    html! {
                        <TargetFailoverGroupsView
                            config={target_options_state.form.failover_groups}
                            readonly={!props.allow_write}
                            on_change={on_change}
                        />
                    }
                })}
            </Card>
        }
    };

    let render_mapping = || {
        let chosen = target_form_state.form.mapping.clone().unwrap_or_default();
        let unknown_label = translate.t("LABEL.UNKNOWN_MAPPING");
        if props.allow_write && !available_mapping_ids.is_empty() {
            // The backend applies mappings in list order, so the picker
            // only appends and the rows carry the order. Ids that are
            // no longer in the config stay in the list, marked unknown.
            let state = target_form_state.clone();
            let on_add_mapping = {
                let state = target_form_state.clone();
                let chosen = chosen.clone();
                Callback::from(move |(_name, selection): (String, DropDownSelection)| {
                    if let Some(id) = selection_first(&selection).map(str::to_string) {
                        let mut updated = chosen.clone();
                        add_mapping_id(&mut updated, &id);
                        if updated != chosen {
                            state.dispatch(ConfigTargetFormAction::Mapping(list_to_option(updated)));
                        }
                    }
                })
            };
            let mut add_options = vec![DropDownOption::new("", html! { translate.t(LABEL_ADD_MAPPING) }, true)];
            for id in available_mapping_ids.iter().filter(|id| !chosen.contains(*id)) {
                add_options.push(DropDownOption::new(id, html! { id.clone() }, false));
            }
            html! {
                <Card class="tp__config-view__card">
                { config_field_child!(translate.t(LABEL_MAPPING), dto_field_id(&target_form_state.form, "mapping"), "CONFIG_TARGET.MAPPING", {
                html! {
                <div class="tp__target-mapping-editor">
                    <Select name={"mapping_add"} aria_label={Some(translate.t(LABEL_MAPPING))} multi_select={false} options={Rc::new(add_options)} on_select={on_add_mapping} />
                    <div class="tp__target-mapping-editor__list">
                    { for chosen.iter().enumerate().map(|(index, id)| {
                        let chosen_len = chosen.len();
                        let on_up = {
                            let chosen = chosen.clone();
                            let state = state.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = chosen.clone();
                                move_up(&mut updated, index);
                                state.dispatch(ConfigTargetFormAction::Mapping(list_to_option(updated)));
                            })
                        };
                        let on_down = {
                            let chosen = chosen.clone();
                            let state = state.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = chosen.clone();
                                move_down(&mut updated, index);
                                state.dispatch(ConfigTargetFormAction::Mapping(list_to_option(updated)));
                            })
                        };
                        let on_delete = {
                            let chosen = chosen.clone();
                            let state = state.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = chosen.clone();
                                delete_at(&mut updated, index);
                                state.dispatch(ConfigTargetFormAction::Mapping(list_to_option(updated)));
                            })
                        };
                        html! {
                            <div key={format!("{index}-{id}")} class="tp__target-mapping-editor__row">
                                <span>{ mapping_display_label(id, &available_mapping_ids, &unknown_label) }</span>
                                <IconButton name={format!("mapping-up-{index}")} icon="ArrowUp"
                                    hint={translate.t("LABEL.MOVE_UP")} aria_disabled={index == 0} onclick={on_up} />
                                <IconButton name={format!("mapping-down-{index}")} icon="ArrowDown"
                                    hint={translate.t("LABEL.MOVE_DOWN")} aria_disabled={index + 1 >= chosen_len} onclick={on_down} />
                                <IconButton name={format!("mapping-delete-{index}")} icon="Delete"
                                    hint={translate.t("LABEL.DELETE")} onclick={on_delete} />
                            </div>
                        }
                    }) }
                    </div>
                </div>
                }
                }) }
                </Card>
            }
        } else if props.allow_write {
            html! {
                <Card class="tp__config-view__card">
                { edit_field_list_option!(target_form_state, translate.t(LABEL_MAPPING), mapping, ConfigTargetFormAction::Mapping, translate.t(LABEL_ADD_MAPPING)) }
                </Card>
            }
        } else {
            let values = chosen
                .iter()
                .map(|id| mapping_display_label(id, &available_mapping_ids, &unknown_label))
                .collect::<Vec<_>>()
                .join(", ");
            html! {
                <Card class="tp__config-view__card">
                { config_field_child!(
                    translate.t(LABEL_MAPPING),
                    "CONFIG_TARGET.MAPPING",
                    { html! { <span class="tp__form-field__value">{ values }</span> } }
                ) }
                </Card>
            }
        }
    };

    let render_rename = || {
        let state = target_form_state.clone();
        html! {
            <Card class="tp__config-view__card">
                { config_field_child!(translate.t(LABEL_RENAME), dto_field_id(&target_form_state.form, "rename"), "CONFIG_TARGET.RENAME", {
                    html! {
                        <TargetRenameEditor
                            key={props.block_id.to_string()}
                            rules={Rc::new(target_form_state.form.rename.clone().unwrap_or_default())}
                            readonly={!props.allow_write}
                            templates={rename_templates.clone()}
                            on_change={Callback::from(move |rules| state.dispatch(ConfigTargetFormAction::Rename(rules)))}
                        />
                    }
                }) }
            </Card>
        }
    };

    // Watch entries get their own page: a fixed input area on top, the
    // configured entries below.
    let render_watch = || {
        let state = target_form_state.clone();
        html! {
            <Card class="tp__config-view__card">
                { config_field_child!(translate.t(LABEL_WATCH), dto_field_id(&target_form_state.form, "watch"), {
                    html! {
                        <WatchEntriesEditor
                            entries={Rc::new(target_form_state.form.watch.clone().unwrap_or_default())}
                            readonly={!props.allow_write}
                            on_change={Callback::from(move |entries: Vec<ConfigWatchDto>| {
                                state.dispatch(ConfigTargetFormAction::Watch((!entries.is_empty()).then_some(entries)));
                            })}
                        />
                    }
                })}
            </Card>
        }
    };

    let render_sort = || {
        let state = target_form_state.clone();
        html! {
            <Card class="tp__config-view__card">
                { config_field_child!(translate.t(LABEL_SORT), dto_field_id(&target_form_state.form, "sort"), "TARGET_FORM.SORT", {
                    html! {
                        <TargetSortEditor
                            sort={target_form_state.form.sort.clone()}
                            readonly={!props.allow_write}
                            templates={rename_templates.clone()}
                            on_change={Callback::from(move |sort| state.dispatch(ConfigTargetFormAction::Sort(sort)))}
                        />
                    }
                }) }
            </Card>
        }
    };

    let render_favourites = || {
        let state = target_form_state.clone();
        html! {
            <Card class="tp__config-view__card">
                { config_field_child!(translate.t(LABEL_FAVOURITES), dto_field_id(&target_form_state.form, "favourites"), "TARGET_FORM.FAVOURITES", {
                    html! {
                        <TargetFavouritesEditor
                            favourites={Rc::new(target_form_state.form.favourites.clone().unwrap_or_default())}
                            readonly={!props.allow_write}
                            templates={rename_templates.clone()}
                            on_change={Callback::from(move |favourites| state.dispatch(ConfigTargetFormAction::Favourites(favourites)))}
                        />
                    }
                }) }
            </Card>
        }
    };

    let render_edit_mode = || {
        html! {
            <>
            if let Some(curation) = target_form_state.form.curation.as_ref() {
                <Card class="tp__config-view__card">
                    <p>{translate.t("LABEL.CURATION_YAML_NOTICE")}</p>
                    { config_field_bool!(curation, translate.t(LABEL_ENABLED), enabled) }
                    { config_field_child!(
                        translate.t("LABEL.CURATION"),
                        "CURATION_CONFIG.CURATION",
                        { html! { <span class="tp__form-field__value">{curation_summary(
                            curation,
                            &translate.t(curation_catalog_selection_label_key(curation.catalog_selection))
                        )}</span> } }
                    ) }
                </Card>
            }
                <Panel value={TargetFormPage::Main.intern()} active={view_visible.intern()}>
                {render_target()}
                </Panel>
                <Panel value={TargetFormPage::Options.intern()} active={view_visible.intern()}>
                {render_options()}
                </Panel>
                {html_if!(!music_only_hides_page(TargetFormPage::FailoverGroups, props.music_only, false), {
                    <Panel value={TargetFormPage::FailoverGroups.intern()} active={view_visible.intern()}>
                    {render_failover_groups()}
                    </Panel>
                })}
                <Panel value={TargetFormPage::Mapping.intern()} active={view_visible.intern()}>
                {render_mapping()}
                </Panel>
                <Panel value={TargetFormPage::Rename.intern()} active={view_visible.intern()}>
                {render_rename()}
                </Panel>
                <Panel value={TargetFormPage::Watch.intern()} active={view_visible.intern()}>
                {render_watch()}
                </Panel>
                <Panel value={TargetFormPage::Sort.intern()} active={view_visible.intern()}>
                {render_sort()}
                </Panel>
                <Panel value={TargetFormPage::Favourites.intern()} active={view_visible.intern()}>
                {render_favourites()}
                </Panel>
                {html_if!(show_managed, {
                    <Panel value={TargetFormPage::ManagedChannels.intern()} active={view_visible.intern()}>
                    {render_managed()}
                    </Panel>
                })}
            </>
        }
    };

    let sections = {
        let section = |page: TargetFormPage, label: &str, icon: &str| FormSection::new(page, translate.t(label), icon);
        let mut sections = vec![
            section(TargetFormPage::Main, LABEL_MAIN, "Settings"),
            section(TargetFormPage::Options, LABEL_OPTIONS, "Options"),
        ];
        if !music_only_hides_page(TargetFormPage::FailoverGroups, props.music_only, false) {
            sections.push(section(TargetFormPage::FailoverGroups, LABEL_FAILOVER_GROUPS, "Failover"));
        }
        sections.extend([
            section(TargetFormPage::Mapping, LABEL_MAPPING, "Mapping"),
            section(TargetFormPage::Rename, LABEL_RENAME, "Edit"),
            section(TargetFormPage::Watch, LABEL_WATCH, "Visibility"),
            section(TargetFormPage::Sort, LABEL_SORT, "Sort"),
            section(TargetFormPage::Favourites, LABEL_FAVOURITES, "Star"),
        ]);
        if show_managed {
            sections.push(section(TargetFormPage::ManagedChannels, LABEL_MANAGED_CHANNELS, "Plugin"));
        }
        sections
    };

    let handle_apply_target = {
        let source_editor_ctx = source_editor_ctx.clone();
        let target_form_state = target_form_state.clone();
        let target_options_state = target_options_state.clone();
        let block_id = props.block_id;
        Callback::from(move |_| {
            let mut target = target_form_state.data().clone();
            let target_options = target_options_state.data();
            if target_options.is_empty() {
                target.options = None;
            } else {
                target.options = Some(target_options.clone());
            }
            source_editor_ctx.on_form_change.emit((block_id, BlockInstance::Target(Rc::new(target))));
            source_editor_ctx.edit_mode.set(EditMode::Inactive);
        })
    };
    let handle_cancel = {
        let source_editor_ctx = source_editor_ctx.clone();
        Callback::from(move |_| {
            source_editor_ctx.edit_mode.set(EditMode::Inactive);
        })
    };

    html! {
        <EditorFormShell name="input" {sections} active={view_visible.to_string()} on_select={handle_menu_click}
            allow_write={props.allow_write} on_cancel={handle_cancel} on_apply={handle_apply_target}>
            { render_edit_mode() }
        </EditorFormShell>
    }
}

#[cfg(test)]
mod tests {
    use super::{
        bouquet_input_visible, managed_page_visible, music_only_hides_page, ConfigTargetOptionsFormAction,
        ConfigTargetOptionsFormState, TargetFormPage,
    };
    use shared::model::{ConfigTargetDto, ConfigTargetOptions, CurationCatalogSelection, CurationConfigDto};
    use std::{rc::Rc, str::FromStr};
    use yew::prelude::Reducible;

    fn default_options_state() -> Rc<ConfigTargetOptionsFormState> {
        ConfigTargetOptionsFormState { form: ConfigTargetOptions::default(), modified: false }.into()
    }

    #[test]
    fn music_only_targets_keep_mapping_watch_and_bouquet_available() {
        for page in [
            TargetFormPage::Main,
            TargetFormPage::Options,
            TargetFormPage::Mapping,
            TargetFormPage::Rename,
            TargetFormPage::Watch,
        ] {
            assert!(!music_only_hides_page(page, true, false), "music-only targets keep the {page} page");
            assert!(!music_only_hides_page(page, false, false));
        }
        assert!(music_only_hides_page(TargetFormPage::FailoverGroups, true, false));
        assert!(music_only_hides_page(TargetFormPage::ManagedChannels, true, false));
        assert!(!music_only_hides_page(TargetFormPage::ManagedChannels, true, true));
        assert!(managed_page_visible(true, true, false), "existing bindings stay accessible when music-only");
        assert!(!managed_page_visible(true, false, true), "music-only targets cannot create bindings");
        assert!(managed_page_visible(false, false, true));
        assert!(!music_only_hides_page(TargetFormPage::FailoverGroups, false, false));
        assert!(bouquet_input_visible(true), "the bouquet control follows the read permission only");
        assert!(!bouquet_input_visible(false));
    }

    #[test]
    fn target_form_name_edits_preserve_yaml_curation() {
        let dto: shared::model::ConfigTargetDto = serde_json::from_value(serde_json::json!({"name": "before", "curation": {"enabled": false, "tmdb": {"enabled": false, "api": {"access_token": "test-token"}, "trending": [
            {"kind": "movie", "time_window": "week", "limit": 500, "create_xtream_category": false, "category_name": "Saved"},
            {"kind": "tv", "time_window": "day", "limit": 100, "category_name": "Shows"},
            {"kind": "movie", "time_window": "day", "category_name": "Movies"}
        ]}}})).unwrap();
        let state = Rc::new(super::ConfigTargetFormState { form: dto.clone(), modified: false });
        let state = state.reduce(super::ConfigTargetFormAction::Name("after".to_string()));
        assert_eq!(state.form.curation, dto.curation);
        assert_eq!(state.form.name, "after");
    }

    #[test]
    fn target_curation_summary_localizes_selection_and_preserves_provider_counts() {
        let curation: CurationConfigDto = serde_json::from_value(serde_json::json!({
            "catalog_selection": "curated",
            "trakt": {
                "lists": [{"user": "alice", "list_slug": "watchlist", "content_type": "vod", "create_xtream_category": false}],
                "charts": [{"kind": "movies", "chart": "popular", "create_xtream_category": false}]
            },
            "tmdb": {
                "trending": [{"kind": "movie", "time_window": "week", "limit": 500, "create_xtream_category": false}]
            }
        }))
        .unwrap();

        assert_eq!(
            super::curation_catalog_selection_label_key(CurationCatalogSelection::Full),
            "LABEL.TRAKT_CATALOG_SELECTION_FULL"
        );
        assert_eq!(
            super::curation_catalog_selection_label_key(curation.catalog_selection),
            "LABEL.TRAKT_CATALOG_SELECTION_CURATED"
        );
        assert_eq!(super::curation_summary(&curation, "Curated catalog"), "Curated catalog · Trakt: 2 · TMDB: 1");
    }

    #[test]
    fn lowercase_epg_ids_action_updates_nested_option() {
        let state = default_options_state().reduce(ConfigTargetOptionsFormAction::LowercaseEpgIds(true));

        assert!(state.form.epg_output.lowercase_ids);
        assert!(state.modified);
        assert!(!state.form.epg_output.lowercase_xmltv_display_names);
    }

    #[test]
    fn adopt_guide_epg_id_case_defaults_on_and_action_updates_nested_option() {
        let state = default_options_state();
        assert!(state.form.epg_output.adopt_guide_id_case);

        let state = state.reduce(ConfigTargetOptionsFormAction::AdoptGuideEpgIdCase(false));

        assert!(!state.form.epg_output.adopt_guide_id_case);
        assert!(state.modified);
        assert!(!state.form.epg_output.lowercase_ids);
    }

    #[test]
    fn clear_invalid_epg_ids_action_updates_target_option() {
        let state = default_options_state().reduce(ConfigTargetOptionsFormAction::ClearInvalidEpgIds(true));

        assert!(state.form.epg_output.clear_invalid_ids);
        assert!(state.modified);
    }

    #[test]
    fn lowercase_xmltv_display_names_action_updates_nested_option() {
        let state = default_options_state().reduce(ConfigTargetOptionsFormAction::LowercaseXmltvDisplayNames(true));

        assert!(state.form.epg_output.lowercase_xmltv_display_names);
        assert!(state.modified);
        assert!(!state.form.epg_output.lowercase_ids);
    }

    #[test]
    fn target_form_page_failover_groups_round_trips() {
        assert_eq!(
            TargetFormPage::from_str(TargetFormPage::FAILOVER_GROUPS).ok(),
            Some(TargetFormPage::FailoverGroups)
        );
        assert_eq!(TargetFormPage::FailoverGroups.to_string(), TargetFormPage::FAILOVER_GROUPS);
    }

    #[test]
    fn target_form_page_rename_round_trips() {
        assert_eq!(TargetFormPage::from_str(TargetFormPage::RENAME).ok(), Some(TargetFormPage::Rename));
        assert_eq!(TargetFormPage::Rename.to_string(), TargetFormPage::RENAME);
    }

    #[test]
    fn rename_rules_survive_other_edits_and_clear_to_none() {
        use shared::model::{ConfigRenameDto, ItemField};
        let rule = ConfigRenameDto {
            field: ItemField::Group,
            pattern: "^DE".to_string(),
            new_name: "1. DE".to_string(),
            t_pattern: None,
        };
        let initial: Rc<super::ConfigTargetFormState> =
            Rc::new(super::ConfigTargetFormState { form: Default::default(), modified: false });
        let state = initial.reduce(super::ConfigTargetFormAction::Rename(Some(vec![rule.clone()])));
        assert_eq!(state.form.rename, Some(vec![rule.clone()]));
        let state = state.reduce(super::ConfigTargetFormAction::Name("renamed".to_string()));
        assert_eq!(state.form.rename, Some(vec![rule]));
        let state = state.reduce(super::ConfigTargetFormAction::Rename(None));
        assert_eq!(state.form.rename, None);
    }

    #[test]
    fn target_form_page_managed_channels_round_trips() {
        assert_eq!(
            TargetFormPage::from_str(TargetFormPage::MANAGED_CHANNELS).ok(),
            Some(TargetFormPage::ManagedChannels)
        );
        assert_eq!(TargetFormPage::ManagedChannels.to_string(), TargetFormPage::MANAGED_CHANNELS);
    }

    #[test]
    fn target_form_page_sort_and_favourites_round_trip() {
        assert_eq!(TargetFormPage::from_str(TargetFormPage::SORT).ok(), Some(TargetFormPage::Sort));
        assert_eq!(TargetFormPage::Sort.to_string(), TargetFormPage::SORT);
        assert_eq!(TargetFormPage::from_str(TargetFormPage::FAVOURITES).ok(), Some(TargetFormPage::Favourites));
        assert_eq!(TargetFormPage::Favourites.to_string(), TargetFormPage::FAVOURITES);
    }

    fn target_with_sort_favourites_and_plugin_keep() -> ConfigTargetDto {
        serde_json::from_value(serde_json::json!({
            "name": "target",
            "sort": {
                "match_as_ascii": true,
                "strategy": "plugin:my-sorter",
                "rules": [
                    {"target": "group", "field": "title", "order": "asc", "filter": "Group ~ \".*\"", "sequence": []},
                    {"target": "channel", "field": "caption", "order": "desc", "natural": true, "filter": "Group ~ \".*\""}
                ]
            },
            "favourites": [
                {"cluster": "series", "group": "My Favourites", "filter": "Name ~ \"Cinema\"", "match_as_ascii": true}
            ],
            "options": {"deduplicate": {"match_by": "name", "keep": "plugin:my-dedup", "match_as_ascii": true}}
        }))
        .unwrap()
    }

    #[test]
    fn sort_favourites_and_plugin_keep_survive_open_and_save_untouched() {
        use super::HasFormData;
        let dto = target_with_sort_favourites_and_plugin_keep();
        let state = Rc::new(super::ConfigTargetFormState { form: dto.clone(), modified: false });
        assert!(!state.modified());
        assert_eq!(state.data(), &dto);

        let state = state.reduce(super::ConfigTargetFormAction::Sort(dto.sort.clone()));
        assert!(!state.modified());
        let state = state.reduce(super::ConfigTargetFormAction::Favourites(dto.favourites.clone()));
        assert!(!state.modified());

        let state = state.reduce(super::ConfigTargetFormAction::Name("renamed".to_string()));
        assert!(state.modified());
        assert_eq!(state.form.sort, dto.sort);
        assert_eq!(state.form.favourites, dto.favourites);
        let sort = state.form.sort.as_ref().unwrap();
        assert_eq!(sort.rules[0].sequence, Some(Vec::new()));
        assert_eq!(sort.rules[1].sequence, None);
        assert_eq!(sort.strategy.as_ref().map(std::string::ToString::to_string), Some("plugin:my-sorter".to_string()));
    }

    #[test]
    fn edited_sort_and_favourites_mark_the_form_modified() {
        let dto = target_with_sort_favourites_and_plugin_keep();
        let initial: Rc<super::ConfigTargetFormState> =
            Rc::new(super::ConfigTargetFormState { form: dto.clone(), modified: false });
        let cleared = initial.clone().reduce(super::ConfigTargetFormAction::Sort(None));
        assert!(cleared.modified());
        assert_eq!(cleared.form.sort, None);
        let cleared = initial.reduce(super::ConfigTargetFormAction::Favourites(Some(Vec::new())));
        assert!(cleared.modified());
        assert_eq!(cleared.form.favourites, Some(Vec::new()));
    }

    #[test]
    fn deduplicate_keep_options_offer_the_saved_plugin() {
        use shared::model::{DeduplicateKeep, PluginRef};
        let plugin: PluginRef = "plugin:my-dedup".parse().unwrap();
        assert_eq!(
            super::deduplicate_keep_options(&DeduplicateKeep::BestQuality, None),
            [DeduplicateKeep::BestQuality, DeduplicateKeep::First]
        );
        assert_eq!(
            super::deduplicate_keep_options(&DeduplicateKeep::Plugin(plugin.clone()), None),
            [DeduplicateKeep::BestQuality, DeduplicateKeep::First, DeduplicateKeep::Plugin(plugin.clone())]
        );
        assert_eq!(
            super::deduplicate_keep_options(&DeduplicateKeep::First, Some(&plugin)),
            [DeduplicateKeep::BestQuality, DeduplicateKeep::First, DeduplicateKeep::Plugin(plugin)]
        );
    }

    #[test]
    fn the_remembered_plugin_survives_a_built_in_choice() {
        use shared::model::{DeduplicateKeep, PluginRef};
        let plugin: PluginRef = "plugin:my-dedup".parse().unwrap();
        let mut remembered = super::remember_plugin(&DeduplicateKeep::Plugin(plugin.clone()), None);
        assert_eq!(remembered, Some(plugin.clone()));

        remembered = super::remember_plugin(&DeduplicateKeep::First, remembered.as_ref());
        assert_eq!(
            super::deduplicate_keep_options(&DeduplicateKeep::First, remembered.as_ref()),
            [DeduplicateKeep::BestQuality, DeduplicateKeep::First, DeduplicateKeep::Plugin(plugin.clone())],
            "the plugin stays selectable after a built-in choice"
        );

        remembered = super::remember_plugin(&DeduplicateKeep::BestQuality, remembered.as_ref());
        assert_eq!(
            super::deduplicate_keep_options(&DeduplicateKeep::BestQuality, remembered.as_ref()),
            [DeduplicateKeep::BestQuality, DeduplicateKeep::First, DeduplicateKeep::Plugin(plugin)]
        );
    }

    #[test]
    fn toggled_deduplicate_restores_the_remembered_config() {
        use shared::model::{DeduplicateConfig, DeduplicateKeep, DeduplicateMatchBy, PluginRef};
        let plugin: PluginRef = "plugin:my-dedup".parse().unwrap();
        let remembered_plugin =
            DeduplicateConfig { keep: DeduplicateKeep::Plugin(plugin), ..DeduplicateConfig::default() };
        assert_eq!(super::toggled_deduplicate(&None, false, Some(&remembered_plugin)), None);
        assert_eq!(super::toggled_deduplicate(&None, true, None), Some(DeduplicateConfig::default()));
        assert_eq!(super::toggled_deduplicate(&None, true, Some(&remembered_plugin)), Some(remembered_plugin));
        let remembered = DeduplicateConfig {
            match_by: DeduplicateMatchBy::Tmdb,
            keep: DeduplicateKeep::First,
            match_as_ascii: true,
        };
        assert_eq!(
            super::toggled_deduplicate(&None, true, Some(&remembered)),
            Some(remembered),
            "switching back on restores match_by, match_as_ascii and keep, not only the plugin"
        );
        let current = DeduplicateConfig { keep: DeduplicateKeep::First, ..DeduplicateConfig::default() };
        assert_eq!(super::toggled_deduplicate(&Some(current.clone()), true, None), Some(current));
    }

    #[test]
    fn deduplicate_action_marks_modified_only_on_real_change() {
        use shared::model::DeduplicateConfig;
        let state = default_options_state().reduce(ConfigTargetOptionsFormAction::Deduplicate(None));
        assert!(!state.modified);
        let state = default_options_state()
            .reduce(ConfigTargetOptionsFormAction::Deduplicate(Some(DeduplicateConfig::default())));
        assert!(state.modified);
        assert_eq!(state.form.deduplicate, Some(DeduplicateConfig::default()));
    }
}
