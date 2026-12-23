//! Reorder view for the saved channel order of one live target group.
//!
//! The draft holds the full group order as row keys; only one page of rows is rendered, so a
//! group of thousands of channels stays fluid while dragging.

use crate::{
    app::{
        components::{
            define_table_columns,
            input::Input,
            menu_item::MenuItem,
            number_input::NumberInput,
            playlist::explorer::{
                bulk_tools::{input_identity_classes, resolved_parent_input},
                identity::{item_override_id, CatalogGeneration, Id},
                sidebar::{format_group_order_field_errors, select_group_order_conflict_message, target_group_cluster},
            },
            pointer_reorder::{
                move_block_to_bottom, move_block_to_position, move_block_to_top, use_pointer_reorder_with,
                PointerReorderOptions,
            },
            popup_menu::PopupMenu,
            table::{PagedTable, TableDefinition, TableRowReorder},
            AppIcon, Checkbox, IconButton, TextButton,
        },
        context::ConfigContext,
    },
    hooks::{use_service_context, Services},
    i18n::{use_translation, YewI18n},
    services::{ChannelOrderSaveResult, DialogService},
};
use shared::model::{
    dedupe_channel_entries, ChannelOrderDto, ChannelOrderEntryDto, ChannelOrderSaveRequest, OverrideItemKind,
    UiPlaylistItem, XtreamCluster, MAX_CHANNEL_ORDER_ENTRIES,
};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};
use wasm_bindgen::JsCast;
use yew::{platform::spawn_local, prelude::*};

/// Row attribute that carries the row key for pointer midpoint queries.
pub const CHANNEL_ROW_ATTR: &str = "data-channel-key";
const FOOTER_SELECTOR: &str = ".tp__channel-order-footer";

define_table_columns! {
    enum ChannelOrderColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") { can_hide: false, content: false },
        Drag => ("drag", "LABEL.EXPLORER_CHANNEL_ORDER_DRAG") { can_hide: false, content: false },
        Select => ("select", "TABLE_COLUMNS.SELECT") { can_hide: false },
        Position => ("position", "LABEL.EXPLORER_CHANNEL_ORDER_POSITION") { can_hide: false },
        Channel => ("channel", "LABEL.CHANNEL") { can_hide: false },
        Input => ("input", "LABEL.INPUT") { can_hide: false },
    }
}

/// One channel row of the reorder view, built once from the group items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelOrderRow {
    /// Unique row key within the draft (the catalog virtual id as text).
    pub key: String,
    /// The savable identity triple, when the channel has a non-empty stable id.
    pub entry: Option<ChannelOrderEntryDto>,
    /// Whether the row can be saved: it has an entry and the entry is unique in the group.
    pub savable: bool,
    pub title: String,
    pub input_name: String,
}

/// Builds the reorder rows for `items` in their current order.
///
/// A row is savable when its stable id (parent input, kind, `override_id`) is non-empty and
/// occurs exactly once in the group. Rows without a stable id or with a duplicated id are
/// still shown, but left out of every save request. The entry names the parent input from
/// `classes`, because the stored order does so for channels loaded through an alias too.
#[must_use]
pub fn channel_order_rows(
    items: &[Rc<UiPlaylistItem>],
    classes: &HashMap<String, Vec<String>>,
) -> Vec<ChannelOrderRow> {
    let mut entries: Vec<Option<ChannelOrderEntryDto>> = Vec::with_capacity(items.len());
    let mut counts: HashMap<ChannelOrderEntryDto, usize> = HashMap::new();
    for item in items {
        let id = item_override_id(item);
        let entry = (!id.trim().is_empty() && !item.input_name.trim().is_empty()).then(|| ChannelOrderEntryDto {
            input: resolved_parent_input(classes, &item.input_name),
            kind: OverrideItemKind::from(item.item_type),
            id: id.to_string(),
        });
        if let Some(entry) = &entry {
            *counts.entry(entry.clone()).or_insert(0) += 1;
        }
        entries.push(entry);
    }
    items
        .iter()
        .zip(entries)
        .map(|(item, entry)| {
            let savable = entry.as_ref().is_some_and(|entry| counts.get(entry).copied() == Some(1));
            ChannelOrderRow {
                key: item.virtual_id.to_string(),
                entry,
                savable,
                title: item.title.to_string(),
                input_name: item.input_name.to_string(),
            }
        })
        .collect()
}

/// Merges the stored order with the current rows: savable rows named by `stored` come first in
/// stored order (deduplicated), then every remaining row in its current order.
#[must_use]
pub fn merge_stored_channel_order(stored: &[ChannelOrderEntryDto], rows: &[ChannelOrderRow]) -> Vec<String> {
    let mut row_by_entry: HashMap<&ChannelOrderEntryDto, usize> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if row.savable {
            if let Some(entry) = &row.entry {
                row_by_entry.insert(entry, index);
            }
        }
    }
    let mut seen: HashSet<usize> = HashSet::new();
    let mut merged = Vec::with_capacity(rows.len());
    for entry in dedupe_channel_entries(stored) {
        if let Some(&index) = row_by_entry.get(&entry) {
            if seen.insert(index) {
                merged.push(rows[index].key.clone());
            }
        }
    }
    for (index, row) in rows.iter().enumerate() {
        if seen.insert(index) {
            merged.push(row.key.clone());
        }
    }
    merged
}

/// Fits `order` to the current rows: keys without a row are dropped, new rows go to the end.
#[must_use]
pub fn fit_order_to_rows(order: &[String], rows: &[Rc<ChannelOrderRow>]) -> Vec<String> {
    let current: HashSet<&str> = rows.iter().map(|row| row.key.as_str()).collect();
    let known: HashSet<&str> = order.iter().map(String::as_str).collect();
    let kept = order.iter().filter(|key| current.contains(key.as_str())).cloned();
    kept.chain(rows.iter().filter(|row| !known.contains(row.key.as_str())).map(|row| row.key.clone())).collect()
}

/// Builds the save request entries for `order`, leaving out rows that cannot be saved.
#[must_use]
pub fn build_channel_order_entries(order: &[String], rows: &[ChannelOrderRow]) -> Vec<ChannelOrderEntryDto> {
    let row_by_key: HashMap<&str, &ChannelOrderRow> = rows.iter().map(|row| (row.key.as_str(), row)).collect();
    let mut seen: HashSet<ChannelOrderEntryDto> = HashSet::new();
    let mut entries = Vec::new();
    for key in order {
        if let Some(row) = row_by_key.get(key.as_str()).filter(|row| row.savable) {
            if let Some(entry) = &row.entry {
                if seen.insert(entry.clone()) {
                    entries.push(entry.clone());
                }
            }
        }
    }
    entries
}

/// Counts the rows that are shown but cannot be saved.
#[must_use]
pub fn unsavable_channel_count(rows: &[ChannelOrderRow]) -> usize { rows.iter().filter(|row| !row.savable).count() }

/// Returns `true` when the group has more channels than the saved order supports.
#[must_use]
pub const fn is_channel_order_over_limit(channel_count: usize) -> bool { channel_count > MAX_CHANNEL_ORDER_ENTRIES }

/// Moves the selection anchor back inside the selection when it points at a row that is no
/// longer selected: the first remaining selected row in `visible` wins, else the smallest id.
fn repair_anchor(selected: &HashSet<String>, anchor: &mut Option<String>, visible: &[String]) {
    let valid = anchor.as_ref().is_some_and(|current| selected.contains(current));
    if valid {
        return;
    }
    *anchor = visible.iter().find(|key| selected.contains(*key)).cloned().or_else(|| selected.iter().min().cloned());
}

/// Toggles one row in the selection. With `shift` held and both rows visible, the whole range
/// between the anchor and `key` in `visible` becomes selected instead.
pub fn toggle_channel_selection(
    selected: &mut HashSet<String>,
    anchor: &mut Option<String>,
    key: &str,
    visible: &[String],
    shift: bool,
) {
    if shift {
        if let Some(anchor_key) = anchor.clone() {
            if let (Some(from), Some(to)) = (
                visible.iter().position(|candidate| candidate == &anchor_key),
                visible.iter().position(|candidate| candidate == key),
            ) {
                let (start, end) = if from <= to { (from, to) } else { (to, from) };
                for range_key in &visible[start..=end] {
                    selected.insert(range_key.clone());
                }
                return;
            }
        }
    }
    if selected.remove(key) {
        repair_anchor(selected, anchor, visible);
    } else {
        selected.insert(key.to_string());
        *anchor = Some(key.to_string());
    }
}

/// Selects or deselects one visible page of rows and repairs the anchor.
pub fn set_page_selection(
    selected: &mut HashSet<String>,
    anchor: &mut Option<String>,
    page_keys: &[String],
    visible: &[String],
    select_all: bool,
) {
    for key in page_keys {
        if select_all {
            selected.insert(key.clone());
        } else {
            selected.remove(key);
        }
    }
    repair_anchor(selected, anchor, visible);
}

/// Returns the selected ids in their current `order` (the block that moves together).
#[must_use]
pub fn selection_block(order: &[String], selected: &HashSet<String>) -> Vec<String> {
    order.iter().filter(|key| selected.contains(*key)).cloned().collect()
}

/// Returns `true` when `row` matches the search text by channel title or parent input name.
#[must_use]
pub fn channel_matches_search(row: &ChannelOrderRow, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty() || row.title.to_lowercase().contains(&query) || row.input_name.to_lowercase().contains(&query)
}

/// Outcome of handling a `PUT /playlist/channel_order` response (including conflict reload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelOrderSaveOutcome {
    Saved { revision: String },
    ConflictReloaded { baseline: Vec<String>, revision: String, saved_exists: bool, error: String },
    Failed(String),
    Stale,
}

/// Resolves the outcome after reloading the stored channel order on a `409 Conflict`.
///
/// The baseline becomes the stored-first merge of the reloaded order; the draft itself is kept
/// by the caller and is not part of the outcome.
#[must_use]
pub fn resolve_channel_order_conflict(
    conflict_msg: &str,
    reload_result: Result<Option<ChannelOrderDto>, String>,
    rows: &[ChannelOrderRow],
    load_failed_template: &str,
) -> ChannelOrderSaveOutcome {
    match reload_result {
        Ok(dto_opt) => {
            let (stored, revision) =
                dto_opt.map_or_else(|| (Vec::new(), String::new()), |dto| (dto.channels.clone(), dto.revision.clone()));
            ChannelOrderSaveOutcome::ConflictReloaded {
                baseline: merge_stored_channel_order(&stored, rows),
                revision,
                saved_exists: !stored.is_empty(),
                error: conflict_msg.to_string(),
            }
        }
        Err(err) => ChannelOrderSaveOutcome::Failed(load_failed_template.replace("{error}", &err)),
    }
}

/// Handles a `ChannelOrderSaveResult` like the group order does: success toast, conflict
/// reload with the draft kept, readable `422` field errors, and a staleness check after awaits.
pub async fn handle_channel_order_save_result(
    services: &Services,
    translate: &YewI18n,
    request: &ChannelOrderSaveRequest,
    rows: &[ChannelOrderRow],
    result: ChannelOrderSaveResult,
    is_still_current: impl Fn() -> bool,
) -> ChannelOrderSaveOutcome {
    match result {
        ChannelOrderSaveResult::Ok(resp) => {
            services.toastr.success(translate.t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_SAVED"));
            ChannelOrderSaveOutcome::Saved { revision: resp.revision }
        }
        ChannelOrderSaveResult::Conflict(server_msg) => {
            let conflict_msg = select_group_order_conflict_message(
                &server_msg,
                &translate.t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_CONFLICT"),
            );
            services.toastr.error(conflict_msg.clone());
            let reload_res =
                services.playlist.get_channel_order(&request.target, request.cluster, &request.group).await;
            if !is_still_current() {
                return ChannelOrderSaveOutcome::Stale;
            }
            let mapped = reload_res.map_err(|err| err.to_string());
            let outcome = resolve_channel_order_conflict(
                &conflict_msg,
                mapped,
                rows,
                &translate.t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_LOAD_FAILED"),
            );
            if let ChannelOrderSaveOutcome::Failed(ref msg) = outcome {
                services.toastr.error(msg.clone());
            }
            outcome
        }
        ChannelOrderSaveResult::FieldErrors(errs) => {
            let msg = format_group_order_field_errors(&errs, translate);
            services.toastr.error(msg.clone());
            ChannelOrderSaveOutcome::Failed(msg)
        }
        ChannelOrderSaveResult::Err(err_msg) => {
            let msg = translate.t("MESSAGES.PLAYLIST_EXPLORER.SAVE_FAILED_ERROR").replace("{error}", &err_msg);
            services.toastr.error(msg.clone());
            ChannelOrderSaveOutcome::Failed(msg)
        }
    }
}

/// Whether the answer to a request still belongs to the open panel. A catalog edit does not
/// change the group the order belongs to, so only another source, target or cluster counts.
fn is_channel_request_current(
    mounted: bool,
    expected_gen: u64,
    current_gen: u64,
    expected: &CatalogGeneration,
    current: &CatalogGeneration,
) -> bool {
    mounted && expected_gen == current_gen && expected.matches_source(current)
}

#[derive(Properties, PartialEq, Clone)]
pub struct ChannelOrderPanelProps {
    /// All channels of the group in their current catalog order; `Id` keeps the comparison cheap.
    pub items: Id<Vec<Rc<UiPlaylistItem>>>,
    pub target_name: String,
    pub cluster: XtreamCluster,
    pub group: String,
    #[prop_or_default]
    pub generation: CatalogGeneration,
    pub on_close: Callback<()>,
    /// Told whether the draft differs from the stored order.
    #[prop_or_default]
    pub on_dirty_change: Callback<bool>,
}

#[component]
pub fn ChannelOrderPanel(props: &ChannelOrderPanelProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let dialog = use_context::<DialogService>();

    let app_config = Id::from_option(use_context::<ConfigContext>().and_then(|context| context.config));
    let rows: Rc<Vec<Rc<ChannelOrderRow>>> = use_memo((props.items.clone(), app_config), |(items, app_config)| {
        let classes = input_identity_classes(app_config.as_ref().map(|config| &config.sources));
        channel_order_rows(items, &classes).into_iter().map(Rc::new).collect()
    });
    let rows_ref = use_mut_ref(|| rows.clone());
    *rows_ref.borrow_mut() = rows.clone();
    let over_limit = is_channel_order_over_limit(rows.len());

    let initial_keys: Rc<Vec<String>> = use_memo(rows.clone(), |rows| rows.iter().map(|row| row.key.clone()).collect());

    let draft_order = use_state(|| initial_keys.clone());
    let draft_ref = use_mut_ref(|| initial_keys.clone());
    let baseline_ref = use_mut_ref(|| initial_keys.clone());
    let revision_ref = use_mut_ref(String::new);
    let saved_exists = use_state(|| false);
    let loading = use_state(|| true);
    let load_failed = use_state(|| false);
    let saving = use_state(|| false);
    let panel_error = use_state(|| None::<String>);
    let search = use_state(String::new);
    let page = use_state(|| 1u32);
    let page_size = use_state(|| 50u16);
    let selection = use_state(|| Rc::new(HashSet::<String>::new()));
    let selection_anchor = use_mut_ref(|| None::<String>);
    let shift_pressed = use_mut_ref(|| false);
    let position_value = use_state(|| None::<i64>);
    let pending_position_focus = use_mut_ref(|| false);
    let menu_key = use_state(|| None::<String>);
    let menu_anchor = use_state(|| None::<web_sys::Element>);
    let panel_ref = use_node_ref();
    let request_gen = use_mut_ref(|| 0u64);
    let is_mounted = use_mut_ref(|| true);
    let latest_generation = use_mut_ref(|| props.generation.clone());
    *latest_generation.borrow_mut() = props.generation.clone();

    let apply_draft = {
        let draft_order = draft_order.clone();
        let draft_ref = draft_ref.clone();
        Callback::from(move |next: Vec<String>| {
            let next = Rc::new(next);
            *draft_ref.borrow_mut() = Rc::clone(&next);
            draft_order.set(next);
        })
    };

    let filter_active = !search.trim().is_empty();
    let busy = *saving || *loading;

    let reorder = use_pointer_reorder_with(
        (*draft_order).clone(),
        CHANNEL_ROW_ATTR,
        PointerReorderOptions {
            scroll_bottom_selector: Some(FOOTER_SELECTOR),
            selected_ids: Some((*selection).clone()),
            ..Default::default()
        },
        apply_draft.clone(),
    );
    let reorder_ref = use_mut_ref(|| reorder.clone());
    *reorder_ref.borrow_mut() = reorder.clone();

    {
        let is_mounted = is_mounted.clone();
        let request_gen = request_gen.clone();
        use_effect_with((), move |()| {
            move || {
                *is_mounted.borrow_mut() = false;
                *request_gen.borrow_mut() += 1;
            }
        });
    }

    // An edit of the catalog keeps the panel and its draft; only the rows change.
    {
        let apply_draft = apply_draft.clone();
        let draft_ref = draft_ref.clone();
        let baseline_ref = baseline_ref.clone();
        let selection = selection.clone();
        use_effect_with(rows.clone(), move |rows| {
            let present: HashSet<&str> = rows.iter().map(|row| row.key.as_str()).collect();
            if selection.iter().any(|key| !present.contains(key.as_str())) {
                let kept = selection.iter().filter(|key| present.contains(key.as_str())).cloned().collect();
                selection.set(Rc::new(kept));
            }
            let baseline = fit_order_to_rows(&baseline_ref.borrow(), rows);
            *baseline_ref.borrow_mut() = Rc::new(baseline);
            let current = draft_ref.borrow().clone();
            let next = fit_order_to_rows(&current, rows);
            if next != *current {
                apply_draft.emit(next);
            }
            || ()
        });
    }

    // Load the stored order once on mount; the parent remounts this panel when the source, target,
    // cluster or group changes, so no draft can leak into another group.
    {
        let services = services.clone();
        let translate = translate.clone();
        let target = props.target_name.clone();
        let cluster = props.cluster;
        let group = props.group.clone();
        let rows_ref = rows_ref.clone();
        let initial_keys = initial_keys.clone();
        let request_gen = request_gen.clone();
        let is_mounted = is_mounted.clone();
        let latest_generation = latest_generation.clone();
        let expected_generation = props.generation.clone();
        let loading = loading.clone();
        let load_failed = load_failed.clone();
        let panel_error = panel_error.clone();
        let saved_exists = saved_exists.clone();
        let apply_draft = apply_draft.clone();
        let baseline_ref = baseline_ref.clone();
        let revision_ref = revision_ref.clone();
        use_effect_with((), move |()| {
            let gen = {
                let mut gen = request_gen.borrow_mut();
                *gen += 1;
                *gen
            };
            let services = services.clone();
            let translate = translate.clone();
            let target = target.clone();
            let group = group.clone();
            let rows_ref = rows_ref.clone();
            let initial_keys = initial_keys.clone();
            let request_gen = request_gen.clone();
            let is_mounted = is_mounted.clone();
            let latest_generation = latest_generation.clone();
            let expected_generation = expected_generation.clone();
            let loading = loading.clone();
            let load_failed = load_failed.clone();
            let panel_error = panel_error.clone();
            let saved_exists = saved_exists.clone();
            let apply_draft = apply_draft.clone();
            let baseline_ref = baseline_ref.clone();
            let revision_ref = revision_ref.clone();
            spawn_local(async move {
                let result = services.playlist.get_channel_order(&target, target_group_cluster(cluster), &group).await;
                if !is_channel_request_current(
                    *is_mounted.borrow(),
                    gen,
                    *request_gen.borrow(),
                    &expected_generation,
                    &latest_generation.borrow(),
                ) {
                    return;
                }
                match result {
                    Ok(dto_opt) => {
                        let (stored, revision) =
                            dto_opt.map_or_else(|| (Vec::new(), String::new()), |dto| (dto.channels, dto.revision));
                        let row_refs: Vec<ChannelOrderRow> =
                            rows_ref.borrow().iter().map(|row| (**row).clone()).collect();
                        let merged = merge_stored_channel_order(&stored, &row_refs);
                        *revision_ref.borrow_mut() = revision;
                        *baseline_ref.borrow_mut() = Rc::new(merged.clone());
                        saved_exists.set(!stored.is_empty());
                        apply_draft.emit(merged);
                        load_failed.set(false);
                    }
                    Err(err) => {
                        let msg = translate
                            .t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_LOAD_FAILED")
                            .replace("{error}", &err.to_string());
                        services.toastr.error(msg.clone());
                        panel_error.set(Some(msg));
                        let baseline = fit_order_to_rows(&initial_keys, &rows_ref.borrow());
                        *baseline_ref.borrow_mut() = Rc::new(baseline);
                        load_failed.set(true);
                    }
                }
                loading.set(false);
            });
            || {}
        });
    }

    // Track the physical Shift key for range selection, like the Explorer selection does.
    {
        let shift_pressed = shift_pressed.clone();
        use_effect_with((), move |()| {
            let on_key = |down: bool| {
                let shift_pressed = shift_pressed.clone();
                wasm_bindgen::prelude::Closure::<dyn FnMut(web_sys::KeyboardEvent)>::wrap(Box::new(
                    move |event: web_sys::KeyboardEvent| {
                        if event.key() == "Shift" {
                            *shift_pressed.borrow_mut() = down;
                        }
                    },
                ))
            };
            let onkeydown = on_key(true);
            let onkeyup = on_key(false);
            let onblur = {
                let shift_pressed = shift_pressed.clone();
                wasm_bindgen::prelude::Closure::<dyn FnMut(web_sys::FocusEvent)>::wrap(Box::new(
                    move |_event: web_sys::FocusEvent| {
                        *shift_pressed.borrow_mut() = false;
                    },
                ))
            };
            if let Some(window) = web_sys::window() {
                let _ = window.add_event_listener_with_callback("keydown", onkeydown.as_ref().unchecked_ref());
                let _ = window.add_event_listener_with_callback("keyup", onkeyup.as_ref().unchecked_ref());
                let _ = window.add_event_listener_with_callback("blur", onblur.as_ref().unchecked_ref());
            }
            move || {
                if let Some(window) = web_sys::window() {
                    let _ = window.remove_event_listener_with_callback("keydown", onkeydown.as_ref().unchecked_ref());
                    let _ = window.remove_event_listener_with_callback("keyup", onkeyup.as_ref().unchecked_ref());
                    let _ = window.remove_event_listener_with_callback("blur", onblur.as_ref().unchecked_ref());
                }
                drop(onkeydown);
                drop(onkeyup);
                drop(onblur);
            }
        });
    }

    // Focus the position input after the menu asked for it; the request rides in a ref so the
    // effect ordering after the render cannot lose it.
    {
        let panel_ref = panel_ref.clone();
        let pending_position_focus = pending_position_focus.clone();
        use_effect(move || {
            if std::mem::take(&mut *pending_position_focus.borrow_mut()) {
                if let Some(root) = panel_ref.cast::<web_sys::HtmlElement>() {
                    if let Some(input) = root
                        .query_selector("input[name=\"channel_order_position\"]")
                        .ok()
                        .flatten()
                        .and_then(|element| element.dyn_into::<web_sys::HtmlInputElement>().ok())
                    {
                        let _ = input.focus();
                        input.select();
                    }
                }
            }
            || ()
        });
    }

    // Visible rows follow the draft order; the search only narrows what is shown.
    let row_by_key: Rc<HashMap<String, usize>> =
        use_memo(rows.clone(), |rows| rows.iter().enumerate().map(|(index, row)| (row.key.clone(), index)).collect());
    let visible_keys: Rc<Vec<String>> = use_memo(
        ((*draft_order).clone(), (*search).clone(), rows.clone(), row_by_key.clone()),
        |(order, query, rows, by_key)| {
            order
                .iter()
                .filter(|key| by_key.get(*key).is_some_and(|index| channel_matches_search(&rows[*index], query)))
                .cloned()
                .collect()
        },
    );
    let unsavable_count = use_memo(rows.clone(), |rows| {
        let values: Vec<ChannelOrderRow> = rows.iter().map(|row| (**row).clone()).collect();
        unsavable_channel_count(&values)
    });
    let position_by_key: Rc<HashMap<String, usize>> = use_memo((*draft_order).clone(), |order| {
        order.iter().enumerate().map(|(index, key)| (key.clone(), index)).collect()
    });

    let move_selection_to = {
        let draft_ref = draft_ref.clone();
        let apply_draft = apply_draft.clone();
        let selection = selection.clone();
        Callback::from(move |kind: String| {
            let current = draft_ref.borrow().clone();
            let block = selection_block(&current, &selection);
            let next = match kind.as_str() {
                "top" => move_block_to_top(&current, &block),
                "bottom" => move_block_to_bottom(&current, &block),
                _ => None,
            };
            drop(current);
            if let Some(next) = next {
                apply_draft.emit(next);
            }
        })
    };

    let on_toggle_row = {
        let selection = selection.clone();
        let selection_anchor = selection_anchor.clone();
        let shift_pressed = shift_pressed.clone();
        let visible_keys = visible_keys.clone();
        Callback::from(move |key: String| {
            let mut next = (**selection).clone();
            let mut anchor = selection_anchor.borrow_mut();
            toggle_channel_selection(&mut next, &mut anchor, &key, &visible_keys, *shift_pressed.borrow());
            drop(anchor);
            selection.set(Rc::new(next));
        })
    };

    let on_toggle_page = {
        let selection = selection.clone();
        let selection_anchor = selection_anchor.clone();
        let visible_keys = visible_keys.clone();
        Callback::from(move |(page_keys, select_all): (Vec<String>, bool)| {
            let mut next = (**selection).clone();
            let mut anchor = selection_anchor.borrow_mut();
            set_page_selection(&mut next, &mut anchor, &page_keys, &visible_keys, select_all);
            drop(anchor);
            selection.set(Rc::new(next));
        })
    };

    let save_channels = {
        let services = services.clone();
        let translate = translate.clone();
        let target = props.target_name.clone();
        let cluster = props.cluster;
        let group = props.group.clone();
        let rows = rows.clone();
        let revision_ref = revision_ref.clone();
        let baseline_ref = baseline_ref.clone();
        let saving = saving.clone();
        let load_failed = load_failed.clone();
        let panel_error = panel_error.clone();
        let saved_exists = saved_exists.clone();
        let on_close = props.on_close.clone();
        let request_gen = request_gen.clone();
        let is_mounted = is_mounted.clone();
        let latest_generation = latest_generation.clone();
        let expected_generation = props.generation.clone();
        let reorder_ref = reorder_ref.clone();
        let rows_ref = rows_ref.clone();
        Callback::from(move |channels: Vec<ChannelOrderEntryDto>| {
            if *saving || *load_failed {
                return;
            }
            reorder_ref.borrow().clear();
            let gen = *request_gen.borrow();
            saving.set(true);
            panel_error.set(None);
            let services = services.clone();
            let translate = translate.clone();
            let target = target.clone();
            let group = group.clone();
            let rows = rows.clone();
            let revision_ref = revision_ref.clone();
            let baseline_ref = baseline_ref.clone();
            let saving = saving.clone();
            let panel_error = panel_error.clone();
            let saved_exists = saved_exists.clone();
            let on_close = on_close.clone();
            let request_gen = request_gen.clone();
            let is_mounted = is_mounted.clone();
            let latest_generation = latest_generation.clone();
            let expected_generation = expected_generation.clone();
            let rows_ref = rows_ref.clone();
            spawn_local(async move {
                let is_still_current = || {
                    is_channel_request_current(
                        *is_mounted.borrow(),
                        gen,
                        *request_gen.borrow(),
                        &expected_generation,
                        &latest_generation.borrow(),
                    )
                };
                let request = ChannelOrderSaveRequest {
                    target: target.clone(),
                    cluster: target_group_cluster(cluster),
                    group: group.clone(),
                    channels,
                    base_revision: revision_ref.borrow().clone(),
                };
                let row_values: Vec<ChannelOrderRow> = rows.iter().map(|row| (**row).clone()).collect();
                let result = services.playlist.save_channel_order(&request).await;
                if !is_still_current() {
                    return;
                }
                match handle_channel_order_save_result(
                    &services,
                    &translate,
                    &request,
                    &row_values,
                    result,
                    is_still_current,
                )
                .await
                {
                    ChannelOrderSaveOutcome::Saved { revision } => {
                        *revision_ref.borrow_mut() = revision;
                        saving.set(false);
                        on_close.emit(());
                    }
                    ChannelOrderSaveOutcome::ConflictReloaded { baseline, revision, saved_exists: exists, error } => {
                        *revision_ref.borrow_mut() = revision;
                        let baseline = fit_order_to_rows(&baseline, &rows_ref.borrow());
                        *baseline_ref.borrow_mut() = Rc::new(baseline);
                        saved_exists.set(exists);
                        panel_error.set(Some(error));
                        saving.set(false);
                    }
                    ChannelOrderSaveOutcome::Failed(msg) => {
                        panel_error.set(Some(msg));
                        saving.set(false);
                    }
                    ChannelOrderSaveOutcome::Stale => {}
                }
            });
        })
    };

    let on_save = {
        let save_channels = save_channels.clone();
        let rows = rows.clone();
        let draft_ref = draft_ref.clone();
        Callback::from(move |_: String| {
            let row_values: Vec<ChannelOrderRow> = rows.iter().map(|row| (**row).clone()).collect();
            let channels = build_channel_order_entries(&draft_ref.borrow(), &row_values);
            if !channels.is_empty() {
                save_channels.emit(channels);
            }
        })
    };

    let on_reset = {
        let save_channels = save_channels.clone();
        let dialog = dialog.clone();
        let translate = translate.clone();
        let saving = saving.clone();
        let is_mounted = is_mounted.clone();
        Callback::from(move |_: String| {
            if *saving {
                return;
            }
            let Some(dialog) = dialog.clone() else {
                return;
            };
            let is_mounted = is_mounted.clone();
            let title = translate.t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_RESET_CONFIRM");
            let save_channels = save_channels.clone();
            spawn_local(async move {
                if dialog.confirm(&title).await == crate::model::DialogResult::Ok && *is_mounted.borrow() {
                    save_channels.emit(Vec::new());
                }
            });
        })
    };

    let on_cancel = {
        let dialog = dialog.clone();
        let translate = translate.clone();
        let saving = saving.clone();
        let draft_ref = draft_ref.clone();
        let baseline_ref = baseline_ref.clone();
        let on_close = props.on_close.clone();
        let is_mounted = is_mounted.clone();
        Callback::from(move |_: String| {
            if *saving {
                return;
            }
            if **draft_ref.borrow() == **baseline_ref.borrow() {
                on_close.emit(());
                return;
            }
            let Some(dialog) = dialog.clone() else {
                on_close.emit(());
                return;
            };
            let title = translate.t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_DISCARD_CONFIRM");
            let on_close = on_close.clone();
            let is_mounted = is_mounted.clone();
            spawn_local(async move {
                if dialog.confirm(&title).await == crate::model::DialogResult::Ok && *is_mounted.borrow() {
                    on_close.emit(());
                }
            });
        })
    };

    let on_search_change = {
        let search = search.clone();
        let page = page.clone();
        let reorder_ref = reorder_ref.clone();
        Callback::from(move |value: String| {
            reorder_ref.borrow().clear();
            search.set(value);
            page.set(1);
        })
    };

    let on_apply_position = {
        let position_value = position_value.clone();
        let selection = selection.clone();
        let draft_ref = draft_ref.clone();
        let apply_draft = apply_draft.clone();
        Callback::from(move |_: String| {
            let Some(value) = *position_value else {
                return;
            };
            let Ok(position) = usize::try_from(value) else {
                return;
            };
            if position == 0 {
                return;
            }
            let current = draft_ref.borrow().clone();
            let block = selection_block(&current, &selection);
            if let Some(next) = move_block_to_position(&current, &block, position) {
                apply_draft.emit(next);
            }
        })
    };

    let on_menu_select = {
        let menu_key = menu_key.clone();
        let menu_anchor = menu_anchor.clone();
        let selection = selection.clone();
        let draft_ref = draft_ref.clone();
        let apply_draft = apply_draft.clone();
        let position_value = position_value.clone();
        let pending_position_focus = pending_position_focus.clone();
        Callback::from(move |(name, _event): (String, MouseEvent)| {
            let Some(key) = (*menu_key).clone() else {
                return;
            };
            menu_key.set(None);
            menu_anchor.set(None);
            if busy {
                return;
            }
            let current = draft_ref.borrow().clone();
            let block =
                if selection.contains(&key) { selection_block(&current, &selection) } else { vec![key.clone()] };
            match name.as_str() {
                "top" => {
                    if let Some(next) = move_block_to_top(&current, &block) {
                        apply_draft.emit(next);
                    }
                }
                "bottom" => {
                    if let Some(next) = move_block_to_bottom(&current, &block) {
                        apply_draft.emit(next);
                    }
                }
                "position" => {
                    if let Some(first) = block.first() {
                        if let Some(index) = current.iter().position(|candidate| candidate == first) {
                            position_value.set(i64::try_from(index + 1).ok());
                        }
                    }
                    // The position field belongs to the toolbar of the selection.
                    if !selection.contains(&key) {
                        *selection_anchor.borrow_mut() = Some(key.clone());
                        selection.set(Rc::new(HashSet::from([key])));
                    }
                    *pending_position_focus.borrow_mut() = true;
                }
                _ => {}
            }
        })
    };

    let dirty = **draft_order != **baseline_ref.borrow();
    {
        let on_dirty_change = props.on_dirty_change.clone();
        use_effect_with(dirty, move |dirty| {
            on_dirty_change.emit(*dirty);
            move || on_dirty_change.emit(false)
        });
    }
    let savable_empty = !rows.is_empty() && *unsavable_count >= rows.len();
    let save_disabled = busy || *load_failed || !dirty || savable_empty;

    let dragging_key = reorder.dragging.clone();
    let grabbed_selected = dragging_key.as_ref().is_some_and(|key| selection.contains(key));
    let dragged_ids: HashSet<String> = if grabbed_selected { (**selection).clone() } else { HashSet::new() };
    let dragged_count = if grabbed_selected { dragged_ids.len() } else { 1 };

    let page_size_usize = usize::from((*page_size).max(1));
    let total_visible = visible_keys.len();
    let total_pages = (total_visible.div_ceil(page_size_usize).max(1)) as u32;
    let current_page = (*page).clamp(1, total_pages);
    let start_idx = ((current_page.saturating_sub(1) as usize) * page_size_usize).min(total_visible);
    let end_idx = (start_idx + page_size_usize).min(total_visible);
    let page_keys: Vec<String> = visible_keys[start_idx..end_idx].to_vec();

    let on_page_change = {
        let page = page.clone();
        let reorder_ref = reorder_ref.clone();
        Callback::from(move |new_page: u32| {
            reorder_ref.borrow().clear();
            page.set(new_page);
        })
    };
    let on_page_size_change = {
        let page_size = page_size.clone();
        let page = page.clone();
        let reorder_ref = reorder_ref.clone();
        Callback::from(move |new_size: u16| {
            reorder_ref.borrow().clear();
            page_size.set(new_size.max(1));
            page.set(1);
        })
    };

    let render_header_cell = {
        let translate = translate.clone();
        let on_toggle_page = on_toggle_page.clone();
        let page_keys = page_keys.clone();
        let selection = selection.clone();
        Callback::<usize, Html>::from(move |col: usize| match ChannelOrderColumn::from_index(col) {
            Some(ChannelOrderColumn::Actions | ChannelOrderColumn::Drag) => html! {},
            Some(ChannelOrderColumn::Select) => {
                let all_selected = !page_keys.is_empty() && page_keys.iter().all(|key| selection.contains(key));
                let page_keys = page_keys.clone();
                let on_toggle_page = on_toggle_page.clone();
                let onchange = Callback::from(move |event: Event| {
                    if let Some(target) = event.target_dyn_into::<web_sys::HtmlInputElement>() {
                        on_toggle_page.emit((page_keys.clone(), target.checked()));
                    }
                });
                let select_label = translate.t("LABEL.EXPLORER_CHANNEL_ORDER_SELECT_PAGE");
                html! {
                    <span class="row-cell-select" onclick={Callback::from(|event: MouseEvent| event.stop_propagation())}>
                        <Checkbox aria_label={Some(select_label)} checked={all_selected} onchange={onchange} />
                    </span>
                }
            }
            Some(col_enum) => html! { <span>{ translate.t(col_enum.header_label()) }</span> },
            None => html! {},
        })
    };

    let render_data_cell = {
        let translate = translate.clone();
        let menu_anchor = menu_anchor.clone();
        let menu_key = menu_key.clone();
        let selection = selection.clone();
        let on_toggle_row = on_toggle_row.clone();
        let reorder_ref = reorder_ref.clone();
        let position_by_key = position_by_key.clone();
        let dragging_key = dragging_key.clone();
        let dragged_ids = dragged_ids.clone();
        let menu_disabled = busy;
        let busy = busy || filter_active;
        Callback::<(usize, usize, Rc<ChannelOrderRow>), Html>::from(
            move |(_row_index, col, row): (usize, usize, Rc<ChannelOrderRow>)| {
                let key = row.key.clone();
                let is_dragged = dragging_key.as_deref() == Some(key.as_str());
                let is_dimmed = dragged_ids.contains(&key) && !is_dragged;
                match ChannelOrderColumn::from_index(col) {
                    Some(ChannelOrderColumn::Actions) => {
                        let set_menu_key = row.key.clone();
                        let menu_anchor_set = menu_anchor.clone();
                        let menu_key_set = menu_key.clone();
                        let onclick = Callback::from(move |(_, event): (String, MouseEvent)| {
                            event.prevent_default();
                            event.stop_propagation();
                            if menu_disabled {
                                return;
                            }
                            if let Some(target) = event.target_dyn_into::<web_sys::Element>() {
                                menu_anchor_set.set(Some(target));
                                menu_key_set.set(Some(set_menu_key.clone()));
                            }
                        });
                        html! {
                            <IconButton
                                name="channel_row_actions"
                                icon="Popup"
                                aria_label={Some(translate.t("LABEL.ACTIONS"))}
                                aria_disabled={Some(menu_disabled)}
                                class={if menu_disabled { "disabled" } else { "" }}
                                onclick={onclick}
                            />
                        }
                    }
                    Some(ChannelOrderColumn::Drag) => {
                        let (onpointerdown, onkeydown) = if busy {
                            (Callback::noop(), Callback::noop())
                        } else {
                            let handle = reorder_ref.borrow();
                            (handle.handle_pointerdown(key.clone()), handle.handle_keydown(key.clone()))
                        };
                        let drag_label = translate.t("LABEL.EXPLORER_CHANNEL_ORDER_DRAG");
                        html! {
                            <span class="tp__channel-order-drag-cell">
                                <span
                                    class="tp__explorer-drag-handle"
                                    data-reorder-handle="true"
                                    role="button"
                                    tabindex={(!busy).then_some("0")}
                                    aria-label={drag_label.clone()}
                                    title={drag_label}
                                    {onpointerdown}
                                    {onkeydown}
                                >
                                    <AppIcon name="DragHandle"/>
                                </span>
                                {
                                    if is_dragged && dragged_count > 1 {
                                        html! {
                                            <span
                                                class="tp__channel-order-badge"
                                                title={translate.t("LABEL.EXPLORER_CHANNEL_ORDER_MOVING").replace("{count}", &dragged_count.to_string())}
                                            >{ dragged_count }</span>
                                        }
                                    } else {
                                        html! {}
                                    }
                                }
                            </span>
                        }
                    }
                    Some(ChannelOrderColumn::Select) => {
                        let checked = selection.contains(&key);
                        let on_toggle_row = on_toggle_row.clone();
                        let key_for_toggle = key.clone();
                        let onchange = Callback::from(move |event: Event| {
                            event.stop_propagation();
                            on_toggle_row.emit(key_for_toggle.clone());
                        });
                        let select_label = translate.t("LABEL.EXPLORER_CHANNEL_ORDER_SELECT_ROW");
                        html! {
                            <span class="row-cell-select" onclick={Callback::from(|event: MouseEvent| event.stop_propagation())}>
                                <Checkbox aria_label={Some(select_label)} checked={checked} onchange={onchange} />
                            </span>
                        }
                    }
                    Some(ChannelOrderColumn::Position) => {
                        let position = position_by_key.get(&key).map_or(0, |index| index + 1);
                        html! {
                            <span class={classes!("tp__channel-order-position", is_dimmed.then_some("tp__channel-order-row--dimmed"))}>
                                { position }
                            </span>
                        }
                    }
                    Some(ChannelOrderColumn::Channel) => {
                        html! {
                            <span class={classes!("tp__channel-order-name", is_dimmed.then_some("tp__channel-order-row--dimmed"))} title={row.title.clone()}>
                                { row.title.clone() }
                                {
                                    if row.savable {
                                        html! {}
                                    } else {
                                        html! { <small class="tp__channel-order-unsavable">{ " " }{ translate.t("LABEL.EXPLORER_CHANNEL_ORDER_NOT_SAVABLE") }</small> }
                                    }
                                }
                            </span>
                        }
                    }
                    Some(ChannelOrderColumn::Input) => {
                        html! {
                            <span class={classes!("tp__channel-order-input", is_dimmed.then_some("tp__channel-order-row--dimmed"))}>
                                { row.input_name.clone() }
                            </span>
                        }
                    }
                    None => html! {},
                }
            },
        )
    };

    let definition = {
        let page_rows: Vec<Rc<ChannelOrderRow>> =
            page_keys.iter().filter_map(|key| row_by_key.get(key).map(|index| Rc::clone(&rows[*index]))).collect();
        Rc::new(TableDefinition::<ChannelOrderRow> {
            table_id: "playlist.explorer.channel_order".into(),
            columns: Rc::new(ChannelOrderColumn::columns()),
            row_key: Callback::from(|(_index, row): (usize, Rc<ChannelOrderRow>)| row.key.clone().into()),
            items: Some(Rc::new(page_rows)),
            on_sort: Callback::noop(),
            render_header_cell,
            render_data_cell,
        })
    };

    let row_reorder = (!filter_active && !over_limit).then(|| TableRowReorder {
        row_attr: CHANNEL_ROW_ATTR,
        list_ref: reorder.list_ref.clone(),
        dragging_key: dragging_key.clone(),
        on_pointer_move: reorder.on_pointer_move.clone(),
        on_pointer_up: reorder.on_pointer_up.clone(),
        on_pointer_cancel: reorder.on_pointer_cancel.clone(),
    });

    let menu_items = match (*menu_key).clone() {
        Some(key) => {
            let block = if selection.contains(&key) { selection_block(&draft_order, &selection) } else { vec![key] };
            let can_top = move_block_to_top(&draft_order, &block).is_some();
            let can_bottom = move_block_to_bottom(&draft_order, &block).is_some();
            html! {
                <>
                    {
                        if can_top {
                            html! {
                                <MenuItem
                                    name="top"
                                    icon="ArrowUp"
                                    label={translate.t("LABEL.EXPLORER_CHANNEL_ORDER_MOVE_TOP")}
                                    onclick={&on_menu_select}
                                />
                            }
                        } else {
                            html! {}
                        }
                    }
                    {
                        if can_bottom {
                            html! {
                                <MenuItem
                                    name="bottom"
                                    icon="ArrowDown"
                                    label={translate.t("LABEL.EXPLORER_CHANNEL_ORDER_MOVE_BOTTOM")}
                                    onclick={&on_menu_select}
                                />
                            }
                        } else {
                            html! {}
                        }
                    }
                    <MenuItem
                        name="position"
                        icon="Sort"
                        label={translate.t("LABEL.EXPLORER_CHANNEL_ORDER_MOVE_TO_POSITION")}
                        onclick={&on_menu_select}
                    />
                </>
            }
        }
        None => html! {},
    };

    let on_close_menu = {
        let menu_key = menu_key.clone();
        let menu_anchor = menu_anchor.clone();
        Callback::from(move |()| {
            menu_key.set(None);
            menu_anchor.set(None);
        })
    };

    let on_position_change = {
        let position_value = position_value.clone();
        Callback::from(move |value: Option<i64>| position_value.set(value))
    };

    html! {
        <div ref={panel_ref.clone()} class="tp__channel-order-panel">
            <div class="tp__channel-order-head">
                <h2>{ translate.t("LABEL.EXPLORER_SORT_CHANNELS") }{ ": " }{ props.group.clone() }</h2>
                {
                    if over_limit {
                        html! {}
                    } else {
                        html! {
                            <div class="tp__channel-order-search">
                                <Input
                                    name="channel_order_search"
                                    placeholder={Some(translate.t("LABEL.EXPLORER_CHANNEL_ORDER_SEARCH"))}
                                    aria_label={Some(translate.t("LABEL.EXPLORER_CHANNEL_ORDER_SEARCH"))}
                                    value={(*search).clone()}
                                    disabled={busy}
                                    on_change={Some(on_search_change.clone())}
                                />
                            </div>
                        }
                    }
                }
            </div>
            {
                if over_limit {
                    html! {
                        <div class="tp__explorer-notice warning" role="status">
                            {
                                translate
                                    .t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_TOO_MANY")
                                    .replace("{max}", &MAX_CHANNEL_ORDER_ENTRIES.to_string())
                            }
                        </div>
                    }
                } else {
                    html! {}
                }
            }
            {
                if let Some(ref err) = *panel_error {
                    html! {
                        <div class="tp__explorer-notice warning" role="alert">{ err.clone() }</div>
                    }
                } else {
                    html! {}
                }
            }
            {
                if *unsavable_count > 0 && !over_limit {
                    html! {
                        <div class="tp__explorer-notice" role="status">
                            {
                                translate
                                    .t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_UNSAVABLE")
                                    .replace("{count}", &(*unsavable_count).to_string())
                            }
                        </div>
                    }
                } else {
                    html! {}
                }
            }
            {
                if !selection.is_empty() && !over_limit {
                    let count = selection.len();
                    html! {
                        <div class="tp__channel-order-toolbar">
                            <span class="tp__selection-count">
                                { format!("{} {}", count, translate.t("LABEL.EXPLORER_CHANNEL_ORDER_SELECTED")) }
                            </span>
                            <TextButton
                                name="top"
                                icon="ArrowUp"
                                title={translate.t("LABEL.EXPLORER_CHANNEL_ORDER_MOVE_TOP")}
                                disabled={busy}
                                onclick={move_selection_to.clone()}
                            />
                            <TextButton
                                name="bottom"
                                icon="ArrowDown"
                                title={translate.t("LABEL.EXPLORER_CHANNEL_ORDER_MOVE_BOTTOM")}
                                disabled={busy}
                                onclick={move_selection_to.clone()}
                            />
                            <NumberInput
                                name="channel_order_position"
                                label={Some(translate.t("LABEL.EXPLORER_CHANNEL_ORDER_POSITION"))}
                                value={*position_value}
                                min_i64={Some(1)}
                                max_i64={i64::try_from(draft_order.len()).ok()}
                                allow_empty_i64={true}
                                on_change={on_position_change.clone()}
                            />
                            <TextButton
                                name="channel_move_position"
                                title={translate.t("LABEL.EXPLORER_CHANNEL_ORDER_MOVE_TO_POSITION")}
                                disabled={busy || position_value.is_none()}
                                onclick={on_apply_position.clone()}
                            />
                        </div>
                    }
                } else {
                    html! {}
                }
            }
            {
                if over_limit {
                    html! {}
                } else {
                    html! {
                        <PagedTable<ChannelOrderRow>
                            definition={definition}
                            page={current_page}
                            page_size={*page_size}
                            total_items={total_visible as u64}
                            total_pages={total_pages}
                            has_prev={current_page > 1}
                            has_next={current_page < total_pages}
                            on_page_change={on_page_change.clone()}
                            on_page_size_change={on_page_size_change.clone()}
                            {row_reorder}
                        />
                    }
                }
            }
            <PopupMenu
                is_open={menu_key.is_some()}
                anchor_ref={(*menu_anchor).clone()}
                on_close={on_close_menu.clone()}
            >
                { menu_items }
            </PopupMenu>
            <div class="tp__dialog__toolbar tp__channel-order-footer">
                <div class="tp__dialog__toolbar-left">
                    <TextButton
                        class="secondary"
                        name="cancel_channel_order"
                        icon="Cancel"
                        title={translate.t("LABEL.CANCEL")}
                        disabled={*saving}
                        onclick={on_cancel.clone()}
                    />
                    {
                        if *saved_exists {
                            html! {
                                <TextButton
                                    class="secondary"
                                    name="reset_channel_order"
                                    icon="Delete"
                                    title={translate.t("LABEL.EXPLORER_CHANNEL_ORDER_RESET")}
                                    disabled={busy}
                                    onclick={on_reset.clone()}
                                />
                            }
                        } else {
                            html! {}
                        }
                    }
                </div>
                <div class="tp__dialog__toolbar-right">
                    {
                        if over_limit {
                            html! {}
                        } else {
                            html! {
                                <TextButton
                                    class="primary"
                                    name="save_channel_order"
                                    icon="Save"
                                    title={translate.t("LABEL.SAVE")}
                                    disabled={save_disabled}
                                    onclick={on_save.clone()}
                                />
                            }
                        }
                    }
                </div>
            </div>
        </div>
    }
}

#[cfg(test)]
#[path = "channel_order_panel.test.rs"]
mod tests;
