use crate::{
    app::components::{
        custom_dialog::CustomDialog,
        input::Input,
        playlist::explorer::{
            bulk_edit::patch_playlist_item_bulk,
            edit_panel::explorer_rating_source,
            identity::{item_override_id, BulkSavedRows, CatalogGeneration, Id},
            sort::{item_chno, sort_items, ExplorerSort},
        },
        Checkbox, DropDownOption, DropDownSelection, Select, TextButton,
    },
    hooks::{use_service_context, Services},
    i18n::use_translation,
};
use shared::model::{
    rewrite_value, BulkOpError, EpgProposalDto, EpgProposalRequestDto, EpgProposalsResponseDto, ImdbRatingSource,
    ItemOverride, ItemOverridePatch, ItemPatchDto, NameRewriteSpecDto, OverrideEntryDto, OverrideFieldOp,
    OverrideFileDto, OverrideItemKind, OverrideProvenanceDto, OverrideSaveRequest, OverrideScopeDto, Permission,
    UiPlaylistItem,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    future::Future,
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

pub fn kind_key(kind: OverrideItemKind) -> &'static str {
    match kind {
        OverrideItemKind::Live => "live",
        OverrideItemKind::Vod => "vod",
        OverrideItemKind::Series => "series",
    }
}

fn make_patch_dto(item: &UiPlaylistItem, patch: ItemOverridePatch) -> ItemPatchDto {
    ItemPatchDto {
        input: Some(item.input_name.to_string()),
        kind: OverrideItemKind::from(item.item_type),
        id: item_override_id(item).to_string(),
        patch,
        hint: Some(format!("{} / {}", item.group, item.title)),
    }
}

/// The selection in the explorer's current sort order, which numbering follows.
pub fn sorted_selection(
    items: &[Rc<UiPlaylistItem>],
    sort: Option<ExplorerSort>,
    desc: bool,
) -> Vec<Rc<UiPlaylistItem>> {
    let mut sorted = items.to_vec();
    if let Some(sort) = sort {
        sort_items(&mut sorted, sort, desc);
    }
    sorted
}

/// Channel numbers other (not selected) items already use, from the stored playlist metadata.
pub fn used_numbers(all_items: &[Rc<UiPlaylistItem>], selected_vids: &HashSet<u32>) -> BTreeSet<u32> {
    all_items
        .iter()
        .filter(|item| !selected_vids.contains(&item.virtual_id))
        .filter_map(|item| item_chno(item))
        .collect()
}

/// Whether a reused numbering plan is still free to apply. With
/// Skip used enabled, a planned number another row took since the
/// failed attempt must not be saved silently: the caller previews
/// a fresh plan instead.
pub fn numbering_reuse_still_free(
    numbers: &[u32],
    all_items: &[Rc<UiPlaylistItem>],
    selected_vids: &HashSet<u32>,
    skip_used: bool,
) -> bool {
    if !skip_used {
        return true;
    }
    let used = used_numbers(all_items, selected_vids);
    numbers.iter().all(|number| !used.contains(number))
}

/// One `chno` set patch per item, in the given (explorer sort) order.
pub fn build_numbering_patches(sorted_items: &[Rc<UiPlaylistItem>], numbers: &[u32]) -> Vec<ItemPatchDto> {
    sorted_items
        .iter()
        .zip(numbers)
        .map(|(item, number)| {
            let patch = ItemOverridePatch { chno: Some(OverrideFieldOp::Set(*number)), ..Default::default() };
            make_patch_dto(item, patch)
        })
        .collect()
}

/// One rewritten item: index into the selection plus the per-item patch to write.
#[derive(Debug, Clone, PartialEq)]
pub struct RewriteApplyItem {
    pub index: usize,
    pub patch: ItemOverridePatch,
}

/// The value a rewrite starts from for one field: the same
/// scope-effective layers the server verification resolves
/// (target scope: target layer, processed fields, input layer,
/// provider; input scope: input layer, provider), falling back
/// to the displayed catalog value without provenance.
pub fn rewrite_scope_base(
    item: &UiPlaylistItem,
    scope: OverrideScopeDto,
    provenance: Option<&OverrideProvenanceDto>,
    field: &str,
) -> String {
    let displayed = if field == "title" { item.title.to_string() } else { item.name.to_string() };
    let Some(provenance) = provenance else { return displayed };
    let layer_value = |layer: &Option<BTreeMap<String, serde_json::Value>>| {
        layer.as_ref().and_then(|map| map.get(field)).and_then(serde_json::Value::as_str).map(str::to_string)
    };
    let dto_value = |fields: &shared::model::ItemFieldsDto| {
        if field == "title" {
            fields.title.clone()
        } else {
            fields.name.clone()
        }
    };
    let resolved = match scope {
        OverrideScopeDto::Target => layer_value(&provenance.target_override)
            .or_else(|| provenance.processed.as_ref().map(dto_value))
            .or_else(|| layer_value(&provenance.input_override))
            .or_else(|| provenance.provider.as_ref().map(dto_value)),
        OverrideScopeDto::Input => {
            layer_value(&provenance.input_override).or_else(|| provenance.provider.as_ref().map(dto_value))
        }
    };
    resolved.unwrap_or(displayed)
}

/// Preview pairs of one rewrite patch: one `(field, before, after)`
/// per field the patch sets, each read from that same field, so a
/// name-only patch previews the name change and a patch changing
/// both fields previews both.
pub fn rewrite_preview_pairs(
    item: &UiPlaylistItem,
    scope: OverrideScopeDto,
    provenance: Option<&OverrideProvenanceDto>,
    patch: &ItemOverridePatch,
) -> Vec<(&'static str, String, String)> {
    let mut pairs = Vec::new();
    for field in ["title", "name"] {
        let op = if field == "title" { &patch.title } else { &patch.name };
        if let Some(OverrideFieldOp::Set(after)) = op {
            let before = rewrite_scope_base(item, scope, provenance, field);
            if after != &before {
                pairs.push((field, before, after.clone()));
            }
        }
    }
    pairs
}

/// Rewrites the selection preview-side: live items rewrite `name`, VOD and series rewrite
/// `title` and `name` (the fields the single-item editor edits). Items whose result is empty
/// land in the skipped list by display title and get no patch. Every rewrite starts from
/// the scope-effective base of the aligned provenance entry
/// (see [`rewrite_scope_base`]), so the preview shows the value
/// server verification expects for the selected scope.
pub fn build_rewrite_patches_scoped(
    items: &[Rc<UiPlaylistItem>],
    spec: &NameRewriteSpecDto,
    scope: OverrideScopeDto,
    provenances: &[Option<OverrideProvenanceDto>],
) -> Result<(Vec<RewriteApplyItem>, Vec<String>), BulkOpError> {
    let compiled = spec.compile_regex()?;
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let display = if item.title.is_empty() { item.name.to_string() } else { item.title.to_string() };
        let provenance = provenances.get(index).and_then(|entry| entry.as_ref());
        let kind = OverrideItemKind::from(item.item_type);
        let mut patch = ItemOverridePatch::default();
        let mut ok = true;
        // A field whose rewrite lands on its base value gets no
        // override at all; name and title compare independently.
        // An empty result still rejects the whole item.
        match kind {
            OverrideItemKind::Live => {
                let base = rewrite_scope_base(item, scope, provenance, "name");
                match rewrite_value(&base, spec, compiled.as_ref()) {
                    Ok(value) => {
                        if value != base {
                            patch.name = Some(OverrideFieldOp::Set(value));
                        }
                    }
                    Err(_) => ok = false,
                }
            }
            OverrideItemKind::Vod | OverrideItemKind::Series => {
                let title_base = rewrite_scope_base(item, scope, provenance, "title");
                match rewrite_value(&title_base, spec, compiled.as_ref()) {
                    Ok(value) => {
                        if value != title_base {
                            patch.title = Some(OverrideFieldOp::Set(value));
                        }
                    }
                    Err(_) => ok = false,
                }
                if ok {
                    let name_base = rewrite_scope_base(item, scope, provenance, "name");
                    match rewrite_value(&name_base, spec, compiled.as_ref()) {
                        Ok(value) => {
                            if value != name_base {
                                patch.name = Some(OverrideFieldOp::Set(value));
                            }
                        }
                        Err(_) => ok = false,
                    }
                }
            }
        }
        if !ok {
            skipped.push(display);
        } else if patch.name.is_some() || patch.title.is_some() {
            applied.push(RewriteApplyItem { index, patch });
        }
    }
    Ok((applied, skipped))
}

/// Realigns provenances fetched for `full_items` to a subset
/// (a retry keeps only the failed items) by override identity.
/// A subset item without a fetched provenance maps to none and
/// falls back to its displayed value.
pub fn align_provenances(
    full_items: &[Rc<UiPlaylistItem>],
    full_provenances: &[Option<OverrideProvenanceDto>],
    subset: &[Rc<UiPlaylistItem>],
) -> Vec<Option<OverrideProvenanceDto>> {
    let by_key: HashMap<(String, OverrideItemKind, String), Option<OverrideProvenanceDto>> = full_items
        .iter()
        .zip(full_provenances.iter())
        .map(|(item, provenance)| (item_override_key(item), provenance.clone()))
        .collect();
    subset.iter().map(|item| by_key.get(&item_override_key(item)).cloned().flatten()).collect()
}

/// The full override identity of one catalog item: its parent
/// input, its kind, and its override id. Override ids repeat
/// across inputs, so the id alone never identifies an item.
pub fn item_override_key(item: &UiPlaylistItem) -> (String, OverrideItemKind, String) {
    (item.input_name.to_string(), OverrideItemKind::from(item.item_type), item_override_id(item).to_string())
}

/// Whether one patch addresses exactly this item.
fn patch_matches_item(patch: &ItemPatchDto, item: &UiPlaylistItem) -> bool {
    patch.input.as_deref() == Some(item.input_name.as_ref())
        && patch.kind == OverrideItemKind::from(item.item_type)
        && patch.id == item_override_id(item)
}

/// EPG patches for the accepted proposals. Each accepted flag
/// belongs to the proposal at its own index; a proposal applies
/// only to the item with the same input, kind, and id, never by
/// position.
pub fn build_epg_patches(
    items: &[Rc<UiPlaylistItem>],
    proposals: &[EpgProposalDto],
    accepted: &[bool],
) -> Vec<ItemPatchDto> {
    let by_key: HashMap<(String, OverrideItemKind, String), (bool, &EpgProposalDto)> = proposals
        .iter()
        .zip(accepted.iter())
        .map(|(proposal, is_accepted)| {
            ((proposal.input.clone(), proposal.kind, proposal.id.clone()), (*is_accepted, proposal))
        })
        .collect();
    items
        .iter()
        .filter_map(|item| {
            let (is_accepted, proposal) = by_key.get(&item_override_key(item))?;
            if !is_accepted {
                return None;
            }
            let epg_id = proposal.epg_channel_id.as_ref()?;
            let patch =
                ItemOverridePatch { epg_channel_id: Some(OverrideFieldOp::Set(epg_id.clone())), ..Default::default() };
            Some(make_patch_dto(item, patch))
        })
        .collect()
}

/// Hide or show patches for the whole selection.
pub fn build_hidden_patches(items: &[Rc<UiPlaylistItem>], hidden: bool) -> Vec<ItemPatchDto> {
    items
        .iter()
        .map(|item| {
            let patch = ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(hidden)), ..Default::default() };
            make_patch_dto(item, patch)
        })
        .collect()
}

/// Virtual ids from `anchor` to `target` inclusive, in list order; empty when either is absent.
pub fn range_vids(ordered: &[u32], anchor: u32, target: u32) -> Vec<u32> {
    let (Some(start), Some(end)) =
        (ordered.iter().position(|vid| *vid == anchor), ordered.iter().position(|vid| *vid == target))
    else {
        return Vec::new();
    };
    let (lo, hi) = if start <= end { (start, end) } else { (end, start) };
    ordered[lo..=hi].to_vec()
}

/// Virtual ids of every item in `group`.
pub fn group_vids(items: &[Rc<UiPlaylistItem>], group: &str) -> Vec<u32> {
    items.iter().filter(|item| item.group.as_ref() == group).map(|item| item.virtual_id).collect()
}

/// The override keys whose stored entry hides the item, under
/// the parent input of the file they came from (entries of a
/// target file carry their own parent input).
/// Every input name that shares one effective (parent) identity:
/// the parent itself and its aliases. An entry scoped to any member
/// hides the item under every member name, so it matches restored
/// rows under their resolved parent input as well as runtime rows.
fn hidden_input_class(classes: &HashMap<String, Vec<String>>, name: &str) -> Vec<String> {
    classes.get(name).cloned().unwrap_or_else(|| vec![name.to_string()])
}

/// The parent input of `name`: the first member of its identity
/// class, or the name itself when it has no class.
pub fn resolved_parent_input(classes: &HashMap<String, Vec<String>>, name: &str) -> String {
    classes
        .get(name)
        .and_then(|class| class.first())
        .filter(|parent| !parent.is_empty())
        .cloned()
        .unwrap_or_else(|| name.to_string())
}

/// Maps every input name (parent or alias) to its full identity
/// class, parent first. Override files store the parent name while
/// catalog rows loaded through an alias carry the alias name, so
/// every lookup by input name must try the whole class.
pub fn input_identity_classes(sources: Option<&shared::model::SourcesConfigDto>) -> HashMap<String, Vec<String>> {
    let mut classes = HashMap::new();
    let Some(sources) = sources else { return classes };
    for input in &sources.inputs {
        let mut class = vec![input.name.to_string()];
        if let Some(aliases) = &input.aliases {
            class.extend(aliases.iter().map(|alias| alias.name.to_string()));
        }
        for member in &class {
            classes.insert(member.clone(), class.clone());
        }
    }
    classes
}

pub fn hidden_item_keys(
    entries: &[OverrideEntryDto],
    parent_input: &str,
    classes: &HashMap<String, Vec<String>>,
) -> HashSet<(String, OverrideItemKind, String)> {
    let mut keys = HashSet::new();
    for entry in entries.iter().filter(|entry| entry.fields.get("hidden") == Some(&serde_json::Value::Bool(true))) {
        let base = entry.input.clone().unwrap_or_else(|| parent_input.to_string());
        for member in hidden_input_class(classes, &base) {
            keys.insert((member, entry.kind, entry.id.clone()));
        }
    }
    keys
}

/// Overlays one override file on the hidden keys collected from
/// the input files: the target layer wins, so an explicit
/// `false` or a clear unhides again and `true` hides. Entries
/// without a `hidden` field keep the input state. Mirrors the
/// backend precedence in `effective_hidden`.
pub fn apply_hidden_overlay(
    keys: &mut HashSet<(String, OverrideItemKind, String)>,
    entries: &[OverrideEntryDto],
    parent_input: &str,
    classes: &HashMap<String, Vec<String>>,
) {
    // The backend resolves one effective entry per input, kind, and
    // id (the last matching target entry wins whole-entry): only
    // that entry's hidden field applies, and when it omits the
    // field the input-layer value stands.
    let mut effective: HashMap<(String, OverrideItemKind, String), &OverrideEntryDto> = HashMap::new();
    for entry in entries {
        // Empty entries are pruned server-side before the later
        // section wins, so one never shadows an earlier entry.
        if entry.fields.is_empty() {
            continue;
        }
        let base = entry.input.clone().unwrap_or_else(|| parent_input.to_string());
        for member in hidden_input_class(classes, &base) {
            effective.insert((member, entry.kind, entry.id.clone()), entry);
        }
    }
    for (key, entry) in effective {
        match entry.fields.get("hidden") {
            Some(serde_json::Value::Bool(true)) => {
                keys.insert(key);
            }
            Some(serde_json::Value::Bool(false) | serde_json::Value::Null) => {
                keys.remove(&key);
            }
            _ => {}
        }
    }
}

/// What a bulk save emits for the undo snapshot: `Some(Some(..))`
/// installs the captured patches, `Some(None)` clears the
/// previous snapshot after a failed capture, and `None` emits
/// nothing (no save landed, so the previous snapshot still
/// describes the stored state).
pub fn undo_after_save(captured: Option<Vec<ItemPatchDto>>, any_saved: bool) -> Option<Option<Vec<ItemPatchDto>>> {
    if !any_saved {
        return None;
    }
    Some(captured)
}

fn previous_op<T>(value: Option<&serde_json::Value>) -> OverrideFieldOp<T>
where
    T: serde::de::DeserializeOwned,
{
    match value {
        None => OverrideFieldOp::Reset,
        Some(serde_json::Value::Null) => OverrideFieldOp::Clear,
        Some(stored) => serde_json::from_value(stored.clone()).map_or(OverrideFieldOp::Reset, OverrideFieldOp::Set),
    }
}

/// The patch that restores the stored state for every field `patch` touches:
/// a stored value becomes `Set`, a stored clear becomes `Clear`, no stored value becomes `Reset`.
pub fn previous_patch_from_entry(
    fields: &BTreeMap<String, serde_json::Value>,
    patch: &ItemOverridePatch,
) -> ItemOverridePatch {
    let mut previous = ItemOverridePatch::default();
    let Ok(serialized) = serde_json::to_value(patch) else {
        return previous;
    };
    let Some(touched) = serialized.as_object() else {
        return previous;
    };
    let get = |field: &str| fields.get(field);
    for field in touched.keys() {
        match field.as_str() {
            "name" => previous.name = Some(previous_op(get("name"))),
            "title" => previous.title = Some(previous_op(get("title"))),
            "group" => previous.group = Some(previous_op(get("group"))),
            "logo" => previous.logo = Some(previous_op(get("logo"))),
            "logo_small" => previous.logo_small = Some(previous_op(get("logo_small"))),
            "epg_channel_id" => previous.epg_channel_id = Some(previous_op(get("epg_channel_id"))),
            "genre" => previous.genre = Some(previous_op(get("genre"))),
            "plot" => previous.plot = Some(previous_op(get("plot"))),
            "cast" => previous.cast = Some(previous_op(get("cast"))),
            "director" => previous.director = Some(previous_op(get("director"))),
            "release_date" => previous.release_date = Some(previous_op(get("release_date"))),
            "parent_code" => previous.parent_code = Some(previous_op(get("parent_code"))),
            "audio_track" => previous.audio_track = Some(previous_op(get("audio_track"))),
            "time_shift" => previous.time_shift = Some(previous_op(get("time_shift"))),
            "rec" => previous.rec = Some(previous_op(get("rec"))),
            "chno" => previous.chno = Some(previous_op(get("chno"))),
            "catchup" => previous.catchup = Some(previous_op(get("catchup"))),
            "tmdb" => previous.tmdb = Some(previous_op(get("tmdb"))),
            "rating" => previous.rating = Some(previous_op(get("rating"))),
            "hidden" => previous.hidden = Some(previous_op(get("hidden"))),
            _ => {}
        }
    }
    previous
}

/// Outcome of saving one or more override files.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SavePatchSetsOutcome {
    pub succeeded_inputs: HashSet<String>,
    pub target_saved: bool,
    pub saved_revisions: HashMap<String, String>,
    /// Save error per file name: the target name in Target scope, the
    /// resolved parent input in Input scope.
    pub errors_by_file: BTreeMap<String, String>,
}

impl SavePatchSetsOutcome {
    #[must_use]
    pub fn any_saved(&self) -> bool { self.target_saved || !self.succeeded_inputs.is_empty() }

    #[must_use]
    pub fn first_error(&self) -> Option<&str> { self.errors_by_file.values().next().map(String::as_str) }

    /// Returns the error of the first patch whose file has one, so a
    /// settled file does not lend its error to the files still remaining.
    #[must_use]
    pub fn error_for_patches(
        &self,
        scope: OverrideScopeDto,
        target_name: Option<&str>,
        classes: &HashMap<String, Vec<String>>,
        patches: &[ItemPatchDto],
    ) -> Option<String> {
        patches.iter().find_map(|patch| {
            let file = match scope {
                OverrideScopeDto::Target => target_name.unwrap_or_default().to_string(),
                OverrideScopeDto::Input => resolved_parent_input(classes, patch.input.as_deref().unwrap_or_default()),
            };
            self.errors_by_file.get(&file).cloned()
        })
    }

    #[must_use]
    pub fn filter_patches(&self, scope: OverrideScopeDto, patches: &[ItemPatchDto]) -> Vec<ItemPatchDto> {
        match scope {
            OverrideScopeDto::Target => {
                if self.target_saved {
                    patches.to_vec()
                } else {
                    Vec::new()
                }
            }
            OverrideScopeDto::Input => patches
                .iter()
                .filter(|patch| patch.input.as_deref().is_some_and(|input| self.succeeded_inputs.contains(input)))
                .cloned()
                .collect(),
        }
    }

    #[must_use]
    pub fn remaining_patches(&self, scope: OverrideScopeDto, patches: &[ItemPatchDto]) -> Vec<ItemPatchDto> {
        match scope {
            OverrideScopeDto::Target => {
                if self.target_saved {
                    Vec::new()
                } else {
                    patches.to_vec()
                }
            }
            OverrideScopeDto::Input => patches
                .iter()
                .filter(|patch| !patch.input.as_deref().is_some_and(|input| self.succeeded_inputs.contains(input)))
                .cloned()
                .collect(),
        }
    }
}

/// Pre-save undo payload: restore patches paired with the post-save file revisions
/// that must still match when Undo runs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UndoCapturePayload {
    pub patches: Vec<ItemPatchDto>,
    pub revisions: HashMap<String, String>,
}

/// Generation-fenced undo emission from a bulk save tool or the bulk edit panel.
#[derive(Debug, Clone, PartialEq)]
pub struct BulkUndoEmission {
    pub generation: CatalogGeneration,
    pub scope: OverrideScopeDto,
    pub target_name: Option<String>,
    /// Save-start sequence from the counter shared by the bulk
    /// edit panel and the bulk tools: an older save finishing
    /// after a newer one must not replace its undo snapshot.
    pub seq: u64,
    /// `Some(payload)` installs a new undo snapshot; `None` clears any stale snapshot
    /// after a save succeeded without a valid pre-save capture.
    pub payload: Option<UndoCapturePayload>,
}

pub fn reconcile_bulk_apply_outcome(
    scope: OverrideScopeDto,
    patches: &[ItemPatchDto],
    captured_undo: Option<Vec<ItemPatchDto>>,
    outcome: &SavePatchSetsOutcome,
) -> (Vec<ItemPatchDto>, Option<Option<UndoCapturePayload>>, Option<String>) {
    let any_saved = outcome.any_saved();
    let saved = outcome.filter_patches(scope, patches);
    let undo_emission = match undo_after_save(captured_undo, any_saved) {
        Some(Some(undo)) => {
            let filtered = outcome.filter_patches(scope, &undo);
            if filtered.is_empty() {
                None
            } else {
                Some(Some(UndoCapturePayload { patches: filtered, revisions: outcome.saved_revisions.clone() }))
            }
        }
        Some(None) => Some(None),
        None => None,
    };
    (saved, undo_emission, outcome.first_error().map(str::to_string))
}

pub fn resolve_save_revision<'a>(captured_revisions: &'a HashMap<String, String>, file_name: &str) -> Option<&'a str> {
    captured_revisions.get(file_name).map(String::as_str)
}

/// Whether `patch` touches any field copied onto `UiPlaylistItem` by local patching.
#[must_use]
pub fn patch_touches_visible_item_fields(patch: &ItemOverridePatch) -> bool {
    patch.name.is_some()
        || patch.title.is_some()
        || patch.group.is_some()
        || patch.logo.is_some()
        || patch.epg_channel_id.is_some()
        || patch.rating.is_some()
        || patch.chno.is_some()
}

pub type OverrideEntryFieldMap = HashMap<(String, OverrideItemKind, String), BTreeMap<String, serde_json::Value>>;

pub(crate) fn patch_needs_reset_provenance(patch: &ItemOverridePatch) -> bool {
    let is_reset = |op: Option<&OverrideFieldOp<String>>| matches!(op, Some(OverrideFieldOp::Reset));
    is_reset(patch.name.as_ref())
        || is_reset(patch.title.as_ref())
        || is_reset(patch.group.as_ref())
        || is_reset(patch.logo.as_ref())
        || is_reset(patch.epg_channel_id.as_ref())
        || matches!(patch.rating, Some(OverrideFieldOp::Reset))
        || matches!(patch.chno, Some(OverrideFieldOp::Reset))
}

/// Whether local patching for `item` still needs `get_override_item` to fetch the provider record.
/// Only `Reset` on a field not already covered by `target_override` (input scope) or `input_override`
/// (target scope) needs it; `Set` and `Clear` patches derive everything from the override files.
pub fn item_needs_provider_provenance(
    patch: &ItemOverridePatch,
    scope: OverrideScopeDto,
    target_id: Option<u16>,
    provenance: Option<&OverrideProvenanceDto>,
) -> bool {
    if !patch_needs_reset_provenance(patch) {
        return false;
    }
    let layer_map = match scope {
        OverrideScopeDto::Input => {
            if target_id.is_none() {
                None
            } else {
                provenance.and_then(|p| p.target_override.as_ref())
            }
        }
        OverrideScopeDto::Target => provenance.and_then(|p| p.input_override.as_ref()),
    };
    let field_uncovered =
        |is_reset: bool, field: &str| is_reset && !layer_map.is_some_and(|map| map.contains_key(field));
    field_uncovered(matches!(patch.name, Some(OverrideFieldOp::Reset)), "name")
        || field_uncovered(matches!(patch.title, Some(OverrideFieldOp::Reset)), "title")
        || field_uncovered(matches!(patch.group, Some(OverrideFieldOp::Reset)), "group")
        || field_uncovered(matches!(patch.logo, Some(OverrideFieldOp::Reset)), "logo")
        || field_uncovered(matches!(patch.epg_channel_id, Some(OverrideFieldOp::Reset)), "epg_channel_id")
        || field_uncovered(matches!(patch.rating, Some(OverrideFieldOp::Reset)), "rating")
        || field_uncovered(matches!(patch.chno, Some(OverrideFieldOp::Reset)), "chno")
}

/// Builds per-item entry lookup from one override file, keyed by
/// the resolved parent input. Entries arrive in file order, so a
/// later section that normalizes to the same parent overwrites an
/// earlier one: the map holds the effective (winning) entry.
pub fn entry_fields_map(
    entries: &[OverrideEntryDto],
    fallback_input: &str,
    classes: &HashMap<String, Vec<String>>,
) -> OverrideEntryFieldMap {
    let mut map = OverrideEntryFieldMap::new();
    for entry in entries {
        // Empty entries are pruned server-side before the later
        // section wins, so one never shadows an earlier entry.
        if entry.fields.is_empty() {
            continue;
        }
        let section = entry.input.as_deref().unwrap_or(fallback_input);
        let parent = resolved_parent_input(classes, section);
        map.insert((parent, entry.kind, entry.id.clone()), entry.fields.clone());
    }
    map
}

/// The stored fields of `item` in one override-file map. The item
/// carries its runtime input name (an alias for alias-loaded rows)
/// while the file stores the parent name, so the lookup tries the
/// whole identity class of the item name.
fn entry_for_item(
    map: &OverrideEntryFieldMap,
    item: &UiPlaylistItem,
    classes: &HashMap<String, Vec<String>>,
) -> Option<BTreeMap<String, serde_json::Value>> {
    let (input, kind, id) = item_override_key(item);
    map.get(&(resolved_parent_input(classes, &input), kind, id)).cloned()
}

/// Builds file-derived provenance for `item` without per-item server round trips.
#[must_use]
pub fn provenance_from_override_files(
    scope: OverrideScopeDto,
    target_entries: Option<&OverrideEntryFieldMap>,
    input_entries: Option<&OverrideEntryFieldMap>,
    item: &UiPlaylistItem,
    classes: &HashMap<String, Vec<String>>,
) -> Option<OverrideProvenanceDto> {
    let target_override = if scope == OverrideScopeDto::Input {
        target_entries.and_then(|map| entry_for_item(map, item, classes))
    } else {
        None
    };
    let input_override = if scope == OverrideScopeDto::Target {
        input_entries.and_then(|map| entry_for_item(map, item, classes))
    } else {
        None
    };
    if target_override.is_none() && input_override.is_none() {
        return None;
    }
    Some(OverrideProvenanceDto {
        provider: None,
        input_override,
        target_override,
        processed: None,
        pending_per_target: Vec::new(),
        ambiguous: false,
        override_layers_unreadable: false,
    })
}

const BULK_FETCH_CONCURRENCY: usize = 12;

pub type CachedOverrideEntries = HashMap<(OverrideScopeDto, String), Vec<OverrideEntryDto>>;

/// Pre-save snapshot together with the captured file revisions and raw file entries.
#[derive(Debug, Clone, Default)]
pub struct CapturedUndo {
    pub patches: Vec<ItemPatchDto>,
    pub revisions: HashMap<String, String>,
    pub entries_by_file: CachedOverrideEntries,
}

/// Outcome of applying a bulk operation locally after server saves.
#[derive(Debug, Clone, Default)]
pub struct ApplyBulkResult {
    pub patched: Vec<UiPlaylistItem>,
    pub saved_patches: Vec<ItemPatchDto>,
    pub remaining_patches: Vec<ItemPatchDto>,
    pub undo_emission: Option<Option<UndoCapturePayload>>,
    /// Restore patches captured before this save attempt, before any
    /// outcome filtering. A retry reuses them as its undo baseline:
    /// a write whose response was lost after commit must not capture
    /// the already-edited values as the restore point.
    pub captured_patches: Option<Vec<ItemPatchDto>>,
    pub error: Option<String>,
    pub warning: Option<String>,
}

/// Outcome of running an undo snapshot.
#[derive(Debug, Clone, Default)]
pub struct ApplyUndoOutcome {
    pub patched: Vec<UiPlaylistItem>,
    pub remaining_patches: Vec<ItemPatchDto>,
    pub error: Option<String>,
}

/// One undo level: the patches that restore the state before the last bulk operation,
/// bound to the post-save file revisions so Undo rejects intervening edits.
#[derive(Debug, Clone, PartialEq)]
pub struct UndoSnapshot {
    pub id: u64,
    pub scope: OverrideScopeDto,
    pub target_name: Option<String>,
    pub patches: Vec<ItemPatchDto>,
    pub revisions: HashMap<String, String>,
}

/// Returns the error description when an override file DTO carries a parse or schema error.
pub(crate) fn override_file_dto_error(file: &OverrideFileDto) -> Option<String> {
    if let Some(ref parse_err) = file.parse_error {
        Some(parse_err.clone())
    } else {
        file.schema_error.map(|version| format!("Unsupported override schema version: {version}"))
    }
}

/// The stored fields of the wanted entries of one override file, keyed like the undo lookup.
/// Entries outside `wanted` never enter the map, so a large override file is not cloned whole
/// into the undo snapshot.
fn collect_wanted_entries(
    entries: &[OverrideEntryDto],
    key_name: &str,
    wanted: &HashSet<(String, &'static str, String)>,
    classes: &HashMap<String, Vec<String>>,
    out: &mut HashMap<(String, &'static str, String), BTreeMap<String, serde_json::Value>>,
) {
    // Sections normalize to their parent and the later section in
    // file order wins whole-entry, so insertion overwrites an
    // earlier section of the same parent: the map ends with the
    // effective entry a save changes.
    for entry in entries {
        // Empty entries never shadow an earlier entry, matching
        // the server-side prune before the later section wins.
        if entry.fields.is_empty() {
            continue;
        }
        let section = entry.input.as_deref().unwrap_or(key_name);
        let key = (resolved_parent_input(classes, section), kind_key(entry.kind), entry.id.clone());
        if wanted.contains(&key) {
            out.insert(key, entry.fields.clone());
        }
    }
}

/// The stored fields of the entry `patch` restores from: the
/// effective entry of the patch input identity class, which the
/// capture keyed by resolved parent with the later section winning.
fn undo_stored_fields<'a>(
    entries: &'a HashMap<(String, &'static str, String), BTreeMap<String, serde_json::Value>>,
    patch: &ItemPatchDto,
    classes: &HashMap<String, Vec<String>>,
) -> Option<&'a BTreeMap<String, serde_json::Value>> {
    let parent = resolved_parent_input(classes, patch.input.as_deref().unwrap_or_default());
    entries.get(&(parent, kind_key(patch.kind), patch.id.clone()))
}

/// The wanted entries of one override file under the expanded identity classes, in file order.
/// Only these entries travel into the undo snapshot and the provenance cache.
fn filter_wanted_entries(
    entries: &[OverrideEntryDto],
    key_name: &str,
    wanted: &HashSet<(String, &'static str, String)>,
    classes: &HashMap<String, Vec<String>>,
) -> Vec<OverrideEntryDto> {
    entries
        .iter()
        .filter(|entry| {
            let section = entry.input.as_deref().unwrap_or(key_name);
            let parent = resolved_parent_input(classes, section);
            wanted.contains(&(parent, kind_key(entry.kind), entry.id.clone()))
        })
        .cloned()
        .collect()
}

/// Reads the current override files and builds the restore patches, captured revisions, and
/// file entries for `patches`. A failed read fails the whole capture: guessing the previous
/// state from an empty file would turn every existing override into a reset on undo.
pub async fn capture_undo_state(
    services: &Services,
    scope: OverrideScopeDto,
    target_name: Option<&str>,
    patches: &[ItemPatchDto],
    classes: &HashMap<String, Vec<String>>,
) -> Result<CapturedUndo, String> {
    let mut entries: HashMap<(String, &'static str, String), BTreeMap<String, serde_json::Value>> = HashMap::new();
    let mut revisions: HashMap<String, String> = HashMap::new();
    let mut entries_by_file: CachedOverrideEntries = HashMap::new();
    let mut files: Vec<(String, OverrideScopeDto, String)> = Vec::new();
    match scope {
        OverrideScopeDto::Target => {
            if let Some(name) = target_name {
                files.push((name.to_string(), OverrideScopeDto::Target, name.to_string()));
            }
        }
        OverrideScopeDto::Input => {
            // Parent and alias rows share one override file, so the
            // file is fetched once under the parent name.
            let mut seen = HashSet::new();
            for patch in patches {
                if let Some(input) = patch.input.as_deref() {
                    let parent = resolved_parent_input(classes, input);
                    if seen.insert(parent.clone()) {
                        files.push((parent.clone(), OverrideScopeDto::Input, parent));
                    }
                }
            }
        }
    }
    // Patches name the runtime input (an alias for alias-loaded items) while stored
    // entries carry section names, so the wanted set is keyed by the resolved parent.
    let mut wanted: HashSet<(String, &'static str, String)> = HashSet::new();
    for patch in patches {
        let parent = resolved_parent_input(classes, patch.input.as_deref().unwrap_or_default());
        wanted.insert((parent, kind_key(patch.kind), patch.id.clone()));
    }
    for (key_name, file_scope, file_name) in files {
        match services.playlist.get_overrides(file_scope, &file_name).await {
            Ok(Some(file)) => {
                if let Some(err) = override_file_dto_error(&file) {
                    return Err(err);
                }
                revisions.insert(file_name.clone(), file.revision);
                collect_wanted_entries(&file.entries, &key_name, &wanted, classes, &mut entries);
                let kept = filter_wanted_entries(&file.entries, &key_name, &wanted, classes);
                entries_by_file.insert((file_scope, file_name), kept);
            }
            Ok(None) => {
                revisions.insert(file_name, String::new());
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    let restore_patches = patches
        .iter()
        .map(|patch| {
            let fields = undo_stored_fields(&entries, patch, classes);
            let restore = match fields {
                Some(fields) => previous_patch_from_entry(fields, &patch.patch),
                None => previous_patch_from_entry(&BTreeMap::new(), &patch.patch),
            };
            ItemPatchDto {
                input: patch.input.clone(),
                kind: patch.kind,
                id: patch.id.clone(),
                patch: restore,
                hint: patch.hint.clone(),
            }
        })
        .collect();
    Ok(CapturedUndo { patches: restore_patches, revisions, entries_by_file })
}

/// Saves per-item patches through the existing override endpoint (input scope is split per
/// parent input file; target scope is one request). Continues across all inputs on partial
/// failures and uses `known_revisions` when present so concurrent edits trigger a conflict.
pub async fn save_patch_sets(
    services: &Services,
    scope: OverrideScopeDto,
    target_name: Option<&str>,
    patches: Vec<ItemPatchDto>,
    rewrite: Option<NameRewriteSpecDto>,
    known_revisions: &HashMap<String, String>,
    classes: &HashMap<String, Vec<String>>,
) -> SavePatchSetsOutcome {
    save_patch_sets_with(
        scope,
        target_name,
        patches,
        rewrite,
        known_revisions,
        false,
        classes,
        |file_scope, file_name| async move {
            services.playlist.get_overrides(file_scope, &file_name).await.map_err(|err| err.to_string())
        },
        |request| async move { save_one(services, &request).await },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn save_patch_sets_with<FOv, FutOv, FSave, FutSave>(
    scope: OverrideScopeDto,
    target_name: Option<&str>,
    patches: Vec<ItemPatchDto>,
    rewrite: Option<NameRewriteSpecDto>,
    known_revisions: &HashMap<String, String>,
    require_known_revision: bool,
    classes: &HashMap<String, Vec<String>>,
    fetch_overrides: FOv,
    save_request: FSave,
) -> SavePatchSetsOutcome
where
    FOv: Fn(OverrideScopeDto, String) -> FutOv,
    FutOv: Future<Output = Result<Option<OverrideFileDto>, String>>,
    FSave: Fn(OverrideSaveRequest) -> FutSave,
    FutSave: Future<Output = Result<String, String>>,
{
    let mut outcome = SavePatchSetsOutcome::default();
    match scope {
        OverrideScopeDto::Target => {
            let name = target_name.unwrap_or_default().to_string();
            let revision = if let Some(rev) = resolve_save_revision(known_revisions, &name) {
                rev.to_string()
            } else if require_known_revision {
                outcome.errors_by_file.insert(name.clone(), "MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string());
                return outcome;
            } else {
                match fetch_overrides(OverrideScopeDto::Target, name.clone()).await {
                    Ok(Some(file)) => {
                        if let Some(err) = override_file_dto_error(&file) {
                            outcome.errors_by_file.insert(name.clone(), err);
                            return outcome;
                        }
                        file.revision
                    }
                    Ok(None) => String::new(),
                    Err(err) => {
                        outcome.errors_by_file.insert(name.clone(), err);
                        return outcome;
                    }
                }
            };
            let request = OverrideSaveRequest { scope, name: name.clone(), base_revision: revision, patches, rewrite };
            match save_request(request).await {
                Ok(committed_rev) => {
                    outcome.target_saved = true;
                    outcome.saved_revisions.insert(name, committed_rev);
                }
                Err(err) => {
                    outcome.errors_by_file.insert(name, err);
                }
            }
        }
        OverrideScopeDto::Input => {
            // Patches carry the runtime input name (an alias for
            // alias-loaded rows); parent and alias belong to one
            // file, so the save groups by the resolved parent and
            // sends one request per file.
            let mut grouped: BTreeMap<String, Vec<ItemPatchDto>> = BTreeMap::new();
            for patch in patches {
                let parent = resolved_parent_input(classes, patch.input.as_deref().unwrap_or_default());
                grouped.entry(parent).or_default().push(patch);
            }
            for (input_name, group) in grouped {
                let revision = if let Some(rev) = resolve_save_revision(known_revisions, &input_name) {
                    rev.to_string()
                } else if require_known_revision {
                    outcome
                        .errors_by_file
                        .insert(input_name.clone(), "MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string());
                    continue;
                } else {
                    match fetch_overrides(OverrideScopeDto::Input, input_name.clone()).await {
                        Ok(Some(file)) => {
                            if let Some(err) = override_file_dto_error(&file) {
                                outcome.errors_by_file.insert(input_name.clone(), err);
                                continue;
                            }
                            file.revision
                        }
                        Ok(None) => String::new(),
                        Err(err) => {
                            outcome.errors_by_file.insert(input_name.clone(), err);
                            continue;
                        }
                    }
                };
                let request = OverrideSaveRequest {
                    scope,
                    name: input_name.clone(),
                    base_revision: revision,
                    patches: group,
                    rewrite: rewrite.clone(),
                };
                match save_request(request).await {
                    Ok(committed_rev) => {
                        // Outcome filters match patches by their
                        // runtime input name, so record the whole
                        // identity class of the saved parent.
                        for member in hidden_input_class(classes, &input_name) {
                            outcome.succeeded_inputs.insert(member);
                        }
                        outcome.saved_revisions.insert(input_name, committed_rev);
                    }
                    Err(err) => {
                        outcome.errors_by_file.insert(input_name, err);
                    }
                }
            }
        }
    }
    outcome
}

/// The translation key for one bulk save failure, or `None` when
/// the message is display text already. Recognizes uppercase
/// key-shaped strings and `error.*` field validation keys; raw
/// server text never goes through the translator.
fn bulk_error_translation_key(message: &str) -> Option<String> {
    match message {
        "conflict" => Some("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string()),
        "validation" => Some("LABEL.VALIDATION".to_string()),
        _ if message.strip_prefix("error.").is_some_and(|rest| {
            !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
        }) =>
        {
            Some(message.to_string())
        }
        _ if !message.is_empty()
            && message.contains('.')
            && message.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_' || ch == '.') =>
        {
            Some(message.to_string())
        }
        _ => None,
    }
}

pub(crate) fn translate_bulk_error(translate: &crate::i18n::YewI18n, message: &str) -> String {
    bulk_error_translation_key(message).map_or_else(|| message.to_string(), |key| translate.t(&key))
}

async fn save_one(services: &Services, request: &OverrideSaveRequest) -> Result<String, String> {
    match services.playlist.save_overrides(request).await {
        crate::services::OverrideSaveResult::Ok(rev) => Ok(rev.revision),
        crate::services::OverrideSaveResult::Conflict(conflict) => {
            Err(conflict.error.unwrap_or_else(|| "MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string()))
        }
        crate::services::OverrideSaveResult::FieldErrors(errors) => {
            Err(errors.first().map_or_else(|| "LABEL.VALIDATION".to_string(), |error| error.message_key.clone()))
        }
        crate::services::OverrideSaveResult::Err(message) => Err(message),
    }
}

/// Patches catalog items locally from `(item, patch)` pairs using file-derived provenance first
/// and `get_override_item` calls only for `Reset` fields lacking layer coverage.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn patch_items_with_provenance(
    services: &Services,
    items_and_patches: Vec<(&Rc<UiPlaylistItem>, &ItemOverridePatch)>,
    scope: OverrideScopeDto,
    target_id: Option<u16>,
    target_name: Option<&str>,
    cached_entries: Option<&CachedOverrideEntries>,
    rating_source: ImdbRatingSource,
    classes: &HashMap<String, Vec<String>>,
) -> (Vec<UiPlaylistItem>, Option<String>) {
    patch_items_with_provenance_using(
        items_and_patches,
        scope,
        target_id,
        target_name,
        cached_entries,
        rating_source,
        classes,
        |file_scope, file_name| async move {
            services.playlist.get_overrides(file_scope, &file_name).await.map_err(|err| err.to_string())
        },
        |input, kind, id, tgt_id| async move {
            services.playlist.get_override_item(&input, kind, &id, tgt_id).await.map_err(|err| err.to_string())
        },
    )
    .await
}

#[derive(Clone)]
enum LayerRead {
    Verified(OverrideEntryFieldMap),
    FetchFailed,
    FileInvalid,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn patch_items_with_provenance_using<FOv, FutOv, FIt, FutIt>(
    items_and_patches: Vec<(&Rc<UiPlaylistItem>, &ItemOverridePatch)>,
    scope: OverrideScopeDto,
    target_id: Option<u16>,
    target_name: Option<&str>,
    cached_entries: Option<&CachedOverrideEntries>,
    rating_source: ImdbRatingSource,
    classes: &HashMap<String, Vec<String>>,
    fetch_overrides: FOv,
    fetch_override_item: FIt,
) -> (Vec<UiPlaylistItem>, Option<String>)
where
    FOv: Fn(OverrideScopeDto, String) -> FutOv,
    FutOv: Future<Output = Result<Option<OverrideFileDto>, String>>,
    FIt: Fn(String, OverrideItemKind, String, Option<u16>) -> FutIt,
    FutIt: Future<Output = Result<Option<OverrideProvenanceDto>, String>>,
{
    if items_and_patches.is_empty() {
        return (Vec::new(), None);
    }

    let any_visible = items_and_patches.iter().any(|(_, patch)| patch_touches_visible_item_fields(patch));
    if !any_visible {
        let patched = items_and_patches
            .into_iter()
            .map(|(item, patch)| patch_playlist_item_bulk(item, patch, scope, None, rating_source))
            .collect();
        return (patched, None);
    }

    let mut refresh_failed = false;

    // Input scope inside a target view needs the target override layer once, not per item.
    // Distinguish a verified absent layer (Ok(None)) from an unreadable layer (Err/parse/schema).
    let target_layer = if scope == OverrideScopeDto::Input && target_id.is_some() {
        match target_name.filter(|name| !name.is_empty()) {
            Some(name) => {
                if let Some(entries) =
                    cached_entries.and_then(|cache| cache.get(&(OverrideScopeDto::Target, name.to_string())))
                {
                    Some(LayerRead::Verified(entry_fields_map(entries, name, classes)))
                } else {
                    match fetch_overrides(OverrideScopeDto::Target, name.to_string()).await {
                        Ok(Some(file)) => {
                            if override_file_dto_error(&file).is_some() {
                                Some(LayerRead::FileInvalid)
                            } else {
                                Some(LayerRead::Verified(entry_fields_map(&file.entries, name, classes)))
                            }
                        }
                        Ok(None) => Some(LayerRead::Verified(HashMap::new())),
                        Err(_) => Some(LayerRead::FetchFailed),
                    }
                }
            }
            None => Some(LayerRead::FetchFailed),
        }
    } else {
        None
    };

    // Target scope with Reset fields needs each parent input override layer once, not per item.
    let any_reset = items_and_patches.iter().any(|(_, patch)| patch_needs_reset_provenance(patch));
    let mut input_layers: HashMap<String, LayerRead> = HashMap::new();
    if scope == OverrideScopeDto::Target && any_reset {
        let mut unique_inputs: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for (item, patch) in &items_and_patches {
            if patch_needs_reset_provenance(patch) && seen.insert(item.input_name.to_string()) {
                unique_inputs.push(item.input_name.to_string());
            }
        }
        let mut to_fetch = Vec::new();
        for input_name in unique_inputs {
            if let Some(entries) =
                cached_entries.and_then(|cache| cache.get(&(OverrideScopeDto::Input, input_name.clone())))
            {
                input_layers
                    .insert(input_name.clone(), LayerRead::Verified(entry_fields_map(entries, &input_name, classes)));
            } else {
                to_fetch.push(input_name);
            }
        }
        let fetched = crate::utils::join_bounded(
            to_fetch.iter().map(|input_name| fetch_overrides(OverrideScopeDto::Input, input_name.clone())),
            BULK_FETCH_CONCURRENCY,
        )
        .await;
        for (input_name, res) in to_fetch.into_iter().zip(fetched) {
            let layer = match res {
                Ok(Some(file)) => {
                    if override_file_dto_error(&file).is_some() {
                        LayerRead::FileInvalid
                    } else {
                        LayerRead::Verified(entry_fields_map(&file.entries, &input_name, classes))
                    }
                }
                Ok(None) => LayerRead::Verified(HashMap::new()),
                Err(_) => LayerRead::FetchFailed,
            };
            input_layers.insert(input_name, layer);
        }
    }

    let mut file_provenances: Vec<Option<OverrideProvenanceDto>> = vec![None; items_and_patches.len()];
    let mut preserve_unchanged: Vec<bool> = vec![false; items_and_patches.len()];
    let mut provider_indices: Vec<usize> = Vec::new();
    let mut layer_fallback_indices: HashSet<usize> = HashSet::new();

    for (idx, (item, patch)) in items_and_patches.iter().enumerate() {
        if !patch_touches_visible_item_fields(patch) {
            continue;
        }
        match scope {
            OverrideScopeDto::Input => match &target_layer {
                Some(LayerRead::FileInvalid) => {
                    preserve_unchanged[idx] = true;
                    refresh_failed = true;
                }
                Some(LayerRead::FetchFailed) => {
                    layer_fallback_indices.insert(idx);
                    provider_indices.push(idx);
                }
                Some(LayerRead::Verified(target_map)) => {
                    file_provenances[idx] =
                        provenance_from_override_files(scope, Some(target_map), None, item, classes);
                    if item_needs_provider_provenance(patch, scope, target_id, file_provenances[idx].as_ref()) {
                        provider_indices.push(idx);
                    }
                }
                None => {
                    if item_needs_provider_provenance(patch, scope, target_id, None) {
                        provider_indices.push(idx);
                    }
                }
            },
            OverrideScopeDto::Target => {
                if patch_needs_reset_provenance(patch) {
                    match input_layers.get(item.input_name.as_ref()) {
                        Some(LayerRead::FileInvalid) => {
                            preserve_unchanged[idx] = true;
                            refresh_failed = true;
                        }
                        Some(LayerRead::FetchFailed) | None => {
                            layer_fallback_indices.insert(idx);
                            provider_indices.push(idx);
                        }
                        Some(LayerRead::Verified(input_map)) => {
                            file_provenances[idx] =
                                provenance_from_override_files(scope, None, Some(input_map), item, classes);
                            if item_needs_provider_provenance(patch, scope, target_id, file_provenances[idx].as_ref()) {
                                provider_indices.push(idx);
                            }
                        }
                    }
                }
            }
        }
    }

    if !provider_indices.is_empty() {
        let fetched = crate::utils::join_bounded(
            provider_indices.iter().map(|&idx| {
                let item = items_and_patches[idx].0;
                fetch_override_item(
                    item.input_name.to_string(),
                    OverrideItemKind::from(item.item_type),
                    item_override_id(item).to_string(),
                    target_id,
                )
            }),
            BULK_FETCH_CONCURRENCY,
        )
        .await;
        for (idx, res) in provider_indices.into_iter().zip(fetched) {
            if let Ok(Some(prov)) = res {
                // A layer fallback recovers the row only when the
                // per-item response verified that layer; an
                // unreadable layer must not pass as an absent entry.
                if layer_fallback_indices.contains(&idx) && prov.override_layers_unreadable {
                    refresh_failed = true;
                    preserve_unchanged[idx] = true;
                } else {
                    file_provenances[idx] = Some(prov);
                }
            } else {
                refresh_failed = true;
                if layer_fallback_indices.contains(&idx) {
                    preserve_unchanged[idx] = true;
                }
            }
        }
    }

    let patched = items_and_patches
        .into_iter()
        .zip(file_provenances)
        .zip(preserve_unchanged)
        .map(|(((item, patch), prov), unchanged)| {
            if unchanged {
                (**item).clone()
            } else {
                patch_playlist_item_bulk(item, patch, scope, prov.as_ref(), rating_source)
            }
        })
        .collect();

    let warning = refresh_failed.then(|| "MESSAGES.PLAYLIST_EXPLORER.SAVED_REFRESH_FAILED".to_string());
    (patched, warning)
}

/// Patches catalog items locally from their own saved patch each.
#[allow(clippy::too_many_arguments)]
pub async fn patch_items_with_own_patches(
    services: &Services,
    items: &[Rc<UiPlaylistItem>],
    patches: &[ItemPatchDto],
    scope: OverrideScopeDto,
    target_id: Option<u16>,
    target_name: Option<&str>,
    cached_entries: Option<&CachedOverrideEntries>,
    rating_source: ImdbRatingSource,
    classes: &HashMap<String, Vec<String>>,
) -> (Vec<UiPlaylistItem>, Option<String>) {
    let pairs: Vec<(&Rc<UiPlaylistItem>, &ItemOverridePatch)> = items
        .iter()
        .filter_map(|item| patches.iter().find(|patch| patch_matches_item(patch, item)).map(|own| (item, &own.patch)))
        .collect();
    patch_items_with_provenance(services, pairs, scope, target_id, target_name, cached_entries, rating_source, classes)
        .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkTool {
    Number,
    Rewrite,
    Epg,
    Hide,
    Show,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RetryParamSnapshot {
    Number { start: String, step: String, skip: bool },
    Other,
}

#[derive(Debug, Clone, PartialEq, Default)]
struct BulkToolRetryState {
    tool: Option<BulkTool>,
    completed_keys: HashSet<(String, OverrideItemKind, String)>,
    failed_patches: Vec<ItemPatchDto>,
    /// `None` before any item saved; `Some(None)` if a prior save lacked valid undo capture;
    /// `Some(Some(payload))` retains the original undo patches and committed revisions for
    /// items already saved.
    retained_undo: Option<Option<UndoCapturePayload>>,
    /// Restore patches captured before the first attempt of this
    /// dialog, kept even for items whose save was never acknowledged.
    first_undo_patches: Option<Vec<ItemPatchDto>>,
    params: Option<RetryParamSnapshot>,
}

/// Whether a retry whose revalidated patches came back empty is
/// already applied: a recorded first attempt plus no patch left
/// to write means the first write landed despite its lost
/// response, so the dialog settles instead of staying open.
pub fn already_applied_retry_settles(patches_empty: bool, retry_attempted: bool) -> bool {
    patches_empty && retry_attempted
}

impl BulkToolRetryState {
    fn is_active_for(&self, tool: BulkTool) -> bool { self.tool == Some(tool) && !self.completed_keys.is_empty() }

    /// Whether this attempt follows a recorded failed attempt of the
    /// same tool, even when no row completed: recorded failures mean
    /// the retry must refresh rewrite provenance instead of trusting
    /// the values fetched when the dialog opened.
    fn retry_attempted_for(&self, tool: BulkTool) -> bool {
        self.tool == Some(tool) && (!self.completed_keys.is_empty() || !self.failed_patches.is_empty())
    }

    fn remaining_items(&self, tool: BulkTool, items: &[Rc<UiPlaylistItem>]) -> Vec<Rc<UiPlaylistItem>> {
        if self.is_active_for(tool) {
            items.iter().filter(|item| !self.completed_keys.contains(&item_override_key(item))).cloned().collect()
        } else {
            items.to_vec()
        }
    }

    fn record_attempt(
        &mut self,
        tool: BulkTool,
        saved_patches: &[ItemPatchDto],
        remaining_patches: Vec<ItemPatchDto>,
        merged_undo: Option<Option<UndoCapturePayload>>,
        captured_patches: Option<Vec<ItemPatchDto>>,
        params: RetryParamSnapshot,
    ) {
        self.tool = Some(tool);
        for patch in saved_patches {
            self.completed_keys.insert((patch.input.clone().unwrap_or_default(), patch.kind, patch.id.clone()));
        }
        self.failed_patches = remaining_patches;
        if let Some(undo) = merged_undo {
            self.retained_undo = Some(undo);
        }
        if self.first_undo_patches.is_none() {
            self.first_undo_patches = captured_patches;
        }
        self.params = Some(params);
    }

    /// First-attempt restore patches for the patches a retry is about
    /// to save. Reusing them keeps Undo pointed at the values from
    /// before the dialog's first save, even when that save committed
    /// without its response arriving.
    fn undo_patches_for_patches(&self, patches: &[ItemPatchDto]) -> Option<Vec<ItemPatchDto>> {
        let first = self.first_undo_patches.as_ref()?;
        let reused: Vec<ItemPatchDto> = first
            .iter()
            .filter(|original| {
                patches.iter().any(|patch| {
                    patch.input == original.input && patch.kind == original.kind && patch.id == original.id
                })
            })
            .cloned()
            .collect();
        (!reused.is_empty()).then_some(reused)
    }
}

fn merge_undo_payloads(
    retained: Option<Option<UndoCapturePayload>>,
    current: Option<Option<UndoCapturePayload>>,
) -> Option<Option<UndoCapturePayload>> {
    match (retained, current) {
        (None, cur) => cur,
        (Some(prev), None) => Some(prev),
        (Some(None), Some(_)) | (Some(_), Some(None)) => Some(None),
        (Some(Some(mut prev)), Some(Some(cur))) => {
            // A retry that saved into a file the retained patches
            // already cover would advance their revision past any
            // edit in between, letting the old inverses overwrite it.
            // Such a save offers no Undo.
            if cur.revisions.keys().any(|file| prev.revisions.contains_key(file)) {
                return Some(None);
            }
            prev.patches.extend(cur.patches);
            prev.revisions.extend(cur.revisions);
            Some(Some(prev))
        }
    }
}

fn validate_override_patch(patch: &ItemOverridePatch, kind: OverrideItemKind, id: &str) -> Result<(), String> {
    let mut probe = ItemOverride::default();
    probe.apply_patch(patch);
    let errors = probe.validate(kind);
    if let Some(first) = errors.first() {
        let _ = id;
        return Err(first.message_key.clone());
    }
    Ok(())
}

/// Revalidates failed retry patches against the current catalog items and tool spec before
/// dispatching another save. Only items present in `current_items` that pass rewrite/override
/// validation are returned.
fn revalidate_retry_patches(
    patches: &[ItemPatchDto],
    current_items: &[Rc<UiPlaylistItem>],
    rewrite: Option<&NameRewriteSpecDto>,
    scope: OverrideScopeDto,
    provenances: &[Option<OverrideProvenanceDto>],
) -> Result<(Vec<ItemPatchDto>, Vec<Rc<UiPlaylistItem>>), String> {
    let mut matched_items = Vec::new();
    let mut matched_patches = Vec::new();
    for patch in patches {
        if let Some(item) = current_items.iter().find(|item| patch_matches_item(patch, item)) {
            matched_items.push(Rc::clone(item));
            matched_patches.push(patch.clone());
        }
    }
    if matched_items.is_empty() {
        return Err("LABEL.VALIDATION".to_string());
    }

    let final_patches =
        if let Some(spec) = rewrite {
            let matched_provenances = align_provenances(current_items, provenances, &matched_items);
            let (applied, skipped) = build_rewrite_patches_scoped(&matched_items, spec, scope, &matched_provenances)
                .map_err(|e| e.message_key.to_string())?;
            if !skipped.is_empty() {
                return Err("error.bulk_empty_result".to_string());
            }
            let built_by_index: std::collections::HashMap<usize, ItemOverridePatch> =
                applied.into_iter().map(|entry| (entry.index, entry.patch)).collect();
            // Compare the rebuilt plan with the confirmed one field by
            // field. A base that already reads the confirmed value means
            // the first attempt committed despite its lost response:
            // that field is done and must not rewrite twice. Any other
            // divergence stops the retry so the refreshed preview is
            // confirmed again before anything is submitted.
            let mut final_patches: Vec<ItemPatchDto> = Vec::new();
            for (position, (item, confirmed)) in matched_items.iter().zip(matched_patches.iter()).enumerate() {
                let provenance = matched_provenances.get(position).and_then(|entry| entry.as_ref());
                let built = built_by_index.get(&position);
                let mut patch = ItemOverridePatch::default();
                let mut mismatch = false;
                for field in ["name", "title"] {
                    let confirmed_op = if field == "title" { &confirmed.patch.title } else { &confirmed.patch.name };
                    let Some(OverrideFieldOp::Set(confirmed_value)) = confirmed_op else { continue };
                    let base = rewrite_scope_base(item, scope, provenance, field);
                    if base == *confirmed_value {
                        continue;
                    }
                    let built_op = built.and_then(|built_patch| {
                        if field == "title" {
                            built_patch.title.clone()
                        } else {
                            built_patch.name.clone()
                        }
                    });
                    if built_op == Some(OverrideFieldOp::Set(confirmed_value.clone())) {
                        if field == "title" {
                            patch.title = Some(OverrideFieldOp::Set(confirmed_value.clone()));
                        } else {
                            patch.name = Some(OverrideFieldOp::Set(confirmed_value.clone()));
                        }
                    } else {
                        mismatch = true;
                    }
                }
                if mismatch {
                    return Err("error.bulk_rewrite_mismatch".to_string());
                }
                if patch.name.is_some() || patch.title.is_some() {
                    let mut dto = make_patch_dto(item, patch);
                    dto.hint = confirmed.hint.clone();
                    final_patches.push(dto);
                }
            }
            final_patches
        } else {
            matched_patches
        };

    for patch in &final_patches {
        validate_override_patch(&patch.patch, patch.kind, &patch.id)?;
    }

    Ok((final_patches, matched_items))
}

/// Preselects each proposal against its own input's threshold, so
/// selection order across inputs never changes the preselection.
/// Mirrors the server proposal batch bound (`EPG_PROPOSAL_MAX_ITEMS`
/// in the overrides endpoint): one request never carries more
/// items than this, so a whole-group selection still proposes.
pub const EPG_PROPOSAL_BATCH_LIMIT: usize = 1000;

/// Combines the per-batch proposal responses back into one
/// response in request order. Proposals are matched by item
/// identity (input, kind, id), the threshold comes from the first
/// batch (every batch reads the same guide), and the truncation
/// warning survives when any batch was truncated.
#[must_use]
pub fn combine_epg_proposal_batches(
    request_items: &[shared::model::EpgProposalRequestItemDto],
    batches: Vec<EpgProposalsResponseDto>,
) -> EpgProposalsResponseDto {
    let mut by_key: HashMap<(String, OverrideItemKind, String), std::collections::VecDeque<EpgProposalDto>> =
        HashMap::new();
    for batch in &batches {
        for proposal in &batch.proposals {
            by_key
                .entry((proposal.input.clone(), proposal.kind, proposal.id.clone()))
                .or_default()
                .push_back(proposal.clone());
        }
    }
    let proposals = request_items
        .iter()
        .map(|item| {
            by_key
                .get_mut(&(item.input.clone(), item.kind, item.id.clone()))
                .and_then(std::collections::VecDeque::pop_front)
                .unwrap_or(EpgProposalDto {
                    input: item.input.clone(),
                    kind: item.kind,
                    id: item.id.clone(),
                    name: item.name.clone(),
                    epg_channel_id: None,
                    score: None,
                    exact: false,
                    threshold: 0,
                })
        })
        .collect();
    EpgProposalsResponseDto {
        threshold: batches.first().map_or(0, |batch| batch.threshold),
        proposals,
        guide_truncated: batches.iter().any(|batch| batch.guide_truncated),
    }
}

pub fn epg_preselected(proposals: &[EpgProposalDto], guide_truncated: bool) -> Vec<bool> {
    // A truncated guide never saw every channel: preselecting from
    // it could accept a lesser match unseen. Manual selection stays.
    if guide_truncated {
        return vec![false; proposals.len()];
    }
    proposals
        .iter()
        .map(|proposal| {
            proposal.epg_channel_id.is_some() && proposal.score.is_some_and(|score| score >= proposal.threshold.max(1))
        })
        .collect()
}

/// Whether a finishing bulk save may release the saving flag: only
/// the latest started operation owns it, so a superseded completion
/// leaves the flag to the operation that replaced it.
pub fn save_completion_releases_saving(dialog_current: bool) -> bool { dialog_current }

/// Whether the rewrite dialog may apply: patches computed before
/// the scope provenance fetch settles can carry the wrong base.
pub fn rewrite_apply_disabled(patches_ready: bool, is_saving: bool, provenance_loading: bool) -> bool {
    !patches_ready || is_saving || provenance_loading
}

/// The provenances a finished fetch may store: only the current
/// generation, so a fetch from a closed dialog or an older source
/// never repopulates the state.
pub fn rewrite_fetch_to_store(
    fetched: Vec<Option<OverrideProvenanceDto>>,
    generation_current: bool,
) -> Option<Vec<Option<OverrideProvenanceDto>>> {
    generation_current.then_some(fetched)
}

fn epg_apply_disabled(
    epg_response: Option<&EpgProposalsResponseDto>,
    live_items: &[Rc<UiPlaylistItem>],
    epg_accepted: &[bool],
    is_saving: bool,
) -> bool {
    if is_saving {
        return true;
    }
    let Some(response) = epg_response else {
        return true;
    };
    build_epg_patches(live_items, &response.proposals, epg_accepted).is_empty()
}

/// Merges the first attempt's restore patches into a retry's fresh
/// capture. A fresh value that differs from the intended retry value
/// is the restore point (no commit yet, or another editor changed the
/// field in between). A fresh value equal to the intended value is
/// ambiguous: the lost first write may have landed, or another editor
/// saved the same value (the reason for a conflict). Neither restore
/// point is safe then, so the retry offers no Undo (`None`). Entries
/// only in the first capture survive for items the first attempt
/// already committed.
#[must_use]
pub fn retry_restore_patches(
    first_restore: &[ItemPatchDto],
    fresh_restore: &[ItemPatchDto],
    intended: &[ItemPatchDto],
) -> Option<Vec<ItemPatchDto>> {
    fn same_identity(a: &ItemPatchDto, b: &ItemPatchDto) -> bool {
        a.input == b.input && a.kind == b.kind && a.id == b.id
    }
    fn ambiguous<T: PartialEq>(
        first: &Option<OverrideFieldOp<T>>,
        fresh: &Option<OverrideFieldOp<T>>,
        intended: &Option<OverrideFieldOp<T>>,
    ) -> bool {
        intended.is_some() && *fresh == *intended && first.is_some() && *first != *fresh
    }
    let mut merged_patches: Vec<ItemPatchDto> = fresh_restore.to_vec();
    for first in first_restore {
        let Some(fresh_patch) = merged_patches.iter().find(|candidate| same_identity(candidate, first)) else {
            merged_patches.push(first.clone());
            continue;
        };
        let intended_patch = intended.iter().find(|patch| same_identity(patch, first));
        let Some(intended_patch) = intended_patch else {
            continue;
        };
        let fp = &first.patch;
        let ip = &intended_patch.patch;
        let patch = &fresh_patch.patch;
        if ambiguous(&fp.audio_track, &patch.audio_track, &ip.audio_track)
            || ambiguous(&fp.cast, &patch.cast, &ip.cast)
            || ambiguous(&fp.catchup, &patch.catchup, &ip.catchup)
            || ambiguous(&fp.chno, &patch.chno, &ip.chno)
            || ambiguous(&fp.director, &patch.director, &ip.director)
            || ambiguous(&fp.epg_channel_id, &patch.epg_channel_id, &ip.epg_channel_id)
            || ambiguous(&fp.genre, &patch.genre, &ip.genre)
            || ambiguous(&fp.group, &patch.group, &ip.group)
            || ambiguous(&fp.logo, &patch.logo, &ip.logo)
            || ambiguous(&fp.logo_small, &patch.logo_small, &ip.logo_small)
            || ambiguous(&fp.name, &patch.name, &ip.name)
            || ambiguous(&fp.parent_code, &patch.parent_code, &ip.parent_code)
            || ambiguous(&fp.plot, &patch.plot, &ip.plot)
            || ambiguous(&fp.rating, &patch.rating, &ip.rating)
            || ambiguous(&fp.rec, &patch.rec, &ip.rec)
            || ambiguous(&fp.release_date, &patch.release_date, &ip.release_date)
            || ambiguous(&fp.time_shift, &patch.time_shift, &ip.time_shift)
            || ambiguous(&fp.title, &patch.title, &ip.title)
            || ambiguous(&fp.tmdb, &patch.tmdb, &ip.tmdb)
            || ambiguous(&fp.hidden, &patch.hidden, &ip.hidden)
            || (!ip.remove_unknown.is_empty()
                && patch.remove_unknown == ip.remove_unknown
                && !fp.remove_unknown.is_empty()
                && fp.remove_unknown != patch.remove_unknown)
        {
            return None;
        }
    }
    Some(merged_patches)
}

#[allow(clippy::too_many_arguments)]
async fn apply_and_patch(
    services: &Services,
    scope: OverrideScopeDto,
    target_name: Option<String>,
    patches: Vec<ItemPatchDto>,
    rewrite: Option<NameRewriteSpecDto>,
    items: &[Rc<UiPlaylistItem>],
    target_id: Option<u16>,
    rating_source: ImdbRatingSource,
    capture_undo: bool,
    reuse_undo_patches: Option<Vec<ItemPatchDto>>,
    classes: &HashMap<String, Vec<String>>,
) -> ApplyBulkResult {
    // The undo snapshot reads the pre-save state, but it only
    // becomes visible once at least one save succeeded; a failed capture
    // clears the previous snapshot instead of letting it revert this save.
    // A retry merges the first attempt's restore patches with its
    // fresh capture; a field the fresh capture already reads at the
    // intended value cannot tell a landed first write from another
    // editor's equal save, so such a retry offers no Undo.
    let captured = if capture_undo {
        capture_undo_state(services, scope, target_name.as_deref(), &patches, classes).await.ok()
    } else {
        None
    };
    let known_revisions = captured.as_ref().map(|c| c.revisions.clone()).unwrap_or_default();
    let cached_entries = captured.as_ref().map(|c| c.entries_by_file.clone());
    let captured_patches = match (&reuse_undo_patches, &captured) {
        (Some(reused), Some(fresh)) => retry_restore_patches(reused, &fresh.patches, &patches),
        // Without a fresh capture the reused restore patch is
        // unverified: another editor may have changed the value
        // since the first attempt. Offer no Undo for this save.
        (Some(_reused), None) => None,
        (None, Some(fresh)) => Some(fresh.patches.clone()),
        (None, None) => None,
    };

    let save_outcome =
        save_patch_sets(services, scope, target_name.as_deref(), patches.clone(), rewrite, &known_revisions, classes)
            .await;
    let (saved_patches, undo_emission, save_error) =
        reconcile_bulk_apply_outcome(scope, &patches, captured_patches.clone(), &save_outcome);
    let remaining_patches = save_outcome.remaining_patches(scope, &patches);

    let (patched, prov_warning) = patch_items_with_own_patches(
        services,
        items,
        &saved_patches,
        scope,
        target_id,
        target_name.as_deref(),
        cached_entries.as_ref(),
        rating_source,
        classes,
    )
    .await;
    ApplyBulkResult {
        patched,
        saved_patches,
        remaining_patches,
        undo_emission,
        captured_patches,
        error: save_error,
        warning: prov_warning,
    }
}

#[allow(clippy::too_many_arguments)]
fn tool_dialog(
    translate: &crate::i18n::YewI18n,
    title_key: &str,
    class: &'static str,
    body: Html,
    apply_disabled: bool,
    on_close: Callback<String>,
    on_apply: Callback<String>,
) -> Html {
    let close_unit = {
        let on_close = on_close.clone();
        Callback::from(move |()| on_close.emit(String::new()))
    };
    portal_to_body(html! {
        <CustomDialog class={Some(class.to_string())} open={true} modal={true} on_close={Some(close_unit)}>
            <h2>{ translate.t(title_key) }</h2>
            <div class="tp__dialog__body">{ body }</div>
            <div class="tp__dialog__toolbar">
                <div class="tp__dialog__toolbar-left">
                    <TextButton class="secondary" name="cancel_tool" icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={on_close} />
                </div>
                <div class="tp__dialog__toolbar-right">
                    <TextButton class="primary" name="apply_tool" icon="CheckMark" title={translate.t("LABEL.EXPLORER_CONFIRM")} disabled={apply_disabled} onclick={on_apply} />
                </div>
            </div>
        </CustomDialog>
    })
}

#[derive(Properties, PartialEq, Clone)]
pub struct BulkToolsProps {
    pub items: Id<Vec<Rc<UiPlaylistItem>>>,
    pub scope: OverrideScopeDto,
    #[prop_or_default]
    pub target_id: Option<u16>,
    #[prop_or_default]
    pub target_name: Option<String>,
    #[prop_or_default]
    pub generation: CatalogGeneration,
    #[prop_or_default]
    pub explorer_sort: Option<ExplorerSort>,
    #[prop_or_default]
    pub explorer_sort_desc: bool,
    #[prop_or_default]
    pub all_items: Option<Id<Vec<Rc<UiPlaylistItem>>>>,
    #[prop_or_default]
    pub on_capture_undo: Option<Callback<BulkUndoEmission>>,
    /// Another panel's save is in flight: tool applies stay
    /// disabled so their row snapshots never predate its commit.
    #[prop_or_default]
    pub external_saving: bool,
    /// Save-start sequence cell shared with the bulk edit panel.
    #[prop_or_default]
    pub save_seq: Option<Rc<std::cell::RefCell<u64>>>,
    pub on_saved: Callback<BulkSavedRows>,
}

#[component]
pub fn BulkTools(props: &BulkToolsProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let config_ctx = use_context::<crate::app::context::ConfigContext>();
    let rating_source = explorer_rating_source(config_ctx.as_ref());
    let identity_classes =
        input_identity_classes(config_ctx.as_ref().and_then(|ctx| ctx.config.as_ref()).map(|cfg| &cfg.sources));
    let items = props.items.clone();
    let first_kind = items.first().map(|item| OverrideItemKind::from(item.item_type));
    let is_live = first_kind == Some(OverrideItemKind::Live);

    let tool = use_state(|| None::<BulkTool>);
    let is_saving = use_state(|| false);
    // Bumped on every save start and dialog close: a save completion
    // may only touch dialog state while its operation is current.
    let save_operation = use_mut_ref(|| 0u64);
    let error_message = use_state(|| None::<String>);
    let pending_retry = use_state(BulkToolRetryState::default);
    let number_start = use_state(|| "1".to_string());
    let number_step = use_state(|| "1".to_string());
    let number_skip = use_state(|| false);
    let rewrite_mode = use_state(|| "regex".to_string());
    let rewrite_pattern = use_state(String::new);
    let rewrite_replacement = use_state(String::new);
    let rewrite_prefix = use_state(String::new);
    let rewrite_suffix = use_state(String::new);
    let epg_response = use_state(|| None::<EpgProposalsResponseDto>);
    let epg_accepted = use_state(Vec::<bool>::new);
    let epg_loading = use_state(|| false);
    // Generation of the current EPG fetch: a late answer of an
    // older fetch must not overwrite the current proposals.
    let epg_generation = use_mut_ref(|| 0u64);
    // Scope-effective bases of the rewrite preview: provenance
    // per selected item, fetched when the dialog opens.
    let rewrite_provenances = use_state(Vec::<Option<OverrideProvenanceDto>>::new);
    let rewrite_loading = use_state(|| false);
    let rewrite_generation = use_mut_ref(|| 0u64);
    let latest_generation = use_mut_ref(|| props.generation.clone());
    *latest_generation.borrow_mut() = props.generation.clone();
    let source_key =
        (props.generation.source_revision, props.generation.target_name.clone(), props.generation.cluster, props.scope);
    let seen_source_key = use_mut_ref(|| source_key.clone());
    if *seen_source_key.borrow() != source_key {
        *seen_source_key.borrow_mut() = source_key;
        pending_retry.set(BulkToolRetryState::default());
        error_message.set(None);
        tool.set(None);
        *save_operation.borrow_mut() += 1;
        is_saving.set(false);
        rewrite_provenances.set(Vec::new());
        rewrite_loading.set(false);
        *rewrite_generation.borrow_mut() += 1;
        *epg_generation.borrow_mut() += 1;
        epg_loading.set(false);
    }

    let close = {
        let tool = tool.clone();
        let error_message = error_message.clone();
        let pending_retry = pending_retry.clone();
        let save_operation = save_operation.clone();
        let is_saving = is_saving.clone();
        let epg_generation = epg_generation.clone();
        let rewrite_generation = rewrite_generation.clone();
        let rewrite_provenances = rewrite_provenances.clone();
        let rewrite_loading = rewrite_loading.clone();
        let epg_loading = epg_loading.clone();
        Callback::from(move |_: String| {
            *save_operation.borrow_mut() += 1;
            is_saving.set(false);
            tool.set(None);
            error_message.set(None);
            pending_retry.set(BulkToolRetryState::default());
            *epg_generation.borrow_mut() += 1;
            *rewrite_generation.borrow_mut() += 1;
            rewrite_provenances.set(Vec::new());
            rewrite_loading.set(false);
            epg_loading.set(false);
        })
    };

    let run_apply = {
        let services = services.clone();
        let translate = translate.clone();
        let tool_state = tool.clone();
        let is_saving = is_saving.clone();
        let error_message = error_message.clone();
        let pending_retry = pending_retry.clone();
        let save_operation = save_operation.clone();
        let on_saved = props.on_saved.clone();
        let generation = props.generation.clone();
        let latest_generation = latest_generation.clone();
        let scope = props.scope;
        let target_name = props.target_name.clone();
        let target_id = props.target_id;
        let on_capture_undo = props.on_capture_undo.clone();
        let external_saving = props.external_saving;
        let save_seq = props.save_seq.clone();
        let rewrite_provenances = rewrite_provenances.clone();
        let items = items.clone();
        Callback::from(
            move |prepared: (
                BulkTool,
                Vec<ItemPatchDto>,
                Option<NameRewriteSpecDto>,
                Vec<Rc<UiPlaylistItem>>,
                RetryParamSnapshot,
            )| {
                if external_saving {
                    return;
                }
                let (active_tool, raw_patches, rewrite, apply_items, params) = prepared;
                let current_retry = (*pending_retry).clone();
                let operation = *save_operation.borrow() + 1;
                *save_operation.borrow_mut() = operation;
                let emission_seq = save_seq.as_ref().map_or(0, |cell| super::allocate_undo_save_seq(cell));
                let services = services.clone();
                let translate = translate.clone();
                let tool_state = tool_state.clone();
                let is_saving = is_saving.clone();
                let error_message = error_message.clone();
                let pending_retry = pending_retry.clone();
                let save_operation = save_operation.clone();
                let on_saved = on_saved.clone();
                let generation = generation.clone();
                let latest_generation = latest_generation.clone();
                let on_capture_undo = on_capture_undo.clone();
                let target_name = target_name.clone();
                let rewrite_provenances = rewrite_provenances.clone();
                let items = items.clone();
                let identity_classes = identity_classes.clone();
                is_saving.set(true);
                error_message.set(None);
                spawn_local(async move {
                    let dialog_current = || *save_operation.borrow() == operation;
                    let confirmed_patches = raw_patches.clone();
                    let (patches, effective_items) = if current_retry.retry_attempted_for(active_tool) {
                        let apply_provenances = if rewrite.is_some() {
                            // A rewrite retry must not rebuild patches from
                            // the provenances fetched when the dialog
                            // opened: an intervening edit changed the base
                            // values, so fetch current provenance for the
                            // failed items and refresh the preview state.
                            let fetched = crate::utils::join_bounded(
                                apply_items.iter().map(|item| {
                                    let services = services.clone();
                                    let input = item.input_name.to_string();
                                    let kind = OverrideItemKind::from(item.item_type);
                                    let id = item_override_id(item).to_string();
                                    async move {
                                        services
                                            .playlist
                                            .get_override_item(&input, kind, &id, target_id)
                                            .await
                                            .ok()
                                            .flatten()
                                    }
                                }),
                                12,
                            )
                            .await;
                            let mut aligned: Vec<Option<OverrideProvenanceDto>> = vec![None; items.len()];
                            for (source, provenance) in items.iter().zip(aligned.iter_mut()) {
                                if let Some(position) =
                                    apply_items.iter().position(|candidate| Rc::ptr_eq(candidate, source))
                                {
                                    *provenance = fetched[position].clone();
                                }
                            }
                            if dialog_current() {
                                rewrite_provenances.set(aligned.clone());
                            }
                            align_provenances(&items, &aligned, &apply_items)
                        } else {
                            align_provenances(&items, &rewrite_provenances, &apply_items)
                        };
                        match revalidate_retry_patches(
                            &raw_patches,
                            &apply_items,
                            rewrite.as_ref(),
                            scope,
                            &apply_provenances,
                        ) {
                            Ok(validated) => validated,
                            Err(err_key) => {
                                if dialog_current() {
                                    is_saving.set(false);
                                    error_message.set(Some(err_key));
                                }
                                return;
                            }
                        }
                    } else {
                        (raw_patches, apply_items)
                    };
                    if patches.is_empty() {
                        if dialog_current() {
                            is_saving.set(false);
                            if already_applied_retry_settles(
                                patches.is_empty(),
                                current_retry.retry_attempted_for(active_tool),
                            ) {
                                // The first attempt landed despite its
                                // lost response: reconcile the rows
                                // from the refreshed state and settle
                                // the dialog. It offers no undo, as
                                // the original write and its revision
                                // were never verified.
                                let (patched, warning) = patch_items_with_own_patches(
                                    &services,
                                    &effective_items,
                                    &confirmed_patches,
                                    scope,
                                    target_id,
                                    target_name.as_deref(),
                                    None,
                                    rating_source,
                                    &identity_classes,
                                )
                                .await;
                                if !dialog_current() {
                                    return;
                                }
                                if let Some(warning) = warning {
                                    services.toastr.warning(translate_bulk_error(&translate, &warning));
                                }
                                if !patched.is_empty() {
                                    on_saved.emit((generation.clone(), Some(effective_items.clone()), patched));
                                }
                                // This save committed, so an older
                                // snapshot must not stay undoable over
                                // it. A snapshot an earlier partial
                                // attempt of this dialog emitted stays.
                                if let Some(callback) =
                                    on_capture_undo.as_ref().filter(|_| current_retry.retained_undo.is_none())
                                {
                                    callback.emit(BulkUndoEmission {
                                        generation: generation.clone(),
                                        scope,
                                        target_name: target_name.clone(),
                                        seq: emission_seq,
                                        payload: None,
                                    });
                                }
                                pending_retry.set(BulkToolRetryState::default());
                                tool_state.set(None);
                            }
                        }
                        return;
                    }
                    let reuse_undo_patches =
                        if on_capture_undo.is_some() { current_retry.undo_patches_for_patches(&patches) } else { None };
                    let result = apply_and_patch(
                        &services,
                        scope,
                        target_name.clone(),
                        patches,
                        rewrite,
                        &effective_items,
                        target_id,
                        rating_source,
                        on_capture_undo.is_some(),
                        reuse_undo_patches,
                        &identity_classes,
                    )
                    .await;
                    if !generation.matches_source(&latest_generation.borrow()) {
                        if save_completion_releases_saving(dialog_current()) {
                            is_saving.set(false);
                        }
                        return;
                    }
                    if let Some(warning) = result.warning.clone() {
                        services.toastr.warning(translate_bulk_error(&translate, &warning));
                    }
                    let merged_undo = if result.saved_patches.is_empty() {
                        None
                    } else {
                        merge_undo_payloads(current_retry.retained_undo.clone(), result.undo_emission.clone())
                    };
                    if let (Some(callback), Some(payload_opt)) = (&on_capture_undo, &merged_undo) {
                        callback.emit(BulkUndoEmission {
                            generation: generation.clone(),
                            scope,
                            target_name: target_name.clone(),
                            seq: emission_seq,
                            payload: payload_opt.clone(),
                        });
                    }
                    if !result.patched.is_empty() {
                        on_saved.emit((generation, Some(effective_items.clone()), result.patched.clone()));
                    }
                    // Committed-row and undo reconciliation above stay
                    // independent of the dialog. Only dialog state is
                    // fenced by the save operation: a completion of an
                    // older save must not close or rewrite a newer dialog.
                    if !dialog_current() {
                        return;
                    }
                    is_saving.set(false);
                    if result.error.is_none() && result.remaining_patches.is_empty() {
                        pending_retry.set(BulkToolRetryState::default());
                        tool_state.set(None);
                    } else {
                        let mut next_retry = current_retry;
                        next_retry.record_attempt(
                            active_tool,
                            &result.saved_patches,
                            result.remaining_patches.clone(),
                            merged_undo,
                            result.captured_patches.clone(),
                            params,
                        );
                        pending_retry.set(next_retry);
                        error_message.set(result.error.clone());
                    }
                });
            },
        )
    };

    let open_tool = {
        let tool = tool.clone();
        let error_message = error_message.clone();
        let pending_retry = pending_retry.clone();
        let services = services.clone();
        let target_id = props.target_id;
        let epg_response = epg_response.clone();
        let epg_accepted = epg_accepted.clone();
        let epg_loading = epg_loading.clone();
        let epg_generation = epg_generation.clone();
        let items_for_epg = items.clone();
        let rewrite_provenances = rewrite_provenances.clone();
        let rewrite_loading = rewrite_loading.clone();
        let rewrite_generation = rewrite_generation.clone();
        let items_for_rewrite = items.clone();
        Callback::from(move |kind: BulkTool| {
            error_message.set(None);
            pending_retry.set(BulkToolRetryState::default());
            tool.set(Some(kind));
            if kind == BulkTool::Rewrite {
                // The preview rewrites from the scope-effective
                // values, not the displayed catalog fields: fetch
                // per-item provenance once, bounded, and let the
                // preview fall back to the displayed value until
                // (or unless) an item's provenance arrives.
                rewrite_provenances.set(Vec::new());
                rewrite_loading.set(true);
                let generation = {
                    let mut gen = rewrite_generation.borrow_mut();
                    *gen += 1;
                    *gen
                };
                let services = services.clone();
                let rewrite_provenances = rewrite_provenances.clone();
                let rewrite_loading = rewrite_loading.clone();
                let rewrite_generation = rewrite_generation.clone();
                let items_for_rewrite = items_for_rewrite.clone();
                spawn_local(async move {
                    let fetched = crate::utils::join_bounded(
                        items_for_rewrite.iter().map(|item| {
                            let services = services.clone();
                            let input = item.input_name.to_string();
                            let kind = OverrideItemKind::from(item.item_type);
                            let id = item_override_id(item).to_string();
                            async move {
                                services.playlist.get_override_item(&input, kind, &id, target_id).await.ok().flatten()
                            }
                        }),
                        12,
                    )
                    .await;
                    if let Some(fetched) = rewrite_fetch_to_store(fetched, *rewrite_generation.borrow() == generation) {
                        rewrite_provenances.set(fetched);
                        rewrite_loading.set(false);
                    }
                });
            }
            if kind == BulkTool::Epg {
                // Stale proposals of an earlier selection never
                // survive reopening the dialog.
                epg_response.set(None);
                epg_accepted.set(Vec::new());
                let generation = {
                    let mut gen = epg_generation.borrow_mut();
                    *gen += 1;
                    *gen
                };
                if let Some(target_id) = target_id {
                    let request_items: Vec<_> = items_for_epg
                        .iter()
                        .filter(|item| OverrideItemKind::from(item.item_type) == OverrideItemKind::Live)
                        .map(|item| shared::model::EpgProposalRequestItemDto {
                            input: item.input_name.to_string(),
                            kind: OverrideItemKind::Live,
                            id: item_override_id(item).to_string(),
                            name: item.name.to_string(),
                        })
                        .collect();
                    let services = services.clone();
                    let epg_response = epg_response.clone();
                    let epg_accepted = epg_accepted.clone();
                    let epg_loading = epg_loading.clone();
                    let epg_generation = epg_generation.clone();
                    epg_loading.set(true);
                    spawn_local(async move {
                        // The server bounds one request, so a
                        // selection past the bound goes out in
                        // batches whose proposals combine by item
                        // identity afterwards.
                        let mut batches = Vec::new();
                        let mut failure = None;
                        for chunk in request_items.chunks(EPG_PROPOSAL_BATCH_LIMIT) {
                            match services
                                .playlist
                                .propose_epg(&EpgProposalRequestDto { target_id, items: chunk.to_vec() })
                                .await
                            {
                                Ok(response) => batches.push(response),
                                Err(err) => failure = Some(err),
                            }
                            if *epg_generation.borrow() != generation {
                                return;
                            }
                            if failure.is_some() {
                                break;
                            }
                        }
                        if *epg_generation.borrow() != generation {
                            return;
                        }
                        if let Some(err) = failure {
                            services.toastr.error(err.to_string());
                        } else {
                            let response = combine_epg_proposal_batches(&request_items, batches);
                            let accepted = epg_preselected(&response.proposals, response.guide_truncated);
                            epg_accepted.set(accepted);
                            epg_response.set(Some(response));
                        }
                        epg_loading.set(false);
                    });
                }
            }
        })
    };

    // The previews below run only inside their own dialog branch:
    // every render of the closed tools must not clone the whole
    // catalog or rewrite the whole selection.
    let error_html = match error_message.as_ref() {
        Some(message) => {
            let text = translate_bulk_error(&translate, message);
            html! { <p class="tp__bulk-tool-error">{ text }</p> }
        }
        None => html! {},
    };

    let number_dialog = if *tool == Some(BulkTool::Number) {
        let working_items = pending_retry.remaining_items(BulkTool::Number, &items);
        let sorted = sorted_selection(&working_items, props.explorer_sort, props.explorer_sort_desc);
        let current_params = RetryParamSnapshot::Number {
            start: (*number_start).clone(),
            step: (*number_step).clone(),
            skip: *number_skip,
        };
        let reuse_failed_numbers = pending_retry.is_active_for(BulkTool::Number)
            && pending_retry.params.as_ref() == Some(&current_params)
            && !pending_retry.failed_patches.is_empty();
        let plan: Result<Vec<u32>, BulkOpError> = if reuse_failed_numbers {
            let mut numbers = Vec::with_capacity(sorted.len());
            for item in &sorted {
                if let Some(n) =
                    pending_retry.failed_patches.iter().find(|patch| patch_matches_item(patch, item)).and_then(
                        |patch| match patch.patch.chno {
                            Some(OverrideFieldOp::Set(n)) => Some(n),
                            _ => None,
                        },
                    )
                {
                    numbers.push(n);
                }
            }
            let reuse_complete = numbers.len() == sorted.len() && !numbers.is_empty();
            let reuse_free = reuse_complete && {
                let selected_vids: HashSet<u32> = working_items.iter().map(|item| item.virtual_id).collect();
                let all: Vec<Rc<UiPlaylistItem>> = props
                    .all_items
                    .as_ref()
                    .map(|all| all.iter().cloned().collect())
                    .unwrap_or_else(|| items.iter().cloned().collect());
                numbering_reuse_still_free(&numbers, &all, &selected_vids, *number_skip)
            };
            if reuse_free {
                Ok(numbers)
            } else {
                let selected_vids: HashSet<u32> = working_items.iter().map(|item| item.virtual_id).collect();
                let all: Vec<Rc<UiPlaylistItem>> = props
                    .all_items
                    .as_ref()
                    .map(|all| all.iter().cloned().collect())
                    .unwrap_or_else(|| items.iter().cloned().collect());
                let used = used_numbers(&all, &selected_vids);
                let start = number_start.trim().parse::<u32>().unwrap_or(0);
                let step = number_step.trim().parse::<u32>().unwrap_or(0);
                shared::model::plan_channel_numbers(start, step, sorted.len(), &used, *number_skip)
            }
        } else {
            let selected_vids: HashSet<u32> = working_items.iter().map(|item| item.virtual_id).collect();
            let all: Vec<Rc<UiPlaylistItem>> = props
                .all_items
                .as_ref()
                .map(|all| all.iter().cloned().collect())
                .unwrap_or_else(|| items.iter().cloned().collect());
            let used = used_numbers(&all, &selected_vids);
            let start = number_start.trim().parse::<u32>().unwrap_or(0);
            let step = number_step.trim().parse::<u32>().unwrap_or(0);
            shared::model::plan_channel_numbers(start, step, sorted.len(), &used, *number_skip)
        };
        let body = match &plan {
            Ok(numbers) => html! {
                <>
                    { error_html.clone() }
                    <div class="tp__bulk-tool-preview">
                        { for sorted.iter().zip(numbers.iter()).map(|(item, number)| {
                            html! { <div key={item.virtual_id} class="tp__bulk-tool-row">
                                <span>{ if item.title.is_empty() { item.name.to_string() } else { item.title.to_string() } }</span>
                                <span>{ "->" } { number }</span>
                            </div> }
                        })}
                    </div>
                </>
            },
            Err(err) => html! { <p class="tp__bulk-tool-error">{ translate.t(err.message_key) }</p> },
        };
        let apply = {
            let run_apply = run_apply.clone();
            let plan = plan.clone();
            let sorted = sorted.clone();
            let current_params = current_params.clone();
            Callback::from(move |_: String| {
                if let Ok(numbers) = &plan {
                    run_apply.emit((
                        BulkTool::Number,
                        build_numbering_patches(&sorted, numbers),
                        None,
                        sorted.clone(),
                        current_params.clone(),
                    ));
                }
            })
        };
        let form = html! {
            <div class="tp__bulk-tool-form">
                <Input label={Some(translate.t("LABEL.EXPLORER_NUMBER_START"))} name="number_start" value={(*number_start).clone()}
                    on_change={Some(Callback::from({ let number_start = number_start.clone(); move |value: String| number_start.set(value) }))} />
                <Input label={Some(translate.t("LABEL.EXPLORER_NUMBER_STEP"))} name="number_step" value={(*number_step).clone()}
                    on_change={Some(Callback::from({ let number_step = number_step.clone(); move |value: String| number_step.set(value) }))} />
                <label class="tp__bulk-tool-check">
                    <Checkbox checked={*number_skip} onchange={Callback::from({ let number_skip = number_skip.clone(); move |event: Event| {
                        if let Some(target) = event.target_dyn_into::<web_sys::HtmlInputElement>() { number_skip.set(target.checked()); }
                    }})} />
                    { translate.t("LABEL.EXPLORER_NUMBER_SKIP_USED") }
                </label>
            </div>
        };
        tool_dialog(
            &translate,
            "LABEL.EXPLORER_BULK_NUMBER",
            "tp__bulk-number-dialog",
            html! { <>{ form }{ body }</> },
            plan.is_err() || *is_saving || props.external_saving,
            close.clone(),
            apply,
        )
    } else {
        html! {}
    };

    let rewrite_dialog = if *tool == Some(BulkTool::Rewrite) {
        let working_items = pending_retry.remaining_items(BulkTool::Rewrite, &items);
        let rewrite_spec = match rewrite_mode.as_str() {
            "prefix" => NameRewriteSpecDto::Prefix { prefix: (*rewrite_prefix).clone() },
            "suffix" => NameRewriteSpecDto::Suffix { suffix: (*rewrite_suffix).clone() },
            _ => NameRewriteSpecDto::Regex {
                pattern: (*rewrite_pattern).clone(),
                replacement: (*rewrite_replacement).clone(),
            },
        };
        // A retry narrows the dialog to the failed items, so the
        // provenances fetched for the full selection are realigned
        // to that subset by override identity before previewing.
        let working_provenances = align_provenances(&items, &rewrite_provenances, &working_items);
        let rewrite_preview =
            build_rewrite_patches_scoped(&working_items, &rewrite_spec, props.scope, &working_provenances);
        let mode_options = Rc::new(vec![
            DropDownOption::new(
                "regex",
                html! { translate.t("LABEL.EXPLORER_REWRITE_REGEX") },
                rewrite_mode.as_str() == "regex",
            ),
            DropDownOption::new(
                "prefix",
                html! { translate.t("LABEL.EXPLORER_REWRITE_PREFIX") },
                rewrite_mode.as_str() == "prefix",
            ),
            DropDownOption::new(
                "suffix",
                html! { translate.t("LABEL.EXPLORER_REWRITE_SUFFIX") },
                rewrite_mode.as_str() == "suffix",
            ),
        ]);
        let on_mode = Callback::from({
            let rewrite_mode = rewrite_mode.clone();
            move |(_, selection): (String, DropDownSelection)| {
                if let DropDownSelection::Single(value) = selection {
                    rewrite_mode.set(value);
                }
            }
        });
        let spec_inputs = match rewrite_mode.as_str() {
            "prefix" => html! {
                <Input label={Some(translate.t("LABEL.EXPLORER_REWRITE_PREFIX"))} name="rewrite_prefix" value={(*rewrite_prefix).clone()}
                    on_change={Some(Callback::from({ let rewrite_prefix = rewrite_prefix.clone(); move |value: String| rewrite_prefix.set(value) }))} />
            },
            "suffix" => html! {
                <Input label={Some(translate.t("LABEL.EXPLORER_REWRITE_SUFFIX"))} name="rewrite_suffix" value={(*rewrite_suffix).clone()}
                    on_change={Some(Callback::from({ let rewrite_suffix = rewrite_suffix.clone(); move |value: String| rewrite_suffix.set(value) }))} />
            },
            _ => html! {
                <>
                    <Input label={Some(translate.t("LABEL.EXPLORER_REWRITE_PATTERN"))} name="rewrite_pattern" value={(*rewrite_pattern).clone()}
                        on_change={Some(Callback::from({ let rewrite_pattern = rewrite_pattern.clone(); move |value: String| rewrite_pattern.set(value) }))} />
                    <Input label={Some(translate.t("LABEL.EXPLORER_REWRITE_REPLACEMENT"))} name="rewrite_replacement" value={(*rewrite_replacement).clone()}
                        on_change={Some(Callback::from({ let rewrite_replacement = rewrite_replacement.clone(); move |value: String| rewrite_replacement.set(value) }))} />
                </>
            },
        };
        let (preview_body, apply_patches_ready) = match &rewrite_preview {
            Ok((applied, skipped)) => {
                let rows = applied.iter().map(|entry| {
                    let item = &working_items[entry.index];
                    let provenance = working_provenances.get(entry.index).and_then(|entry| entry.as_ref());
                    let pairs = rewrite_preview_pairs(item, props.scope, provenance, &entry.patch);
                    html! { <div key={item.virtual_id} class="tp__bulk-tool-row">
                        { for pairs.into_iter().map(|(field, before, after)| {
                            let label_key = if field == "name" { "LABEL.NAME" } else { "LABEL.TITLE" };
                            html! { <span>{ format!("{}: {before} -> {after}", translate.t(label_key)) }</span> }
                        }) }
                    </div> }
                });
                let skipped_html = if skipped.is_empty() {
                    html! {}
                } else {
                    html! { <p class="tp__bulk-tool-skipped">{ format!("{}: {}", translate.t("LABEL.EXPLORER_REWRITE_SKIPPED"), skipped.join(", ")) }</p> }
                };
                let loading_html = if *rewrite_loading {
                    html! { <p class="tp__bulk-tool-skipped">{ translate.t("LABEL.LOADING") }</p> }
                } else {
                    html! {}
                };
                (
                    html! { <>{ error_html.clone() }{ loading_html }<div class="tp__bulk-tool-preview">{ for rows }</div>{ skipped_html }</> },
                    !applied.is_empty(),
                )
            }
            Err(err) => (html! { <p class="tp__bulk-tool-error">{ translate.t(err.message_key) }</p> }, false),
        };
        let apply = {
            let run_apply = run_apply.clone();
            let spec = rewrite_spec.clone();
            let items_for_apply = working_items.clone();
            let provenances_for_apply = working_provenances.clone();
            let scope = props.scope;
            Callback::from(move |_: String| {
                if let Ok((applied, _skipped)) =
                    build_rewrite_patches_scoped(&items_for_apply, &spec, scope, &provenances_for_apply)
                {
                    let patches: Vec<ItemPatchDto> = applied
                        .iter()
                        .map(|entry| make_patch_dto(&items_for_apply[entry.index], entry.patch.clone()))
                        .collect();
                    run_apply.emit((
                        BulkTool::Rewrite,
                        patches,
                        Some(spec.clone()),
                        items_for_apply.clone(),
                        RetryParamSnapshot::Other,
                    ));
                }
            })
        };
        let form = html! {
            <div class="tp__bulk-tool-form">
                <Select name="rewrite_mode" options={mode_options} on_select={on_mode} />
                { spec_inputs }
            </div>
        };
        tool_dialog(
            &translate,
            "LABEL.EXPLORER_BULK_REWRITE",
            "tp__bulk-rewrite-dialog",
            html! { <>{ form }{ preview_body }</> },
            rewrite_apply_disabled(apply_patches_ready, *is_saving || props.external_saving, *rewrite_loading),
            close.clone(),
            apply,
        )
    } else {
        html! {}
    };

    let epg_dialog = if *tool == Some(BulkTool::Epg) {
        let working_items = pending_retry.remaining_items(BulkTool::Epg, &items);
        let live_items: Vec<Rc<UiPlaylistItem>> = working_items
            .iter()
            .filter(|item| OverrideItemKind::from(item.item_type) == OverrideItemKind::Live)
            .cloned()
            .collect();
        let remaining_keys: HashSet<(String, OverrideItemKind, String)> =
            live_items.iter().map(|item| item_override_key(item)).collect();
        let is_retry = pending_retry.is_active_for(BulkTool::Epg);
        let body = match epg_response.as_ref() {
            Some(response) => {
                let rows = response.proposals.iter().enumerate().filter_map(|(index, proposal)| {
                    if is_retry
                        && !remaining_keys.contains(&(proposal.input.clone(), proposal.kind, proposal.id.clone()))
                    {
                        return None;
                    }
                    let accepted = epg_accepted.get(index).copied().unwrap_or(false);
                    let on_toggle = Callback::from({
                        let epg_accepted = epg_accepted.clone();
                        move |event: Event| {
                            if let Some(target) = event.target_dyn_into::<web_sys::HtmlInputElement>() {
                                epg_accepted.set((*epg_accepted).iter().enumerate().map(|(i, value)| if i == index { target.checked() } else { *value }).collect());
                            }
                        }
                    });
                    let proposal_text = proposal.epg_channel_id.clone().unwrap_or_else(|| translate.t("LABEL.EXPLORER_EPG_NO_MATCH"));
                    let score_text = proposal.score.map_or_else(String::new, |score| score.to_string());
                    Some(html! { <div key={index} class="tp__bulk-tool-row">
                        <Checkbox checked={accepted} disabled={proposal.epg_channel_id.is_none()} onchange={on_toggle} />
                        <span>{ proposal.name.clone() }</span><span>{ proposal_text }</span><span>{ score_text }</span>
                    </div> })
                });
                let truncated_note = response.guide_truncated.then(|| {
                    html! { <p class="tp__bulk-tool-skipped">{ translate.t("LABEL.EXPLORER_EPG_GUIDE_TRUNCATED") }</p> }
                });
                html! { <>{ error_html.clone() }{ truncated_note }<div class="tp__bulk-tool-preview">{ for rows }</div></> }
            }
            None => {
                html! { <p>{ if *epg_loading { translate.t("LABEL.LOADING") } else { String::new() } }</p> }
            }
        };
        let apply_disabled = epg_apply_disabled(
            (*epg_response).as_ref(),
            &live_items,
            &epg_accepted,
            *is_saving || props.external_saving,
        );
        let apply = {
            let run_apply = run_apply.clone();
            let live_items = live_items.clone();
            let epg_accepted = epg_accepted.clone();
            let epg_response = epg_response.clone();
            Callback::from(move |_: String| {
                if let Some(response) = (*epg_response).as_ref() {
                    let patches = build_epg_patches(&live_items, &response.proposals, &epg_accepted);
                    run_apply.emit((BulkTool::Epg, patches, None, live_items.clone(), RetryParamSnapshot::Other));
                }
            })
        };
        tool_dialog(
            &translate,
            "LABEL.EXPLORER_BULK_EPG_MATCH",
            "tp__bulk-epg-dialog",
            body,
            apply_disabled,
            close.clone(),
            apply,
        )
    } else {
        html! {}
    };

    let hide_dialog = if matches!(*tool, Some(BulkTool::Hide | BulkTool::Show)) {
        let active_tool = (*tool).unwrap_or(BulkTool::Hide);
        let hidden = active_tool == BulkTool::Hide;
        let working_items = pending_retry.remaining_items(active_tool, &items);
        let title_key = if hidden { "LABEL.EXPLORER_BULK_HIDE" } else { "LABEL.EXPLORER_BULK_SHOW" };
        let body = html! {
            <p>{ translate.t(if hidden { "LABEL.EXPLORER_BULK_HIDE_MSG" } else { "LABEL.EXPLORER_BULK_SHOW_MSG" })
                .replace("{count}", &working_items.len().to_string()) }</p>
        };
        let apply = {
            let run_apply = run_apply.clone();
            let items_for_apply = working_items.clone();
            Callback::from(move |_: String| {
                run_apply.emit((
                    active_tool,
                    build_hidden_patches(&items_for_apply, hidden),
                    None,
                    items_for_apply.clone(),
                    RetryParamSnapshot::Other,
                ));
            })
        };
        tool_dialog(
            &translate,
            title_key,
            "tp__bulk-hide-dialog",
            html! { <>{ error_html.clone() }{ body }</> },
            working_items.is_empty() || *is_saving || props.external_saving,
            close.clone(),
            apply,
        )
    } else {
        html! {}
    };

    let button = |name: &'static str, kind: BulkTool, label_key: &'static str, open_tool: Callback<BulkTool>| {
        let open_tool = open_tool.clone();
        html! {
            <TextButton class="secondary" {name} title={translate.t(label_key)} onclick={Callback::from(move |_: String| open_tool.emit(kind))} />
        }
    };

    html! {
        <>
            <div class="tp__bulk-tools">
                { if is_live && services.auth.has_permission(Permission::PlaylistWrite) {
                    button("bulk_number", BulkTool::Number, "LABEL.EXPLORER_BULK_NUMBER", open_tool.clone())
                } else { html! {} } }
                { button("bulk_rewrite", BulkTool::Rewrite, "LABEL.EXPLORER_BULK_REWRITE", open_tool.clone()) }
                { if is_live && props.target_id.is_some() {
                    button("bulk_epg_match", BulkTool::Epg, "LABEL.EXPLORER_BULK_EPG_MATCH", open_tool.clone())
                } else { html! {} } }
                { button("bulk_hide", BulkTool::Hide, "LABEL.EXPLORER_BULK_HIDE", open_tool.clone()) }
                { button("bulk_show", BulkTool::Show, "LABEL.EXPLORER_BULK_SHOW", open_tool.clone()) }
            </div>
            { number_dialog }
            { rewrite_dialog }
            { epg_dialog }
            { hide_dialog }
        </>
    }
}

/// Merges undo-patched rows onto the current catalog items: fields the
/// undo patch changed (patched differs from the item captured before
/// the save) come from the patched row, everything else stays at the
/// current catalog value. A bulk save that landed while the undo ran
/// therefore keeps its newer values instead of reverting to the
/// captured snapshot. When both sides changed a field, the current
/// value stays; the server holds the saved value and the row converges
/// on the next catalog load.
pub fn merge_undo_patched_onto_current(
    captured: &[Rc<UiPlaylistItem>],
    patched: &[UiPlaylistItem],
    current: &[Rc<UiPlaylistItem>],
) -> Vec<UiPlaylistItem> {
    // One pass per slice: a lookup per patched row would scan the
    // whole catalog for every row of a large bulk save.
    let wanted: HashSet<_> = patched.iter().map(|item| (item.xtream_cluster, item.virtual_id)).collect();
    let index = |items: &[Rc<UiPlaylistItem>]| -> HashMap<_, Rc<UiPlaylistItem>> {
        let mut map = HashMap::with_capacity(wanted.len());
        for item in items {
            let key = (item.xtream_cluster, item.virtual_id);
            if wanted.contains(&key) {
                map.entry(key).or_insert_with(|| Rc::clone(item));
            }
        }
        map
    };
    let captured_by_key = index(captured);
    let current_by_key = index(current);
    patched
        .iter()
        .map(|patched_item| {
            let key = (patched_item.xtream_cluster, patched_item.virtual_id);
            let Some(current_item) = current_by_key.get(&key) else {
                return patched_item.clone();
            };
            let Some(captured_item) = captured_by_key.get(&key) else {
                return patched_item.clone();
            };
            let mut merged = (**current_item).clone();
            if patched_item.name != captured_item.name && current_item.name == captured_item.name {
                merged.name = patched_item.name.clone();
            }
            if patched_item.title != captured_item.title && current_item.title == captured_item.title {
                merged.title = patched_item.title.clone();
            }
            if patched_item.group != captured_item.group && current_item.group == captured_item.group {
                merged.group = patched_item.group.clone();
            }
            if patched_item.logo != captured_item.logo && current_item.logo == captured_item.logo {
                merged.logo = patched_item.logo.clone();
            }
            if patched_item.url != captured_item.url && current_item.url == captured_item.url {
                merged.url = patched_item.url.clone();
            }
            if patched_item.epg_channel_id != captured_item.epg_channel_id
                && current_item.epg_channel_id == captured_item.epg_channel_id
            {
                merged.epg_channel_id = patched_item.epg_channel_id.clone();
            }
            if patched_item.rating != captured_item.rating && current_item.rating == captured_item.rating {
                merged.rating = patched_item.rating;
                merged.effective_rating = patched_item.effective_rating;
                merged.imdb_rating = patched_item.imdb_rating;
                merged.imdb_votes = patched_item.imdb_votes;
                merged.rating_origin = patched_item.rating_origin;
                merged.tmdb_rating = patched_item.tmdb_rating;
            }
            if patched_item.explorer_meta != captured_item.explorer_meta
                && current_item.explorer_meta == captured_item.explorer_meta
            {
                merged.explorer_meta = patched_item.explorer_meta.clone();
            }
            merged
        })
        .collect()
}

/// Whether one serialized field op already matches the stored value: a set
/// equals the stored value, a clear equals a stored null, and a reset equals
/// an absent field.
fn field_op_matches_stored(op: &serde_json::Value, stored: Option<&serde_json::Value>) -> bool {
    let Some(kind) = op.get("op").and_then(serde_json::Value::as_str) else {
        return false;
    };
    match kind {
        "set" => matches!((op.get("value"), stored), (Some(want), Some(have)) if want == have),
        "clear" => matches!(stored, Some(serde_json::Value::Null)),
        "reset" => stored.is_none(),
        _ => false,
    }
}

/// Whether every field `patch` touches already holds the patch target in the
/// stored entry. An entry without any of the touched fields matches only a
/// patch that resets every touched field.
fn patch_already_applied(patch: &ItemOverridePatch, stored: Option<&BTreeMap<String, serde_json::Value>>) -> bool {
    let Ok(serialized) = serde_json::to_value(patch) else {
        return false;
    };
    let Some(fields) = serialized.as_object() else {
        return false;
    };
    fields.iter().all(|(field, op)| {
        if field == "remove_unknown" {
            op.as_array().is_some_and(|names| {
                names.iter().all(|name| {
                    name.as_str().is_some_and(|field_name| stored.is_none_or(|entry| !entry.contains_key(field_name)))
                })
            })
        } else {
            field_op_matches_stored(op, stored.and_then(|entry| entry.get(field)))
        }
    })
}

/// Settles failed undo patches whose target the server already holds, for
/// example after a save committed but its response was lost. Each remaining
/// file reloads once through the injected fetch; a file settles only when
/// every patch in it already matches the stored entries. A failed or invalid
/// reload leaves the patches remaining, so genuine conflicts keep the
/// no-rebase behavior.
async fn settle_applied_undo_patches<FOv, FutOv>(
    scope: OverrideScopeDto,
    target_name: Option<&str>,
    remaining: Vec<ItemPatchDto>,
    classes: &HashMap<String, Vec<String>>,
    fetch_overrides: FOv,
) -> (Vec<ItemPatchDto>, Vec<ItemPatchDto>)
where
    FOv: Fn(OverrideScopeDto, String) -> FutOv,
    FutOv: Future<Output = Result<Option<OverrideFileDto>, String>>,
{
    let mut grouped: BTreeMap<String, Vec<ItemPatchDto>> = BTreeMap::new();
    for patch in remaining {
        let file_name = match scope {
            OverrideScopeDto::Target => target_name.unwrap_or_default().to_string(),
            OverrideScopeDto::Input => resolved_parent_input(classes, patch.input.as_deref().unwrap_or_default()),
        };
        grouped.entry(file_name).or_default().push(patch);
    }
    let mut settled = Vec::new();
    let mut still_remaining = Vec::new();
    for (file_name, group) in grouped {
        let group_settled = match fetch_overrides(scope, file_name.clone()).await {
            Ok(Some(file)) if override_file_dto_error(&file).is_none() => {
                let stored_by_key = entry_fields_map(&file.entries, &file_name, classes);
                group.iter().all(|patch| {
                    let key = (
                        resolved_parent_input(classes, patch.input.as_deref().unwrap_or_default()),
                        patch.kind,
                        patch.id.clone(),
                    );
                    patch_already_applied(&patch.patch, stored_by_key.get(&key))
                })
            }
            // An absent file is a verified empty map.
            Ok(None) => group.iter().all(|patch| patch_already_applied(&patch.patch, None)),
            _ => false,
        };
        if group_settled {
            settled.extend(group);
        } else {
            still_remaining.extend(group);
        }
    }
    (settled, still_remaining)
}

/// Runs one undo snapshot end to end using its captured post-save file revisions so
/// intervening edits trigger a conflict and stay in `remaining_patches` without rebasing.
pub async fn apply_undo_snapshot(
    services: &Services,
    snapshot: &UndoSnapshot,
    catalog_items: &[Rc<UiPlaylistItem>],
    target_id: Option<u16>,
    target_name: Option<&str>,
    rating_source: ImdbRatingSource,
    classes: &HashMap<String, Vec<String>>,
) -> ApplyUndoOutcome {
    apply_undo_snapshot_with(
        snapshot,
        catalog_items,
        target_id,
        target_name,
        rating_source,
        classes,
        |file_scope, file_name| async move {
            services.playlist.get_overrides(file_scope, &file_name).await.map_err(|err| err.to_string())
        },
        |request| async move { save_one(services, &request).await },
        |input, kind, id, tgt_id| async move {
            services.playlist.get_override_item(&input, kind, &id, tgt_id).await.map_err(|err| err.to_string())
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_undo_snapshot_with<FOv, FutOv, FSave, FutSave, FIt, FutIt>(
    snapshot: &UndoSnapshot,
    catalog_items: &[Rc<UiPlaylistItem>],
    target_id: Option<u16>,
    target_name: Option<&str>,
    rating_source: ImdbRatingSource,
    classes: &HashMap<String, Vec<String>>,
    fetch_overrides: FOv,
    save_request: FSave,
    fetch_override_item: FIt,
) -> ApplyUndoOutcome
where
    FOv: Fn(OverrideScopeDto, String) -> FutOv + Clone,
    FutOv: Future<Output = Result<Option<OverrideFileDto>, String>>,
    FSave: Fn(OverrideSaveRequest) -> FutSave,
    FutSave: Future<Output = Result<String, String>>,
    FIt: Fn(String, OverrideItemKind, String, Option<u16>) -> FutIt,
    FutIt: Future<Output = Result<Option<OverrideProvenanceDto>, String>>,
{
    let save_outcome = save_patch_sets_with(
        snapshot.scope,
        snapshot.target_name.as_deref(),
        snapshot.patches.clone(),
        None,
        &snapshot.revisions,
        true,
        classes,
        fetch_overrides.clone(),
        save_request,
    )
    .await;
    let mut saved_patches = save_outcome.filter_patches(snapshot.scope, &snapshot.patches);
    let mut remaining_patches = save_outcome.remaining_patches(snapshot.scope, &snapshot.patches);
    if !remaining_patches.is_empty() {
        // A save that committed but lost its response leaves the patches
        // remaining at the stale base revision forever. Reload each failed
        // file once and settle the patches the server already holds.
        let (settled, still_remaining) = settle_applied_undo_patches(
            snapshot.scope,
            snapshot.target_name.as_deref(),
            remaining_patches,
            classes,
            fetch_overrides.clone(),
        )
        .await;
        saved_patches.extend(settled);
        remaining_patches = still_remaining;
    }
    // The reported error belongs to a file still remaining after settlement.
    let save_error =
        save_outcome.error_for_patches(snapshot.scope, snapshot.target_name.as_deref(), classes, &remaining_patches);
    let pairs: Vec<(&Rc<UiPlaylistItem>, &ItemOverridePatch)> = catalog_items
        .iter()
        .filter_map(|item| {
            saved_patches.iter().find(|patch| patch_matches_item(patch, item)).map(|own| (item, &own.patch))
        })
        .collect();
    let (patched, prov_warning) = patch_items_with_provenance_using(
        pairs,
        snapshot.scope,
        target_id,
        target_name.or(snapshot.target_name.as_deref()),
        None,
        rating_source,
        classes,
        fetch_overrides,
        fetch_override_item,
    )
    .await;
    ApplyUndoOutcome { patched, remaining_patches, error: save_error.or(prov_warning) }
}

#[cfg(test)]
#[path = "bulk_tools.test.rs"]
mod tests;
