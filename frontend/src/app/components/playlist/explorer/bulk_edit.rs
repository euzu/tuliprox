use crate::{
    app::components::{
        custom_dialog::CustomDialog,
        input::Input,
        playlist::explorer::{
            bulk_tools::{
                capture_undo_state, input_identity_classes, override_file_dto_error, patch_items_with_provenance,
                resolve_save_revision, resolved_parent_input, translate_bulk_error, undo_after_save, BulkTools,
                BulkUndoEmission, CachedOverrideEntries, UndoCapturePayload,
            },
            channel_choice::ChannelChoice,
            edit_panel::explorer_rating_source,
            epg_picker::EpgPicker,
            identity::{item_override_id, BulkSavedRows, CatalogGeneration, GroupOrderUpdate, Id},
            image_preview::ImagePreview,
            sidebar::{
                handle_group_order_save_result, placement_group_order, target_group_cluster, GroupOrderSaveOutcome,
            },
            sort::ExplorerSort,
        },
        DropDownOption, DropDownSelection, FieldLabel, IconButton, Select, TextButton,
    },
    hooks::{use_service_context, Services},
    i18n::use_translation,
};
use shared::{
    model::{
        FieldError, ImdbRatingSource, ItemOverridePatch, ItemPatchDto, OverrideFieldOp, OverrideItemKind,
        OverrideProvenanceDto, OverrideSaveRequest, OverrideScopeDto, Permission, TargetGroupOrderSaveRequest,
        UiPlaylistItem,
    },
    utils::parse_localized_float,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    rc::Rc,
};
use yew::{create_portal, platform::spawn_local, prelude::*};

fn portal_to_body(content: Html) -> Html {
    if let Some(body) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.body()) {
        create_portal(content, body.into())
    } else {
        content
    }
}

pub const BULK_UNIQUE_FIELDS: &[&str] = &["chno", "name", "title", "tmdb"];

pub fn is_bulk_field_allowed(field: &str, kind: OverrideItemKind) -> bool {
    if BULK_UNIQUE_FIELDS.contains(&field) {
        return false;
    }
    match kind {
        OverrideItemKind::Live => matches!(
            field,
            "group" | "logo" | "logo_small" | "epg_channel_id" | "parent_code" | "audio_track" | "time_shift" | "rec"
        ),
        OverrideItemKind::Vod | OverrideItemKind::Series => {
            matches!(field, "group" | "logo" | "genre" | "rating" | "plot" | "cast" | "director" | "release_date")
        }
    }
}

pub fn group_patches_by_parent_input(
    items: &[Rc<UiPlaylistItem>],
    patch: &ItemOverridePatch,
    classes: &HashMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<ItemPatchDto>> {
    // Patches keep the runtime input name on the row, but parent
    // and alias rows save to one file: group by the resolved
    // parent so one request carries both names' patches.
    let mut map: BTreeMap<String, Vec<ItemPatchDto>> = BTreeMap::new();
    for item in items {
        let input_name = item.input_name.to_string();
        let dto = ItemPatchDto {
            input: Some(input_name.clone()),
            kind: OverrideItemKind::from(item.item_type),
            id: item_override_id(item).to_string(),
            patch: patch.clone(),
            hint: Some(format!("{} / {}", item.group, item.title)),
        };
        map.entry(resolved_parent_input(classes, &input_name)).or_default().push(dto);
    }
    map
}

pub fn prepare_bulk_input_save_requests(
    base_revisions: &HashMap<String, String>,
    items: &[Rc<UiPlaylistItem>],
    patch: &ItemOverridePatch,
    classes: &HashMap<String, Vec<String>>,
) -> Vec<OverrideSaveRequest> {
    let grouped = group_patches_by_parent_input(items, patch, classes);
    grouped
        .into_iter()
        .map(|(input_name, patches)| {
            let base_revision = base_revisions.get(&input_name).cloned().unwrap_or_default();
            OverrideSaveRequest {
                scope: OverrideScopeDto::Input,
                name: input_name,
                base_revision,
                patches,
                rewrite: None,
            }
        })
        .collect()
}

pub fn prepare_bulk_target_save_request(
    target_name: &str,
    base_revision: &str,
    items: &[Rc<UiPlaylistItem>],
    patch: &ItemOverridePatch,
) -> OverrideSaveRequest {
    let patches = items
        .iter()
        .map(|item| ItemPatchDto {
            input: Some(item.input_name.to_string()),
            kind: OverrideItemKind::from(item.item_type),
            id: item_override_id(item).to_string(),
            patch: patch.clone(),
            hint: Some(format!("{} / {}", item.group, item.title)),
        })
        .collect();

    OverrideSaveRequest {
        scope: OverrideScopeDto::Target,
        name: target_name.to_string(),
        base_revision: base_revision.to_string(),
        patches,
        rewrite: None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkInputStatus {
    Saved(String),
    Conflict(String),
    ValidationError(Vec<FieldError>),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkInputResult {
    pub input: String,
    pub count: usize,
    pub status: BulkInputStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BulkResultsSummary {
    pub results: Vec<BulkInputResult>,
}

impl BulkResultsSummary {
    pub fn is_all_success(&self) -> bool {
        !self.results.is_empty() && self.results.iter().all(|r| matches!(r.status, BulkInputStatus::Saved(_)))
    }

    pub fn successful_inputs(&self) -> Vec<String> {
        self.results
            .iter()
            .filter_map(|r| match &r.status {
                BulkInputStatus::Saved(_) => Some(r.input.clone()),
                _ => None,
            })
            .collect()
    }
}

pub fn summarize_bulk_results(results: Vec<BulkInputResult>) -> BulkResultsSummary { BulkResultsSummary { results } }

pub fn patch_playlist_item_bulk(
    item: &UiPlaylistItem,
    patch: &ItemOverridePatch,
    scope: OverrideScopeDto,
    provenance: Option<&OverrideProvenanceDto>,
    rating_source: ImdbRatingSource,
) -> UiPlaylistItem {
    crate::app::components::playlist::explorer::edit_panel::patch_playlist_item_from_patch(
        item,
        patch,
        scope,
        provenance,
        true,
        rating_source,
    )
}

/// Patches the saved items locally using file-derived provenance first and batched item queries
/// only for `Reset` fields that lack layer coverage.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn patch_saved_items<'a>(
    services: &Services,
    items: impl Iterator<Item = &'a Rc<UiPlaylistItem>>,
    patch: &ItemOverridePatch,
    scope: OverrideScopeDto,
    target_id: Option<u16>,
    target_name: Option<&str>,
    cached_entries: Option<&CachedOverrideEntries>,
    rating_source: ImdbRatingSource,
    classes: &HashMap<String, Vec<String>>,
) -> (Vec<UiPlaylistItem>, Option<String>) {
    let pairs: Vec<(&Rc<UiPlaylistItem>, &ItemOverridePatch)> = items.map(|item| (item, patch)).collect();
    patch_items_with_provenance(services, pairs, scope, target_id, target_name, cached_entries, rating_source, classes)
        .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BulkFieldAction {
    #[default]
    Unchanged,
    Set,
    Clear,
    Reset,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BulkFieldState {
    pub action: BulkFieldAction,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BulkFormData {
    pub group: BulkFieldState,
    pub logo: BulkFieldState,
    pub logo_small: BulkFieldState,
    pub epg_channel_id: BulkFieldState,
    pub genre: BulkFieldState,
    pub rating: BulkFieldState,
    pub plot: BulkFieldState,
    pub cast: BulkFieldState,
    pub director: BulkFieldState,
    pub release_date: BulkFieldState,
}

impl BulkFormData {
    pub fn build_patch(&self, kind: OverrideItemKind) -> ItemOverridePatch {
        let mut patch = ItemOverridePatch::default();

        macro_rules! apply_string_field {
            ($field:ident) => {
                match self.$field.action {
                    BulkFieldAction::Unchanged => {}
                    BulkFieldAction::Reset => patch.$field = Some(OverrideFieldOp::Reset),
                    BulkFieldAction::Clear => patch.$field = Some(OverrideFieldOp::Clear),
                    BulkFieldAction::Set => {
                        let trimmed = self.$field.value.trim();
                        patch.$field = Some(OverrideFieldOp::Set(trimmed.to_string()));
                    }
                }
            };
        }

        if is_bulk_field_allowed("group", kind) {
            match self.group.action {
                BulkFieldAction::Unchanged | BulkFieldAction::Clear => {}
                BulkFieldAction::Reset => patch.group = Some(OverrideFieldOp::Reset),
                BulkFieldAction::Set => {
                    let trimmed = self.group.value.trim();
                    if !trimmed.is_empty() {
                        patch.group = Some(OverrideFieldOp::Set(trimmed.to_string()));
                    }
                }
            }
        }

        if is_bulk_field_allowed("logo", kind) {
            apply_string_field!(logo);
        }

        if kind == OverrideItemKind::Live {
            if is_bulk_field_allowed("logo_small", kind) {
                apply_string_field!(logo_small);
            }
            if is_bulk_field_allowed("epg_channel_id", kind) {
                apply_string_field!(epg_channel_id);
            }
        } else {
            if is_bulk_field_allowed("genre", kind) {
                apply_string_field!(genre);
            }
            if is_bulk_field_allowed("plot", kind) {
                apply_string_field!(plot);
            }
            if is_bulk_field_allowed("cast", kind) {
                apply_string_field!(cast);
            }
            if is_bulk_field_allowed("director", kind) {
                apply_string_field!(director);
            }
            if is_bulk_field_allowed("release_date", kind) {
                apply_string_field!(release_date);
            }
            if is_bulk_field_allowed("rating", kind) {
                match self.rating.action {
                    BulkFieldAction::Unchanged => {}
                    BulkFieldAction::Reset => patch.rating = Some(OverrideFieldOp::Reset),
                    BulkFieldAction::Clear => patch.rating = Some(OverrideFieldOp::Clear),
                    BulkFieldAction::Set => {
                        if let Some(rating) = parse_localized_float(self.rating.value.trim()) {
                            patch.rating = Some(OverrideFieldOp::Set(rating));
                        }
                    }
                }
            }
        }

        patch
    }

    pub fn has_changes(&self) -> bool {
        self.group.action != BulkFieldAction::Unchanged
            || self.logo.action != BulkFieldAction::Unchanged
            || self.logo_small.action != BulkFieldAction::Unchanged
            || self.epg_channel_id.action != BulkFieldAction::Unchanged
            || self.genre.action != BulkFieldAction::Unchanged
            || self.rating.action != BulkFieldAction::Unchanged
            || self.plot.action != BulkFieldAction::Unchanged
            || self.cast.action != BulkFieldAction::Unchanged
            || self.director.action != BulkFieldAction::Unchanged
            || self.release_date.action != BulkFieldAction::Unchanged
    }
}

/// Returns `true` when bulk-edit navigation and scope controls are interactive (not saving).
#[must_use]
pub const fn is_bulk_panel_interactive(is_saving: bool) -> bool { !is_saving }

/// Returns `true` when an async bulk-edit operation still belongs to the mounted component
/// and active source/target/cluster generation.
#[must_use]
pub fn is_bulk_request_active(
    mounted: bool,
    expected_generation: &CatalogGeneration,
    current_generation: &CatalogGeneration,
) -> bool {
    mounted && expected_generation.matches_source(current_generation)
}

/// What a confirmed bulk save does after an `await`.
///
/// The user confirmed the save, so every remaining override and group-order request runs even when
/// the panel went stale: the commits reflect what the user asked for. Only the UI reconciliation
/// (item patches, the results dialog, and the placement report) needs the panel's source generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkSaveProgress {
    /// The panel still matches its source generation.
    Current,
    /// The panel went stale: keep persisting, but stop updating the UI.
    StalePersist,
}

impl BulkSaveProgress {
    #[must_use]
    pub const fn after_await(is_active: bool) -> Self {
        if is_active {
            Self::Current
        } else {
            Self::StalePersist
        }
    }

    /// Returns `true` when item patches, the results dialog, and the placement report apply.
    #[must_use]
    pub const fn reconciles_ui(self) -> bool { matches!(self, Self::Current) }
}

/// What a target-scope bulk save does after its single override request settled.
///
/// The new-group placement stores `source.yml` for the user, so it follows the committed overrides
/// and not the panel generation: a stale panel only suppresses the item patches and the placement
/// report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetBulkSavePlan {
    /// Re-patch the edited items from the committed overrides and emit them to the panel.
    pub patch_items: bool,
    /// Store the new group of a target-scope edit directly after its anchor group.
    pub place_group: bool,
}

#[must_use]
pub const fn plan_target_bulk_save(save_succeeded: bool, progress: BulkSaveProgress) -> TargetBulkSavePlan {
    TargetBulkSavePlan { patch_items: save_succeeded && progress.reconciles_ui(), place_group: save_succeeded }
}

/// Group placement after the item overrides of a bulk edit were committed.
///
/// The committed overrides stay `Saved`; a failed placement is tracked here so the results dialog
/// can retry only the group-order save with the latest stored order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BulkPlacementState {
    #[default]
    Idle,
    Failed {
        new_group: String,
        anchor_group: String,
        error: String,
    },
    Retrying {
        new_group: String,
        anchor_group: String,
    },
}

impl BulkPlacementState {
    #[must_use]
    pub fn failed(new_group: String, anchor_group: String, error: String) -> Self {
        Self::Failed { new_group, anchor_group, error }
    }

    /// Message of a failed placement; `None` while idle, retrying, or after a successful retry.
    #[must_use]
    pub fn failure(&self) -> Option<&str> {
        match self {
            Self::Failed { error, .. } => Some(error),
            Self::Idle | Self::Retrying { .. } => None,
        }
    }

    /// The `(new_group, anchor_group)` pair to retry; only a failed placement offers one, so a
    /// running retry cannot start a second time.
    #[must_use]
    pub fn retry_target(&self) -> Option<(&str, &str)> {
        match self {
            Self::Failed { new_group, anchor_group, .. } => Some((new_group, anchor_group)),
            Self::Idle | Self::Retrying { .. } => None,
        }
    }

    /// Marks the placement as retrying, keeping the new group and its anchor.
    #[must_use]
    pub fn retrying(&self) -> Self {
        match self.retry_target() {
            Some((new_group, anchor_group)) => {
                Self::Retrying { new_group: new_group.to_string(), anchor_group: anchor_group.to_string() }
            }
            None => self.clone(),
        }
    }
}

/// Returns the placement failure carried by a group-order save outcome, or `None` when the
/// placement was saved or the panel went stale.
#[must_use]
pub fn placement_failure(outcome: &GroupOrderSaveOutcome) -> Option<String> {
    match outcome {
        GroupOrderSaveOutcome::Saved { .. } | GroupOrderSaveOutcome::Stale => None,
        GroupOrderSaveOutcome::ConflictReloaded { error, .. } => Some(error.clone()),
        GroupOrderSaveOutcome::Failed(msg) => Some(msg.clone()),
    }
}

/// Builds the order for a placement retry: the latest stored order merged with the current group
/// titles, with the new group inserted after its anchor.
#[must_use]
pub fn placement_retry_order(
    stored: &[String],
    current: &[String],
    new_group: &str,
    anchor_group: &str,
) -> Vec<String> {
    placement_group_order(stored, current, new_group, anchor_group)
}

/// Returns `(new_group, anchor_group)` when a target-scope bulk edit sets `group` to a name that
/// does not exist in `existing_groups` yet and a real sidebar group is selected.
#[must_use]
pub fn pending_new_group_order_insertion(
    scope: OverrideScopeDto,
    can_write_sources: bool,
    target_name: &str,
    patch: &ItemOverridePatch,
    existing_groups: &[String],
    selected_real_group: Option<&str>,
) -> Option<(String, String)> {
    if scope != OverrideScopeDto::Target || !can_write_sources || target_name.trim().is_empty() {
        return None;
    }
    let anchor = selected_real_group.map(str::trim).filter(|g| !g.is_empty())?;
    let Some(OverrideFieldOp::Set(ref new_group)) = patch.group else {
        return None;
    };
    let trimmed = new_group.trim();
    if trimmed.is_empty() || existing_groups.iter().any(|group| group == trimmed) {
        return None;
    }
    Some((trimmed.to_string(), anchor.to_string()))
}

#[derive(Properties, PartialEq, Clone)]
pub struct BulkEditPanelProps {
    /// `Id` keeps the prop comparison at a pointer check.
    pub items: Id<Vec<Rc<UiPlaylistItem>>>,
    pub active_scope: UseStateHandle<OverrideScopeDto>,
    #[prop_or_default]
    pub target_id: Option<u16>,
    #[prop_or_default]
    pub target_name: Option<String>,
    #[prop_or_default]
    pub generation: CatalogGeneration,
    #[prop_or_default]
    pub selected_real_group: Option<String>,
    #[prop_or_default]
    pub cluster_groups: Rc<Vec<String>>,
    #[prop_or_default]
    pub on_group_order_saved: Option<Callback<GroupOrderUpdate>>,
    #[prop_or_default]
    pub explorer_sort: Option<ExplorerSort>,
    #[prop_or_default]
    pub explorer_sort_desc: bool,
    #[prop_or_default]
    pub all_items: Option<Id<Vec<Rc<UiPlaylistItem>>>>,
    #[prop_or_default]
    pub on_capture_undo: Option<Callback<BulkUndoEmission>>,
    /// Undo save sequence cell owned by the Explorer, shared with
    /// the bulk tools; a panel-local cell when unset.
    #[prop_or_default]
    pub save_seq: Option<Rc<std::cell::RefCell<u64>>>,
    pub on_close: Callback<()>,
    pub on_saved: Callback<BulkSavedRows>,
}

#[component]
pub fn BulkEditPanel(props: &BulkEditPanelProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let config_ctx = use_context::<crate::app::context::ConfigContext>();
    let rating_source = explorer_rating_source(config_ctx.as_ref());
    let identity_classes =
        input_identity_classes(config_ctx.as_ref().and_then(|ctx| ctx.config.as_ref()).map(|cfg| &cfg.sources));

    let form_data = use_state(BulkFormData::default);
    let is_saving = use_state(|| false);
    // Save-start sequence shared with the bulk tools below: an
    // older save finishing last must not replace the newer
    // save's undo snapshot. The Explorer owns the cell when it
    // passes one, so reopening this panel keeps numbering ahead
    // of the sequences the Explorer already accepted.
    let local_save_seq = use_mut_ref(|| 0u64);
    let undo_save_seq = props.save_seq.clone().unwrap_or_else(|| local_save_seq.clone());
    let confirm_open = use_state(|| false);
    let results_summary = use_state(|| None::<BulkResultsSummary>);
    let placement_state = use_state(BulkPlacementState::default);
    let is_mounted = use_mut_ref(|| true);
    let latest_generation = use_mut_ref(|| props.generation.clone());
    *latest_generation.borrow_mut() = props.generation.clone();

    {
        let is_mounted = is_mounted.clone();
        use_effect_with((), move |()| {
            move || {
                *is_mounted.borrow_mut() = false;
            }
        });
    }

    let items = props.items.clone();
    let count = items.len();

    // Grouping summary for the confirmation dialog, built once per selection.
    let input_counts: Rc<BTreeMap<String, usize>> = use_memo(items.clone(), |items| {
        let mut map = BTreeMap::new();
        for it in items.iter() {
            *map.entry(it.input_name.to_string()).or_insert(0) += 1;
        }
        map
    });

    // Every hook has to run before this return: the selection is empty for a moment when the source changes.
    let Some(first_item) = items.first() else {
        return html! {};
    };

    let kind = OverrideItemKind::from(first_item.item_type);
    let item_cluster = first_item.xtream_cluster;
    let is_target_view = props.target_id.is_some();
    let can_write_sources = services.auth.has_permission(Permission::SourceWrite);

    let on_save_click = {
        let confirm_open = confirm_open.clone();
        let form_data = form_data.clone();
        let is_saving = is_saving.clone();
        let scope = *props.active_scope;

        Callback::from(move |_: String| {
            if *is_saving || !form_data.has_changes() {
                return;
            }
            if scope == OverrideScopeDto::Input {
                confirm_open.set(true);
            } else {
                // In target scope, directly proceed to save
                confirm_open.set(true);
            }
        })
    };

    let execute_save = {
        let services = services.clone();
        let items = items.clone();
        let form_data = form_data.clone();
        let is_saving = is_saving.clone();
        let confirm_open = confirm_open.clone();
        let results_summary = results_summary.clone();
        let placement_state = placement_state.clone();
        let scope = *props.active_scope;
        let on_saved = props.on_saved.clone();
        let target_name = props.target_name.clone().unwrap_or_default();
        let target_id = props.target_id;
        let selected_real_group = props.selected_real_group.clone();
        let existing_groups = (*props.cluster_groups).clone();
        let on_group_order_saved = props.on_group_order_saved.clone();
        let on_capture_undo = props.on_capture_undo.clone();
        let translate = translate.clone();
        let expected_gen = props.generation.clone();
        let is_mounted = is_mounted.clone();
        let latest_generation = latest_generation.clone();
        let identity_classes = identity_classes.clone();
        let undo_save_seq = undo_save_seq.clone();

        Callback::from(move |_: String| {
            if *is_saving {
                return;
            }
            let emission_seq = crate::app::components::playlist::explorer::allocate_undo_save_seq(&undo_save_seq);
            confirm_open.set(false);
            is_saving.set(true);
            placement_state.set(BulkPlacementState::Idle);

            let services = services.clone();
            let items = items.clone();
            let patch = form_data.build_patch(kind);
            let results_summary = results_summary.clone();
            let placement_state = placement_state.clone();
            let is_saving = is_saving.clone();
            let on_saved = on_saved.clone();
            let target_name = target_name.clone();
            let selected_real_group = selected_real_group.clone();
            let existing_groups = existing_groups.clone();
            let on_group_order_saved = on_group_order_saved.clone();
            let on_capture_undo = on_capture_undo.clone();
            let translate = translate.clone();
            let expected_gen = expected_gen.clone();
            let is_mounted = is_mounted.clone();
            let latest_generation = latest_generation.clone();
            let identity_classes = identity_classes.clone();

            spawn_local(async move {
                // The snapshot reads pre-save state now but is
                // emitted only after a successful save while this
                // request generation is still active; a failed
                // capture clears the previous snapshot instead of
                // guessing.
                let captured_state = match &on_capture_undo {
                    Some(_) => {
                        let capture_patches: Vec<ItemPatchDto> = if scope == OverrideScopeDto::Input {
                            group_patches_by_parent_input(&items[..], &patch, &identity_classes)
                                .into_values()
                                .flatten()
                                .collect()
                        } else {
                            prepare_bulk_target_save_request(&target_name, "", &items[..], &patch).patches
                        };
                        capture_undo_state(&services, scope, Some(&target_name), &capture_patches, &identity_classes)
                            .await
                            .ok()
                    }
                    None => None,
                };
                let known_revisions = captured_state.as_ref().map(|c| c.revisions.clone()).unwrap_or_default();
                let cached_entries = captured_state.as_ref().map(|c| c.entries_by_file.clone());
                let captured_undo = captured_state.map(|c| c.patches);
                let is_still_active =
                    || is_bulk_request_active(*is_mounted.borrow(), &expected_gen, &latest_generation.borrow());

                if scope == OverrideScopeDto::Input {
                    let grouped = group_patches_by_parent_input(&items[..], &patch, &identity_classes);
                    let mut base_revisions = HashMap::new();
                    let mut input_results = Vec::new();

                    // Every request finishes once the user confirmed the save; a stale panel only
                    // suppresses the UI reconciliation below.
                    for (input_name, patches) in &grouped {
                        if let Some(rev) = resolve_save_revision(&known_revisions, input_name) {
                            base_revisions.insert(input_name.clone(), rev.to_string());
                        } else {
                            match services.playlist.get_overrides(OverrideScopeDto::Input, input_name).await {
                                Ok(Some(f)) => {
                                    if let Some(err) = override_file_dto_error(&f) {
                                        input_results.push(BulkInputResult {
                                            input: input_name.clone(),
                                            count: patches.len(),
                                            status: BulkInputStatus::Error(err),
                                        });
                                    } else {
                                        base_revisions.insert(input_name.clone(), f.revision);
                                    }
                                }
                                Ok(None) => {
                                    base_revisions.insert(input_name.clone(), String::new());
                                }
                                Err(err) => {
                                    input_results.push(BulkInputResult {
                                        input: input_name.clone(),
                                        count: patches.len(),
                                        status: BulkInputStatus::Error(err.to_string()),
                                    });
                                }
                            }
                        }
                    }

                    let requests =
                        prepare_bulk_input_save_requests(&base_revisions, &items[..], &patch, &identity_classes);
                    for req in requests {
                        if !base_revisions.contains_key(&req.name) {
                            continue;
                        }
                        let count = req.patches.len();
                        let input_name = req.name.clone();
                        let save_res = services.playlist.save_overrides(&req).await;
                        let status = match save_res {
                            crate::services::OverrideSaveResult::Ok(rev) => BulkInputStatus::Saved(rev.revision),
                            crate::services::OverrideSaveResult::Conflict(c) => BulkInputStatus::Conflict(
                                c.error.unwrap_or_else(|| translate.t("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION")),
                            ),
                            crate::services::OverrideSaveResult::FieldErrors(errs) => {
                                BulkInputStatus::ValidationError(errs)
                            }
                            crate::services::OverrideSaveResult::Err(e) => BulkInputStatus::Error(e),
                        };

                        input_results.push(BulkInputResult { input: input_name, count, status });
                    }

                    let summary = summarize_bulk_results(input_results);
                    if BulkSaveProgress::after_await(is_still_active()).reconciles_ui() {
                        let successful_inputs: HashSet<String> = summary.successful_inputs().into_iter().collect();

                        if let Some(callback) = &on_capture_undo {
                            match undo_after_save(captured_undo.clone(), !successful_inputs.is_empty()) {
                                Some(Some(undo)) => {
                                    let saved_undo: Vec<ItemPatchDto> = undo
                                        .iter()
                                        .filter(|patch| {
                                            patch.input.as_ref().is_some_and(|input| {
                                                successful_inputs
                                                    .contains(&resolved_parent_input(&identity_classes, input))
                                            })
                                        })
                                        .cloned()
                                        .collect();
                                    if !saved_undo.is_empty() {
                                        let saved_revisions: HashMap<String, String> = summary
                                            .results
                                            .iter()
                                            .filter_map(|res| match &res.status {
                                                BulkInputStatus::Saved(rev) => Some((res.input.clone(), rev.clone())),
                                                _ => None,
                                            })
                                            .collect();
                                        callback.emit(BulkUndoEmission {
                                            generation: expected_gen.clone(),
                                            scope,
                                            target_name: (!target_name.is_empty()).then(|| target_name.clone()),
                                            seq: emission_seq,
                                            payload: Some(UndoCapturePayload {
                                                patches: saved_undo,
                                                revisions: saved_revisions,
                                            }),
                                        });
                                    }
                                }
                                Some(None) => callback.emit(BulkUndoEmission {
                                    generation: expected_gen.clone(),
                                    scope,
                                    target_name: (!target_name.is_empty()).then(|| target_name.clone()),
                                    seq: emission_seq,
                                    payload: None,
                                }),
                                None => {}
                            }
                        }

                        // Locally patch items from successful inputs
                        let (patched_items, prov_warning) = patch_saved_items(
                            &services,
                            items.iter().filter(|it| {
                                successful_inputs
                                    .contains(&resolved_parent_input(&identity_classes, it.input_name.as_ref()))
                            }),
                            &patch,
                            scope,
                            target_id,
                            (!target_name.is_empty()).then_some(target_name.as_str()),
                            cached_entries.as_ref(),
                            rating_source,
                            &identity_classes,
                        )
                        .await;
                        if let Some(warning) = prov_warning {
                            services.toastr.warning(translate_bulk_error(&translate, &warning));
                        }

                        if !patched_items.is_empty() {
                            // Pass the save-start rows so the completion
                            // merges onto the current catalog rows: a
                            // concurrent Group save edit to the same row
                            // survives instead of being replaced.
                            on_saved.emit((expected_gen.clone(), Some((*items).clone()), patched_items));
                        }

                        results_summary.set(Some(summary));
                    }
                } else {
                    // Target scope: one request
                    let current_rev = if let Some(rev) = resolve_save_revision(&known_revisions, &target_name) {
                        rev.to_string()
                    } else {
                        match services.playlist.get_overrides(OverrideScopeDto::Target, &target_name).await {
                            Ok(Some(f)) => {
                                if let Some(err) = override_file_dto_error(&f) {
                                    if BulkSaveProgress::after_await(is_still_active()).reconciles_ui() {
                                        results_summary.set(Some(summarize_bulk_results(vec![BulkInputResult {
                                            input: target_name.clone(),
                                            count: items.len(),
                                            status: BulkInputStatus::Error(err),
                                        }])));
                                    }
                                    is_saving.set(false);
                                    return;
                                }
                                f.revision
                            }
                            Ok(None) => String::new(),
                            Err(err) => {
                                if BulkSaveProgress::after_await(is_still_active()).reconciles_ui() {
                                    results_summary.set(Some(summarize_bulk_results(vec![BulkInputResult {
                                        input: target_name.clone(),
                                        count: items.len(),
                                        status: BulkInputStatus::Error(err.to_string()),
                                    }])));
                                }
                                is_saving.set(false);
                                return;
                            }
                        }
                    };

                    let req = prepare_bulk_target_save_request(&target_name, &current_rev, &items[..], &patch);
                    let save_res = services.playlist.save_overrides(&req).await;
                    let status = match save_res {
                        crate::services::OverrideSaveResult::Ok(rev) => BulkInputStatus::Saved(rev.revision),
                        crate::services::OverrideSaveResult::Conflict(c) => BulkInputStatus::Conflict(
                            c.error.unwrap_or_else(|| translate.t("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION")),
                        ),
                        crate::services::OverrideSaveResult::FieldErrors(errs) => {
                            BulkInputStatus::ValidationError(errs)
                        }
                        crate::services::OverrideSaveResult::Err(e) => BulkInputStatus::Error(e),
                    };

                    let summary = summarize_bulk_results(vec![BulkInputResult {
                        input: target_name.clone(),
                        count: items.len(),
                        status,
                    }]);
                    let is_success = summary.is_all_success();
                    let plan = plan_target_bulk_save(is_success, BulkSaveProgress::after_await(is_still_active()));

                    if plan.patch_items {
                        if let Some(callback) = &on_capture_undo {
                            if let Some(emission) = undo_after_save(captured_undo.clone(), true) {
                                let payload = emission.map(|patches| {
                                    let revisions = summary
                                        .results
                                        .iter()
                                        .filter_map(|res| match &res.status {
                                            BulkInputStatus::Saved(rev) => Some((res.input.clone(), rev.clone())),
                                            _ => None,
                                        })
                                        .collect();
                                    UndoCapturePayload { patches, revisions }
                                });
                                callback.emit(BulkUndoEmission {
                                    generation: expected_gen.clone(),
                                    scope,
                                    target_name: (!target_name.is_empty()).then(|| target_name.clone()),
                                    seq: emission_seq,
                                    payload,
                                });
                            }
                        }
                        let (patched_items, prov_warning) = patch_saved_items(
                            &services,
                            items.iter(),
                            &patch,
                            scope,
                            target_id,
                            (!target_name.is_empty()).then_some(target_name.as_str()),
                            cached_entries.as_ref(),
                            rating_source,
                            &identity_classes,
                        )
                        .await;
                        if let Some(warning) = prov_warning {
                            services.toastr.warning(translate_bulk_error(&translate, &warning));
                        }
                        // Same merge contract as the input branch above:
                        // save-start rows ride along so a concurrent
                        // Group save edit survives this completion.
                        on_saved.emit((expected_gen.clone(), Some((*items).clone()), patched_items));
                    }

                    if plan.place_group {
                        if let Some((new_group, anchor_group)) = pending_new_group_order_insertion(
                            scope,
                            can_write_sources,
                            &target_name,
                            &patch,
                            &existing_groups,
                            selected_real_group.as_deref(),
                        ) {
                            let cluster = target_group_cluster(item_cluster);
                            match services.playlist.get_group_order(&target_name, cluster).await {
                                Ok(dto_opt) => {
                                    let stored = dto_opt.map(|dto| dto.groups).unwrap_or_default();
                                    let next_order =
                                        placement_group_order(&stored, &existing_groups, &new_group, &anchor_group);
                                    let req = TargetGroupOrderSaveRequest {
                                        target: target_name.clone(),
                                        cluster,
                                        groups: next_order,
                                    };
                                    let save_order_res = services.playlist.save_group_order(&req).await;
                                    let outcome = handle_group_order_save_result(
                                        &services,
                                        &translate,
                                        &req,
                                        &existing_groups,
                                        save_order_res,
                                        false,
                                        is_still_active,
                                    )
                                    .await;
                                    // The order is stored either way; only the panel update and the
                                    // placement report need the current generation.
                                    if BulkSaveProgress::after_await(is_still_active()).reconciles_ui() {
                                        match &outcome {
                                            GroupOrderSaveOutcome::Stale => {}
                                            GroupOrderSaveOutcome::Saved { groups, pending } => {
                                                if let Some(ref cb) = on_group_order_saved {
                                                    cb.emit(GroupOrderUpdate {
                                                        generation: expected_gen.clone(),
                                                        groups: groups.clone(),
                                                        pending: Some(*pending),
                                                    });
                                                }
                                            }
                                            GroupOrderSaveOutcome::ConflictReloaded { merged_groups, .. } => {
                                                if let Some(ref cb) = on_group_order_saved {
                                                    cb.emit(GroupOrderUpdate {
                                                        generation: expected_gen.clone(),
                                                        groups: merged_groups.clone(),
                                                        pending: None,
                                                    });
                                                }
                                            }
                                            GroupOrderSaveOutcome::Failed(_) => {}
                                        }
                                        placement_state.set(placement_failure(&outcome).map_or(
                                            BulkPlacementState::Idle,
                                            |error| {
                                                BulkPlacementState::failed(
                                                    new_group.clone(),
                                                    anchor_group.clone(),
                                                    error,
                                                )
                                            },
                                        ));
                                    }
                                }
                                Err(err) => {
                                    if BulkSaveProgress::after_await(is_still_active()).reconciles_ui() {
                                        let msg = translate
                                            .t("MESSAGES.PLAYLIST_EXPLORER.GROUP_ORDER_LOAD_FAILED")
                                            .replace("{error}", &err.to_string());
                                        services.toastr.error(msg.clone());
                                        placement_state.set(BulkPlacementState::failed(new_group, anchor_group, msg));
                                    }
                                }
                            }
                        }
                    }

                    if BulkSaveProgress::after_await(is_still_active()).reconciles_ui() {
                        results_summary.set(Some(summary));
                    }
                }

                is_saving.set(false);
            });
        })
    };

    let on_retry_placement = {
        let services = services.clone();
        let translate = translate.clone();
        let target_name = props.target_name.clone().unwrap_or_default();
        let cluster = target_group_cluster(item_cluster);
        let cluster_groups = (*props.cluster_groups).clone();
        let placement_state = placement_state.clone();
        let on_group_order_saved = props.on_group_order_saved.clone();
        let is_saving = is_saving.clone();
        let expected_gen = props.generation.clone();
        let is_mounted = is_mounted.clone();
        let latest_generation = latest_generation.clone();

        Callback::from(move |_: String| {
            let Some((new_group, anchor_group)) =
                placement_state.retry_target().map(|(new_group, anchor)| (new_group.to_string(), anchor.to_string()))
            else {
                return;
            };
            if *is_saving || target_name.trim().is_empty() {
                return;
            }
            placement_state.set(placement_state.retrying());
            is_saving.set(true);

            let services = services.clone();
            let translate = translate.clone();
            let target_name = target_name.clone();
            let cluster_groups = cluster_groups.clone();
            let placement_state = placement_state.clone();
            let on_group_order_saved = on_group_order_saved.clone();
            let is_saving = is_saving.clone();
            let expected_gen = expected_gen.clone();
            let is_mounted = is_mounted.clone();
            let latest_generation = latest_generation.clone();

            spawn_local(async move {
                let is_still_active =
                    || is_bulk_request_active(*is_mounted.borrow(), &expected_gen, &latest_generation.borrow());

                // Retry only the placement: the item overrides already committed, so the order is
                // rebuilt from the latest stored order and the current group titles.
                let (next_state, update) = match services.playlist.get_group_order(&target_name, cluster).await {
                    Ok(dto_opt) => {
                        let stored = dto_opt.map(|dto| dto.groups).unwrap_or_default();
                        let groups = placement_retry_order(&stored, &cluster_groups, &new_group, &anchor_group);
                        let req = TargetGroupOrderSaveRequest { target: target_name.clone(), cluster, groups };
                        let save_res = services.playlist.save_group_order(&req).await;
                        let outcome = handle_group_order_save_result(
                            &services,
                            &translate,
                            &req,
                            &cluster_groups,
                            save_res,
                            true,
                            is_still_active,
                        )
                        .await;
                        let update = match &outcome {
                            GroupOrderSaveOutcome::Saved { groups, pending } => Some(GroupOrderUpdate {
                                generation: expected_gen.clone(),
                                groups: groups.clone(),
                                pending: Some(*pending),
                            }),
                            GroupOrderSaveOutcome::ConflictReloaded { merged_groups, .. } => Some(GroupOrderUpdate {
                                generation: expected_gen.clone(),
                                groups: merged_groups.clone(),
                                pending: None,
                            }),
                            GroupOrderSaveOutcome::Stale | GroupOrderSaveOutcome::Failed(_) => None,
                        };
                        let state = placement_failure(&outcome).map_or(BulkPlacementState::Idle, |error| {
                            BulkPlacementState::failed(new_group, anchor_group, error)
                        });
                        (state, update)
                    }
                    Err(err) => {
                        let msg = translate
                            .t("MESSAGES.PLAYLIST_EXPLORER.GROUP_ORDER_LOAD_FAILED")
                            .replace("{error}", &err.to_string());
                        (BulkPlacementState::failed(new_group, anchor_group, msg), None)
                    }
                };

                if !BulkSaveProgress::after_await(is_still_active()).reconciles_ui() {
                    is_saving.set(false);
                    return;
                }
                if let (Some(update), Some(cb)) = (update, on_group_order_saved) {
                    cb.emit(update);
                }
                placement_state.set(next_state);
                is_saving.set(false);
            });
        })
    };

    let on_close_results = {
        let results_summary = results_summary.clone();
        let placement_state = placement_state.clone();
        let on_close = props.on_close.clone();
        Callback::from(move |_: String| {
            results_summary.set(None);
            placement_state.set(BulkPlacementState::Idle);
            on_close.emit(());
        })
    };

    let on_cancel_confirm = {
        let confirm_open = confirm_open.clone();
        Callback::from(move |_: String| confirm_open.set(false))
    };

    let on_cancel_confirm_dialog = {
        let confirm_open = confirm_open.clone();
        Callback::from(move |()| confirm_open.set(false))
    };

    let on_close_results_dialog = {
        let results_summary = results_summary.clone();
        let placement_state = placement_state.clone();
        let on_close = props.on_close.clone();
        Callback::from(move |()| {
            results_summary.set(None);
            placement_state.set(BulkPlacementState::Idle);
            on_close.emit(());
        })
    };

    let placement_row = {
        let retrying = matches!(*placement_state, BulkPlacementState::Retrying { .. });
        if placement_state.failure().is_some() || retrying {
            let new_group = match &*placement_state {
                BulkPlacementState::Failed { new_group, .. } | BulkPlacementState::Retrying { new_group, .. } => {
                    new_group.clone()
                }
                BulkPlacementState::Idle => String::new(),
            };
            html! {
                <div class="tp__explorer-bulk-result-row tp__explorer-bulk-placement">
                    <span class="input-name">
                        { translate.t("LABEL.EXPLORER_REORDER_GROUPS") }
                        { ": " }
                        { new_group }
                    </span>
                    <span class="badge status-error">
                        { placement_state.failure().unwrap_or_default().to_string() }
                    </span>
                    <TextButton
                        name="retry_placement"
                        icon="Refresh"
                        title={translate.t("LABEL.RETRY")}
                        disabled={retrying || *is_saving}
                        onclick={on_retry_placement.clone()}
                    />
                </div>
            }
        } else {
            html! {}
        }
    };

    let toggle_scope = {
        let active_scope = props.active_scope.clone();
        let is_saving = is_saving.clone();
        Callback::from(move |new_scope: OverrideScopeDto| {
            if is_bulk_panel_interactive(*is_saving) {
                active_scope.set(new_scope);
            }
        })
    };

    html! {
        <div class="det tp__explorer-edit-panel tp__explorer-bulk-panel">
            <div class="in tp__explorer-bulk-panel-content">
                <div class="tp__explorer-edit-header">
                    <IconButton
                        name="close_bulk"
                        icon="Back"
                        class={if *is_saving { "tp__explorer-panel-back disabled" } else { "tp__explorer-panel-back" }}
                        aria_label={Some(translate.t("LABEL.BACK"))}
                        aria_disabled={Some(*is_saving)}
                        onclick={
                            let on_close = props.on_close.clone();
                            let is_saving = is_saving.clone();
                            Callback::from(move |(_name, _): (String, MouseEvent)| {
                                if is_bulk_panel_interactive(*is_saving) {
                                    on_close.emit(());
                                }
                            })
                        }
                    />
                    <h2>{ translate.t("LABEL.EXPLORER_BULK_EDIT") }</h2>
                    <div class="meta">
                        <span class="tp__explorer-count-badge">
                            { format!("{count} {}", translate.t("LABEL.EXPLORER_ITEMS_SELECTED")) }
                        </span>
                    </div>
                </div>

                // Scope toggle
                <div class="scope">
                    <TextButton
                        class={if *props.active_scope == OverrideScopeDto::Input { "active" } else { "" }}
                        name="scope_input"
                        title={translate.t("LABEL.EXPLORER_SCOPE_INPUT")}
                        disabled={*is_saving}
                        onclick={let toggle_scope = toggle_scope.clone(); Callback::from(move |_: String| toggle_scope.emit(OverrideScopeDto::Input))}
                    />
                    {
                        if is_target_view {
                            html! {
                                <TextButton
                                    class={if *props.active_scope == OverrideScopeDto::Target { "active" } else { "" }}
                                    name="scope_target"
                                    title={translate.t("LABEL.EXPLORER_SCOPE_TARGET")}
                                    disabled={*is_saving}
                                    onclick={let toggle_scope = toggle_scope.clone(); Callback::from(move |_: String| toggle_scope.emit(OverrideScopeDto::Target))}
                                />
                            }
                        } else {
                            html! {}
                        }
                    }
                </div>

                <div class="tp__explorer-notice info tp__bulk-disabled-note">
                    { format!("{}: {}, {}, {}, {} (chno, name, title, tmdb)",
                        translate.t("LABEL.EXPLORER_BULK_DISABLED_HINT"),
                        translate.t("LABEL.CHNO"),
                        translate.t("LABEL.NAME"),
                        translate.t("LABEL.TITLE"),
                        translate.t("LABEL.TMDB")) }
                </div>

                <div class="tp__explorer-fields-scroll">
                    // Group Field
                    { render_bulk_field(
                        "group",
                        "LABEL.GROUP",
                        &form_data.group,
                        false,
                        {
                            let form_data = form_data.clone();
                            Callback::from(move |st| {
                                let mut d = (*form_data).clone();
                                d.group = st;
                                form_data.set(d);
                            })
                        },
                        None,
                        None,
                        &translate,
                    ) }

                    // Logo Field + Preview
                    { render_bulk_field(
                        "logo",
                        "LABEL.LOGO",
                        &form_data.logo,
                        true,
                        {
                            let form_data = form_data.clone();
                            Callback::from(move |st| {
                                let mut d = (*form_data).clone();
                                d.logo = st;
                                form_data.set(d);
                            })
                        },
                        None,
                        Some(html! {
                            <ImagePreview
                                url={form_data.logo.value.clone()}
                                is_provider_value={false}
                                class={"tp__explorer-logo-preview"}
                            />
                        }),
                        &translate,
                    ) }

                    // Live-specific fields
                    {
                        if kind == OverrideItemKind::Live {
                            let epg_input = {
                                let on_epg_change = {
                                    let form_data = form_data.clone();
                                    Callback::from(move |val: String| {
                                        let mut d = (*form_data).clone();
                                        d.epg_channel_id.value = val;
                                        form_data.set(d);
                                    })
                                };
                                html! {
                                    <EpgPicker
                                        value={form_data.epg_channel_id.value.clone()}
                                        on_select={on_epg_change}
                                        target_id={props.target_id}
                                        input={Some(first_item.input_name.to_string())}
                                        field_id={Some("PLAYLIST_OVERRIDE.EPG_CHANNEL_ID".to_string())}
                                    />
                                }
                            };
                            html! {
                                <>
                                    { render_bulk_field(
                                        "epg_channel_id",
                                        "LABEL.EPG_CHANNEL_ID",
                                        &form_data.epg_channel_id,
                                        true,
                                        {
                                            let form_data = form_data.clone();
                                            Callback::from(move |st| {
                                                let mut d = (*form_data).clone();
                                                d.epg_channel_id = st;
                                                form_data.set(d);
                                            })
                                        },
                                        Some(epg_input),
                                        None,
                                        &translate,
                                    ) }

                                    { render_bulk_field(
                                        "logo_small",
                                        "LABEL.LOGO_SMALL",
                                        &form_data.logo_small,
                                        true,
                                        {
                                            let form_data = form_data.clone();
                                            Callback::from(move |st| {
                                                let mut d = (*form_data).clone();
                                                d.logo_small = st;
                                                form_data.set(d);
                                            })
                                        },
                                        None,
                                        Some(html! {
                                            <ImagePreview
                                                url={form_data.logo_small.value.clone()}
                                                is_provider_value={false}
                                                class={"tp__explorer-logo-preview"}
                                            />
                                        }),
                                        &translate,
                                    ) }
                                </>
                            }
                        } else {
                            // VOD / Series fields
                            html! {
                                <>
                                    { render_bulk_field(
                                        "genre",
                                        "LABEL.GENRE",
                                        &form_data.genre,
                                        true,
                                        {
                                            let form_data = form_data.clone();
                                            Callback::from(move |st| {
                                                let mut d = (*form_data).clone();
                                                d.genre = st;
                                                form_data.set(d);
                                            })
                                        },
                                        None,
                                        None,
                                        &translate,
                                    ) }

                                    { render_bulk_field(
                                        "rating",
                                        "LABEL.RATING",
                                        &form_data.rating,
                                        true,
                                        {
                                            let form_data = form_data.clone();
                                            Callback::from(move |st| {
                                                let mut d = (*form_data).clone();
                                                d.rating = st;
                                                form_data.set(d);
                                            })
                                        },
                                        None,
                                        None,
                                        &translate,
                                    ) }

                                    { render_bulk_field(
                                        "plot",
                                        "LABEL.PLOT",
                                        &form_data.plot,
                                        true,
                                        {
                                            let form_data = form_data.clone();
                                            Callback::from(move |st| {
                                                let mut d = (*form_data).clone();
                                                d.plot = st;
                                                form_data.set(d);
                                            })
                                        },
                                        None,
                                        None,
                                        &translate,
                                    ) }
                                </>
                            }
                        }
                    }
                </div>

                // Toolbar
                <div class="tp__dialog__toolbar">
                    <div class="tp__dialog__toolbar-left">
                        <TextButton
                            class="secondary"
                            name="cancel"
                            icon="Cancel"
                            title={translate.t("LABEL.CANCEL")}
                            disabled={*is_saving}
                            onclick={
                                let on_close = props.on_close.clone();
                                let is_saving = is_saving.clone();
                                Callback::from(move |_: String| {
                                    if !*is_saving {
                                        on_close.emit(());
                                    }
                                })
                            }
                        />
                    </div>
                    <div class="tp__dialog__toolbar-right">
                        <TextButton
                            class="primary"
                            name="save"
                            icon="Save"
                            title={translate.t("LABEL.SAVE")}
                            disabled={!form_data.has_changes() || *is_saving}
                            onclick={on_save_click}
                        />
                    </div>
                </div>
            </div>

            <ChannelChoice items={props.items.clone()} target_name={props.target_name.clone()} />
            <BulkTools
                items={props.items.clone()}
                scope={*props.active_scope}
                target_id={props.target_id}
                target_name={props.target_name.clone()}
                generation={props.generation.clone()}
                explorer_sort={props.explorer_sort}
                explorer_sort_desc={props.explorer_sort_desc}
                all_items={props.all_items.clone()}
                on_capture_undo={props.on_capture_undo.clone()}
                external_saving={*is_saving}
                save_seq={Some(undo_save_seq.clone())}
                on_saved={props.on_saved.clone()}
            />

            // Confirmation Dialog
            {
                if *confirm_open {
                    portal_to_body(html! {
                        <CustomDialog
                            class={Some("tp__bulk-confirm-dialog".to_string())}
                            open={true}
                            modal={true}
                            on_close={Some(on_cancel_confirm_dialog.clone())}
                        >
                            <h2>{ translate.t("LABEL.EXPLORER_CONFIRM_BULK_SAVE") }</h2>
                            <div class="tp__dialog__body">
                                <p>
                                    { translate.t("LABEL.EXPLORER_CONFIRM_BULK_MSG")
                                        .replace("{count}", &count.to_string())
                                        .replace("{inputs_count}", &input_counts.len().to_string()) }
                                </p>
                                <ul class="tp__bulk-inputs-list">
                                    { for input_counts.iter().map(|(inp, cnt)| {
                                        html! {
                                            <li key={inp.clone()}>
                                                { translate.t("LABEL.EXPLORER_BULK_INPUT_ITEMS")
                                                    .replace("{input}", inp)
                                                    .replace("{count}", &cnt.to_string()) }
                                            </li>
                                        }
                                    })}
                                </ul>
                            </div>
                            <div class="tp__dialog__toolbar">
                                <div class="tp__dialog__toolbar-left">
                                    <TextButton
                                        class="secondary"
                                        name="cancel_confirm"
                                        icon="Cancel"
                                        title={translate.t("LABEL.CANCEL")}
                                        onclick={on_cancel_confirm}
                                    />
                                </div>
                                <div class="tp__dialog__toolbar-right">
                                    <TextButton
                                        class="primary"
                                        name="execute_bulk_save"
                                        icon="CheckMark"
                                        title={translate.t("LABEL.EXPLORER_CONFIRM")}
                                        disabled={*is_saving}
                                        onclick={execute_save}
                                    />
                                </div>
                            </div>
                        </CustomDialog>
                    })
                } else {
                    html! {}
                }
            }

            // Results Dialog
            {
                if let Some(summary) = (*results_summary).as_ref() {
                    portal_to_body(html! {
                        <CustomDialog
                            class={Some("tp__bulk-results-dialog".to_string())}
                            open={true}
                            modal={true}
                            on_close={Some(on_close_results_dialog.clone())}
                        >
                            <h2>{ translate.t("LABEL.EXPLORER_BULK_RESULTS_TITLE") }</h2>
                            <div class="tp__dialog__body">
                                <div class="tp__explorer-bulk-results-list">
                                    { for summary.results.iter().map(|res| {
                                        let (status_class, status_label) = match &res.status {
                                            BulkInputStatus::Saved(_) => ("status-saved", translate.t("LABEL.EXPLORER_STATUS_SAVED")),
                                            BulkInputStatus::Conflict(msg) => ("status-conflict", format!("{} ({})", translate.t("LABEL.EXPLORER_STATUS_CONFLICT"), msg)),
                                            BulkInputStatus::ValidationError(_) => ("status-error", translate.t("LABEL.EXPLORER_STATUS_VALIDATION_ERROR")),
                                            BulkInputStatus::Error(msg) => ("status-error", format!("{}: {}", translate.t("LABEL.EXPLORER_STATUS_ERROR"), msg)),
                                        };
                                        html! {
                                            <div key={res.input.clone()} class="tp__explorer-bulk-result-row">
                                                <span class="input-name">
                                                    { translate.t("LABEL.EXPLORER_BULK_RESULT_COUNT")
                                                        .replace("{input}", &res.input)
                                                        .replace("{count}", &res.count.to_string()) }
                                                </span>
                                                <span class={format!("badge {}", status_class)}>{ status_label }</span>
                                            </div>
                                        }
                                    })}
                                    { placement_row.clone() }
                                </div>
                            </div>
                            <div class="tp__dialog__toolbar">
                                <div class="tp__dialog__toolbar-right">
                                    <TextButton
                                        class="primary"
                                        name="close_results"
                                        icon="CheckMark"
                                        title={translate.t("LABEL.OK")}
                                        onclick={on_close_results}
                                    />
                                </div>
                            </div>
                        </CustomDialog>
                    })
                } else {
                    html! {}
                }
            }
        </div>
    }
}

#[allow(clippy::too_many_arguments)]
fn render_bulk_field(
    field_id: &'static str,
    label_key: &'static str,
    state: &BulkFieldState,
    clearable: bool,
    on_update: Callback<BulkFieldState>,
    custom_input: Option<Html>,
    extra_content: Option<Html>,
    translate: &crate::i18n::YewI18n,
) -> Html {
    let full_field_id = format!("PLAYLIST_OVERRIDE.{}", field_id.to_uppercase());

    let mut options = vec![
        DropDownOption::new(
            "unchanged",
            html! { translate.t("LABEL.EXPLORER_UNCHANGED") },
            state.action == BulkFieldAction::Unchanged,
        ),
        DropDownOption::new(
            "set",
            html! { translate.t("LABEL.EXPLORER_SET_VALUE") },
            state.action == BulkFieldAction::Set,
        ),
    ];

    if clearable {
        options.push(DropDownOption::new(
            "clear",
            html! { translate.t("LABEL.EXPLORER_CLEAR_FIELD") },
            state.action == BulkFieldAction::Clear,
        ));
    }

    options.push(DropDownOption::new(
        "reset",
        html! { translate.t("LABEL.RESET") },
        state.action == BulkFieldAction::Reset,
    ));

    let on_action_select = {
        let state = state.clone();
        let on_update = on_update.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let DropDownSelection::Single(val) = selection {
                let action = match val.as_str() {
                    "set" => BulkFieldAction::Set,
                    "clear" => BulkFieldAction::Clear,
                    "reset" => BulkFieldAction::Reset,
                    _ => BulkFieldAction::Unchanged,
                };
                on_update.emit(BulkFieldState { action, value: state.value.clone() });
            }
        })
    };

    let on_value_change = {
        let state = state.clone();
        let on_update = on_update.clone();
        Callback::from(move |val: String| {
            on_update.emit(BulkFieldState { action: state.action, value: val });
        })
    };

    html! {
        <div class="tp__explorer-field-row tp__explorer-bulk-field-row tp__bulk-field-group">
            <div class="tp__explorer-field-header">
                <FieldLabel
                    label={translate.t(label_key)}
                    field_id={full_field_id.clone()}
                />
                <div class="tp__bulk-action-select-wrap">
                    <Select
                        name={format!("{field_id}_op")} aria_label={Some(translate.t(label_key))}
                        options={Rc::new(options)}
                        on_select={on_action_select}
                    />
                </div>
            </div>

            {
                if state.action == BulkFieldAction::Set {
                    html! {
                        <div class="tp__form-field tp__form-field__text tp__bulk-field-input-wrap">
                            {
                                if let Some(custom) = custom_input {
                                    custom
                                } else {
                                    html! {
                                        <Input
                                            label={Option::<String>::None}
                                            aria_label={Some(translate.t(label_key))}
                                            name={field_id}
                                            field_id={Some(full_field_id)}
                                            value={state.value.clone()}
                                            on_change={on_value_change}
                                        />
                                    }
                                }
                            }
                            { extra_content.unwrap_or_default() }
                        </div>
                    }
                } else {
                    html! {}
                }
            }
        </div>
    }
}

#[cfg(test)]
#[path = "bulk_edit.test.rs"]
mod tests;
