pub mod bulk_edit;
pub mod bulk_tools;
pub mod channel_choice;
pub mod channel_order_panel;
pub mod detail_panel;
pub mod edit_panel;
pub mod epg_picker;
pub mod identity;
pub mod image_preview;
pub mod live_view;
pub mod orphans_view;
pub mod poster_grid;
pub mod sidebar;
pub mod sort;

use crate::{
    app::{
        components::{
            failover_groups::FailoverGroupsPreselect,
            menu_item::MenuItem,
            popup_menu::{PopupMenu, PopupMenuPlacement},
            recording::{
                ensure_recording_available, target_for_id, target_name_for_id, PaddingBounds, RecordingForm,
                RecordingFormPrefill,
            },
            DropDownOption, DropDownSelection, IconButton, NoContent, PlayPreviewDialog, PlayTarget,
            PluginActionDialog, PluginActionMenuItems, PluginActionRequest, PluginSlot, Search, Select, SplitButton,
            SplitPane, TextButton, PLAY_PERMISSION,
        },
        context::{ConfigContext, FailoverGroupsNavigation, PlaylistContext, PlaylistExplorerContext},
    },
    hooks::{use_clipboard_copy, use_service_context},
    html_if,
    i18n::use_translation,
    model::{BusyStatus, DialogAction, DialogActions, DialogResult, EventMessage},
    services::{CreateRecordingTaskRequest, DialogService, RecordingService, RecordingSourceInput},
    utils::is_mobile_viewport,
};
/// Minimum star rating the VOD/series rating filter starts with.
const DEFAULT_MIN_RATING: u8 = 6;
/// Gap between a poster card's action button and its menu (same as `Select`).
const CARD_POPUP_GAP_PX: f64 = 2.0;
/// Thresholds offered by the rating filter dropdown.
const RATING_FILTER_STEPS: [u8; 9] = [1, 2, 3, 4, 5, 6, 7, 8, 9];

pub use bulk_edit::BulkEditPanel;
use bulk_tools::{
    apply_hidden_overlay, apply_undo_snapshot, group_vids, hidden_item_keys, input_identity_classes, item_override_key,
    merge_undo_patched_onto_current, override_file_dto_error, range_vids, translate_bulk_error, BulkUndoEmission,
    UndoSnapshot,
};
use channel_order_panel::ChannelOrderPanel;
pub use detail_panel::*;
use identity::{use_identity_revision, BulkSavedRows, CatalogGeneration, GroupOrderUpdate, Id};
pub use live_view::*;
pub use orphans_view::ExplorerOrphansView;
pub use poster_grid::*;
use serde_json::{json, Value};
use shared::{
    error::TuliproxError,
    model::{
        recording::RecordingVisibility, ChannelMemberRefDto, ItemPatchDto, OverrideScopeDto, Permission,
        PlaylistItemType, PlaylistRequest, PlaylistUrlResolveRequest, PluginChannelContextDto, PluginSlotDto,
        SearchRequest, SeriesStreamDetailEpisodeProperties, SeriesStreamProperties, SourcesConfigDto,
        UiPlaylistCategories, UiPlaylistGroup, UiPlaylistItem, VirtualId, XtreamCluster,
    },
    utils::format_float_localized,
};
pub use sidebar::*;
pub use sort::*;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Display,
    rc::Rc,
    str::FromStr,
};
use wasm_bindgen::{prelude::Closure, JsCast};
use yew::{platform::spawn_local, prelude::*};

const COPY_LINK_TULIPROX_VIRTUAL_ID: &str = "copy_link_tuliprox_virtual_id";
const COPY_LINK_TULIPROX_WEBPLAYER_URL: &str = "copy_link_tuliprox_webplayer_url";
const COPY_LINK_PROVIDER_URL: &str = "copy_link_provider_url";
const RECORD_ITEM: &str = "record_item";
const PLAY_ITEM: &str = "play_item";
const OPEN_FAILOVER_GROUP: &str = "open_failover_group";
const ADD_TO_FAILOVER_GROUP: &str = "add_to_failover_group";
const TP_EXPLORER_SEARCH_FIELDS_KEY: &str = "tp-explorer-search-fields";

#[derive(Clone)]
pub struct ChannelSelection {
    pub virtual_id: VirtualId,
    pub cluster: XtreamCluster,
    pub item_type: PlaylistItemType,
    pub downloadable: bool,
    pub url: String,
    pub title: String,
    pub input_name: String,
    pub input_stream_id: String,
    /// What a plugin may see of the channel; never carries a URL.
    pub plugin_context: PluginChannelContextDto,
}

/// The slot context of a playlist item. Stream and catch-up URLs embed provider
/// credentials, so none of them is copied.
#[must_use]
pub fn plugin_channel_context(item: &UiPlaylistItem) -> PluginChannelContextDto {
    PluginChannelContextDto {
        virtual_id: item.virtual_id,
        name: item.name.to_string(),
        title: item.title.to_string(),
        group: item.group.to_string(),
        item_type: item.item_type.as_str().to_string(),
        epg_channel_id: item.epg_channel_id.as_ref().map(ToString::to_string),
        input_name: (!item.input_name.is_empty()).then(|| item.input_name.to_string()),
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ExplorerAction {
    Play,
    CopyLinkTuliproxVirtualId,
    CopyLinkTuliproxWebPlayerUrl,
    CopyLinkProviderUrl,
    Record,
    OpenFailoverGroup,
    AddToFailoverGroup,
}

impl Display for ExplorerAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Play => PLAY_ITEM,
                Self::CopyLinkTuliproxVirtualId => COPY_LINK_TULIPROX_VIRTUAL_ID,
                Self::CopyLinkTuliproxWebPlayerUrl => COPY_LINK_TULIPROX_WEBPLAYER_URL,
                Self::CopyLinkProviderUrl => COPY_LINK_PROVIDER_URL,
                Self::Record => RECORD_ITEM,
                Self::OpenFailoverGroup => OPEN_FAILOVER_GROUP,
                Self::AddToFailoverGroup => ADD_TO_FAILOVER_GROUP,
            }
        )
    }
}

impl FromStr for ExplorerAction {
    type Err = TuliproxError;

    fn from_str(s: &str) -> Result<Self, TuliproxError> {
        if s.eq(PLAY_ITEM) {
            Ok(Self::Play)
        } else if s.eq(COPY_LINK_TULIPROX_VIRTUAL_ID) {
            Ok(Self::CopyLinkTuliproxVirtualId)
        } else if s.eq(COPY_LINK_TULIPROX_WEBPLAYER_URL) {
            Ok(Self::CopyLinkTuliproxWebPlayerUrl)
        } else if s.eq(COPY_LINK_PROVIDER_URL) {
            Ok(Self::CopyLinkProviderUrl)
        } else if s.eq(RECORD_ITEM) {
            Ok(Self::Record)
        } else if s.eq(OPEN_FAILOVER_GROUP) {
            Ok(Self::OpenFailoverGroup)
        } else if s.eq(ADD_TO_FAILOVER_GROUP) {
            Ok(Self::AddToFailoverGroup)
        } else {
            Err(TuliproxError::Config(format!("Unknown ExplorerAction: {s}")))
        }
    }
}

#[must_use]
pub fn can_show_record_action(can_write_recordings: bool, selected_channel: Option<&ChannelSelection>) -> bool {
    can_write_recordings
        && selected_channel.is_some_and(|item| item.cluster == XtreamCluster::Live || item.downloadable)
}

/// The entry to preview for a selection, or `None` when it cannot be played
/// in the browser. Playing needs a target: the webplayer address names one.
#[must_use]
pub fn play_target_for_selection(
    selected_channel: &ChannelSelection,
    target_id: u16,
    revision: Option<String>,
) -> Option<PlayTarget> {
    let title = if selected_channel.title.trim().is_empty() {
        &selected_channel.plugin_context.name
    } else {
        &selected_channel.title
    };
    PlayTarget::new(
        title,
        target_id,
        selected_channel.virtual_id.get(),
        selected_channel.cluster,
        selected_channel.item_type,
        &selected_channel.url,
        revision,
    )
}

/// Whether the menu offers playing: the account may ask for a webplayer
/// address (the playlist read permission), a target is browsed, and the
/// selected entry can be played at all.
#[must_use]
pub fn can_show_play_action(
    can_read_playlist: bool,
    target_id: Option<u16>,
    selected_channel: Option<&ChannelSelection>,
) -> bool {
    can_read_playlist
        && target_id.is_some_and(|id| {
            selected_channel.is_some_and(|selection| play_target_for_selection(selection, id, None).is_some())
        })
}

/// Name of the browsed target when it has failover groups enabled.
#[must_use]
pub fn failover_group_target(
    request: Option<&PlaylistRequest>,
    sources: Option<&SourcesConfigDto>,
    input_name: &str,
) -> Option<String> {
    let PlaylistRequest::Target(target_id) = request? else { return None };
    let target = target_for_id(sources?, *target_id, Some(input_name))?;
    target.options.as_ref()?.failover_groups.as_ref()?.enabled.then(|| target.name.clone())
}

/// Live channels of a target with failover groups can be opened in, or added to, a failover group; the channel
/// reference needs the id the provider gave the stream.
#[must_use]
pub fn can_show_failover_group_actions(
    selected_channel: Option<&ChannelSelection>,
    failover_target: Option<&str>,
) -> bool {
    failover_target.is_some()
        && selected_channel.is_some_and(|item| item.cluster == XtreamCluster::Live && !item.input_stream_id.is_empty())
}

fn channel_preselect_title<'a>(title: &'a str, name: &'a str) -> &'a str {
    if title.trim().is_empty() {
        name
    } else {
        title
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum ExplorerLevel {
    Browser,
    SeriesEpisodes(Rc<UiPlaylistItem>, Option<Box<SeriesStreamProperties>>),
}

#[must_use]
pub fn selected_group_from_id(id: &str) -> SelectedGroup {
    match id {
        "__all__" => SelectedGroup::All,
        "__without_epg__" => SelectedGroup::WithoutEpg,
        "__edited__" => SelectedGroup::Edited,
        s if s.starts_with("grp:") => SelectedGroup::Group(s[4..].into()),
        _ => SelectedGroup::All,
    }
}

/// Determines the next `ExplorerLevel` when a group is selected in the sidebar.
///
/// If the user was viewing series episodes, selecting any group returns them to
/// the catalog browser so the selected group is displayed.
#[must_use]
pub fn level_after_group_select(current: &ExplorerLevel) -> ExplorerLevel {
    match current {
        ExplorerLevel::SeriesEpisodes(_, _) => ExplorerLevel::Browser,
        ExplorerLevel::Browser => ExplorerLevel::Browser,
    }
}

/// Determines the next `ExplorerLevel` when a search is executed or cleared.
///
/// Running a search while viewing episodes returns to the catalog browser to show
/// matching items.
#[must_use]
pub fn level_after_search(current: &ExplorerLevel) -> ExplorerLevel {
    match current {
        ExplorerLevel::SeriesEpisodes(_, _) => ExplorerLevel::Browser,
        ExplorerLevel::Browser => ExplorerLevel::Browser,
    }
}

/// Returns the default override scope for an explorer playlist source.
#[must_use]
pub const fn default_bulk_scope(request: Option<&PlaylistRequest>) -> OverrideScopeDto {
    if matches!(request, Some(PlaylistRequest::Target(_))) {
        OverrideScopeDto::Target
    } else {
        OverrideScopeDto::Input
    }
}

/// Computes the pending-group-order cluster set after a save or conflict reload.
///
/// Only `Some(true)` marks a cluster as pending; `Some(false)` or `None` never clears an
/// existing pending marker because only a full playlist reload applies stored changes.
#[must_use]
pub fn apply_pending_group_order_update(
    current: &HashSet<XtreamCluster>,
    cluster: XtreamCluster,
    pending_flag: Option<bool>,
) -> HashSet<XtreamCluster> {
    let mut next = current.clone();
    if pending_flag == Some(true) {
        next.insert(cluster);
    }
    next
}

/// Saved group orders by cluster, re-applied whenever a later update changes the catalog.
pub type SavedGroupOrders = HashMap<XtreamCluster, Vec<String>>;

/// Applies a saved group order to the source catalog and to the visible (possibly
/// search-filtered) catalog.
///
/// The source keeps local edits such as items moved into a new group; the visible catalog is
/// reordered instead of replaced, so an active search keeps its filter.
#[must_use]
pub fn apply_group_order_update(
    source: &UiPlaylistCategories,
    visible: Option<&UiPlaylistCategories>,
    cluster: XtreamCluster,
    order: &[String],
) -> (UiPlaylistCategories, Option<UiPlaylistCategories>) {
    (
        reorder_categories_groups(source, cluster, order),
        visible.map(|visible| reorder_categories_groups(visible, cluster, order)),
    )
}

/// Applies committed bulk item patches to the catalog current at completion and re-applies every
/// saved group order.
///
/// A bulk result that lands after an order save therefore keeps that order, and the opposite
/// completion order yields the same catalog.
#[must_use]
pub fn apply_bulk_update(
    source: &UiPlaylistCategories,
    visible: Option<&UiPlaylistCategories>,
    patches: &edit_panel::BulkPatchMap,
    saved_orders: &SavedGroupOrders,
) -> (UiPlaylistCategories, Option<UiPlaylistCategories>) {
    let apply = |categories: &UiPlaylistCategories, patches: &edit_panel::BulkPatchMap| {
        saved_orders
            .iter()
            .fold(edit_panel::apply_bulk_patches_to_categories(categories, patches), |current, (cluster, order)| {
                reorder_categories_groups(&current, *cluster, order)
            })
    };
    // The visible catalog is the search-filtered view: a patch for a
    // row outside the active search must not insert that row into
    // the view. The source catalog still receives every patch.
    let visible_patches = visible.map(|visible| {
        let visible_ids: std::collections::HashSet<(XtreamCluster, u32)> = [
            (XtreamCluster::Live, visible.live.as_ref()),
            (XtreamCluster::Video, visible.vod.as_ref()),
            (XtreamCluster::Series, visible.series.as_ref()),
        ]
        .into_iter()
        .flat_map(|(cluster, groups)| {
            groups.into_iter().flat_map(move |groups| {
                groups.iter().flat_map(move |group| group.channels.iter().map(move |item| (cluster, item.virtual_id)))
            })
        })
        .collect();
        patches.iter().filter(|(key, _)| visible_ids.contains(key)).map(|(key, item)| (*key, item.clone())).collect()
    });
    (
        apply(source, patches),
        match (visible, &visible_patches) {
            (Some(visible), Some(visible_patches)) => Some(apply(visible, visible_patches)),
            _ => None,
        },
    )
}

/// Computes the bulk-edit scope after a potential playlist source or revision change.
#[must_use]
pub const fn resolve_bulk_scope_after_source_change(
    current_scope: OverrideScopeDto,
    request: Option<&PlaylistRequest>,
    source_changed: bool,
) -> OverrideScopeDto {
    if source_changed {
        default_bulk_scope(request)
    } else {
        current_scope
    }
}

#[derive(Properties, PartialEq)]
pub struct PlaylistExplorerProps {
    pub stale_target: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShiftEvent {
    KeyDown,
    KeyUp,
    Blur,
}

fn next_shift_pressed(_current: bool, event: ShiftEvent) -> bool {
    match event {
        ShiftEvent::KeyDown => true,
        ShiftEvent::KeyUp | ShiftEvent::Blur => false,
    }
}

#[derive(Clone, PartialEq, Debug, Default)]
struct HiddenSourceBinding {
    request: Option<PlaylistRequest>,
    target_name: Option<String>,
}

#[derive(Clone, PartialEq, Debug, Default)]
struct HiddenOverrideState {
    binding: Option<HiddenSourceBinding>,
    keys: HashSet<(String, shared::model::OverrideItemKind, String)>,
}

fn active_hidden_keys<'a>(
    state: &'a HiddenOverrideState,
    current: &HiddenSourceBinding,
) -> &'a HashSet<(String, shared::model::OverrideItemKind, String)> {
    static EMPTY: std::sync::OnceLock<HashSet<(String, shared::model::OverrideItemKind, String)>> =
        std::sync::OnceLock::new();
    if state.binding.as_ref() == Some(current) {
        &state.keys
    } else {
        EMPTY.get_or_init(HashSet::new)
    }
}

/// Moves the shift anchor back inside the selection when it
/// points at a row that is no longer selected or no longer in
/// the visible order: the nearest remaining selected row in
/// `ordered` takes over (the first such row when the old anchor
/// has no position there), else the smallest selected id. An
/// empty selection carries no anchor.
fn repair_anchor(set: &HashSet<u32>, anchor: &mut Option<u32>, ordered: &[u32]) {
    let valid =
        anchor.is_some_and(|current| set.contains(&current) && (ordered.is_empty() || ordered.contains(&current)));
    if valid {
        return;
    }
    let old_position = anchor.and_then(|current| ordered.iter().position(|vid| *vid == current));
    let nearest = ordered
        .iter()
        .enumerate()
        .filter(|(_, vid)| set.contains(vid))
        .min_by_key(|(position, _)| (old_position.map_or(0, |old| old.abs_diff(*position)), *position))
        .map(|(_, vid)| *vid);
    *anchor = nearest.or_else(|| set.iter().min().copied());
}

/// Toggles one id and keeps the shift anchor inside the
/// selection: an empty selection carries no anchor.
fn toggle_select_state(set: &mut HashSet<u32>, anchor: &mut Option<u32>, vid: u32, ordered: &[u32]) {
    if set.remove(&vid) {
        repair_anchor(set, anchor, ordered);
    } else {
        set.insert(vid);
        *anchor = Some(vid);
    }
}

/// Selects or deselects one page of rows, then repairs the
/// shift anchor so a non-empty selection always carries one
/// inside the visible order.
fn select_page_state(set: &mut HashSet<u32>, anchor: &mut Option<u32>, vids: &[u32], select: bool, ordered: &[u32]) {
    for vid in vids {
        if select {
            set.insert(*vid);
        } else {
            set.remove(vid);
        }
    }
    repair_anchor(set, anchor, ordered);
}

fn clear_selection_state(ids: &mut HashSet<u32>, anchor: &mut Option<u32>) {
    ids.clear();
    *anchor = None;
}

fn clear_selection(selected_ids: &UseStateHandle<HashSet<u32>>, selection_anchor: &Rc<RefCell<Option<u32>>>) {
    let mut empty = HashSet::new();
    let mut anchor = selection_anchor.borrow_mut();
    clear_selection_state(&mut empty, &mut anchor);
    selected_ids.set(empty);
}

/// Allocates the next undo save sequence from the Explorer-owned
/// cell shared by the bulk edit panel and the bulk tools, so a
/// save after the panel reopens still outranks every sequence
/// the watermark here has already accepted.
pub(crate) fn allocate_undo_save_seq(cell: &std::cell::RefCell<u64>) -> u64 {
    let mut value = cell.borrow_mut();
    *value = value.wrapping_add(1).max(1);
    *value
}

fn accept_captured_undo(
    emission: BulkUndoEmission,
    latest_gen: &CatalogGeneration,
    next_id: &mut u64,
    active_undo_id: &mut Option<u64>,
    last_seq: &mut u64,
) -> Option<Option<UndoSnapshot>> {
    // Save-start order decides: a save that started earlier but
    // finished after a newer save must not replace the newer
    // save's undo snapshot.
    if emission.seq <= *last_seq {
        return None;
    }
    if !emission.generation.matches_source(latest_gen) || emission.generation.cluster_visit != latest_gen.cluster_visit
    {
        return None;
    }
    *last_seq = emission.seq;
    if let Some(payload) = emission.payload {
        *next_id = next_id.wrapping_add(1).max(1);
        let id = *next_id;
        *active_undo_id = Some(id);
        Some(Some(UndoSnapshot {
            id,
            scope: emission.scope,
            target_name: emission.target_name,
            patches: payload.patches,
            revisions: payload.revisions,
        }))
    } else {
        *active_undo_id = None;
        Some(None)
    }
}

fn finish_undo_snapshot(
    snapshot: UndoSnapshot,
    remaining_patches: Vec<ItemPatchDto>,
    dispatch_gen: &CatalogGeneration,
    latest_gen: &CatalogGeneration,
    active_undo_id: &mut Option<u64>,
) -> Option<Option<UndoSnapshot>> {
    if !dispatch_gen.matches_source(latest_gen)
        || dispatch_gen.cluster_visit != latest_gen.cluster_visit
        || *active_undo_id != Some(snapshot.id)
    {
        return None;
    }
    if remaining_patches.is_empty() {
        *active_undo_id = None;
        Some(None)
    } else {
        Some(Some(UndoSnapshot { patches: remaining_patches, ..snapshot }))
    }
}

/// Maps every input name (parent or alias) to its full identity
/// class, so hidden keys match items under any member name.
fn hidden_input_classes(sources: Option<&shared::model::SourcesConfigDto>) -> HashMap<String, Vec<String>> {
    input_identity_classes(sources)
}

/// Every catalog item of the live source catalog, in catalog order.
fn source_catalog_items(source: &shared::model::UiPlaylistCategories) -> Vec<Rc<UiPlaylistItem>> {
    let mut items = Vec::new();
    for groups in [&source.live, &source.vod, &source.series].into_iter().flatten() {
        for group in groups {
            items.extend(group.channels.iter().cloned());
        }
    }
    items
}

/// Whether an undo completion may still publish its rows: the
/// dispatch generation still matches the live source and no newer
/// bulk save took over the active undo snapshot meanwhile.
/// Whether committed undo rows may reconcile onto the live
/// catalog. The snapshot guard stays with the undo snapshot
/// itself (`finish_undo_snapshot`): a newer snapshot installed
/// while this undo ran must not drop rows the server already
/// committed, it only supersedes the snapshot bookkeeping.
fn undo_rows_still_current(matches_source: bool) -> bool { matches_source }

fn merge_hidden_layer(
    keys: &mut HashSet<(String, shared::model::OverrideItemKind, String)>,
    result: Result<Option<&shared::model::OverrideFileDto>, ()>,
    name: &str,
    overlay: bool,
    classes: &HashMap<String, Vec<String>>,
) -> Result<(), ()> {
    let file = result?;
    if let Some(file) = file {
        if override_file_dto_error(file).is_some() {
            return Err(());
        }
        if overlay {
            apply_hidden_overlay(keys, &file.entries, name, classes);
        } else {
            keys.extend(hidden_item_keys(&file.entries, name, classes));
        }
    }
    Ok(())
}

async fn refresh_hidden_override_ids<FOv, FutOv, S>(
    files: Vec<(OverrideScopeDto, String, bool)>,
    generation: u64,
    clear_on_error: bool,
    fetch_generation: std::rc::Rc<std::cell::RefCell<u64>>,
    fetch_overrides: FOv,
    set_hidden: S,
    classes: &HashMap<String, Vec<String>>,
) where
    FOv: Fn(OverrideScopeDto, String) -> FutOv,
    FutOv: std::future::Future<Output = Result<Option<shared::model::OverrideFileDto>, String>>,
    S: Fn(HashSet<(String, shared::model::OverrideItemKind, String)>),
{
    let mut keys = HashSet::new();
    for (scope, name, overlay) in files {
        let result = fetch_overrides(scope, name.clone()).await;
        if *fetch_generation.borrow() != generation {
            return;
        }
        match &result {
            Err(err) => log::warn!("Failed to read hidden overrides for {scope:?}/{name}: {err}"),
            Ok(Some(file)) => {
                if let Some(err) = override_file_dto_error(file) {
                    log::warn!("Invalid hidden overrides for {scope:?}/{name}: {err}");
                }
            }
            Ok(None) => {}
        }
        if merge_hidden_layer(
            &mut keys,
            result.as_ref().map(|opt| opt.as_ref()).map_err(|_| ()),
            &name,
            overlay,
            classes,
        )
        .is_err()
        {
            // A same-view refetch keeps the previous complete set.
            // After a view target change that set belongs to the old
            // view, so a failed fetch installs an empty set instead
            // of leaking the old view's hidden items into the new one.
            if clear_on_error && *fetch_generation.borrow() == generation {
                set_hidden(HashSet::new());
            }
            return;
        }
    }
    if *fetch_generation.borrow() == generation {
        set_hidden(keys);
    }
}

#[component]
pub fn PlaylistExplorer(props: &PlaylistExplorerProps) -> Html {
    let explorer_ctx = use_context::<PlaylistExplorerContext>();
    let failover_navigation = use_context::<FailoverGroupsNavigation>();
    let cfg_ctx = use_context::<ConfigContext>();
    let playlist_scope = use_context::<PlaylistContext>().and_then(|ctx| ctx.revision);
    let dialog_ctx = use_context::<DialogService>();
    let translate = use_translation();

    let (Some(context), Some(config_ctx), Some(dialog)) = (explorer_ctx, cfg_ctx, dialog_ctx) else {
        log::error!("PlaylistExplorer rendered without required context providers");
        return html! { <NoContent text={translate.t("LABEL.NO_CONTENT")} /> };
    };

    let service_ctx = use_service_context();
    let can_write = service_ctx.auth.has_permission(Permission::PlaylistWrite);
    let can_write_sources = service_ctx.auth.has_permission(Permission::SourceWrite);
    let can_write_recordings = service_ctx.auth.has_permission(Permission::RecordingCreate);
    let can_read_playlist = service_ctx.auth.has_permission(PLAY_PERMISSION);
    let is_admin_role = service_ctx.auth.is_admin();

    let (target_id, target_name) = match context.playlist_request.as_ref() {
        Some(PlaylistRequest::Target(id)) => {
            let name = config_ctx
                .config
                .as_ref()
                .and_then(|app_config| target_name_for_id(&app_config.sources, *id, None))
                .or_else(|| (*context.target_name).clone());
            (Some(*id), name)
        }
        _ => (None, None),
    };

    let recording_padding = {
        let rec = config_ctx
            .config
            .as_ref()
            .and_then(|cfg| cfg.config.video.as_ref())
            .and_then(|video| video.recording.as_ref());
        PaddingBounds {
            default_pre_roll_secs: rec.and_then(|c| c.default_pre_roll_secs).unwrap_or(0),
            max_pre_roll_secs: rec.map_or(900, |c| c.max_pre_roll_secs),
            default_post_roll_secs: rec.and_then(|c| c.default_post_roll_secs).unwrap_or(0),
            max_post_roll_secs: rec.map_or(1800, |c| c.max_post_roll_secs),
        }
    };
    let recording_padding = Rc::new(recording_padding);

    let active_cluster = use_state(|| XtreamCluster::Live);
    let current_level = use_state(|| ExplorerLevel::Browser);
    let playlist = use_state(|| (*context.playlist).clone());
    // Revision of the catalog currently shown. Hook dependencies compare this counter (or an
    // `Id`) instead of the playlist value, so a render costs a pointer comparison instead of
    // several full catalog scans.
    let playlist_revision = use_identity_revision(&playlist);
    // Set when this component writes the context playlist itself (item/bulk updates) so the sync
    // effect can tell its own write apart from a freshly loaded playlist.
    let self_written_playlist = use_mut_ref(|| None::<Rc<UiPlaylistCategories>>);
    // Catalogs as of the latest render or local write. Async result handlers reconcile against
    // these instead of the snapshot of the render that dispatched them, so a late bulk or
    // group-order result never rolls back an update that landed in between.
    let current_source_catalog = use_mut_ref(|| (*context.playlist).clone());
    let current_visible_catalog = use_mut_ref(|| (*playlist).clone());
    // Orders saved in this session, keyed by cluster. A bulk completion re-applies them so item
    // patches keep the saved order.
    let saved_group_orders = use_mut_ref(SavedGroupOrders::new);

    let commit_catalogs = {
        let set_playlist = playlist.clone();
        let explorer_ctx = context.clone();
        let self_written = self_written_playlist.clone();
        let current_source_catalog = current_source_catalog.clone();
        let current_visible_catalog = current_visible_catalog.clone();
        Rc::new(move |source: Rc<UiPlaylistCategories>, visible: Option<Rc<UiPlaylistCategories>>| {
            let visible = visible.unwrap_or_else(|| source.clone());
            *current_source_catalog.borrow_mut() = Some(source.clone());
            *current_visible_catalog.borrow_mut() = Some(visible.clone());
            set_playlist.set(Some(visible));
            *self_written.borrow_mut() = Some(source.clone());
            explorer_ctx.playlist.set(Some(source));
        })
    };

    let incoming_playlist = (*context.playlist).clone();
    let context_playlist_revision = use_identity_revision(&context.playlist);
    // Track external loads/reloads and source switches synchronously during render so in-flight
    // async results observe the new generation before post-render effects run.
    let seen_source =
        use_mut_ref(|| (incoming_playlist.clone(), (*context.playlist_request).clone(), target_name.clone()));
    let source_revision_ref = use_mut_ref(|| 0u32);
    let cluster_visit_ref = use_mut_ref(|| 0u64);
    let latest_incoming_playlist = use_mut_ref(|| incoming_playlist.clone());
    *latest_incoming_playlist.borrow_mut() = incoming_playlist.clone();
    {
        let mut seen = seen_source.borrow_mut();
        let playlist_changed = match (&seen.0, &incoming_playlist) {
            (Some(prev), Some(curr)) => !Rc::ptr_eq(prev, curr),
            (None, None) => false,
            _ => true,
        };
        let request_changed = seen.1 != *context.playlist_request;
        let target_changed = seen.2 != target_name;
        let is_self_write = if playlist_changed && !request_changed && !target_changed {
            let written = self_written_playlist.borrow();
            matches!((incoming_playlist.as_ref(), written.as_ref()), (Some(curr), Some(w)) if Rc::ptr_eq(curr, w))
        } else {
            false
        };
        if playlist_changed {
            self_written_playlist.borrow_mut().take();
        }
        if (playlist_changed && !is_self_write) || request_changed || target_changed {
            *seen = (incoming_playlist.clone(), (*context.playlist_request).clone(), target_name.clone());
            let mut rev = source_revision_ref.borrow_mut();
            *rev = rev.wrapping_add(1);
        } else if playlist_changed {
            seen.0 = incoming_playlist;
        }
    }
    let source_revision = *source_revision_ref.borrow();
    let current_generation = CatalogGeneration {
        source_revision,
        catalog_revision: context_playlist_revision,
        target_name: target_name.clone(),
        cluster: *active_cluster,
        cluster_visit: *cluster_visit_ref.borrow(),
    };
    let latest_generation = use_mut_ref(|| current_generation.clone());
    *latest_generation.borrow_mut() = current_generation.clone();

    let (default_sort, default_desc) = default_sort_for_kind(*active_cluster);
    let active_sort = use_state(|| default_sort);
    let active_desc = use_state(|| default_desc);

    let selected_group = use_state(|| SelectedGroup::All);
    let selected_item = use_state(|| None::<Rc<UiPlaylistItem>>);
    let is_vod_list_view = use_state(|| false);

    let selected_ids = use_state(HashSet::<u32>::new);
    let selection_anchor = use_mut_ref(|| None::<u32>);
    let shift_pressed = use_mut_ref(|| false);
    let bulk_undo = use_state(|| None::<UndoSnapshot>);
    let next_undo_id = use_mut_ref(|| 0u64);
    let last_undo_seq = use_mut_ref(|| 0u64);
    // Save sequences are allocated here, beside the watermark
    // that compares them, so reopening the bulk panel cannot
    // restart the numbering below an accepted sequence.
    let undo_save_seq = use_mut_ref(|| 0u64);
    let active_undo_id = use_mut_ref(|| None::<u64>);
    let show_hidden = use_state(|| true);
    let hidden_override_ids = use_state(HiddenOverrideState::default);
    // Bumped when the orphan cleanup dialog closes, so discarded
    // hidden overrides drop out of the badge/filter set.
    let hidden_refresh_seq = use_state(|| 0u32);
    let hidden_classes = hidden_input_classes(config_ctx.config.as_ref().map(|app_config| &app_config.sources));
    let hidden_classes_for_undo = hidden_classes.clone();
    let current_hidden_binding =
        HiddenSourceBinding { request: (*context.playlist_request).clone(), target_name: target_name.clone() };
    // Generation of the current hidden-ids fetch: a late answer
    // of an older fetch must not overwrite the current target.
    let hidden_fetch_generation = use_mut_ref(|| 0u64);
    // View target of the current hidden-ids fetch. A fetch for a
    // different target must not inherit this target's hidden set.
    let hidden_fetch_target = use_mut_ref(|| None::<(bool, Option<String>)>);
    let is_bulk_edit_open = use_state(|| false);
    let is_orphans_open = use_state(|| false);
    let pending_group_order_clusters = use_state(HashSet::<XtreamCluster>::new);
    let channel_reorder_open = use_state(|| false);
    let channel_order_dirty = Rc::clone(&context.channel_order_dirty);

    let is_target_view = matches!(context.playlist_request.as_ref(), Some(PlaylistRequest::Target(_)));
    let bulk_scope = use_state(|| default_bulk_scope(context.playlist_request.as_ref()));
    {
        let bulk_scope = bulk_scope.clone();
        use_effect_with(((*context.playlist_request).clone(), source_revision), move |(req, _)| {
            bulk_scope.set(resolve_bulk_scope_after_source_change(*bulk_scope, req.as_ref(), true));
            || {}
        });
    }

    // Shift state for range selection: checkbox change events carry no modifier, so the
    // window listeners track the physical Shift key while it is held and clear on blur.
    {
        let shift_pressed = shift_pressed.clone();
        use_effect_with((), move |()| {
            let on_key = |kind: ShiftEvent| {
                let shift_pressed = shift_pressed.clone();
                Closure::<dyn FnMut(web_sys::KeyboardEvent)>::wrap(Box::new(move |event: web_sys::KeyboardEvent| {
                    if event.key() == "Shift" {
                        let next = next_shift_pressed(*shift_pressed.borrow(), kind);
                        *shift_pressed.borrow_mut() = next;
                    }
                }))
            };
            let onkeydown = on_key(ShiftEvent::KeyDown);
            let onkeyup = on_key(ShiftEvent::KeyUp);
            let onblur = {
                let shift_pressed = shift_pressed.clone();
                Closure::<dyn FnMut(web_sys::FocusEvent)>::wrap(Box::new(move |_event: web_sys::FocusEvent| {
                    let next = next_shift_pressed(*shift_pressed.borrow(), ShiftEvent::Blur);
                    *shift_pressed.borrow_mut() = next;
                }))
            };
            if let Some(win) = web_sys::window() {
                let _ = win.add_event_listener_with_callback("keydown", onkeydown.as_ref().unchecked_ref());
                let _ = win.add_event_listener_with_callback("keyup", onkeyup.as_ref().unchecked_ref());
                let _ = win.add_event_listener_with_callback("blur", onblur.as_ref().unchecked_ref());
            }
            move || {
                if let Some(win) = web_sys::window() {
                    let _ = win.remove_event_listener_with_callback("keydown", onkeydown.as_ref().unchecked_ref());
                    let _ = win.remove_event_listener_with_callback("keyup", onkeyup.as_ref().unchecked_ref());
                    let _ = win.remove_event_listener_with_callback("blur", onblur.as_ref().unchecked_ref());
                }
                drop(onkeydown);
                drop(onkeyup);
                drop(onblur);
            }
        });
    }

    // Filter chip states
    let filter_without_epg = use_state(|| false);
    let filter_edited = use_state(|| false);
    let filter_rating = use_state(|| false);
    let filter_rating_min = use_state(|| DEFAULT_MIN_RATING);

    // Context popup & selection
    let selected_channel = use_state(|| None::<ChannelSelection>);
    let play_target = use_state(|| None::<PlayTarget>);
    // The plugin action being shown in its dialog, with the context it was opened with.
    let plugin_action = use_state(|| None::<(PluginActionRequest, Value)>);
    let popup_anchor_ref = use_state(|| None::<web_sys::Element>);
    let popup_is_open = use_state(|| false);
    let popup_scope = use_state(|| None::<String>);
    let popup_invalid = props.stale_target || (is_target_view && *popup_scope != playlist_scope);
    let menu_open = *popup_is_open && !popup_invalid;
    let copy_to_clipboard = use_clipboard_copy();
    let is_mobile = use_state(is_mobile_viewport);
    let search_reset_seq = use_state(|| 0u32);

    {
        let popup_is_open = popup_is_open.clone();
        use_effect_with(popup_invalid, move |&invalid| {
            if invalid {
                popup_is_open.set(false);
            }
        });
    }

    // Keep mobile state in sync on resize, and close context/dropdown menus on viewport change.
    // The listener is registered once, so it reads the current values through refs that every render
    // refreshes; reading the state handles captured at registration would see the first render only.
    let mobile_now = use_mut_ref(|| *is_mobile);
    let popup_open_now = use_mut_ref(|| false);
    *mobile_now.borrow_mut() = *is_mobile;
    *popup_open_now.borrow_mut() = *popup_is_open;
    {
        let is_mobile = is_mobile.clone();
        let popup_is_open = popup_is_open.clone();
        let selected_channel = selected_channel.clone();
        let popup_anchor_ref = popup_anchor_ref.clone();
        let mobile_now = mobile_now.clone();
        let popup_open_now = popup_open_now.clone();
        use_effect_with((), move |()| {
            let onresize = Closure::<dyn FnMut(web_sys::Event)>::wrap(Box::new(move |_| {
                let mobile = is_mobile_viewport();
                if *mobile_now.borrow() != mobile {
                    *mobile_now.borrow_mut() = mobile;
                    is_mobile.set(mobile);
                }
                if *popup_open_now.borrow() {
                    *popup_open_now.borrow_mut() = false;
                    popup_is_open.set(false);
                    selected_channel.set(None);
                    popup_anchor_ref.set(None);
                }
            }));
            if let Some(win) = web_sys::window() {
                let _ = win.add_event_listener_with_callback("resize", onresize.as_ref().unchecked_ref());
            }
            move || {
                if let Some(win) = web_sys::window() {
                    let _ = win.remove_event_listener_with_callback("resize", onresize.as_ref().unchecked_ref());
                }
                drop(onresize);
            }
        });
    }

    // When an external playlist load or source switch arrives, reset selection. Edits pushed by
    // this component do not bump `source_revision`: the detail panel stays open after a save.
    {
        let set_playlist = playlist.clone();
        let set_level = current_level.clone();
        let set_selected_item = selected_item.clone();
        let set_selected_group = selected_group.clone();
        let set_selected_ids = selected_ids.clone();
        let set_bulk_undo = bulk_undo.clone();
        let set_active_undo_id = active_undo_id.clone();
        let set_selection_anchor = selection_anchor.clone();
        let set_bulk_edit_open = is_bulk_edit_open.clone();
        let set_popup_is_open = popup_is_open.clone();
        let set_selected_channel = selected_channel.clone();
        let set_popup_anchor_ref = popup_anchor_ref.clone();
        let set_channel_reorder_open = channel_reorder_open.clone();
        let set_play_target = play_target.clone();
        let pending_clusters = pending_group_order_clusters.clone();
        let latest_incoming = latest_incoming_playlist.clone();
        let current_source_catalog = current_source_catalog.clone();
        let current_visible_catalog = current_visible_catalog.clone();
        let saved_group_orders = saved_group_orders.clone();
        use_effect_with(source_revision, move |&rev| {
            if rev > 0 {
                let incoming = latest_incoming.borrow().clone();
                *current_source_catalog.borrow_mut() = incoming.clone();
                *current_visible_catalog.borrow_mut() = incoming.clone();
                set_playlist.set(incoming);
                set_level.set(ExplorerLevel::Browser);
                set_selected_item.set(None);
                set_selected_group.set(SelectedGroup::All);
                clear_selection(&set_selected_ids, &set_selection_anchor);
                *set_active_undo_id.borrow_mut() = None;
                set_bulk_undo.set(None);
                set_bulk_edit_open.set(false);
                set_channel_reorder_open.set(false);
                set_popup_is_open.set(false);
                set_play_target.set(None);
                set_selected_channel.set(None);
                set_popup_anchor_ref.set(None);
                pending_clusters.set(HashSet::new());
                saved_group_orders.borrow_mut().clear();
            }
            || {}
        });
    }

    // Runs an action that closes the channel order; an unsaved order asks first.
    let on_channel_order_dirty = {
        let channel_order_dirty = channel_order_dirty.clone();
        Callback::from(move |dirty: bool| *channel_order_dirty.borrow_mut() = dirty)
    };
    let leave_channel_order = {
        let channel_order_dirty = channel_order_dirty.clone();
        let dialog = dialog.clone();
        let translate = translate.clone();
        let latest_generation = latest_generation.clone();
        Callback::from(move |action: Callback<()>| {
            if !*channel_order_dirty.borrow() {
                action.emit(());
                return;
            }
            let dialog = dialog.clone();
            let title = translate.t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_DISCARD_CONFIRM");
            let latest_generation = latest_generation.clone();
            let asked_for = latest_generation.borrow().clone();
            spawn_local(async move {
                // The answer can come after another source or target was loaded.
                if dialog.confirm(&title).await == DialogResult::Ok
                    && asked_for.matches_source(&latest_generation.borrow())
                {
                    action.emit(());
                }
            });
        })
    };

    // Cluster change handler
    let handle_cluster_change = {
        let leave_channel_order = leave_channel_order.clone();
        let active_cluster = active_cluster.clone();
        let active_sort = active_sort.clone();
        let active_desc = active_desc.clone();
        let selected_group = selected_group.clone();
        let selected_item = selected_item.clone();
        let current_level = current_level.clone();
        let filter_without_epg = filter_without_epg.clone();
        let filter_edited = filter_edited.clone();
        let filter_rating = filter_rating.clone();
        let set_selected_ids = selected_ids.clone();
        let set_bulk_undo = bulk_undo.clone();
        let set_active_undo_id = active_undo_id.clone();
        let set_selection_anchor = selection_anchor.clone();
        let set_bulk_edit_open = is_bulk_edit_open.clone();
        let cluster_visit_ref = cluster_visit_ref.clone();
        let channel_reorder_open = channel_reorder_open.clone();

        let change = Callback::from(move |cluster: XtreamCluster| {
            {
                let mut visit = cluster_visit_ref.borrow_mut();
                *visit = visit.wrapping_add(1);
            }
            active_cluster.set(cluster);
            let (def_sort, def_desc) = default_sort_for_kind(cluster);
            active_sort.set(def_sort);
            active_desc.set(def_desc);
            selected_group.set(SelectedGroup::All);
            selected_item.set(None);
            current_level.set(ExplorerLevel::Browser);
            filter_without_epg.set(false);
            filter_edited.set(false);
            filter_rating.set(false);
            clear_selection(&set_selected_ids, &set_selection_anchor);
            *set_active_undo_id.borrow_mut() = None;
            set_bulk_undo.set(None);
            set_bulk_edit_open.set(false);
            channel_reorder_open.set(false);
        });
        Callback::from(move |cluster: XtreamCluster| leave_channel_order.emit(change.reform(move |()| cluster)))
    };

    // Collect all items and groups for the active cluster. The dependency is the playlist
    // revision, never the catalog itself.
    let groups_for_cluster = use_memo((playlist_revision, *active_cluster), |(_, cluster)| {
        playlist.as_ref().and_then(|cat| match cluster {
            XtreamCluster::Live => cat.live.clone().map(Rc::new),
            XtreamCluster::Video => cat.vod.clone().map(Rc::new),
            XtreamCluster::Series => cat.series.clone().map(Rc::new),
        })
    });

    let all_cluster_groups = use_memo((context_playlist_revision, *active_cluster), |(_, cluster)| {
        context.playlist.as_ref().and_then(|cat| match cluster {
            XtreamCluster::Live => cat.live.clone().map(Rc::new),
            XtreamCluster::Video => cat.vod.clone().map(Rc::new),
            XtreamCluster::Series => cat.series.clone().map(Rc::new),
        })
    });
    let all_cluster_group_names =
        use_memo(Id::new(all_cluster_groups.clone()), |groups: &Id<Option<Rc<Vec<Rc<UiPlaylistGroup>>>>>| {
            groups.as_ref().map(|list| list.iter().map(|g| g.title.to_string()).collect::<Vec<_>>()).unwrap_or_default()
        });
    let all_cluster_items =
        use_memo(Id::new(all_cluster_groups.clone()), |groups: &Id<Option<Rc<Vec<Rc<UiPlaylistGroup>>>>>| {
            let mut items = Vec::new();
            if let Some(groups) = groups.as_ref() {
                for group in groups.iter() {
                    items.extend(group.channels.iter().cloned());
                }
            }
            items
        });

    // Channels of the selected live group in source catalog order, for the channel order panel.
    let channel_order_group_items =
        use_memo((Id::new(all_cluster_items.clone()), (*selected_group).clone()), |(items, group)| match group {
            SelectedGroup::Group(title) => {
                items.iter().filter(|item| item.group.as_ref() == title.as_ref()).cloned().collect()
            }
            _ => Vec::new(),
        });

    let all_items_for_cluster =
        use_memo(Id::new(groups_for_cluster.clone()), |groups: &Id<Option<Rc<Vec<Rc<UiPlaylistGroup>>>>>| {
            let mut items = Vec::new();
            if let Some(groups) = groups.as_ref() {
                for group in groups.iter() {
                    items.extend(group.channels.iter().cloned());
                }
            }
            items
        });

    // Counts for tabs
    let live_count = playlist
        .as_ref()
        .and_then(|p| p.live.as_ref())
        .map_or(0, |gs| gs.iter().map(|g| g.channels.len()).sum::<usize>());
    let vod_count = playlist
        .as_ref()
        .and_then(|p| p.vod.as_ref())
        .map_or(0, |gs| gs.iter().map(|g| g.channels.len()).sum::<usize>());
    let series_count = playlist
        .as_ref()
        .and_then(|p| p.series.as_ref())
        .map_or(0, |gs| gs.iter().map(|g| g.channels.len()).sum::<usize>());

    let all_items_id = Id::new(all_items_for_cluster.clone());
    let total_items = all_items_id.len();
    let edited_count = use_memo(all_items_id.clone(), |items| count_edited(&items[..]));
    let without_epg_count = use_memo(all_items_id.clone(), |items| count_without_epg(&items[..]));

    // Memoized sort per (items, cluster, sort, desc)
    let sorted_items = use_memo(
        (all_items_id.clone(), *active_cluster, *active_sort, *active_desc),
        |(items, _cluster, sort, desc)| {
            let mut sorted = Vec::with_capacity(items.len());
            sorted.extend(items.iter().cloned());
            sort_items(&mut sorted, *sort, *desc);
            sorted
        },
    );

    let active_hidden_set = active_hidden_keys(&hidden_override_ids, &current_hidden_binding);
    // Filter items based on selected group & active chips
    let filtered_items = use_memo(
        (
            Id::new(sorted_items.clone()),
            (*selected_group).clone(),
            *filter_without_epg,
            *filter_edited,
            *filter_rating,
            *filter_rating_min,
            *show_hidden,
            active_hidden_set.clone(),
        ),
        |(sorted, group_filter, without_epg, edited, rating_on, rating_min, show_hidden_items, hidden_set)| {
            let mut list = Vec::new();
            for item in sorted.iter() {
                if !*show_hidden_items && hidden_set.contains(&item_override_key(item)) {
                    continue;
                }
                // Group match
                let matches_group = match group_filter {
                    SelectedGroup::All => true,
                    SelectedGroup::WithoutEpg => is_without_epg(item),
                    SelectedGroup::Edited => is_edited(item),
                    SelectedGroup::Group(title) => item.group.as_ref() == title.as_ref(),
                };
                if !matches_group {
                    continue;
                }

                // Filter chips match
                if *without_epg && !is_without_epg(item) {
                    continue;
                }
                if *edited && !is_edited(item) {
                    continue;
                }
                if !passes_rating_filter(item, *rating_on, *rating_min) {
                    continue;
                }

                list.push(Rc::clone(item));
            }
            list
        },
    );

    let filtered_items_id = Id::new(filtered_items.clone());
    let raw_cluster_total = cluster_item_count(context.playlist.as_deref(), *active_cluster);
    let empty_filtered = is_filtered_empty(raw_cluster_total, filtered_items.len());

    // Search options
    let search_fields = use_memo((translate.clone(),), |(translate,)| {
        let persisted: Vec<String> = crate::utils::get_local_storage_item(TP_EXPLORER_SEARCH_FIELDS_KEY)
            .map(|value| value.split(',').filter(|id| !id.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        let is_selected = |id: &str| persisted.iter().any(|p| p == id);
        vec![
            DropDownOption::new(
                shared::model::SEARCH_FIELD_GROUP,
                html! { translate.t("LABEL.GROUP") },
                is_selected(shared::model::SEARCH_FIELD_GROUP),
            ),
            DropDownOption::new(
                shared::model::SEARCH_FIELD_TITLE,
                html! { translate.t("LABEL.TITLE") },
                is_selected(shared::model::SEARCH_FIELD_TITLE),
            ),
            DropDownOption::new(
                shared::model::SEARCH_FIELD_NAME,
                html! { translate.t("LABEL.NAME") },
                is_selected(shared::model::SEARCH_FIELD_NAME),
            ),
            DropDownOption::new(
                shared::model::SEARCH_FIELD_URL,
                html! { translate.t("LABEL.URL") },
                is_selected(shared::model::SEARCH_FIELD_URL),
            ),
            DropDownOption::new(
                shared::model::SEARCH_FIELD_PROVIDER_ID,
                html! { translate.t("LABEL.PROVIDER_ID") },
                is_selected(shared::model::SEARCH_FIELD_PROVIDER_ID),
            ),
        ]
    });

    let handle_search_fields_change = Callback::from(move |fields: Option<Rc<Vec<String>>>| {
        let value = fields.as_ref().map(|f| f.join(",")).unwrap_or_default();
        crate::utils::set_local_storage_item(TP_EXPLORER_SEARCH_FIELDS_KEY, &value);
    });

    let handle_search = {
        let services = service_ctx.clone();
        let set_playlist = playlist.clone();
        let current_level = current_level.clone();
        let current_source_catalog = current_source_catalog.clone();
        let current_visible_catalog = current_visible_catalog.clone();
        Callback::from(move |search_req| {
            current_level.set(level_after_search(&current_level));
            let source = current_source_catalog.borrow().clone();
            match search_req {
                SearchRequest::Clear => {
                    *current_visible_catalog.borrow_mut() = source.clone();
                    set_playlist.set(source);
                }
                SearchRequest::Text(ref _text, ref _search_fields)
                | SearchRequest::Regexp(ref _text, ref _search_fields) => {
                    services.event.broadcast(EventMessage::Busy(BusyStatus::Show));
                    let set_playlist = set_playlist.clone();
                    let current_visible_catalog = current_visible_catalog.clone();
                    let services = services.clone();
                    spawn_local(async move {
                        let filtered = source
                            .as_ref()
                            .map(|categories| {
                                categories.filter(&search_req).unwrap_or(UiPlaylistCategories {
                                    live: None,
                                    vod: None,
                                    series: None,
                                })
                            })
                            .map(Rc::new);
                        *current_visible_catalog.borrow_mut() = filtered.clone();
                        set_playlist.set(filtered);
                        services.event.broadcast(EventMessage::Busy(BusyStatus::Hide));
                    });
                }
            }
        })
    };

    // Popup actions
    let handle_episode_popup_onclick = {
        let set_selected_channel = selected_channel.clone();
        let set_anchor_ref = popup_anchor_ref.clone();
        let set_is_open = popup_is_open.clone();
        let set_popup_scope = popup_scope.clone();
        let revision = playlist_scope.clone();
        let stale_target = props.stale_target;
        Callback::from(move |(dto, event): (ChannelSelection, MouseEvent)| {
            event.prevent_default();
            event.stop_propagation();
            if stale_target || (is_target_view && revision.is_none()) {
                return;
            }
            if let Some(target) = event.target_dyn_into::<web_sys::Element>() {
                set_selected_channel.set(Some(dto));
                set_anchor_ref.set(Some(target));
                set_popup_scope.set(revision.clone());
                set_is_open.set(true);
            }
        })
    };

    let handle_plugin_action = {
        let plugin_action = plugin_action.clone();
        let selected_channel = selected_channel.clone();
        let set_is_open = popup_is_open.clone();
        Callback::from(move |request: PluginActionRequest| {
            if !menu_open {
                return;
            }
            if let Some(selection) = selected_channel.as_ref() {
                let context = if request.slot == PluginSlotDto::ChannelDetailPanel {
                    json!({ "channel": selection.plugin_context.clone() })
                } else {
                    json!({ "channels": [selection.plugin_context.clone()] })
                };
                plugin_action.set(Some((request, context)));
            }
            set_is_open.set(false);
        })
    };

    let handle_plugin_action_close = {
        let plugin_action = plugin_action.clone();
        Callback::from(move |()| plugin_action.set(None))
    };

    let handle_popup_onclick = handle_episode_popup_onclick.reform(|(dto, event): (Rc<UiPlaylistItem>, MouseEvent)| {
        (
            ChannelSelection {
                virtual_id: VirtualId::new(dto.virtual_id),
                cluster: dto.xtream_cluster,
                item_type: dto.item_type,
                downloadable: dto.xtream_cluster == XtreamCluster::Video,
                url: dto.url.to_string(),
                title: dto.title.to_string(),
                input_name: dto.input_name.to_string(),
                input_stream_id: dto.input_stream_id.to_string(),
                plugin_context: plugin_channel_context(&dto),
            },
            event,
        )
    });

    let handle_popup_close = {
        let set_is_open = popup_is_open.clone();
        Callback::from(move |()| {
            set_is_open.set(false);
        })
    };

    let handle_play_close = {
        let play_target = play_target.clone();
        Callback::from(move |()| play_target.set(None))
    };

    let handle_menu_click = {
        let services = service_ctx.clone();
        let dialog = dialog.clone();
        let popup_is_open_state = popup_is_open.clone();
        let selected_channel = selected_channel.clone();
        let playlist_ctx = context.clone();
        let translate_clone = translate.clone();
        let copy_to_clipboard = copy_to_clipboard.clone();
        let config = config_ctx.config.clone();
        let failover_navigation = failover_navigation.clone();
        let popup_scope = (*popup_scope).clone();
        let play_target = play_target.clone();

        Callback::from(move |(name, _): (String, _)| {
            if !menu_open {
                return;
            }
            if let Ok(action) = ExplorerAction::from_str(&name) {
                match action {
                    ExplorerAction::Play => {
                        if can_read_playlist {
                            if let Some(PlaylistRequest::Target(target_id)) = playlist_ctx.playlist_request.as_ref() {
                                if let Some(dto) = &*selected_channel {
                                    if let Some(target) =
                                        play_target_for_selection(dto, *target_id, popup_scope.clone())
                                    {
                                        play_target.set(Some(target));
                                    }
                                }
                            }
                        }
                    }
                    ExplorerAction::OpenFailoverGroup | ExplorerAction::AddToFailoverGroup => {
                        let (Some(navigation), Some(dto)) = (failover_navigation.as_ref(), selected_channel.as_ref())
                        else {
                            return;
                        };
                        let request = playlist_ctx.playlist_request.as_ref();
                        let sources = config.as_ref().map(|app_config| &app_config.sources);
                        let Some(target) = failover_group_target(request, sources, &dto.input_name) else { return };
                        let preselect = FailoverGroupsPreselect::for_target(&target);
                        let title = channel_preselect_title(&dto.title, &dto.plugin_context.name);
                        navigation.open(if action == ExplorerAction::OpenFailoverGroup {
                            preselect.with_group_search(title)
                        } else {
                            let member = ChannelMemberRefDto {
                                input: dto.input_name.clone(),
                                stream_id: dto.input_stream_id.clone(),
                            };
                            preselect.with_channel(member, title)
                        });
                    }
                    ExplorerAction::CopyLinkTuliproxVirtualId => {
                        if let Some(dto) = &*selected_channel {
                            copy_to_clipboard.emit(dto.virtual_id.to_string());
                        }
                    }
                    ExplorerAction::CopyLinkTuliproxWebPlayerUrl => {
                        if let Some(PlaylistRequest::Target(target_id)) = playlist_ctx.playlist_request.as_ref() {
                            if let Some(dto) = &*selected_channel {
                                let copy_to_clipboard = copy_to_clipboard.clone();
                                let services = services.clone();
                                let virtual_id = dto.virtual_id;
                                let cluster = dto.cluster;
                                let translate_clone = translate_clone.clone();
                                let target_id = *target_id;
                                let Some(revision) = popup_scope.clone() else { return };
                                let services_clone = services.clone();
                                spawn_local(async move {
                                    let request = PlaylistUrlResolveRequest::Webplayer {
                                        target_id,
                                        virtual_id: virtual_id.get(),
                                        cluster,
                                    };
                                    if let Some(url) =
                                        services.playlist.resolve_url_scoped(request, Some(&revision)).await
                                    {
                                        copy_to_clipboard.emit(url);
                                        services_clone.toastr.success(
                                            translate_clone.t("MESSAGES.PLAYLIST.WEBPLAYER_URL_COPY_TO_CLIPBOARD"),
                                        );
                                    } else {
                                        services_clone
                                            .toastr
                                            .error(translate_clone.t("MESSAGES.FAILED_TO_RETRIEVE_WEBPLAYER_URL"));
                                    }
                                });
                            }
                        }
                    }
                    ExplorerAction::CopyLinkProviderUrl => {
                        if let Some(dto) = &*selected_channel {
                            let url = dto.url.clone();
                            if let Some(playlist_request) = playlist_ctx.playlist_request.as_ref() {
                                let copy_to_clipboard = copy_to_clipboard.clone();
                                let services = services.clone();
                                let translate = translate_clone.clone();
                                let virtual_id = dto.virtual_id;
                                let playlist_request = playlist_request.clone();
                                let revision = popup_scope.clone();
                                spawn_local(async move {
                                    let url = if url.is_empty() {
                                        let Some(episode) = services
                                            .playlist
                                            .get_episode(virtual_id.get(), &playlist_request, revision.as_deref())
                                            .await
                                        else {
                                            services
                                                .toastr
                                                .error(translate.t("MESSAGES.FAILED_TO_RETRIEVE_PROVIDER_URL"));
                                            return;
                                        };
                                        episode.url.to_string()
                                    } else {
                                        url
                                    };
                                    let request =
                                        PlaylistUrlResolveRequest::Provider { playlist_request, url: url.clone() };
                                    let scope = if is_target_view { revision.as_deref() } else { None };
                                    match services.playlist.resolve_url_scoped(request, scope).await {
                                        Some(resolved) => copy_to_clipboard.emit(resolved),
                                        None if !is_target_view => copy_to_clipboard.emit(url),
                                        None => services
                                            .toastr
                                            .error(translate.t("MESSAGES.FAILED_TO_RETRIEVE_PROVIDER_URL")),
                                    }
                                });
                            } else if !url.is_empty() {
                                copy_to_clipboard.emit(url);
                            }
                        }
                    }
                    ExplorerAction::Record => {
                        if !can_write_recordings {
                            popup_is_open_state.set(false);
                            return;
                        }
                        if let Some(dto) = &*selected_channel {
                            let dialog = dialog.clone();
                            let services = services.clone();
                            let translate_clone = translate_clone.clone();
                            let playlist_request = (*playlist_ctx.playlist_request).clone();
                            let selected = dto.clone();
                            let padding = Rc::clone(&recording_padding);
                            let target_name = match playlist_request.as_ref() {
                                Some(PlaylistRequest::Target(target_id)) => config.as_ref().and_then(|app_config| {
                                    target_name_for_id(&app_config.sources, *target_id, Some(&selected.input_name))
                                }),
                                _ => None,
                            };
                            spawn_local(async move {
                                if !ensure_recording_available(&services, &translate_clone).await {
                                    return;
                                }
                                let target_name = if let Some(name) = target_name {
                                    name
                                } else {
                                    services.toastr.error(translate_clone.t("MESSAGES.RECORDING.NO_TARGET"));
                                    return;
                                };
                                let source = RecordingSourceInput {
                                    target_id: target_name,
                                    virtual_id: selected.virtual_id.to_string(),
                                    cluster: selected.cluster,
                                    input_name: selected.input_name.clone(),
                                };
                                if selected.cluster != XtreamCluster::Live {
                                    let request = CreateRecordingTaskRequest {
                                        source,
                                        program_title: selected.title.clone(),
                                        program_start: None,
                                        program_end: None,
                                        pre_roll_secs: None,
                                        post_roll_secs: None,
                                        visibility: RecordingVisibility::Private,
                                        channel_id: None,
                                        channel_name: None,
                                        epg: None,
                                    };
                                    match RecordingService::new().create_task(request).await {
                                        Ok(()) => {
                                            services.toastr.success(translate_clone.t("MESSAGES.RECORDING.QUEUED"));
                                        }
                                        Err(error) => services.toastr.error(error.to_string()),
                                    }
                                    return;
                                }
                                let now = chrono::Utc::now().timestamp();
                                let program_end = now + 90 * 60;
                                let prefill = RecordingFormPrefill::new(
                                    source,
                                    selected.title.clone(),
                                    now,
                                    program_end,
                                    (*padding).clone(),
                                )
                                .with_channel_name(selected.title.clone());
                                let request_slot: Rc<RefCell<Option<CreateRecordingTaskRequest>>> =
                                    Rc::new(RefCell::new(None));
                                let on_submit = {
                                    let request_slot = Rc::clone(&request_slot);
                                    Callback::from(move |request: CreateRecordingTaskRequest| {
                                        *request_slot.borrow_mut() = Some(request);
                                    })
                                };
                                let on_cancel = Callback::from(|()| {});
                                let body = html! {
                                    <RecordingForm
                                        prefill={prefill}
                                        has_recording_manage={can_write_recordings}
                                        is_admin_role={is_admin_role}
                                        on_submit={on_submit}
                                        on_cancel={on_cancel}
                                    />
                                };
                                let actions = DialogActions {
                                    left: Some(vec![DialogAction::new(
                                        "cancel",
                                        "LABEL.CANCEL",
                                        DialogResult::Cancel,
                                        Some("Close".to_owned()),
                                        None,
                                    )]),
                                    right: vec![DialogAction::new_focused(
                                        "record",
                                        "LABEL.RECORD",
                                        DialogResult::Ok,
                                        Some("Record".to_owned()),
                                        Some("primary".to_string()),
                                    )],
                                };
                                let result = dialog.content(body, Some(actions), false).await;
                                if result != DialogResult::Ok {
                                    return;
                                }
                                let request = if let Some(r) = request_slot.borrow_mut().take() {
                                    r
                                } else {
                                    services.toastr.error(translate_clone.t("MESSAGES.RECORDING.NO_REQUEST"));
                                    return;
                                };
                                let recording_svc = RecordingService::new();
                                match recording_svc.create_task(request).await {
                                    Ok(()) => {
                                        services.toastr.success(translate_clone.t("MESSAGES.RECORDING.QUEUED"));
                                    }
                                    Err(err) => {
                                        services.toastr.error(err.to_string());
                                    }
                                }
                            });
                        }
                    }
                }
            }
            popup_is_open_state.set(false);
        })
    };

    // Series detail loading
    let load_series_info = {
        let current_level = current_level.clone();
        let services = service_ctx.clone();
        let ctx = context.clone();
        let playlist_scope = playlist_scope.clone();

        Callback::from(move |dto: Rc<UiPlaylistItem>| {
            let revision = playlist_scope.clone();
            let current_level = current_level.clone();
            let services = services.clone();
            let ctx = ctx.clone();
            services.event.broadcast(EventMessage::Busy(BusyStatus::Show));
            spawn_local(async move {
                let mut handled = false;
                if let Some(playlist_request) = ctx.playlist_request.as_ref() {
                    if let Some(props) =
                        services.playlist.get_series_info(&dto, playlist_request, revision.as_deref()).await
                    {
                        handled = true;
                        current_level.set(ExplorerLevel::SeriesEpisodes(dto.clone(), Some(Box::new(props))));
                    }
                }
                if !handled {
                    current_level.set(ExplorerLevel::SeriesEpisodes(dto, None));
                }
                services.event.broadcast(EventMessage::Busy(BusyStatus::Hide));
            });
        })
    };

    let handle_back_click = {
        let current_level = current_level.clone();
        Callback::from(move |(_name, _): (String, MouseEvent)| {
            current_level.set(ExplorerLevel::Browser);
        })
    };

    let handle_select_item = {
        let selected_item = selected_item.clone();
        Callback::from(move |item: Rc<UiPlaylistItem>| {
            selected_item.set(Some(item));
        })
    };

    let handle_close_detail = {
        let selected_item = selected_item.clone();
        Callback::from(move |()| {
            selected_item.set(None);
        })
    };

    let handle_item_updated = {
        let selected_item = selected_item.clone();
        let current_source_catalog = current_source_catalog.clone();
        let current_visible_catalog = current_visible_catalog.clone();
        let commit_catalogs = commit_catalogs.clone();
        Callback::from(move |patched_item: Rc<UiPlaylistItem>| {
            selected_item.set(Some(patched_item.clone()));
            let source = current_source_catalog.borrow().clone();
            if let Some(ref source) = source {
                let new_source = Rc::new(edit_panel::replace_item_in_categories(source, (*patched_item).clone()));
                // The visible catalog may be a filtered view of the source; patching it
                // directly keeps an active search or group filter alive across the save.
                let new_visible = current_visible_catalog
                    .borrow()
                    .as_ref()
                    .map(|visible| Rc::new(edit_panel::replace_item_in_categories(visible, (*patched_item).clone())));
                commit_catalogs(new_source, new_visible);
            }
        })
    };

    let handle_toggle_select = {
        let selected_ids = selected_ids.clone();
        let selection_anchor = selection_anchor.clone();
        let shift_pressed = shift_pressed.clone();
        let filtered_items = filtered_items.clone();
        Callback::from(move |vid: u32| {
            let mut set = (*selected_ids).clone();
            let ordered: Vec<u32> = filtered_items.iter().map(|item| item.virtual_id).collect();
            if *shift_pressed.borrow() {
                if let Some(anchor) = *selection_anchor.borrow() {
                    let range = range_vids(&ordered, anchor, vid);
                    if !range.is_empty() {
                        for range_vid in range {
                            set.insert(range_vid);
                        }
                        selected_ids.set(set);
                        return;
                    }
                }
            }
            {
                let mut anchor = selection_anchor.borrow_mut();
                toggle_select_state(&mut set, &mut anchor, vid, &ordered);
            }
            selected_ids.set(set);
        })
    };

    let handle_select_page = {
        let selected_ids = selected_ids.clone();
        let selection_anchor = selection_anchor.clone();
        let filtered_items = filtered_items.clone();
        Callback::from(move |(vids, select): (Vec<u32>, bool)| {
            let mut set = (*selected_ids).clone();
            let ordered: Vec<u32> = filtered_items.iter().map(|item| item.virtual_id).collect();
            {
                let mut anchor = selection_anchor.borrow_mut();
                select_page_state(&mut set, &mut anchor, &vids, select, &ordered);
            }
            selected_ids.set(set);
        })
    };

    let selected_ids_rc = Rc::new((*selected_ids).clone());
    let hidden_ids_rc = Rc::new(active_hidden_set.clone());

    // Hidden items come from both override layers: the input
    // files of the cluster first, then the target file as an
    // overlay in a target view, so a target unhide wins over
    // an input hide like on the backend. Keys carry the parent
    // input, so a hidden id never hides another input's item.
    {
        let hidden_override_ids = hidden_override_ids.clone();
        let hidden_fetch_generation = hidden_fetch_generation.clone();
        let hidden_fetch_target = hidden_fetch_target.clone();
        let service_ctx = service_ctx.clone();
        let fetch_key = (Id::new(all_cluster_items.clone()), is_target_view, current_hidden_binding.clone());
        use_effect_with(fetch_key, move |(items, is_target, binding)| {
            if hidden_override_ids.binding.as_ref() != Some(binding) {
                hidden_override_ids.set(HiddenOverrideState::default());
            }
            let generation = {
                let mut gen = hidden_fetch_generation.borrow_mut();
                *gen += 1;
                *gen
            };
            let target_key = (*is_target, binding.target_name.clone());
            let clear_on_error = {
                let mut previous = hidden_fetch_target.borrow_mut();
                let changed = previous.as_ref() != Some(&target_key);
                *previous = Some(target_key);
                changed
            };
            let mut files: Vec<(OverrideScopeDto, String, bool)> = Vec::new();
            let mut seen = HashSet::new();
            for item in items.iter() {
                let input = item.input_name.to_string();
                if seen.insert(input.clone()) {
                    files.push((OverrideScopeDto::Input, input, false));
                }
            }
            if *is_target {
                if let Some(name) = binding.target_name.as_deref() {
                    files.push((OverrideScopeDto::Target, name.to_string(), true));
                }
            }
            let service_ctx = service_ctx.clone();
            let hidden_classes = hidden_classes.clone();
            let hidden_override_ids = hidden_override_ids.clone();
            let fetch_generation = hidden_fetch_generation.clone();
            let cleanup_generation = hidden_fetch_generation.clone();
            let fetch_binding = binding.clone();
            spawn_local(async move {
                refresh_hidden_override_ids(
                    files,
                    generation,
                    clear_on_error,
                    fetch_generation,
                    |scope, name| {
                        let service_ctx = service_ctx.clone();
                        async move {
                            service_ctx.playlist.get_overrides(scope, &name).await.map_err(|err| err.to_string())
                        }
                    },
                    move |keys| {
                        hidden_override_ids.set(HiddenOverrideState {
                            binding: Some(fetch_binding.clone()),
                            keys,
                        });
                    },
                    &hidden_classes,
                )
                .await;
            });
            move || {
                *cleanup_generation.borrow_mut() += 1;
            }
        });
    }

    let handle_capture_undo = {
        let bulk_undo = bulk_undo.clone();
        let latest_generation = latest_generation.clone();
        let next_undo_id = next_undo_id.clone();
        let active_undo_id = active_undo_id.clone();
        let last_undo_seq = last_undo_seq.clone();
        Callback::from(move |emission: BulkUndoEmission| {
            let mut next_id = next_undo_id.borrow_mut();
            let mut active_id = active_undo_id.borrow_mut();
            let mut last_seq = last_undo_seq.borrow_mut();
            if let Some(snapshot) =
                accept_captured_undo(emission, &latest_generation.borrow(), &mut next_id, &mut active_id, &mut last_seq)
            {
                bulk_undo.set(snapshot);
            }
        })
    };

    let handle_bulk_updated = {
        let selected_item = selected_item.clone();
        let latest_generation = latest_generation.clone();
        let current_source_catalog = current_source_catalog.clone();
        let current_visible_catalog = current_visible_catalog.clone();
        let saved_group_orders = saved_group_orders.clone();
        let commit_catalogs = commit_catalogs.clone();
        Callback::from(move |(expected_gen, captured_items, patched_items): BulkSavedRows| {
            // The catalog revision may have moved on (a group order saved after dispatch); that is
            // fine as long as the panel still belongs to the same source, target, and cluster.
            if !expected_gen.matches_source(&latest_generation.borrow()) || patched_items.is_empty() {
                return;
            }
            // With the save-start snapshot attached, only the fields
            // this save committed land on the current rows: a newer
            // edit to the same row made while the save ran survives.
            let patched_items = match captured_items {
                Some(captured) => {
                    let current = current_source_catalog
                        .borrow()
                        .clone()
                        .map(|source| source_catalog_items(&source))
                        .unwrap_or_default();
                    bulk_tools::merge_undo_patched_onto_current(&captured, &patched_items, &current)
                }
                None => patched_items,
            };
            let patch_map = edit_panel::bulk_patch_map(patched_items);

            if let Some(ref sel) = *selected_item {
                if let Some(patched) = patch_map.get(&(sel.xtream_cluster, sel.virtual_id)) {
                    selected_item.set(Some(Rc::new(patched.clone())));
                }
            }

            let source = current_source_catalog.borrow().clone();
            if let Some(ref source) = source {
                let visible = current_visible_catalog.borrow().clone();
                let orders = saved_group_orders.borrow().clone();
                let (new_source, new_visible) = apply_bulk_update(source, visible.as_deref(), &patch_map, &orders);
                commit_catalogs(Rc::new(new_source), new_visible.map(Rc::new));
            }
        })
    };

    let undo_in_flight = use_mut_ref(|| false);

    let handle_undo = {
        let services = service_ctx.clone();
        let translate = translate.clone();
        let bulk_undo = bulk_undo.clone();
        let active_undo_id = active_undo_id.clone();
        let generation = current_generation.clone();
        let latest_generation = latest_generation.clone();
        let on_bulk_updated = handle_bulk_updated.clone();
        let catalog_items = all_cluster_items.clone();
        let live_source = current_source_catalog.clone();
        let undo_classes = hidden_classes_for_undo.clone();
        let undo_target_id = target_id;
        let undo_target_name = target_name.clone();
        let undo_in_flight = undo_in_flight.clone();
        let rating_source = edit_panel::explorer_rating_source(use_context::<ConfigContext>().as_ref());
        Callback::from(move |_: String| {
            if *undo_in_flight.borrow() {
                return;
            }
            let Some(snapshot) = (*bulk_undo).clone() else {
                return;
            };
            *undo_in_flight.borrow_mut() = true;
            let services = services.clone();
            let translate = translate.clone();
            let bulk_undo = bulk_undo.clone();
            let active_undo_id = active_undo_id.clone();
            let generation = generation.clone();
            let latest_generation = latest_generation.clone();
            let on_bulk_updated = on_bulk_updated.clone();
            let catalog_items = catalog_items.clone();
            let live_source = live_source.clone();
            let undo_classes = undo_classes.clone();
            let undo_target_name = undo_target_name.clone();
            let undo_in_flight = undo_in_flight.clone();
            spawn_local(async move {
                let captured_items: Vec<Rc<UiPlaylistItem>> = (*catalog_items).clone();
                let outcome = apply_undo_snapshot(
                    &services,
                    &snapshot,
                    &captured_items,
                    undo_target_id,
                    undo_target_name.as_deref(),
                    rating_source,
                    &undo_classes,
                )
                .await;
                *undo_in_flight.borrow_mut() = false;
                if !outcome.patched.is_empty() {
                    let still_current = undo_rows_still_current(generation.matches_source(&latest_generation.borrow()));
                    if still_current {
                        // The merge base is the live catalog at completion, not the
                        // dispatch snapshot: edits that landed while the undo ran win.
                        let current_items = live_source
                            .borrow()
                            .as_ref()
                            .map(|source| source_catalog_items(source))
                            .unwrap_or_else(|| captured_items.clone());
                        let merged = merge_undo_patched_onto_current(&captured_items, &outcome.patched, &current_items);
                        on_bulk_updated.emit((generation.clone(), None, merged));
                    }
                }
                let mut active_id = active_undo_id.borrow_mut();
                if let Some(next_undo) = finish_undo_snapshot(
                    snapshot,
                    outcome.remaining_patches,
                    &generation,
                    &latest_generation.borrow(),
                    &mut active_id,
                ) {
                    bulk_undo.set(next_undo);
                }
                if let Some(message) = outcome.error {
                    services.toastr.error(translate_bulk_error(&translate, &message));
                }
            });
        })
    };

    let can_reorder_groups = is_target_view && can_write_sources && target_name.is_some();
    let channel_group_title: Option<String> = match &*selected_group {
        SelectedGroup::Group(title) => Some(title.to_string()),
        _ => None,
    };
    let can_reorder_channels = is_target_view
        && can_write
        && *active_cluster == XtreamCluster::Live
        && channel_group_title.is_some()
        && target_name.is_some();
    let channel_order_over_limit = channel_order_panel::is_channel_order_over_limit(channel_order_group_items.len());
    let shows_channel_order =
        *channel_reorder_open && can_reorder_channels && !channel_order_over_limit && !props.stale_target;

    let handle_group_order_saved = {
        let pending_clusters = pending_group_order_clusters.clone();
        let latest_generation = latest_generation.clone();
        let current_source_catalog = current_source_catalog.clone();
        let current_visible_catalog = current_visible_catalog.clone();
        let saved_group_orders = saved_group_orders.clone();
        let commit_catalogs = commit_catalogs.clone();
        Callback::from(move |update: GroupOrderUpdate| {
            // A catalog edit after dispatch does not invalidate the saved order; only a source,
            // target, or cluster change does.
            if !update.generation.matches_source(&latest_generation.borrow()) {
                return;
            }
            let cluster = update.generation.cluster;
            let next_pending = apply_pending_group_order_update(&pending_clusters, cluster, update.pending);
            if next_pending != *pending_clusters {
                pending_clusters.set(next_pending);
            }
            saved_group_orders.borrow_mut().insert(cluster, update.groups.clone());

            let source = current_source_catalog.borrow().clone();
            if let Some(ref source) = source {
                let visible = current_visible_catalog.borrow().clone();
                let (new_source, new_visible) =
                    apply_group_order_update(source, visible.as_deref(), cluster, &update.groups);
                commit_catalogs(Rc::new(new_source), new_visible.map(Rc::new));
            }
        })
    };

    let handle_select_group = {
        let selected_group = selected_group.clone();
        let current_level = current_level.clone();
        let channel_reorder_open = channel_reorder_open.clone();
        let select = Callback::from(move |group: SelectedGroup| {
            current_level.set(level_after_group_select(&current_level));
            channel_reorder_open.set(false);
            selected_group.set(group);
        });
        let leave_channel_order = leave_channel_order.clone();
        Callback::from(move |group: SelectedGroup| {
            leave_channel_order.emit(select.reform(move |()| group.clone()));
        })
    };

    let handle_reset_filters = {
        let filter_rating = filter_rating.clone();
        let filter_without_epg = filter_without_epg.clone();
        let filter_edited = filter_edited.clone();
        let selected_group = selected_group.clone();
        let set_playlist = playlist.clone();
        let current_source_catalog = current_source_catalog.clone();
        let current_visible_catalog = current_visible_catalog.clone();
        let active_cluster = *active_cluster;
        let search_reset_seq = search_reset_seq.clone();
        let set_selected_ids = selected_ids.clone();
        let set_selection_anchor = selection_anchor.clone();
        let set_bulk_edit_open = is_bulk_edit_open.clone();
        let set_show_hidden = show_hidden.clone();
        let channel_reorder_open = channel_reorder_open.clone();

        Callback::from(move |()| {
            channel_reorder_open.set(false);
            filter_rating.set(false);
            filter_without_epg.set(false);
            filter_edited.set(false);
            set_show_hidden.set(true);
            let source = current_source_catalog.borrow().clone();
            *current_visible_catalog.borrow_mut() = source.clone();
            set_playlist.set(source.clone());
            search_reset_seq.set(search_reset_seq.wrapping_add(1));
            clear_selection(&set_selected_ids, &set_selection_anchor);
            set_bulk_edit_open.set(false);

            let cluster_channels = cluster_items(source.as_deref(), active_cluster);
            if !group_has_matches(&selected_group, &cluster_channels) {
                selected_group.set(SelectedGroup::All);
            }
        })
    };

    // Built only on mobile, and only when its inputs change: thousands of groups must not be walked
    // on every click.
    let mobile_group_options = use_memo(
        (
            *is_mobile,
            playlist_revision,
            *active_cluster,
            (*selected_group).clone(),
            *edited_count,
            *without_epg_count,
            total_items,
            Id::new(groups_for_cluster.clone()),
        ),
        {
            let translate = translate.clone();
            let active_cluster = *active_cluster;
            let groups_for_cluster = groups_for_cluster.clone();
            move |(mobile, _, _, selected_group, edited_count, without_epg_count, total_items, _)| {
                if !*mobile {
                    return Rc::new(Vec::new());
                }
                let total_items = *total_items;
                let mut opts = Vec::new();

                // 1. All groups
                opts.push(DropDownOption::new(
                    "__all__",
                    html! { <>{ translate.t("LABEL.EXPLORER_VIRTUAL_GROUP_ALL") }{ format!(" ({total_items})") }</> },
                    *selected_group == SelectedGroup::All,
                ));

                // 2. Without EPG (live only)
                if active_cluster == XtreamCluster::Live {
                    let without_epg_count = *without_epg_count;
                    opts.push(DropDownOption::new(
                        "__without_epg__",
                        html! { <>{ "⚠ " }{ translate.t("LABEL.EXPLORER_VIRTUAL_GROUP_WITHOUT_EPG") }{ format!(" ({without_epg_count})") }</> },
                        *selected_group == SelectedGroup::WithoutEpg,
                    ));
                }

                // 3. Edited
                let edited_count = *edited_count;
                opts.push(DropDownOption::new(
                    "__edited__",
                    html! { <>{ "✎ " }{ translate.t("LABEL.EXPLORER_VIRTUAL_GROUP_EDITED") }{ format!(" ({edited_count})") }</> },
                    *selected_group == SelectedGroup::Edited,
                ));

                // 4. Every group with its count
                if let Some(ref groups) = *groups_for_cluster {
                    for g in groups.iter() {
                        let is_sel = match selected_group {
                            SelectedGroup::Group(title) => title == &g.title,
                            _ => false,
                        };
                        opts.push(DropDownOption::new(
                            &format!("grp:{}", g.title),
                            html! { <>{ g.title.clone() }{ format!(" ({})", g.channels.len()) }</> },
                            is_sel,
                        ));
                    }
                }
                Rc::new(opts)
            }
        },
    );

    let handle_mobile_group_select = {
        let handle_select_group = handle_select_group.clone();
        Callback::from(move |(_name, sel): (String, DropDownSelection)| {
            if let DropDownSelection::Single(id) = sel {
                handle_select_group.emit(selected_group_from_id(&id));
            }
        })
    };

    // Sort options per cluster
    let available_sorts = match *active_cluster {
        XtreamCluster::Live => vec![ExplorerSort::ChannelNo, ExplorerSort::Name, ExplorerSort::Group],
        XtreamCluster::Video => {
            vec![ExplorerSort::Added, ExplorerSort::Title, ExplorerSort::Year, ExplorerSort::Rating]
        }
        XtreamCluster::Series => {
            vec![ExplorerSort::LastModified, ExplorerSort::Title, ExplorerSort::Year, ExplorerSort::Rating]
        }
    };

    let handle_sort_change = {
        let active_sort = active_sort.clone();
        let active_desc = active_desc.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let DropDownSelection::Single(id) = selection {
                if let Some(sort) = ExplorerSort::from_id(&id) {
                    active_sort.set(sort);
                    active_desc.set(sort.default_desc());
                }
            }
        })
    };

    if playlist.is_none() {
        if let Some(err) = context.error.as_ref() {
            return html! {
                <div class="tp__playlist-explorer">
                    <NoContent
                        text={translate.t("MESSAGES.PLAYLIST_EXPLORER.FETCH_FAILED")}
                        hint={if err.is_empty() {
                            translate.t("MESSAGES.PLAYLIST_EXPLORER.FETCH_FAILED_HINT")
                        } else {
                            err.clone()
                        }}
                    />
                </div>
            };
        }
        return html! {
            <div class="tp__playlist-explorer">
                <NoContent
                    text={translate.t("MESSAGES.PLAYLIST_EXPLORER.SELECT_A_PLAYLIST_TO_VIEW_CONTENT")}
                    hint={translate.t("MESSAGES.PLAYLIST_EXPLORER.SELECT_A_PLAYLIST_HINT")}
                />
            </div>
        };
    }

    // Series episodes rendering if in SeriesEpisodes level
    let render_series_episodes_view =
        |series_info: &Rc<UiPlaylistItem>, props: Option<&Box<SeriesStreamProperties>>| {
            let (backdrop, plot, cast, genre, release_date, rating, details) = match props {
                Some(series_props) => {
                    let backdrop = series_props.backdrop_path.as_ref().and_then(|l| l.first()).map_or_else(
                        || {
                            if series_props.cover.is_empty() {
                                series_info.logo.to_string()
                            } else {
                                series_props.cover.to_string()
                            }
                        },
                        ToString::to_string,
                    );
                    (
                        Some(backdrop),
                        series_props.plot.as_deref().map(ToString::to_string).unwrap_or_default(),
                        series_props.cast.to_string(),
                        series_props.genre.as_deref().map(ToString::to_string).unwrap_or_default(),
                        series_props.release_date.as_deref().map(ToString::to_string).unwrap_or_default(),
                        series_props.rating,
                        series_props.details.as_ref(),
                    )
                }
                None => (None, String::new(), String::new(), String::new(), String::new(), 0.0, None),
            };

            let style = backdrop.as_deref().map(background_style).unwrap_or_default();

            let render_ep = |chan: &SeriesStreamDetailEpisodeProperties| {
                let channel_select = ChannelSelection {
                    virtual_id: VirtualId::new(chan.id),
                    cluster: XtreamCluster::Series,
                    item_type: PlaylistItemType::Series,
                    downloadable: true,
                    url: chan.direct_source.to_string(),
                    title: chan.title.to_string(),
                    input_name: String::new(),
                    input_stream_id: String::new(),
                    plugin_context: PluginChannelContextDto {
                        virtual_id: chan.id,
                        name: chan.title.to_string(),
                        title: chan.title.to_string(),
                        group: series_info.group.to_string(),
                        item_type: shared::model::PlaylistItemType::Series.as_str().to_string(),
                        epg_channel_id: None,
                        input_name: None,
                    },
                };
                let popup_onclick = handle_episode_popup_onclick.clone();
                let ep_rating = chan.rating.unwrap_or_default();
                let logo = if chan.movie_image.is_empty() {
                    "assets/missing-logo.svg".to_string()
                } else {
                    chan.movie_image.to_string()
                };

                html! {
                    <div class="ep" key={format!("ep-{}", chan.id)}>
                        <span class="th">
                            <img alt={chan.title.to_string()} src={logo} loading="lazy" />
                        </span>
                        <span>
                            <b>{ chan.title.clone() }</b>
                            <br />
                            <small>{ if ep_rating > 0.001 { format!("★ {} · ", format_float_localized(ep_rating, 1, false)) } else { String::new() } }{ translate.t("LABEL.EPISODE") }</small>
                            <IconButton
                                name="episode_actions"
                                icon="Popup"
                                aria_label={Some(translate.t("LABEL.ACTIONS"))}
                                onclick={Callback::from(move |(_, e): (String, MouseEvent)| popup_onclick.emit((channel_select.clone(), e)))}
                            />
                        </span>
                    </div>
                }
            };

            let episodes_html = if let Some(episodes) = details.as_ref().and_then(|d| d.episodes.as_ref()) {
                let mut grouped: HashMap<u32, Vec<&SeriesStreamDetailEpisodeProperties>> = HashMap::new();
                for item in episodes {
                    grouped.entry(item.season).or_default().push(item);
                }
                let mut grouped_list: Vec<(u32, Vec<&SeriesStreamDetailEpisodeProperties>)> =
                    grouped.into_iter().collect();
                grouped_list.sort_by_key(|(season, _)| *season);

                html! {
                    for (season, season_episodes) in grouped_list.iter() {
                        <div key={format!("season-{season}")}>
                            <div class="seasons">
                                <span class="on">{ translate.t("LABEL.SEASON") } { " " } { season }</span>
                            </div>
                            <div>
                                for episode in season_episodes.iter() {
                                    { render_ep(episode) }
                                }
                            </div>
                        </div>
                    }
                }
            } else {
                html! {}
            };

            html! {
                <div class="tp__playlist-explorer__series-info">
                    <div class="hero" style={style}>
                        <div class="hero-overlay">
                            <b class="title">{ series_info.title.clone() }</b>
                            <div class="meta">
                                { if rating > 0.001 { format!("★ {} · ", format_float_localized(rating, 1, false)) } else { String::new() } }
                                { release_date } { " · " } { genre }
                            </div>
                            <p class="plot">{ plot }</p>
                            <small class="cast">{ cast }</small>
                        </div>
                    </div>
                    <div class="in">
                        { episodes_html }
                    </div>
                    <PluginSlot
                        slot={PluginSlotDto::ChannelDetailPanel}
                        context={Some(json!({ "channel": plugin_channel_context(series_info) }))}
                    />
                </div>
            }
        };

    // A poster card has its action button on the right: open its menu right-aligned below the button,
    // attached like a select list. Row menus (button in the first column) keep the adaptive placement.
    let popup_in_card =
        (*popup_anchor_ref).as_ref().and_then(|anchor| anchor.closest(".post").ok().flatten()).is_some();
    let popup_placement = if popup_in_card { PopupMenuPlacement::BottomEndFlip } else { PopupMenuPlacement::default() };

    let failover_target = selected_channel.as_ref().and_then(|channel| {
        failover_group_target(
            context.playlist_request.as_ref(),
            config_ctx.config.as_ref().map(|app_config| &app_config.sources),
            &channel.input_name,
        )
    });

    html! {
        <div class="tp__playlist-explorer tpx">
            // TOP BAR
            <div class="top">
                <div class="tabs">
                    <TextButton
                        name={"live"}
                        class={if *active_cluster == XtreamCluster::Live { "active" } else { "" }}
                        aria_pressed={Some((*active_cluster == XtreamCluster::Live).to_string())}
                        title={translate.t("LABEL.LIVE")}
                        badge={Some(live_count.to_string())}
                        onclick={
                            let ch = handle_cluster_change.clone();
                            Callback::from(move |_: String| ch.emit(XtreamCluster::Live))
                        }
                    />
                    <TextButton
                        name={"video"}
                        class={if *active_cluster == XtreamCluster::Video { "active" } else { "" }}
                        aria_pressed={Some((*active_cluster == XtreamCluster::Video).to_string())}
                        title={translate.t("LABEL.VOD")}
                        badge={Some(vod_count.to_string())}
                        onclick={
                            let ch = handle_cluster_change.clone();
                            Callback::from(move |_: String| ch.emit(XtreamCluster::Video))
                        }
                    />
                    <TextButton
                        name={"series"}
                        class={if *active_cluster == XtreamCluster::Series { "active" } else { "" }}
                        aria_pressed={Some((*active_cluster == XtreamCluster::Series).to_string())}
                        title={translate.t("LABEL.SERIES")}
                        badge={Some(series_count.to_string())}
                        onclick={
                            let ch = handle_cluster_change.clone();
                            Callback::from(move |_: String| ch.emit(XtreamCluster::Series))
                        }
                    />
                </div>

                <div class="search">
                    <Search
                        key={format!("search-{}", *search_reset_seq)}
                        onsearch={handle_search}
                        options={search_fields.clone()}
                        on_fields_change={handle_search_fields_change}
                    />
                </div>

                <div class="top-actions">
                    { html_if!(can_write, {
                        <TextButton
                            name="orphan_cleanup"
                            icon="DeleteSweep"
                            title={translate.t("LABEL.EXPLORER_OVERRIDE_CLEANUP")}
                            aria_label={Some(translate.t("LABEL.EXPLORER_OVERRIDE_CLEANUP"))}
                            onclick={let is_orphans_open = is_orphans_open.clone(); Callback::from(move |_: String| is_orphans_open.set(true))}
                        />
                    })}
                </div>
            </div>

            // BODY: SIDEBAR + MAIN + DETAIL PANEL
            <SplitPane
                class="body"
                first_class="tp__explorer-group-panel"
                second_class="tp__split-pane__second"
                first={if *is_mobile {
                    html! {}
                } else {
                    html! {
                        <ExplorerSidebar
                            cluster={*active_cluster}
                            groups={Id::from_option((*groups_for_cluster).clone())}
                            all_cluster_groups={Id::from_option((*all_cluster_groups).clone())}
                            target_name={target_name.clone()}
                            generation={current_generation.clone()}
                            can_reorder={can_reorder_groups}
                            group_order_pending={pending_group_order_clusters.contains(&*active_cluster)}
                            on_group_order_saved={Some(handle_group_order_saved.clone())}
                            total_items={total_items}
                            edited_count={*edited_count}
                            without_epg_count={*without_epg_count}
                            selected_group={(*selected_group).clone()}
                            on_select_group={handle_select_group}
                        />
                    }
                }}
                second={html! {
                    <>
                        // MAIN CONTENT
                        <div class="main">
                    // BACK BUTTON IF IN SERIES EPISODES
                    {
                        if matches!(*current_level, ExplorerLevel::SeriesEpisodes(_, _)) {
                            html! {
                                <div class="tp__explorer-back">
                                    <IconButton icon="Back" name="back" onclick={handle_back_click} />
                                </div>
                            }
                        } else {
                            html! {}
                        }
                    }

                    // TOOLBAR / FILTER CHIPS
                    {
                        if matches!(*current_level, ExplorerLevel::Browser) && !shows_channel_order {
                            html! {
                                <div class="bar">
                                    // Mobile Group Select
                                    { html_if!(*is_mobile, {
                                        <Select
                                            name="explorer_mobile_group"
                                            class="tp__explorer-group-select sel"
                                            options={(*mobile_group_options).clone()}
                                            on_select={handle_mobile_group_select}
                                            close_on_resize=true
                                        />
                                    })}
                                    // Live Chips
                                    {
                                        if *active_cluster == XtreamCluster::Live {
                                            let we_chip = filter_without_epg.clone();
                                            let ed_chip = filter_edited.clone();
                                            let all_chip_click = {
                                                let we = filter_without_epg.clone();
                                                let ed = filter_edited.clone();
                                                Callback::from(move |_: String| { we.set(false); ed.set(false); })
                                            };
                                            html! {
                                                <>
                                                    <TextButton
                                                        name="filter_all"
                                                        class={if !*we_chip && !*ed_chip { "active" } else { "" }}
                                                        aria_pressed={Some((!*we_chip && !*ed_chip).to_string())}
                                                        title={translate.t("LABEL.EXPLORER_FILTER_ALL")}
                                                        onclick={all_chip_click}
                                                    />
                                                    <TextButton
                                                        name="filter_without_epg"
                                                        class={if *we_chip { "active" } else { "" }}
                                                        aria_pressed={Some((*we_chip).to_string())}
                                                        title={translate.t("LABEL.EXPLORER_FILTER_WITHOUT_EPG")}
                                                        onclick={Callback::from(move |_: String| we_chip.set(!*we_chip))}
                                                    />
                                                    <TextButton
                                                        name="filter_edited"
                                                        class={if *ed_chip { "active" } else { "" }}
                                                        aria_pressed={Some((*ed_chip).to_string())}
                                                        title={translate.t("LABEL.EXPLORER_VIRTUAL_GROUP_EDITED")}
                                                        onclick={Callback::from(move |_: String| ed_chip.set(!*ed_chip))}
                                                    />
                                                </>
                                            }
                                        } else {
                                            html! {}
                                        }
                                    }

                                    // VOD / Series Chips
                                    {
                                        if *active_cluster == XtreamCluster::Video || *active_cluster == XtreamCluster::Series {
                                            let ed_chip = filter_edited.clone();
                                            let r_chip = filter_rating.clone();
                                            let r_min = filter_rating_min.clone();
                                            let on_rating_min = {
                                                let r_chip = filter_rating.clone();
                                                let r_min = filter_rating_min.clone();
                                                Callback::from(move |(_, sel): (String, DropDownSelection)| {
                                                    if let DropDownSelection::Single(v) = sel {
                                                        if let Ok(min) = v.parse::<u8>() {
                                                            r_min.set(min);
                                                            r_chip.set(true);
                                                        }
                                                    }
                                                })
                                            };
                                            html! {
                                                <>
                                                    <SplitButton
                                                        name="filter_rating"
                                                        active={*r_chip}
                                                        title={translate.t("LABEL.EXPLORER_FILTER_RATING_GTE").replace("{rating}", &r_min.to_string())}
                                                        menu_label={Some(translate.t("LABEL.EXPLORER_FILTER_RATING_MIN"))}
                                                        options={Rc::new(RATING_FILTER_STEPS.iter().map(|n| DropDownOption::new(
                                                            &n.to_string(),
                                                            html! { { translate.t("LABEL.EXPLORER_FILTER_RATING_GTE").replace("{rating}", &n.to_string()) } },
                                                            *n == *r_min,
                                                        )).collect::<Vec<_>>())}
                                                        onclick={Callback::from(move |_: String| r_chip.set(!*r_chip))}
                                                        on_select={on_rating_min}
                                                    />
                                                    <TextButton
                                                        name="filter_edited"
                                                        class={if *ed_chip { "active" } else { "" }}
                                                        aria_pressed={Some((*ed_chip).to_string())}
                                                        title={translate.t("LABEL.EXPLORER_VIRTUAL_GROUP_EDITED")}
                                                        onclick={Callback::from(move |_: String| ed_chip.set(!*ed_chip))}
                                                    />
                                                </>
                                            }
                                        } else {
                                            html! {}
                                        }
                                    }

                                    // Sort dropdown
                                    <Select
                                        name="explorer_sort"
                                        class="sel"
                                        options={Rc::new(available_sorts.iter().map(|s| DropDownOption::new(
                                            s.id(),
                                            html! { <>{ translate.t("LABEL.EXPLORER_SORT_PREFIX") }{ translate.t(s.label_key()) }</> },
                                            *s == *active_sort,
                                        )).collect::<Vec<_>>())}
                                        close_on_resize=true
                                        on_select={handle_sort_change}
                                    />

                                    // Show hidden toggle: hidden items stay listed (with a badge) unless the user hides them here.
                                    <TextButton
                                        name="show_hidden"
                                        class={if *show_hidden { "active" } else { "" }}
                                        aria_pressed={Some((*show_hidden).to_string())}
                                        title={translate.t("LABEL.EXPLORER_SHOW_HIDDEN")}
                                        onclick={Callback::from({ let sh = show_hidden.clone(); move |_: String| sh.set(!*sh) })}
                                    />

                                    {
                                        if can_reorder_channels && channel_order_over_limit {
                                            html! {
                                                <span class="tp__explorer-notice warning" role="status">
                                                    {
                                                        translate
                                                            .t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_TOO_MANY")
                                                            .replace("{max}", &shared::model::MAX_CHANNEL_ORDER_ENTRIES.to_string())
                                                    }
                                                </span>
                                            }
                                        } else if can_reorder_channels {
                                            html! {
                                                <TextButton
                                                    name="sort_channels"
                                                    icon="Sort"
                                                    title={translate.t("LABEL.EXPLORER_SORT_CHANNELS")}
                                                    onclick={Callback::from({ let open = channel_reorder_open.clone(); move |_: String| open.set(true) })}
                                                />
                                            }
                                        } else {
                                            html! {}
                                        }
                                    }

                                    // Bulk selection bar. Undo and
                                    // select-group stay reachable with
                                    // an empty selection: undo after
                                    // the selection was cleared, and
                                    // selecting a whole group.
                                    {
                                        if selected_ids.is_empty()
                                            && bulk_undo.is_none()
                                            && !matches!(&*selected_group, SelectedGroup::Group(_))
                                        {
                                            html! {}
                                        } else {
                                            let is_bulk = is_bulk_edit_open.clone();
                                            let sel = selected_ids.clone();
                                            let anchor = selection_anchor.clone();
                                            let has_selection = !selected_ids.is_empty();
                                            html! {
                                                <div class="tp__bulk-actions-bar">
                                                    <span class="tp__selection-count">
                                                        { format!("{} {}", selected_ids.len(), translate.t("LABEL.EXPLORER_SELECTED_ITEMS")) }
                                                    </span>
                                                    { html_if!(can_write && has_selection, {
                                                        <TextButton
                                                            class="primary"
                                                            name="bulk_edit"
                                                            icon="Edit"
                                                            title={translate.t("LABEL.EXPLORER_BULK_EDIT")}
                                                            onclick={Callback::from(move |_: String| is_bulk.set(true))}
                                                        />
                                                    })}
                                                    { html_if!(has_selection, {
                                                        <TextButton
                                                            name="clear_selection"
                                                            icon="Clear"
                                                            title={translate.t("LABEL.EXPLORER_CLEAR_SELECTION")}
                                                            onclick={Callback::from(move |_: String| clear_selection(&sel, &anchor))}
                                                        />
                                                    })}
                                                    {
                                                        html_if!(bulk_undo.is_some(), {
                                                            <TextButton
                                                                name="undo_bulk"
                                                                title={translate.t("LABEL.EXPLORER_BULK_UNDO")}
                                                                onclick={handle_undo.clone()}
                                                            />
                                                        })
                                                    }
                                                    {
                                                        if let SelectedGroup::Group(group_title) = &*selected_group {
                                                            let group_title = group_title.clone();
                                                            let sel = selected_ids.clone();
                                                            let items = filtered_items.clone();
                                                            html! {
                                                                <TextButton
                                                                    name="select_group"
                                                                    title={translate.t("LABEL.EXPLORER_SELECT_GROUP")}
                                                                    onclick={Callback::from(move |_: String| {
                                                                        let mut set = (*sel).clone();
                                                                        for vid in group_vids(&items, &group_title) {
                                                                            set.insert(vid);
                                                                        }
                                                                        sel.set(set);
                                                                    })}
                                                                />
                                                            }
                                                        } else {
                                                            html! {}
                                                        }
                                                    }
                                                </div>
                                            }
                                        }
                                    }

                                    // View toggle for VOD
                                    {
                                        if *active_cluster == XtreamCluster::Video {
                                            let is_list = is_vod_list_view.clone();
                                            let toggle_grid = {
                                                let is_list = is_list.clone();
                                                Callback::from(move |_: (String, MouseEvent)| is_list.set(false))
                                            };
                                            let toggle_list = {
                                                let is_list = is_list.clone();
                                                Callback::from(move |_: (String, MouseEvent)| is_list.set(true))
                                            };
                                            html! {
                                                <div class="view-toggle">
                                                    <IconButton
                                                        name="grid_view"
                                                        icon="VideoLibrary"
                                                        class={if *is_list { "" } else { "active" }}
                                                        hint={translate.t("LABEL.EXPLORER_GRID_VIEW")}
                                                        aria_label={Some(translate.t("LABEL.EXPLORER_GRID_VIEW"))}
                                                        onclick={toggle_grid}
                                                    />
                                                    <IconButton
                                                        name="list_view"
                                                        icon="Log"
                                                        class={if *is_list { "active" } else { "" }}
                                                        hint={translate.t("LABEL.EXPLORER_LIST_VIEW")}
                                                        aria_label={Some(translate.t("LABEL.EXPLORER_LIST_VIEW"))}
                                                        onclick={toggle_list}
                                                    />
                                                </div>
                                            }
                                        } else {
                                            html! {}
                                        }
                                    }

                                    // Count
                                    <span class="cnt">
                                        { format!("{} {}", filtered_items.len(), match *active_cluster {
                                            XtreamCluster::Live => translate.t("LABEL.CHANNELS"),
                                            XtreamCluster::Video => translate.t("LABEL.VOD"),
                                            XtreamCluster::Series => translate.t("LABEL.SERIES"),
                                        }) }
                                    </span>
                                </div>
                            }
                        } else {
                            html! {}
                        }
                    }

                    // MAIN VIEW CONTENT
                    {
                        if shows_channel_order {
                            match &channel_group_title {
                                Some(group_title) => {
                                    let panel_key = format!(
                                        "{}-{:?}-{}-{}",
                                        current_generation.source_revision,
                                        current_generation.cluster,
                                        target_name.clone().unwrap_or_default(),
                                        group_title,
                                    );
                                    let close_panel = {
                                        let channel_reorder_open = channel_reorder_open.clone();
                                        Callback::from(move |()| channel_reorder_open.set(false))
                                    };
                                    html! {
                                        <ChannelOrderPanel
                                            key={panel_key}
                                            items={Id::new(channel_order_group_items.clone())}
                                            target_name={target_name.clone().unwrap_or_default()}
                                            cluster={*active_cluster}
                                            group={group_title.clone()}
                                            generation={current_generation.clone()}
                                            on_close={close_panel}
                                            on_dirty_change={on_channel_order_dirty.clone()}
                                        />
                                    }
                                }
                                None => html! {},
                            }
                        } else {
                        match *current_level {
                            ExplorerLevel::SeriesEpisodes(ref series_pli, ref props) => {
                                render_series_episodes_view(series_pli, props.as_ref())
                            }
                            ExplorerLevel::Browser => {
                                if empty_filtered {
                                    html! {
                                        <NoContent
                                            text={translate.t("MESSAGES.PLAYLIST_EXPLORER.NO_MATCHING_ENTRIES")}
                                            action_label={translate.t("LABEL.RESET_FILTERS")}
                                            onaction={handle_reset_filters.clone()}
                                        />
                                    }
                                } else {
                                    match *active_cluster {
                                        XtreamCluster::Live => {
                                            html! {
                                                <ExplorerLiveView
                                                    items={filtered_items_id.clone()}
                                                    selected_item={Id::from_option((*selected_item).clone())}
                                                    on_select_item={handle_select_item.clone()}
                                                    on_popup_menu={handle_popup_onclick.clone()}
                                                    selected_ids={selected_ids_rc.clone()}
                                                    hidden_ids={hidden_ids_rc.clone()}
                                                    on_toggle_select={handle_toggle_select.clone()}
                                                    on_select_page={handle_select_page.clone()}
                                                    is_mobile={*is_mobile}
                                                />
                                            }
                                        }
                                        XtreamCluster::Video => {
                                            html! {
                                                <ExplorerPosterGrid
                                                    cluster={XtreamCluster::Video}
                                                    items={filtered_items_id.clone()}
                                                    selected_item={Id::from_option((*selected_item).clone())}
                                                    on_select_item={handle_select_item.clone()}
                                                    on_popup_menu={handle_popup_onclick.clone()}
                                                    is_list_view={*is_vod_list_view}
                                                    selected_ids={selected_ids_rc.clone()}
                                                    hidden_ids={hidden_ids_rc.clone()}
                                                    on_toggle_select={handle_toggle_select.clone()}
                                                    on_select_page={handle_select_page.clone()}
                                                />
                                            }
                                        }
                                        XtreamCluster::Series => {
                                            html! {
                                                <ExplorerPosterGrid
                                                    cluster={XtreamCluster::Series}
                                                    items={filtered_items_id.clone()}
                                                    selected_item={Id::from_option((*selected_item).clone())}
                                                    on_select_item={handle_select_item.clone()}
                                                    on_popup_menu={handle_popup_onclick.clone()}
                                                    on_open_series={Some(load_series_info.clone())}
                                                    is_list_view={false}
                                                    selected_ids={selected_ids_rc.clone()}
                                                    hidden_ids={hidden_ids_rc.clone()}
                                                    on_toggle_select={handle_toggle_select.clone()}
                                                    on_select_page={handle_select_page.clone()}
                                                />
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        }
                    }
                </div>

                // DETAIL PANEL OR BULK EDIT PANEL
                {
                    if can_write && *is_bulk_edit_open && !selected_ids.is_empty() {
                        let selected_items: Rc<Vec<Rc<UiPlaylistItem>>> = Rc::new(
                            all_cluster_items
                                .iter()
                                .filter(|it| selected_ids.contains(&it.virtual_id))
                                .cloned()
                                .collect(),
                        );

                        let handle_bulk_close = {
                            let is_bulk_edit_open = is_bulk_edit_open.clone();
                            let selected_ids = selected_ids.clone();
                            let selection_anchor = selection_anchor.clone();
                            Callback::from(move |()| {
                                is_bulk_edit_open.set(false);
                                clear_selection(&selected_ids, &selection_anchor);
                            })
                        };

                        let selected_real_group = match &*selected_group {
                            SelectedGroup::Group(title) => Some(title.to_string()),
                            _ => None,
                        };

                        html! {
                            <BulkEditPanel
                                items={Id::new(selected_items)}
                                active_scope={bulk_scope.clone()}
                                target_id={target_id}
                                target_name={target_name.clone()}
                                generation={current_generation.clone()}
                                selected_real_group={selected_real_group}
                                cluster_groups={all_cluster_group_names.clone()}
                                explorer_sort={Some(*active_sort)}
                                explorer_sort_desc={*active_desc}
                                all_items={Id::new(all_cluster_items.clone())}
                                on_capture_undo={Some(handle_capture_undo.clone())}
                                save_seq={Some(undo_save_seq.clone())}
                                on_group_order_saved={Some(handle_group_order_saved.clone())}
                                on_close={handle_bulk_close}
                                on_saved={handle_bulk_updated.clone()}
                            />
                        }
                    } else if selected_item.is_some() {
                        html! {
                            <ExplorerDetailPanel
                                item={Id::from_option((*selected_item).clone())}
                                playlist_revision={playlist_revision}
                                on_close={handle_close_detail}
                                on_item_updated={handle_item_updated}
                                on_open_series={Some(load_series_info.clone())}
                            />
                        }
                    } else {
                        html! {}
                    }
                }
                    </>
                }}
                first_hidden={*is_mobile}
                initial_size="14rem"
                min_size="8rem"
                max_size="28rem"
                collapsible={true}
                start_collapsed={*is_mobile}
                storage_key="tp-explorer-group-panel-width"
            />

            // POPUP CONTEXT MENU
            <PopupMenu
                is_open={menu_open}
                anchor_ref={(*popup_anchor_ref).clone()}
                placement={popup_placement}
                gap={popup_in_card.then_some(CARD_POPUP_GAP_PX)}
                class={classes!(popup_in_card.then_some("tp__popup-menu--select"))}
                on_close={handle_popup_close}
            >
                {
                    html_if!(context.playlist_request.as_ref().is_some_and(|r| matches!(r, PlaylistRequest::Target(_))), {
                        <>
                            {
                                html_if!(
                                    can_show_play_action(can_read_playlist, target_id, selected_channel.as_ref()),
                                    {
                                        <MenuItem
                                            icon="Play"
                                            name={ExplorerAction::Play.to_string()}
                                            label={translate.t("LABEL.WEB_PLAYER_PLAY")}
                                            onclick={&handle_menu_click}
                                        />
                                    }
                                )
                            }
                            <MenuItem
                                icon="Clipboard"
                                name={ExplorerAction::CopyLinkTuliproxVirtualId.to_string()}
                                label={translate.t("LABEL.COPY_LINK_TULIPROX_VIRTUAL_ID")}
                                onclick={&handle_menu_click}
                            />
                            <MenuItem
                                icon="Clipboard"
                                name={ExplorerAction::CopyLinkTuliproxWebPlayerUrl.to_string()}
                                label={translate.t("LABEL.COPY_LINK_TULIPROX_WEBPLAYER_URL")}
                                onclick={&handle_menu_click}
                            />
                        </>
                    })
                }
                <MenuItem
                    icon="Clipboard"
                    name={ExplorerAction::CopyLinkProviderUrl.to_string()}
                    label={translate.t("LABEL.COPY_LINK_PROVIDER_URL")}
                    onclick={&handle_menu_click}
                />
                {
                    html_if!(
                        can_show_failover_group_actions(selected_channel.as_ref(), failover_target.as_deref()),
                        {
                            <>
                                <MenuItem
                                    icon="Failover"
                                    name={ExplorerAction::OpenFailoverGroup.to_string()}
                                    label={translate.t("LABEL.FAILOVER_GROUPS_OPEN_FAILOVER_GROUP")}
                                    onclick={&handle_menu_click}
                                />
                                {
                                    html_if!(can_write, {
                                        <MenuItem
                                            icon="Add"
                                            name={ExplorerAction::AddToFailoverGroup.to_string()}
                                            label={translate.t("LABEL.FAILOVER_GROUPS_ADD_TO_GROUP_ELLIPSIS")}
                                            onclick={&handle_menu_click}
                                        />
                                    })
                                }
                            </>
                        }
                    )
                }
                {
                    html_if!(can_show_record_action(can_write_recordings, selected_channel.as_ref()), {
                        <MenuItem
                            icon="Record"
                            name={ExplorerAction::Record.to_string()}
                            label={translate.t("LABEL.RECORD")}
                            onclick={&handle_menu_click}
                        />
                    })
                }
                // Live and VOD channels have no detail view: their `channel-detail-panel`
                // contributions open from the menu (series show theirs in the series view).
                {
                    html_if!(
                        selected_channel.as_ref().is_some_and(|selection| selection.cluster != XtreamCluster::Series),
                        { <PluginActionMenuItems slot={PluginSlotDto::ChannelDetailPanel} onselect={handle_plugin_action.clone()} /> }
                    )
                }
                <PluginActionMenuItems onselect={handle_plugin_action} />
            </PopupMenu>

            // PLAY PREVIEW DIALOG
            {
                if let Some(target) = (*play_target).as_ref() {
                    html! { <PlayPreviewDialog target={target.clone()} on_close={handle_play_close.clone()} /> }
                } else {
                    Html::default()
                }
            }

            // PLUGIN ACTION DIALOG
            {
                if let Some((request, context)) = (*plugin_action).as_ref() {
                    html! {
                        <PluginActionDialog
                            request={request.clone()}
                            context={Some(context.clone())}
                            on_close={handle_plugin_action_close}
                        />
                    }
                } else {
                    html! {}
                }
            }

            // ORPHANS CLEANUP DIALOG
            {
                if can_write && *is_orphans_open {
                    let close_orphans = {
                        let is_orphans_open = is_orphans_open.clone();
                        let hidden_refresh_seq = hidden_refresh_seq.clone();
                        Callback::from(move |()| {
                            is_orphans_open.set(false);
                            hidden_refresh_seq.set(*hidden_refresh_seq + 1);
                        })
                    };
                    let initial_input = context.playlist_request.as_ref().and_then(|r| match r {
                        PlaylistRequest::Input(ref inp) => Some(inp.clone()),
                        _ => None,
                    });
                    html! {
                        <ExplorerOrphansView
                            input={initial_input}
                            on_close={close_orphans}
                        />
                    }
                } else {
                    html! {}
                }
            }
        </div>
    }
}

/// Builds a `background-image` declaration for an untrusted backdrop URL.
///
/// The URL comes from provider metadata, so it must not be able to break out of the
/// declaration: quotes, parentheses, backslashes and whitespace/control characters would allow
/// a second declaration to be injected. Any such URL yields an empty style instead.
#[must_use]
pub fn background_style(url: &str) -> String {
    let trimmed = url.trim();
    let is_safe = !trimmed.is_empty()
        && !trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '(' | ')' | '\\' | ';'));
    if is_safe {
        format!("background-image: url(\"{trimmed}\");")
    } else {
        String::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum ExplorerEmptyState {
    /// Items are present to show.
    NotEmpty,
    /// The cluster has items, but active filters leave none.
    FilteredEmpty,
    /// The cluster really has no items.
    ReallyEmpty,
}

/// Decides whether the explorer view is "filtered empty" vs "really empty" (or "not empty").
///
/// - `FilteredEmpty`: The cluster contains items (`cluster_total > 0`), but active filters leave none (`filtered_count == 0`).
/// - `ReallyEmpty`: The cluster itself has no items (`cluster_total == 0`).
/// - `NotEmpty`: Filtered items are present (`filtered_count > 0`).
#[must_use]
pub fn check_empty_state(cluster_total: usize, filtered_count: usize) -> ExplorerEmptyState {
    if filtered_count > 0 {
        ExplorerEmptyState::NotEmpty
    } else if cluster_total > 0 {
        ExplorerEmptyState::FilteredEmpty
    } else {
        ExplorerEmptyState::ReallyEmpty
    }
}

/// Convenience predicate for whether the view should show the "no matching entries" state.
#[must_use]
pub fn is_filtered_empty(cluster_total: usize, filtered_count: usize) -> bool {
    check_empty_state(cluster_total, filtered_count) == ExplorerEmptyState::FilteredEmpty
}

/// Checks whether the given group has any matching items in the cluster items list.
#[must_use]
pub fn group_has_matches(group: &SelectedGroup, items: &[Rc<UiPlaylistItem>]) -> bool {
    match group {
        SelectedGroup::All => true,
        SelectedGroup::WithoutEpg => items.iter().any(|item| is_without_epg(item)),
        SelectedGroup::Edited => items.iter().any(|item| is_edited(item)),
        SelectedGroup::Group(title) => items.iter().any(|item| item.group.as_ref() == title.as_ref()),
    }
}

/// Returns the total channel count for a cluster from categories.
#[must_use]
pub fn cluster_item_count(categories: Option<&UiPlaylistCategories>, cluster: XtreamCluster) -> usize {
    categories
        .and_then(|cat| match cluster {
            XtreamCluster::Live => cat.live.as_ref(),
            XtreamCluster::Video => cat.vod.as_ref(),
            XtreamCluster::Series => cat.series.as_ref(),
        })
        .map_or(0, |groups| groups.iter().map(|g| g.channels.len()).sum())
}

/// Returns all channel items for a cluster from categories.
#[must_use]
pub fn cluster_items(categories: Option<&UiPlaylistCategories>, cluster: XtreamCluster) -> Vec<Rc<UiPlaylistItem>> {
    let mut items = Vec::new();
    if let Some(groups) = categories.and_then(|cat| match cluster {
        XtreamCluster::Live => cat.live.as_ref(),
        XtreamCluster::Video => cat.vod.as_ref(),
        XtreamCluster::Series => cat.series.as_ref(),
    }) {
        for group in groups {
            items.extend(group.channels.iter().cloned());
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn selected_group_from_id_maps_ids_correctly() {
        assert_eq!(selected_group_from_id("__all__"), SelectedGroup::All);
        assert_eq!(selected_group_from_id("__without_epg__"), SelectedGroup::WithoutEpg);
        assert_eq!(selected_group_from_id("__edited__"), SelectedGroup::Edited);
        assert_eq!(selected_group_from_id("grp:Sports"), SelectedGroup::Group("Sports".into()));
        assert_eq!(selected_group_from_id("unknown"), SelectedGroup::All);
    }

    #[test]
    fn search_by_provider_id_matches_override_id_and_provider_id() {
        use shared::model::{PlaylistItemType, UiItemExplorerMeta, UiPlaylistItem};
        use std::sync::Arc;

        let item_with_override = Rc::new(UiPlaylistItem {
            virtual_id: 1,
            provider_id: Arc::from("m3u-stream-id"),
            name: Arc::from("Channel 1"),
            title: Arc::from("Channel 1"),
            group: Arc::from("Group"),
            logo: Arc::from(""),
            url: Arc::from(""),
            item_type: PlaylistItemType::Live,
            xtream_cluster: shared::model::XtreamCluster::Live,
            category_id: 1,
            rating: 0.0,
            input_name: Arc::from("m3u-input"),
            input_stream_id: "".into(),
            epg_channel_id: None,
            explorer_meta: Some(UiItemExplorerMeta {
                override_id: Some(Arc::from("urlhash-v1:blake3hash123")),
                ..Default::default()
            }),
            ..Default::default()
        });

        let item_plain = Rc::new(UiPlaylistItem {
            virtual_id: 2,
            provider_id: Arc::from("xtream-12345"),
            name: Arc::from("Channel 2"),
            title: Arc::from("Channel 2"),
            group: Arc::from("Group"),
            logo: Arc::from(""),
            url: Arc::from(""),
            item_type: PlaylistItemType::Live,
            xtream_cluster: shared::model::XtreamCluster::Live,
            category_id: 1,
            rating: 0.0,
            input_name: Arc::from("xtream-input"),
            input_stream_id: "".into(),
            epg_channel_id: None,
            explorer_meta: None,
            ..Default::default()
        });

        let group = Rc::new(shared::model::UiPlaylistGroup {
            id: 1,
            title: Arc::from("Group"),
            channels: vec![item_with_override.clone(), item_plain.clone()],
            xtream_cluster: shared::model::XtreamCluster::Live,
        });

        let categories = shared::model::UiPlaylistCategories { live: Some(vec![group]), vod: None, series: None };

        // 1. Search by override_id exact
        let req_override_id = shared::model::SearchRequest::Text(
            "urlhash-v1:blake3hash123".to_string(),
            Some(Rc::new(vec![shared::model::SEARCH_FIELD_PROVIDER_ID.to_string()])),
        );
        let res1 = categories.filter(&req_override_id);
        assert!(res1.is_some());
        let live1 = res1.unwrap().live.unwrap();
        assert_eq!(live1[0].channels.len(), 1);
        assert_eq!(live1[0].channels[0].virtual_id, 1);

        // 2. Search by provider_id exact
        let req_provider_id = shared::model::SearchRequest::Text(
            "xtream-12345".to_string(),
            Some(Rc::new(vec![shared::model::SEARCH_FIELD_PROVIDER_ID.to_string()])),
        );
        let res2 = categories.filter(&req_provider_id);
        assert!(res2.is_some());
        let live2 = res2.unwrap().live.unwrap();
        assert_eq!(live2[0].channels.len(), 1);
        assert_eq!(live2[0].channels[0].virtual_id, 2);
    }

    #[test]
    fn plain_urls_are_accepted() {
        assert_eq!(
            background_style("https://cdn.example.com/a.jpg"),
            "background-image: url(\"https://cdn.example.com/a.jpg\");"
        );
        assert_eq!(
            background_style("/api/v1/resource?token=abc"),
            "background-image: url(\"/api/v1/resource?token=abc\");"
        );
    }

    #[test]
    fn declaration_breakout_is_refused() {
        assert_eq!(background_style("https://x/a.jpg\");background:red"), "");
        assert_eq!(background_style("javascript:alert(1)"), "");
        assert_eq!(background_style("https://x/a b.jpg"), "");
        assert_eq!(background_style("   "), "");
    }

    fn make_test_item(virtual_id: u32, cluster: shared::model::XtreamCluster) -> shared::model::UiPlaylistItem {
        shared::model::UiPlaylistItem {
            virtual_id,
            provider_id: std::sync::Arc::from("prov-1"),
            name: std::sync::Arc::from("Series 1"),
            title: std::sync::Arc::from("Series 1"),
            group: std::sync::Arc::from("Group"),
            logo: std::sync::Arc::from(""),
            url: std::sync::Arc::from(""),
            item_type: shared::model::PlaylistItemType::Series,
            xtream_cluster: cluster,
            category_id: 1,
            rating: 8.0,
            input_name: std::sync::Arc::from("input-1"),
            input_stream_id: "".into(),
            epg_channel_id: None,
            explorer_meta: None,
            ..Default::default()
        }
    }

    #[test]
    fn group_selection_leaves_series_episodes_level() {
        let dummy = Rc::new(make_test_item(10, XtreamCluster::Series));
        let level = ExplorerLevel::SeriesEpisodes(dummy, None);
        assert_eq!(level_after_group_select(&level), ExplorerLevel::Browser);
        assert_eq!(level_after_group_select(&ExplorerLevel::Browser), ExplorerLevel::Browser);
    }

    #[test]
    fn search_leaves_series_episodes_level() {
        let dummy = Rc::new(make_test_item(10, XtreamCluster::Series));
        let level = ExplorerLevel::SeriesEpisodes(dummy, None);
        assert_eq!(level_after_search(&level), ExplorerLevel::Browser);
        assert_eq!(level_after_search(&ExplorerLevel::Browser), ExplorerLevel::Browser);
    }

    #[test]
    fn empty_state_decision_filtered_empty_vs_really_empty() {
        // When cluster has items, but active filters leave none -> FilteredEmpty
        assert_eq!(check_empty_state(5, 0), ExplorerEmptyState::FilteredEmpty);
        assert_eq!(check_empty_state(1, 0), ExplorerEmptyState::FilteredEmpty);
        assert!(is_filtered_empty(5, 0));
        assert!(is_filtered_empty(1, 0));

        // When cluster really has no items -> ReallyEmpty
        assert_eq!(check_empty_state(0, 0), ExplorerEmptyState::ReallyEmpty);
        assert!(!is_filtered_empty(0, 0));

        // When items are present after filtering -> NotEmpty
        assert_eq!(check_empty_state(10, 3), ExplorerEmptyState::NotEmpty);
        assert_eq!(check_empty_state(1, 1), ExplorerEmptyState::NotEmpty);
        assert!(!is_filtered_empty(10, 3));
        assert!(!is_filtered_empty(1, 1));
    }

    #[test]
    fn group_has_matches_verifies_group_presence() {
        let item1 = Rc::new(make_test_item(1, XtreamCluster::Video));
        let mut item2_raw = make_test_item(2, XtreamCluster::Video);
        item2_raw.group = std::sync::Arc::from("Action");
        let item2 = Rc::new(item2_raw);
        let items = vec![item1, item2];

        assert!(group_has_matches(&SelectedGroup::All, &items));
        assert!(group_has_matches(&SelectedGroup::Group("Group".into()), &items));
        assert!(group_has_matches(&SelectedGroup::Group("Action".into()), &items));
        assert!(!group_has_matches(&SelectedGroup::Group("Comedy".into()), &items));
    }

    #[test]
    fn cluster_item_count_and_items_extract_per_cluster() {
        let live_item = Rc::new(make_test_item(1, XtreamCluster::Live));
        let vod_item = Rc::new(make_test_item(2, XtreamCluster::Video));

        let live_group = Rc::new(shared::model::UiPlaylistGroup {
            id: 1,
            title: "Live Grp".into(),
            channels: vec![live_item.clone()],
            xtream_cluster: XtreamCluster::Live,
        });
        let vod_group = Rc::new(shared::model::UiPlaylistGroup {
            id: 2,
            title: "Vod Grp".into(),
            channels: vec![vod_item.clone()],
            xtream_cluster: XtreamCluster::Video,
        });

        let categories = shared::model::UiPlaylistCategories {
            live: Some(vec![live_group]),
            vod: Some(vec![vod_group]),
            series: None,
        };

        assert_eq!(cluster_item_count(Some(&categories), XtreamCluster::Live), 1);
        assert_eq!(cluster_item_count(Some(&categories), XtreamCluster::Video), 1);
        assert_eq!(cluster_item_count(Some(&categories), XtreamCluster::Series), 0);
        assert_eq!(cluster_item_count(None, XtreamCluster::Live), 0);

        let live_chans = cluster_items(Some(&categories), XtreamCluster::Live);
        assert_eq!(live_chans.len(), 1);
        assert_eq!(live_chans[0].virtual_id, 1);

        let series_chans = cluster_items(Some(&categories), XtreamCluster::Series);
        assert_eq!(series_chans.len(), 0);
    }

    #[test]
    fn every_explorer_i18n_key_exists_in_en_json() {
        const SOURCES: &[(&str, &str)] = &[
            ("bulk_edit.rs", include_str!("bulk_edit.rs")),
            ("detail_panel.rs", include_str!("detail_panel.rs")),
            ("edit_panel.rs", include_str!("edit_panel.rs")),
            ("epg_picker.rs", include_str!("epg_picker.rs")),
            ("identity.rs", include_str!("identity.rs")),
            ("image_preview.rs", include_str!("image_preview.rs")),
            ("live_view.rs", include_str!("live_view.rs")),
            ("mod.rs", include_str!("mod.rs")),
            ("orphans_view.rs", include_str!("orphans_view.rs")),
            ("poster_grid.rs", include_str!("poster_grid.rs")),
            ("sidebar.rs", include_str!("sidebar.rs")),
            ("sort.rs", include_str!("sort.rs")),
        ];

        let en: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../public/assets/i18n/en.json")).expect("en.json parses");

        fn collect_dotted(prefix: &str, v: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
            match v {
                serde_json::Value::Object(map) => {
                    for (k, val) in map {
                        let next = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                        if val.is_object() {
                            collect_dotted(&next, val, out);
                        } else {
                            out.insert(next);
                        }
                    }
                }
                _ => {
                    if !prefix.is_empty() {
                        out.insert(prefix.to_string());
                    }
                }
            }
        }

        let mut en_keys = std::collections::BTreeSet::new();
        collect_dotted("", &en, &mut en_keys);

        let mut missing = Vec::new();
        for (file, source) in SOURCES {
            let mut rest = *source;
            while let Some(open) = rest.find('"') {
                let after_open = &rest[open + 1..];
                let Some(close) = after_open.find('"') else { break };
                let literal = &after_open[..close];
                let is_i18n_key = (literal.starts_with("LABEL.") && literal.len() > "LABEL.".len()
                    || literal.starts_with("MESSAGES.") && literal.len() > "MESSAGES.".len()
                    || literal.starts_with("EXPLANATION.") && literal.len() > "EXPLANATION.".len())
                    && !literal.contains("{}");
                if is_i18n_key && !en_keys.contains(literal) {
                    missing.push(format!("{file}: key \"{literal}\" not found in en.json"));
                }
                rest = &after_open[close + 1..];
            }
        }

        assert!(missing.is_empty(), "Found missing i18n keys in explorer sources:\n{}", missing.join("\n"));
    }

    #[test]
    fn channel_preselect_title_falls_back_to_name_when_title_is_empty() {
        assert_eq!(channel_preselect_title("Sport 1 HD", "Sport 1"), "Sport 1 HD");
        assert_eq!(channel_preselect_title("", "Sport 1"), "Sport 1");
        assert_eq!(channel_preselect_title("   ", "Sport 1"), "Sport 1");
    }

    #[test]
    fn explorer_resets_bulk_scope_when_source_changes() {
        use shared::model::{PlaylistRequestM3u, PlaylistRequestXtream};

        assert_eq!(default_bulk_scope(None), OverrideScopeDto::Input);
        assert_eq!(default_bulk_scope(Some(&PlaylistRequest::Target(7))), OverrideScopeDto::Target);
        assert_eq!(default_bulk_scope(Some(&PlaylistRequest::Input("prov-a".to_string()))), OverrideScopeDto::Input);
        assert_eq!(
            default_bulk_scope(Some(&PlaylistRequest::CustomXtream(PlaylistRequestXtream {
                username: "u".to_string(),
                password: "p".to_string(),
                url: "http://example.com".to_string(),
            }))),
            OverrideScopeDto::Input
        );
        assert_eq!(
            default_bulk_scope(Some(&PlaylistRequest::CustomM3u(PlaylistRequestM3u {
                url: "http://example.com/list.m3u".to_string(),
            }))),
            OverrideScopeDto::Input
        );

        let target_req = PlaylistRequest::Target(7);
        let input_req = PlaylistRequest::Input("prov-a".to_string());
        // Unchanged source keeps an explicit user selection; source change resets to the new source default.
        assert_eq!(
            resolve_bulk_scope_after_source_change(OverrideScopeDto::Input, Some(&target_req), false),
            OverrideScopeDto::Input
        );
        assert_eq!(
            resolve_bulk_scope_after_source_change(OverrideScopeDto::Input, Some(&target_req), true),
            OverrideScopeDto::Target
        );
        assert_eq!(
            resolve_bulk_scope_after_source_change(OverrideScopeDto::Target, Some(&input_req), true),
            OverrideScopeDto::Input
        );
        assert_eq!(
            resolve_bulk_scope_after_source_change(OverrideScopeDto::Target, None, true),
            OverrideScopeDto::Input
        );
    }

    #[test]
    fn pending_marker_is_not_cleared_by_save_with_pending_false() {
        let mut initial = HashSet::new();
        initial.insert(XtreamCluster::Live);

        // Saving again with pending=false must keep an existing pending marker until playlist reload.
        assert_eq!(apply_pending_group_order_update(&initial, XtreamCluster::Live, Some(false)), initial);
        assert_eq!(apply_pending_group_order_update(&initial, XtreamCluster::Live, None), initial);

        // Saving on an empty set with pending=false does not add the cluster.
        assert_eq!(apply_pending_group_order_update(&HashSet::new(), XtreamCluster::Live, Some(false)), HashSet::new());

        let after_vod = apply_pending_group_order_update(&initial, XtreamCluster::Video, Some(true));
        let mut expected = HashSet::new();
        expected.insert(XtreamCluster::Live);
        expected.insert(XtreamCluster::Video);
        assert_eq!(after_vod, expected);
    }

    fn test_item(vid: u32, group: &str, title: &str, logo: &str) -> Rc<UiPlaylistItem> {
        Rc::new(UiPlaylistItem {
            virtual_id: vid,
            group: std::sync::Arc::from(group),
            title: std::sync::Arc::from(title),
            name: std::sync::Arc::from(title),
            logo: std::sync::Arc::from(logo),
            xtream_cluster: XtreamCluster::Live,
            item_type: shared::model::PlaylistItemType::Live,
            category_id: 1,
            ..Default::default()
        })
    }

    fn test_group(title: &str, channels: Vec<Rc<UiPlaylistItem>>) -> Rc<UiPlaylistGroup> {
        Rc::new(UiPlaylistGroup {
            id: 1,
            title: std::sync::Arc::from(title),
            channels,
            xtream_cluster: XtreamCluster::Live,
        })
    }

    fn live_categories(groups: Vec<Rc<UiPlaylistGroup>>) -> UiPlaylistCategories {
        UiPlaylistCategories { live: Some(groups), vod: None, series: None }
    }

    fn live_titles(categories: &UiPlaylistCategories) -> Vec<String> {
        categories.live.as_ref().expect("live groups").iter().map(|group| group.title.to_string()).collect()
    }

    fn group_channel_titles(categories: &UiPlaylistCategories, title: &str) -> Vec<String> {
        categories
            .live
            .as_ref()
            .expect("live groups")
            .iter()
            .find(|group| group.title.as_ref() == title)
            .expect("group exists")
            .channels
            .iter()
            .map(|channel| channel.title.to_string())
            .collect()
    }

    #[test]
    fn group_order_update_reorders_source_and_keeps_filtered_visible_catalog() {
        let source = live_categories(vec![
            test_group("A", vec![test_item(1, "A", "a1", "logo-a1"), test_item(2, "A", "a2", "logo-a2")]),
            test_group("B", vec![test_item(3, "B", "b1", "logo-b1")]),
        ]);
        let visible = live_categories(vec![test_group("B", vec![test_item(3, "B", "b1", "logo-b1")])]);
        let order = vec!["B".to_string(), "A".to_string()];

        let (new_source, new_visible) = apply_group_order_update(&source, Some(&visible), XtreamCluster::Live, &order);
        assert_eq!(live_titles(&new_source), order);
        let new_visible = new_visible.expect("visible catalog kept");
        assert_eq!(live_titles(&new_visible), vec!["B".to_string()], "the active search stays filtered");

        assert!(apply_group_order_update(&source, None, XtreamCluster::Live, &order).1.is_none());
    }

    #[test]
    fn group_order_update_keeps_local_group_moves() {
        let source = live_categories(vec![
            test_group("A", vec![test_item(1, "A", "a1", "logo-a1"), test_item(2, "A", "a2", "logo-a2")]),
            test_group("B", vec![test_item(3, "B", "b1", "logo-b1")]),
        ]);
        // A local edit moves a2 into a new group C before the order result arrives.
        let moved = edit_panel::replace_item_in_categories(&source, (*test_item(2, "C", "a2", "logo-a2")).clone());
        let order = vec!["A".to_string(), "C".to_string(), "B".to_string()];

        let (ordered, _) = apply_group_order_update(&moved, None, XtreamCluster::Live, &order);
        assert_eq!(live_titles(&ordered), order);
        assert_eq!(group_channel_titles(&ordered, "C"), vec!["a2".to_string()]);
    }

    #[test]
    fn bulk_patches_and_saved_order_converge_in_both_completion_orders() {
        let base = live_categories(vec![
            test_group("A", vec![test_item(1, "A", "a1", "logo-a1"), test_item(2, "A", "a2", "logo-a2")]),
            test_group("B", vec![test_item(3, "B", "b1", "logo-b1")]),
        ]);
        // The bulk edit moves a1 into a new group C and sets its logo.
        let patches = edit_panel::bulk_patch_map(vec![(*test_item(1, "C", "a1", "logo-new")).clone()]);
        let order = vec!["A".to_string(), "C".to_string(), "B".to_string()];
        let saved_orders: SavedGroupOrders = [(XtreamCluster::Live, order.clone())].into_iter().collect();

        // Order save first, bulk completion second.
        let (ordered, _) = apply_group_order_update(&base, None, XtreamCluster::Live, &order);
        let (bulk_last, _) = apply_bulk_update(&ordered, None, &patches, &saved_orders);

        // Bulk completion first, order save second.
        let (bulk_first, _) = apply_bulk_update(&base, None, &patches, &SavedGroupOrders::new());
        let (order_last, _) = apply_group_order_update(&bulk_first, None, XtreamCluster::Live, &order);

        assert_eq!(live_titles(&bulk_last), order, "a late bulk completion keeps the saved order");
        assert_eq!(live_titles(&bulk_last), live_titles(&order_last), "both completion orders converge");
        for result in [&bulk_last, &order_last] {
            assert_eq!(group_channel_titles(result, "C"), vec!["a1".to_string()]);
            let moved_group = result
                .live
                .as_ref()
                .expect("live groups")
                .iter()
                .find(|group| group.title.as_ref() == "C")
                .expect("group C exists");
            assert_eq!(&*moved_group.channels[0].logo, "logo-new");
        }
    }

    #[test]
    fn bulk_update_keeps_active_search_filter() {
        let source = live_categories(vec![
            test_group("A", vec![test_item(1, "A", "a1", "logo-a1")]),
            test_group("B", vec![test_item(3, "B", "b1", "logo-b1")]),
        ]);
        let visible = live_categories(vec![test_group("B", vec![test_item(3, "B", "b1", "logo-b1")])]);
        let patches = edit_panel::bulk_patch_map(vec![(*test_item(3, "B", "b1", "logo-new")).clone()]);

        let (new_source, new_visible) = apply_bulk_update(&source, Some(&visible), &patches, &SavedGroupOrders::new());
        assert_eq!(live_titles(&new_source), vec!["A".to_string(), "B".to_string()]);
        assert_eq!(live_titles(&new_visible.expect("visible catalog kept")), vec!["B".to_string()]);
    }

    #[test]
    fn bulk_update_does_not_insert_patched_rows_outside_the_active_search() {
        let source = live_categories(vec![
            test_group("A", vec![test_item(1, "A", "a1", "logo-a1")]),
            test_group("B", vec![test_item(3, "B", "b1", "logo-b1")]),
        ]);
        // Searching for B: a1 is outside the visible catalog.
        let visible = live_categories(vec![test_group("B", vec![test_item(3, "B", "b1", "logo-b1")])]);
        let patches = edit_panel::bulk_patch_map(vec![
            (*test_item(1, "A", "a1", "logo-a1-new")).clone(),
            (*test_item(3, "B", "b1", "logo-b1-new")).clone(),
        ]);

        let (new_source, new_visible) = apply_bulk_update(&source, Some(&visible), &patches, &SavedGroupOrders::new());
        assert_eq!(
            group_channel_titles(&new_source, "A"),
            vec!["a1".to_string()],
            "the source catalog keeps both rows"
        );
        let new_visible = new_visible.expect("visible catalog kept");
        assert_eq!(
            live_titles(&new_visible),
            vec!["B".to_string()],
            "the search view must not gain the patched-out row"
        );
        assert_eq!(group_channel_titles(&new_visible, "B"), vec!["b1".to_string()]);
    }

    #[test]
    fn shift_selection_state_clears_on_window_blur() {
        assert!(next_shift_pressed(false, ShiftEvent::KeyDown));
        assert!(!next_shift_pressed(true, ShiftEvent::KeyUp));
        assert!(!next_shift_pressed(true, ShiftEvent::Blur));
        assert!(!next_shift_pressed(false, ShiftEvent::Blur));
    }

    #[test]
    fn hidden_layer_merge_aborts_on_read_error_instead_of_installing_partial_keys() {
        let mut keys = HashSet::new();
        let file = shared::model::OverrideFileDto {
            revision: "1".to_string(),
            entries: vec![shared::model::OverrideEntryDto {
                input: None,
                kind: shared::model::OverrideItemKind::Live,
                id: "a".to_string(),
                hint: None,
                fields: std::collections::BTreeMap::from([("hidden".to_string(), serde_json::Value::Bool(true))]),
            }],
            field_errors: Vec::new(),
            parse_error: None,
            schema_error: None,
        };
        assert_eq!(merge_hidden_layer(&mut keys, Ok(Some(&file)), "input-a", false, &HashMap::new()), Ok(()));
        assert_eq!(merge_hidden_layer(&mut keys, Err(()), "input-b", false, &HashMap::new()), Err(()));

        let parse_err_file = shared::model::OverrideFileDto {
            parse_error: Some("bad yaml".to_string()),
            ..shared::model::OverrideFileDto::default()
        };
        assert_eq!(
            merge_hidden_layer(&mut keys, Ok(Some(&parse_err_file)), "target-a", true, &HashMap::new()),
            Err(())
        );

        let schema_err_file =
            shared::model::OverrideFileDto { schema_error: Some(99), ..shared::model::OverrideFileDto::default() };
        assert_eq!(
            merge_hidden_layer(&mut keys, Ok(Some(&schema_err_file)), "target-a", true, &HashMap::new()),
            Err(())
        );

        // A valid empty target file must still clear keys hidden by the input layer.
        let valid_empty = shared::model::OverrideFileDto::default();
        assert_eq!(merge_hidden_layer(&mut keys, Ok(Some(&valid_empty)), "target-a", true, &HashMap::new()), Ok(()));
    }

    #[test]
    fn hidden_override_fetch_keeps_previous_set_during_load_and_on_error() {
        use std::future::Future;
        let initial_key = ("input-a".to_string(), shared::model::OverrideItemKind::Live, "old-hidden".to_string());
        let installed = Rc::new(RefCell::new(HashSet::from([initial_key.clone()])));
        let generation_cell = Rc::new(RefCell::new(1u64));

        // While a fetch is still pending, the previous complete hidden set must stay intact.
        let empty_classes: HashMap<String, Vec<String>> = HashMap::new();
        let mut pending_fut = std::pin::pin!(refresh_hidden_override_ids(
            vec![(OverrideScopeDto::Input, "input-a".to_string(), false)],
            1,
            false,
            Rc::clone(&generation_cell),
            |_, _| std::future::pending(),
            {
                let installed = Rc::clone(&installed);
                move |next| *installed.borrow_mut() = next
            },
            &empty_classes,
        ));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(pending_fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            *installed.borrow(),
            HashSet::from([initial_key.clone()]),
            "loading window must not clear the previous hidden set"
        );

        // When a layer fetch fails, the previous complete hidden set must stay intact.
        futures::executor::block_on(refresh_hidden_override_ids(
            vec![(OverrideScopeDto::Input, "input-a".to_string(), false)],
            1,
            false,
            Rc::clone(&generation_cell),
            |_, _| async { Err("network error".to_string()) },
            {
                let installed = Rc::clone(&installed);
                move |next| *installed.borrow_mut() = next
            },
            &HashMap::new(),
        ));
        assert_eq!(
            *installed.borrow(),
            HashSet::from([initial_key.clone()]),
            "failed fetch must not clear the previous hidden set"
        );

        // A stale generation never overwrites the installed hidden set.
        *generation_cell.borrow_mut() = 2;
        let file = shared::model::OverrideFileDto {
            revision: "1".to_string(),
            entries: vec![shared::model::OverrideEntryDto {
                input: None,
                kind: shared::model::OverrideItemKind::Live,
                id: "new-hidden".to_string(),
                hint: None,
                fields: std::collections::BTreeMap::from([("hidden".to_string(), serde_json::Value::Bool(true))]),
            }],
            field_errors: Vec::new(),
            parse_error: None,
            schema_error: None,
        };
        futures::executor::block_on(refresh_hidden_override_ids(
            vec![(OverrideScopeDto::Input, "input-a".to_string(), false)],
            1,
            false,
            Rc::clone(&generation_cell),
            {
                let file = file.clone();
                move |_, _| {
                    let file = file.clone();
                    async move { Ok(Some(file)) }
                }
            },
            {
                let installed = Rc::clone(&installed);
                move |next| *installed.borrow_mut() = next
            },
            &HashMap::new(),
        ));
        assert_eq!(*installed.borrow(), HashSet::from([initial_key]));

        // A current complete fetch replaces the hidden set atomically.
        futures::executor::block_on(refresh_hidden_override_ids(
            vec![(OverrideScopeDto::Input, "input-a".to_string(), false)],
            2,
            false,
            Rc::clone(&generation_cell),
            move |_, _| {
                let file = file.clone();
                async move { Ok(Some(file)) }
            },
            {
                let installed = Rc::clone(&installed);
                move |next| *installed.borrow_mut() = next
            },
            &HashMap::new(),
        ));
        assert_eq!(
            *installed.borrow(),
            HashSet::from([("input-a".to_string(), shared::model::OverrideItemKind::Live, "new-hidden".to_string())])
        );
    }

    #[test]
    fn hidden_override_fetch_clears_previous_set_on_error_after_view_target_change() {
        let initial_key = ("input-a".to_string(), shared::model::OverrideItemKind::Live, "old-hidden".to_string());
        let installed = Rc::new(RefCell::new(HashSet::from([initial_key.clone()])));
        let generation_cell = Rc::new(RefCell::new(1u64));

        // The view target changed, so the previous view's hidden set
        // must not survive a failed fetch for the new view.
        futures::executor::block_on(refresh_hidden_override_ids(
            vec![(OverrideScopeDto::Input, "input-a".to_string(), false)],
            1,
            true,
            Rc::clone(&generation_cell),
            |_, _| async { Err("network error".to_string()) },
            {
                let installed = Rc::clone(&installed);
                move |next| *installed.borrow_mut() = next
            },
            &HashMap::new(),
        ));
        assert_eq!(
            *installed.borrow(),
            HashSet::<(String, shared::model::OverrideItemKind, String)>::new(),
            "failed fetch after a view target change must clear the previous hidden set"
        );

        // A stale generation must not clear the set a newer fetch installed.
        let newer_key = ("input-b".to_string(), shared::model::OverrideItemKind::Live, "newer-hidden".to_string());
        *installed.borrow_mut() = HashSet::from([newer_key.clone()]);
        *generation_cell.borrow_mut() = 2;
        futures::executor::block_on(refresh_hidden_override_ids(
            vec![(OverrideScopeDto::Input, "input-a".to_string(), false)],
            1,
            true,
            Rc::clone(&generation_cell),
            |_, _| async { Err("network error".to_string()) },
            {
                let installed = Rc::clone(&installed);
                move |next| *installed.borrow_mut() = next
            },
            &HashMap::new(),
        ));
        assert_eq!(*installed.borrow(), HashSet::from([newer_key]));
    }

    #[test]
    fn hidden_keys_are_isolated_by_source_and_target_binding() {
        let binding_a = HiddenSourceBinding {
            request: Some(PlaylistRequest::Target(1)),
            target_name: Some("target-a".to_string()),
        };
        let binding_b = HiddenSourceBinding {
            request: Some(PlaylistRequest::Target(2)),
            target_name: Some("target-b".to_string()),
        };
        let key = ("shared-input".to_string(), shared::model::OverrideItemKind::Live, "42".to_string());
        let state = HiddenOverrideState { binding: Some(binding_a.clone()), keys: HashSet::from([key.clone()]) };

        assert_eq!(active_hidden_keys(&state, &binding_a), &HashSet::from([key]));
        assert!(active_hidden_keys(&state, &binding_b).is_empty(), "target B must never inherit target A hidden keys");
    }

    #[test]
    fn late_undo_capture_from_previous_source_is_rejected() {
        use bulk_tools::UndoCapturePayload;
        let gen_a = CatalogGeneration {
            source_revision: 1,
            catalog_revision: 1,
            target_name: Some("target-a".to_string()),
            cluster: XtreamCluster::Live,
            cluster_visit: 0,
        };
        let gen_b = CatalogGeneration {
            source_revision: 2,
            catalog_revision: 2,
            target_name: Some("target-b".to_string()),
            cluster: XtreamCluster::Live,
            cluster_visit: 0,
        };
        let emission = BulkUndoEmission {
            generation: gen_a,
            scope: OverrideScopeDto::Target,
            target_name: Some("target-a".to_string()),
            seq: 1,
            payload: Some(UndoCapturePayload {
                patches: vec![ItemPatchDto {
                    input: Some("src".to_string()),
                    kind: shared::model::OverrideItemKind::Live,
                    id: "1".to_string(),
                    patch: Default::default(),
                    hint: None,
                }],
                revisions: HashMap::from([("target-a".to_string(), "rev-1".to_string())]),
            }),
        };
        let mut next_id = 0;
        let mut active_id = None;
        let mut last_seq = 0;
        assert_eq!(accept_captured_undo(emission, &gen_b, &mut next_id, &mut active_id, &mut last_seq), None);
        assert_eq!(active_id, None);
    }

    #[test]
    fn undo_capture_from_a_previous_visit_to_the_same_cluster_is_rejected() {
        use bulk_tools::UndoCapturePayload;
        let dispatched = CatalogGeneration {
            source_revision: 1,
            catalog_revision: 4,
            target_name: Some("target-a".to_string()),
            cluster: XtreamCluster::Live,
            cluster_visit: 1,
        };
        // The user left Live for Video and returned: source, target,
        // and cluster all match again, only the visit moved on.
        let returned = CatalogGeneration { cluster_visit: 3, ..dispatched.clone() };
        assert!(dispatched.matches_source(&returned));
        let emission = BulkUndoEmission {
            generation: dispatched.clone(),
            scope: OverrideScopeDto::Target,
            target_name: Some("target-a".to_string()),
            seq: 1,
            payload: Some(UndoCapturePayload { patches: Vec::new(), revisions: HashMap::new() }),
        };
        let mut next_id = 0;
        let mut active_id = None;
        let mut last_seq = 0;
        assert_eq!(
            accept_captured_undo(emission, &returned, &mut next_id, &mut active_id, &mut last_seq),
            None,
            "a save that finishes after a cluster round-trip must not resurrect Undo"
        );
        assert_eq!(active_id, None);
    }

    #[test]
    fn older_undo_completion_preserves_newer_undo_snapshot() {
        use bulk_tools::UndoCapturePayload;
        let gen = CatalogGeneration {
            source_revision: 1,
            catalog_revision: 1,
            target_name: Some("target-a".to_string()),
            cluster: XtreamCluster::Live,
            cluster_visit: 0,
        };
        let patch = |id: &str| ItemPatchDto {
            input: Some("src".to_string()),
            kind: shared::model::OverrideItemKind::Live,
            id: id.to_string(),
            patch: Default::default(),
            hint: None,
        };
        let mut next_id = 0;
        let mut active_id = None;
        let mut last_seq = 0;
        let snap1 = accept_captured_undo(
            BulkUndoEmission {
                generation: gen.clone(),
                scope: OverrideScopeDto::Input,
                target_name: None,
                seq: 1,
                payload: Some(UndoCapturePayload { patches: vec![patch("1")], revisions: HashMap::new() }),
            },
            &gen,
            &mut next_id,
            &mut active_id,
            &mut last_seq,
        )
        .unwrap()
        .unwrap();
        let snap2 = accept_captured_undo(
            BulkUndoEmission {
                generation: gen.clone(),
                scope: OverrideScopeDto::Input,
                target_name: None,
                seq: 2,
                payload: Some(UndoCapturePayload { patches: vec![patch("2")], revisions: HashMap::new() }),
            },
            &gen,
            &mut next_id,
            &mut active_id,
            &mut last_seq,
        )
        .unwrap()
        .unwrap();

        assert_eq!(active_id, Some(snap2.id));
        assert_eq!(finish_undo_snapshot(snap1, Vec::new(), &gen, &gen, &mut active_id), None);
        assert_eq!(active_id, Some(snap2.id));
        assert_eq!(finish_undo_snapshot(snap2, Vec::new(), &gen, &gen, &mut active_id), Some(None));
        assert_eq!(active_id, None);
    }

    #[test]
    fn clearing_selection_resets_shift_anchor_and_numbering_uses_unfiltered_catalog() {
        let mut selected = HashSet::from([1u32, 2u32]);
        let mut anchor = Some(1u32);
        clear_selection_state(&mut selected, &mut anchor);
        assert!(selected.is_empty());
        assert_eq!(anchor, None);

        let a1 = Rc::new(UiPlaylistItem {
            virtual_id: 1,
            provider_id: std::sync::Arc::from("a1"),
            name: std::sync::Arc::from("Alpha"),
            title: std::sync::Arc::from("Alpha"),
            group: std::sync::Arc::from("News"),
            xtream_cluster: XtreamCluster::Live,
            item_type: shared::model::PlaylistItemType::Live,
            explorer_meta: Some(shared::model::UiItemExplorerMeta { chno: Some(1), ..Default::default() }),
            ..Default::default()
        });
        let a2 = Rc::new(UiPlaylistItem {
            virtual_id: 2,
            provider_id: std::sync::Arc::from("a2"),
            name: std::sync::Arc::from("Beta"),
            title: std::sync::Arc::from("Beta"),
            group: std::sync::Arc::from("News"),
            xtream_cluster: XtreamCluster::Live,
            item_type: shared::model::PlaylistItemType::Live,
            explorer_meta: Some(shared::model::UiItemExplorerMeta { chno: Some(10), ..Default::default() }),
            ..Default::default()
        });
        let unfiltered = vec![a1.clone(), a2];
        assert_eq!(group_vids(&unfiltered, "News"), vec![1, 2]);
        let used = bulk_tools::used_numbers(&unfiltered, &HashSet::from([1]));
        let plan = shared::model::plan_channel_numbers(10, 1, 1, &used, true).expect("plan");
        assert_eq!(plan, vec![11], "numbering collision check must skip channel 10 from unfiltered catalog");
    }

    #[test]
    fn toggling_off_the_last_item_clears_the_shift_anchor() {
        let mut selected = HashSet::new();
        let mut anchor = None;
        toggle_select_state(&mut selected, &mut anchor, 10, &[10]);
        assert_eq!(selected, HashSet::from([10]));
        assert_eq!(anchor, Some(10));
        toggle_select_state(&mut selected, &mut anchor, 10, &[10]);
        assert!(selected.is_empty());
        assert_eq!(anchor, None);
    }

    #[test]
    fn toggling_off_one_of_many_items_moves_the_anchor_to_a_selected_row() {
        let mut selected = HashSet::from([10, 20]);
        let mut anchor = Some(20);
        toggle_select_state(&mut selected, &mut anchor, 20, &[10, 20]);
        assert_eq!(selected, HashSet::from([10]));
        assert_eq!(anchor, Some(10), "the removed row must not stay the shift anchor");
    }

    #[test]
    fn toggling_off_the_anchor_picks_the_nearest_remaining_row_in_view() {
        let mut selected = HashSet::from([10, 20, 30, 99]);
        let mut anchor = Some(20);
        toggle_select_state(&mut selected, &mut anchor, 20, &[10, 20, 30]);
        assert_eq!(selected, HashSet::from([10, 30, 99]));
        assert_eq!(anchor, Some(10), "the nearest remaining visible row takes over deterministically");
    }

    #[test]
    fn repairing_an_anchor_outside_the_view_moves_it_to_a_visible_selected_row() {
        let mut selected = HashSet::from([10, 20, 99]);
        let mut anchor = Some(99);
        toggle_select_state(&mut selected, &mut anchor, 20, &[10, 20, 30]);
        assert_eq!(selected, HashSet::from([10, 99]));
        assert_eq!(anchor, Some(10), "an anchor outside the visible order must not survive repair");
    }

    #[test]
    fn deselecting_the_anchor_page_moves_it_to_a_remaining_selected_row() {
        let mut selected = HashSet::from([10, 20, 30]);
        let mut anchor = Some(20);
        select_page_state(&mut selected, &mut anchor, &[20, 30], false, &[10, 20, 30]);
        assert_eq!(selected, HashSet::from([10]));
        assert_eq!(anchor, Some(10), "the deselected anchor must not survive the page deselection");

        select_page_state(&mut selected, &mut anchor, &[10], false, &[10, 20, 30]);
        assert!(selected.is_empty());
        assert_eq!(anchor, None);
    }

    #[test]
    fn selecting_a_page_without_an_anchor_anchors_at_the_first_page_row() {
        let mut selected = HashSet::new();
        let mut anchor = None;
        select_page_state(&mut selected, &mut anchor, &[10, 20], true, &[10, 20]);
        assert_eq!(selected, HashSet::from([10, 20]));
        assert_eq!(anchor, Some(10), "select page must leave a shift anchor inside the selection");

        select_page_state(&mut selected, &mut anchor, &[30], true, &[10, 20, 30]);
        assert_eq!(anchor, Some(10), "a valid anchor survives later page selections");
    }

    #[test]
    fn select_group_uses_filtered_items_only() {
        let item = |vid: u32| {
            Rc::new(UiPlaylistItem {
                virtual_id: vid,
                name: std::sync::Arc::from(format!("Item{vid}")),
                group: std::sync::Arc::from("News"),
                ..Default::default()
            })
        };
        let filtered = vec![item(1)];
        assert_eq!(group_vids(&filtered, "News"), vec![1], "a filtered-out group row stays unselected");
    }

    #[test]
    fn source_catalog_items_flatten_every_cluster() {
        let item = |vid: u32| {
            Rc::new(UiPlaylistItem {
                virtual_id: vid,
                name: std::sync::Arc::from(format!("Item{vid}")),
                ..Default::default()
            })
        };
        let group = |vid: u32| UiPlaylistGroup {
            id: vid,
            title: std::sync::Arc::from("G"),
            channels: vec![item(vid)],
            xtream_cluster: XtreamCluster::Live,
        };
        let source = UiPlaylistCategories {
            live: Some(vec![Rc::new(group(1))]),
            vod: Some(vec![Rc::new(group(2))]),
            series: None,
        };
        let items = source_catalog_items(&source);
        assert_eq!(items.iter().map(|item| item.virtual_id).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn undo_rows_publish_while_the_source_still_matches() {
        assert!(undo_rows_still_current(true), "committed rows reconcile on a source match alone");
        assert!(!undo_rows_still_current(false), "a source switch supersedes the rows");
    }

    #[test]
    fn older_save_sequence_does_not_replace_the_newer_undo_snapshot() {
        use bulk_tools::UndoCapturePayload;
        let gen = CatalogGeneration {
            source_revision: 1,
            catalog_revision: 1,
            target_name: Some("target-a".to_string()),
            cluster: XtreamCluster::Live,
            cluster_visit: 0,
        };
        let emission = |seq: u64, id: &str| BulkUndoEmission {
            generation: gen.clone(),
            scope: OverrideScopeDto::Input,
            target_name: None,
            seq,
            payload: Some(UndoCapturePayload {
                patches: vec![ItemPatchDto {
                    input: Some("src".to_string()),
                    kind: shared::model::OverrideItemKind::Live,
                    id: id.to_string(),
                    patch: Default::default(),
                    hint: None,
                }],
                revisions: HashMap::new(),
            }),
        };
        let mut next_id = 0;
        let mut active_id = None;
        let mut last_seq = 0;
        let newer = accept_captured_undo(emission(2, "newer"), &gen, &mut next_id, &mut active_id, &mut last_seq)
            .expect("newer save accepted")
            .expect("payload snapshot");
        assert_eq!(active_id, Some(newer.id));
        assert_eq!(
            accept_captured_undo(emission(1, "older"), &gen, &mut next_id, &mut active_id, &mut last_seq),
            None,
            "an older-started save finishing last must not replace the newer snapshot"
        );
        assert_eq!(active_id, Some(newer.id), "the newer snapshot stays active");
        assert_eq!(last_seq, 2);
    }

    #[test]
    fn reopened_panel_save_sequences_stay_ahead_of_the_watermark() {
        use bulk_tools::UndoCapturePayload;
        use std::cell::RefCell;
        let gen = CatalogGeneration {
            source_revision: 1,
            catalog_revision: 1,
            target_name: Some("target-a".to_string()),
            cluster: XtreamCluster::Live,
            cluster_visit: 0,
        };
        let emission = |seq: u64, id: &str| BulkUndoEmission {
            generation: gen.clone(),
            scope: OverrideScopeDto::Input,
            target_name: None,
            seq,
            payload: Some(UndoCapturePayload {
                patches: vec![ItemPatchDto {
                    input: Some("src".to_string()),
                    kind: shared::model::OverrideItemKind::Live,
                    id: id.to_string(),
                    patch: Default::default(),
                    hint: None,
                }],
                revisions: HashMap::new(),
            }),
        };
        // One Explorer-owned cell survives the panel close and reopen.
        let cell = Rc::new(RefCell::new(0u64));
        let mut next_id = 0;
        let mut active_id = None;
        let mut last_seq = 0;

        let first_seq = allocate_undo_save_seq(&cell);
        let first =
            accept_captured_undo(emission(first_seq, "first"), &gen, &mut next_id, &mut active_id, &mut last_seq)
                .expect("first panel session accepted")
                .expect("payload snapshot");

        let reopened_seq = allocate_undo_save_seq(&cell);
        assert!(reopened_seq > first_seq, "reopening must not restart the numbering at {reopened_seq}");
        let reopened =
            accept_captured_undo(emission(reopened_seq, "reopened"), &gen, &mut next_id, &mut active_id, &mut last_seq)
                .expect("reopened panel save accepted")
                .expect("payload snapshot");
        assert_eq!(active_id, Some(reopened.id));
        assert_ne!(first.id, reopened.id);

        // A stale completion from the closed panel keeps its older sequence and is rejected.
        assert_eq!(
            accept_captured_undo(emission(first_seq, "stale"), &gen, &mut next_id, &mut active_id, &mut last_seq),
            None,
            "a completion from the closed panel must not replace the newer snapshot"
        );
        assert_eq!(active_id, Some(reopened.id));
        assert_eq!(last_seq, reopened_seq);
    }
}
