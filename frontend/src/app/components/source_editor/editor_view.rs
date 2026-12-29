use crate::{
    app::{
        components::{
            add_link, auto_unlink_target_outputs, block_plugin_id, block_warning_key,
            bouquet_editor::TargetBouquetView,
            can_connect, epg_accounts, epg_source_name, epg_sources_without_account, move_epg_sources,
            plugin_block_label, plugin_issue_text, plugin_ref_issue, remove_link, rename_epg_account, rename_link,
            source_editor::layout::{layout, plugin_tile_origin},
            sync_epg_connections, target_is_music_only, target_media_kind, use_plugin_ui, AutoUnlinkedOutput, Block,
            BlockId, BlockInstance, BlockSpec, BlockType, BlockView, Connection, EditMode, InputRow, PageHeader,
            PluginTileKind, PluginTileView, PortStatus, SourceEditorContext, SourceEditorForm, SourceEditorSidebar,
            SubsonicApiHint, TargetMediaKind, TextButton, BLOCK_HEIGHT, BLOCK_WIDTH, TOAST_IPTV_AUTO_UNLINKED,
            TOAST_MULTIPLE_SUBSONIC_AUTO_UNLINKED, TOAST_SUBSONIC_AUTO_UNLINKED,
        },
        ConfigContext, PlaylistContext,
    },
    hooks::{is_text_input_focused, use_key_down, use_service_context, use_unsaved_changes_guard},
    i18n::use_translation,
    model::DialogResult,
    services::DialogService,
};
use gloo_timers::callback::Timeout;
use shared::{
    model::{
        permission::Permission, ConfigInputDto, ConfigInputStagedDto, ConfigSourceDto, ConfigTargetDto,
        HdHomeRunTargetOutputDto, InputType, M3uTargetOutputDto, NamedEpgSourceDto, OutputMediaViolation,
        PluginSlotDto, PluginTargetOutputDto, SourcesConfigDto, StremioTargetOutputDto, StrmTargetOutputDto,
        SubsonicTargetOutputDto, TargetOutputDto, XtreamTargetOutputDto,
    },
    utils::BATCH_SCHEME_PREFIX,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
};
use wasm_bindgen::{prelude::Closure, JsCast};
use web_sys::{window, Element, Event, HtmlElement, KeyboardEvent, MouseEvent, TouchEvent, WheelEvent};
use yew::{platform::spawn_local, prelude::*};

const PENDING_LINE: &str = "pending-line";
const SELECTION_RECT: &str = "selection-rect";

const BLOCK_MIDDLE_Y: f32 = BLOCK_HEIGHT / 2.0;
const PORT_SNAP_THRESHOLD: f32 = 100.0;
const CLONE_OFFSET: f32 = 30.0;
const MIN_ZOOM_FACTOR: f32 = 0.5;
const MAX_ZOOM_FACTOR: f32 = 1.0;
const ZOOM_INDICATOR_TIMEOUT_MS: u32 = 900;

const LABEL_SOURCE_EDITOR: &str = "LABEL.SOURCE_EDITOR";
const LABEL_SAVE: &str = "LABEL.SAVE";

type Position = (f32, f32);
type MoveBlockParams = (f32, f32, Position, Vec<(BlockId, Position)>);
type BlockCreatePosition = (BlockSpec, Position);

#[derive(Properties, Clone, PartialEq)]
pub struct SourceEditorProps {
    #[prop_or_default]
    pub on_sources_change: Option<Callback<SourcesConfigDto>>,
    #[prop_or(true)]
    pub show_save_button: bool,
}

#[derive(Clone, PartialEq)]
struct DragState {
    block_id: Option<BlockId>,
    drag_offset: Position,
    sidebar_drag_offset: Position,
    dragging_group: HashSet<BlockId>,
}

impl Default for DragState {
    fn default() -> Self {
        Self {
            block_id: None,
            drag_offset: (0.0f32, 0.0f32),
            dragging_group: HashSet::<BlockId>::new(),
            sidebar_drag_offset: (0.0f32, 0.0f32),
        }
    }
}

impl DragState {
    pub fn with_drag_block_offset(&mut self, block_id: BlockId, drag_offset: Position) {
        self.block_id = Some(block_id);
        self.drag_offset = (drag_offset.0, drag_offset.1);
    }

    pub(crate) fn reset_dragging(&mut self) {
        self.block_id = None;
        self.drag_offset = (0.0f32, 0.0f32);
        self.dragging_group.clear();
        self.sidebar_drag_offset = (0.0f32, 0.0f32);
    }
}

#[derive(Clone, PartialEq)]
struct SelectionState {
    is_selecting: bool,
    select_rect_elem: Option<Element>,
    selection_rect: Option<(f32, f32, f32, f32)>, // x,y,w,h relative to canva;
    selection_start: Position,
    selected_blocks: HashSet<BlockId>,
    group_initial_positions: Vec<(BlockId, Position)>,
    group_anchor_mouse: Position,
}

impl Default for SelectionState {
    fn default() -> Self {
        Self {
            is_selecting: false,
            select_rect_elem: None,
            selection_rect: None,
            selection_start: (0.0f32, 0.0f32),
            selected_blocks: HashSet::<BlockId>::new(),
            group_initial_positions: Vec::<(BlockId, Position)>::new(),
            group_anchor_mouse: (0.0f32, 0.0f32),
        }
    }
}

impl SelectionState {
    pub fn reset_selection(&mut self) {
        self.is_selecting = false;
        if let Some(rect) = &self.select_rect_elem {
            let _ = hide_selection_rect(rect);
        }
        self.selection_rect = None;
        self.selection_start = (0.0f32, 0.0f32);
        self.selected_blocks.clear();
        self.group_initial_positions.clear();
        self.group_anchor_mouse = (0.0f32, 0.0f32);
    }

    pub fn stop_selection(&mut self) {
        self.is_selecting = false;
        if let Some(rect) = &self.select_rect_elem {
            let _ = hide_selection_rect(rect);
        }
        self.selection_rect = None;
        self.selection_start = (0.0f32, 0.0f32);
    }

    pub fn with_selecting_start_rect_and_clear_blocks(
        &mut self,
        is_selecting: bool,
        selection_start: Position,
        selection_rect: Option<(f32, f32, f32, f32)>,
    ) {
        self.is_selecting = is_selecting;
        self.selection_rect = selection_rect;
        self.selection_start = selection_start;
        self.selected_blocks.clear();
    }

    pub fn with_selecting_start_and_rect(
        &mut self,
        is_selecting: bool,
        selection_start: Position,
        selection_rect: Option<(f32, f32, f32, f32)>,
    ) {
        self.is_selecting = is_selecting;
        self.selection_rect = selection_rect;
        self.selection_start = selection_start;
    }

    pub(crate) fn with_cleared_blocks(&mut self, block_id: BlockId) {
        let updated_selections: HashSet<BlockId> = self
            .selected_blocks
            .iter()
            .filter(|&&id| id != block_id)
            .map(|&id| if id > block_id { id - 1 } else { id })
            .collect();

        self.selected_blocks = updated_selections;
    }
}

struct EditorState {
    canvas_offset: Position,
    zoom_factor: f32,
    pinch_distance: Option<f32>,
    pan_start: Position,
    drag: DragState,
    selection: SelectionState,
    next_id: BlockId,
    blocks: Vec<Block>,
    connections: Vec<Connection>,
    block_elements: HashMap<BlockId, HtmlElement>,
    connection_elements: HashMap<(BlockId, BlockId), Element>,
    pending_line: Option<(Position, Position)>,
    pending_line_element: Option<Element>,
    pending_connection: Option<BlockId>,
    is_panning: bool,
}

impl Default for EditorState {
    fn default() -> Self {
        Self {
            canvas_offset: (0.0f32, 0.0f32),
            zoom_factor: 1.0,
            pinch_distance: None,
            pan_start: (0.0f32, 0.0f32),
            drag: DragState::default(),
            selection: SelectionState::default(),
            next_id: 1,
            blocks: Vec::<Block>::new(),
            connections: Vec::<Connection>::new(),
            block_elements: HashMap::<BlockId, HtmlElement>::new(),
            connection_elements: HashMap::<(BlockId, BlockId), Element>::new(),
            pending_line: None,
            pending_line_element: None,
            pending_connection: None,
            is_panning: false,
        }
    }
}

impl EditorState {
    pub fn get_block(&self, block_id: BlockId) -> Option<&Block> {
        block_id.checked_sub(1).and_then(|idx| self.blocks.get(idx as usize))
    }

    pub fn get_block_mut(&mut self, block_id: BlockId) -> Option<&mut Block> {
        block_id.checked_sub(1).and_then(|idx| self.blocks.get_mut(idx as usize))
    }

    pub fn clear_pending(&mut self) {
        self.pending_connection = None;
        self.pending_line = None;
        self.pending_line_element = None;
    }
}

/// Re-evaluates the given targets after their inputs changed and removes
/// the output connections that no longer fit (see
/// [`auto_unlink_target_outputs`]).
fn auto_unlink_targets(state: &mut EditorState, target_ids: &[BlockId]) -> Vec<AutoUnlinkedOutput> {
    let mut unlinked = Vec::new();
    for target_id in target_ids {
        unlinked.extend(auto_unlink_target_outputs(&state.blocks, &mut state.connections, *target_id));
    }
    unlinked
}

/// Duplicates the current block selection and any connections fully contained in it.
fn duplicate_selection_in_graph(editor_state: &mut EditorState) -> (bool, Vec<AutoUnlinkedOutput>) {
    let mut selected: Vec<BlockId> = editor_state.selection.selected_blocks.iter().copied().collect();
    if selected.is_empty() {
        return (false, Vec::new());
    }
    // Clone in id order so new ids are allocated deterministically.
    selected.sort_unstable();
    let selected_set: HashSet<BlockId> = selected.iter().copied().collect();

    // Track names per namespace, kept current as clone names are minted.
    let mut input_names: HashSet<String> = editor_state
        .blocks
        .iter()
        .filter_map(|b| match &b.instance {
            BlockInstance::Input(dto) => Some(dto.name.to_string()),
            _ => None,
        })
        .collect();
    let mut target_names: HashSet<String> = editor_state
        .blocks
        .iter()
        .filter_map(|b| match &b.instance {
            BlockInstance::Target(dto) => Some(dto.name.clone()),
            _ => None,
        })
        .collect();

    let mut epg_source_names: HashSet<String> =
        editor_state.blocks.iter().filter_map(epg_source_name).map(ToString::to_string).collect();
    let mut epg_source_rename: Vec<(String, String)> = Vec::new();

    let mut old_to_new: HashMap<BlockId, BlockId> = HashMap::new();
    let mut input_rename: HashMap<String, String> = HashMap::new();
    let mut new_blocks: Vec<Block> = Vec::with_capacity(selected.len());

    for old_id in &selected {
        let Some(source) = editor_state.blocks.iter().find(|b| b.id == *old_id) else {
            continue;
        };
        let block_type = source.block_type;
        let position = (source.position.0 + CLONE_OFFSET, source.position.1 + CLONE_OFFSET);
        let source_instance = source.instance.clone();
        let new_id = editor_state.next_id;
        editor_state.next_id += 1;
        old_to_new.insert(*old_id, new_id);

        let instance = match &source_instance {
            BlockInstance::Input(dto) => {
                let mut cloned = dto.as_ref().clone();
                let old_name = cloned.name.to_string();
                let new_name = unique_copy_name(&old_name, &input_names);
                if !new_name.is_empty() {
                    input_names.insert(new_name.clone());
                    if !old_name.trim().is_empty() {
                        input_rename.insert(old_name, new_name.clone());
                    }
                    cloned.name = new_name.into();
                }
                BlockInstance::Input(Rc::new(cloned))
            }
            BlockInstance::Target(dto) => {
                let mut cloned = dto.as_ref().clone();
                let new_name = unique_copy_name(&cloned.name, &target_names);
                if !new_name.is_empty() {
                    target_names.insert(new_name.clone());
                    cloned.name = new_name;
                }
                BlockInstance::Target(Rc::new(cloned))
            }
            BlockInstance::Output(dto) => BlockInstance::Output(Rc::new(dto.as_ref().clone())),
            BlockInstance::EpgSource(dto) => {
                let mut cloned = dto.as_ref().clone();
                let new_name = unique_copy_name(&cloned.name, &epg_source_names);
                if !new_name.is_empty() {
                    epg_source_names.insert(new_name.clone());
                    epg_source_rename.push((cloned.name.trim().to_string(), new_name.clone()));
                    cloned.name = new_name;
                }
                BlockInstance::EpgSource(Rc::new(cloned))
            }
        };

        new_blocks.push(Block { id: new_id, block_type, position, instance });
    }

    if new_blocks.is_empty() {
        return (false, Vec::new());
    }

    // When a staged input and its provider are cloned together, point the
    // clone at the cloned provider instead of the original.
    for block in &mut new_blocks {
        let replacement = if let BlockInstance::Input(dto) = &block.instance {
            dto.staged
                .as_ref()
                .and_then(|staged| staged.for_input.as_deref())
                .and_then(|provider| input_rename.get(provider))
                .map(|new_provider| {
                    let mut cloned = dto.as_ref().clone();
                    if let Some(staged) = cloned.staged.as_mut() {
                        staged.for_input = Some(new_provider.clone().into());
                    }
                    BlockInstance::Input(Rc::new(cloned))
                })
        } else {
            None
        };
        if let Some(instance) = replacement {
            block.instance = instance;
        }
    }

    // The same for an input that is cloned together with its EPG source.
    for block in &mut new_blocks {
        for (old_name, new_name) in &epg_source_rename {
            rename_link(block, old_name, new_name);
        }
        for (old_name, new_name) in &input_rename {
            rename_epg_account(block, old_name.trim(), new_name);
        }
    }

    // Duplicate connections fully contained in the selection.
    let cloned_connections: Vec<Connection> = editor_state
        .connections
        .iter()
        .filter(|c| selected_set.contains(&c.from) && selected_set.contains(&c.to))
        .filter_map(|c| match (old_to_new.get(&c.from), old_to_new.get(&c.to)) {
            (Some(&from), Some(&to)) => Some(Connection { from, to }),
            _ => None,
        })
        .collect();

    let new_ids: HashSet<BlockId> = new_blocks.iter().map(|b| b.id).collect();
    editor_state.blocks.extend(new_blocks);
    editor_state.connections.extend(cloned_connections);
    sync_epg_connections(&editor_state.blocks, &mut editor_state.connections);
    editor_state.selection.selected_blocks = new_ids;
    editor_state.block_elements.clear();
    editor_state.connection_elements.clear();
    (true, Vec::new())
}

/// The targets one input block feeds, by connection to a target block.
fn targets_fed_by(state: &EditorState, input_id: BlockId) -> Vec<BlockId> {
    state
        .connections
        .iter()
        .filter(|connection| connection.from == input_id)
        .filter_map(|connection| state.get_block(connection.to))
        .filter(|block| block.block_type.is_target())
        .map(|block| block.id)
        .collect()
}

/// Deletes one block and renumbers the following block ids,
/// without re-evaluating any target. Returns whether a block
/// was deleted.
fn delete_block_no_unlink(state: &mut EditorState, block_id: BlockId) -> bool {
    let Some(block) = state.get_block(block_id) else { return false };
    if let Some(name) = epg_source_name(block).map(ToString::to_string) {
        for block in &mut state.blocks {
            remove_link(block, &name);
        }
    }
    state.blocks.retain(|block| block.id != block_id);
    state.connections.retain(|connection| connection.from != block_id && connection.to != block_id);
    for block in &mut state.blocks {
        if block.id >= block_id {
            block.id -= 1;
        }
    }
    for connection in &mut state.connections {
        if connection.from >= block_id {
            connection.from -= 1;
        }
        if connection.to >= block_id {
            connection.to -= 1;
        }
    }
    let max_id = state.blocks.iter().map(|block| block.id).max().unwrap_or(0);
    state.next_id = max_id + 1;
    true
}

/// Deletes one block, renumbers the following block ids, then removes the
/// output connections that stop fitting the targets the block fed.
/// Returns whether a block was deleted and what got auto-unlinked.
fn remove_block_from_graph(state: &mut EditorState, block_id: BlockId) -> (bool, Vec<AutoUnlinkedOutput>) {
    remove_blocks_from_graph(state, &[block_id])
}

/// Deletes every given block first, renumbering after each one,
/// and only then re-evaluates the surviving targets the deleted
/// inputs fed. Deleting one block at a time would auto-unlink
/// (and warn about) outputs that the same Delete gesture removes
/// anyway. Returns whether anything was deleted and what got
/// auto-unlinked.
fn remove_blocks_from_graph(state: &mut EditorState, block_ids: &[BlockId]) -> (bool, Vec<AutoUnlinkedOutput>) {
    let deleted: Vec<BlockId> = block_ids
        .iter()
        .copied()
        .filter(|id| state.get_block(*id).is_some())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if deleted.is_empty() {
        return (false, Vec::new());
    }
    // Targets fed by a deleted input, minus the targets deleted
    // themselves, remapped through every renumbering below.
    let affected: Vec<BlockId> = deleted
        .iter()
        .flat_map(|id| targets_fed_by(state, *id))
        .filter(|target_id| !deleted.contains(target_id))
        .map(|target_id| target_id - deleted.iter().filter(|id| **id < target_id).count() as BlockId)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let mut ordered = deleted;
    ordered.sort_unstable_by(|a, b| b.cmp(a));
    let mut changed = false;
    for id in ordered {
        changed |= delete_block_no_unlink(state, id);
    }
    let unlinked = if changed { auto_unlink_targets(state, &affected) } else { Vec::new() };
    (changed, unlinked)
}

/// Deletes one connection, then removes the output connections that stop
/// fitting when an input-to-target connection went away.
fn remove_connection_from_graph(
    state: &mut EditorState,
    from: BlockId,
    to: BlockId,
) -> (bool, Vec<AutoUnlinkedOutput>) {
    let affected: Vec<BlockId> = match (state.get_block(from), state.get_block(to)) {
        (Some(from_block), Some(to_block))
            if from_block.block_type.is_input()
                && !matches!(from_block.block_type, BlockType::InputStaged)
                && to_block.block_type.is_target() =>
        {
            vec![to]
        }
        _ => Vec::new(),
    };
    if let Some(name) = state.get_block(from).and_then(epg_source_name).map(ToString::to_string) {
        if let Some(input) = state.get_block_mut(to) {
            remove_link(input, &name);
        }
    }
    let before_connections = state.connections.len();
    state.connections.retain(|connection| !(connection.from == from && connection.to == to));
    let changed = before_connections != state.connections.len();
    let unlinked = if changed { auto_unlink_targets(state, &affected) } else { Vec::new() };
    (changed, unlinked)
}

/// Applies a form change to one block. An input change re-evaluates every
/// target the input feeds, so a changed input type unlinks outputs that
/// stop fitting.
fn apply_block_instance(
    state: &mut EditorState,
    block_id: BlockId,
    instance: BlockInstance,
) -> Vec<AutoUnlinkedOutput> {
    let is_input = matches!(instance, BlockInstance::Input(_));
    if let BlockInstance::EpgSource(source) = &instance {
        let old_name = state.get_block(block_id).and_then(epg_source_name).map(ToString::to_string);
        if let Some(old_name) = old_name.filter(|name| *name != source.name) {
            for block in &mut state.blocks {
                rename_link(block, &old_name, &source.name);
            }
        }
    }
    if let BlockInstance::Input(input) = &instance {
        let old_name = state.get_block(block_id).and_then(|block| match &block.instance {
            BlockInstance::Input(old) => Some(old.name.trim().to_string()),
            _ => None,
        });
        if let Some(old_name) = old_name.filter(|name| !name.is_empty() && name != input.name.trim()) {
            for block in &mut state.blocks {
                rename_epg_account(block, &old_name, input.name.trim());
            }
        }
    }
    if let Some(block) = state.get_block_mut(block_id) {
        block.instance = match instance {
            BlockInstance::Input(input_cfg) => {
                let mut normalized_input = input_cfg.as_ref().clone();
                normalize_input_type_by_url(&mut normalized_input, block.block_type);
                BlockInstance::Input(Rc::new(normalized_input))
            }
            other => other,
        };
    }
    sync_epg_connections(&state.blocks, &mut state.connections);
    if !is_input {
        return Vec::new();
    }
    let affected = targets_fed_by(state, block_id);
    auto_unlink_targets(state, &affected)
}

const EPG_ACCOUNT_IN_USE: &str = "MESSAGES.EPG_SOURCE_INPUT_IN_USE";

fn target_type_label_key(target_type: shared::model::TargetType) -> &'static str {
    match target_type {
        shared::model::TargetType::Xtream => "SOURCE_EDITOR.BRICK_OutputXtream",
        shared::model::TargetType::M3u => "SOURCE_EDITOR.BRICK_OutputM3u",
        shared::model::TargetType::Strm => "SOURCE_EDITOR.BRICK_OutputStrm",
        shared::model::TargetType::HdHomeRun => "SOURCE_EDITOR.BRICK_OutputHdHomeRun",
        shared::model::TargetType::Plugin => "SOURCE_EDITOR.BRICK_OutputPlugin",
        shared::model::TargetType::Subsonic => "SOURCE_EDITOR.BRICK_OutputSubsonic",
        shared::model::TargetType::Stremio => "SOURCE_EDITOR.BRICK_OutputStremio",
    }
}

/// The one toast text for a batch of auto-unlinked outputs, or `None`
/// when nothing was disconnected.
fn auto_unlink_toast_text(
    unlinked: &[AutoUnlinkedOutput],
    mut translate: impl FnMut(&str) -> String,
) -> Option<String> {
    if unlinked.is_empty() {
        return None;
    }
    let parts: Vec<String> = unlinked
        .iter()
        .map(|item| match item.violation {
            OutputMediaViolation::SubsonicWithoutMusicInput => {
                translate(TOAST_SUBSONIC_AUTO_UNLINKED).replace("{target}", &item.target_name)
            }
            OutputMediaViolation::IptvOutputOnMusicOnly(output_type) => {
                let output_label = translate(target_type_label_key(output_type));
                translate(TOAST_IPTV_AUTO_UNLINKED)
                    .replace("{output}", &output_label)
                    .replace("{target}", &item.target_name)
            }
            OutputMediaViolation::MultipleSubsonicOutputs => {
                translate(TOAST_MULTIPLE_SUBSONIC_AUTO_UNLINKED).replace("{target}", &item.target_name)
            }
        })
        .collect();
    Some(parts.join("; "))
}

fn clear_active_interaction(editor_state: &mut EditorState) -> bool {
    let had_active_interaction = editor_state.is_panning
        || editor_state.drag.block_id.is_some()
        || editor_state.selection.is_selecting
        || editor_state.selection.selection_rect.is_some()
        || editor_state.pinch_distance.is_some();
    editor_state.block_elements.clear();
    editor_state.connection_elements.clear();
    if editor_state.drag.block_id.is_some() {
        editor_state.drag.reset_dragging();
    }
    editor_state.selection.stop_selection();
    editor_state.is_panning = false;
    editor_state.pinch_distance = None;
    had_active_interaction
}

fn is_canvas_background(target: Option<&web_sys::Element>, canvas: Option<&web_sys::Element>) -> bool {
    let (Some(target), Some(canvas)) = (target, canvas) else {
        return false;
    };
    target.is_same_node(Some(canvas)) || target.tag_name().eq_ignore_ascii_case("svg")
}

fn start_canvas_pan(editor_state: &mut EditorState, client_x: f32, client_y: f32) {
    editor_state.selection.reset_selection();
    editor_state.is_panning = true;
    editor_state.pan_start = (client_x, client_y);
}

fn pan_canvas(editor_state: &mut EditorState, client_x: f32, client_y: f32) -> MoveBlockParams {
    let (start_x, start_y) = editor_state.pan_start;
    let dx = client_x - start_x;
    let dy = client_y - start_y;
    let (canvas_ox, canvas_oy) = editor_state.canvas_offset;
    editor_state.canvas_offset = (canvas_ox + dx, canvas_oy + dy);
    editor_state.pan_start = (client_x, client_y);

    let initial_positions: Vec<(BlockId, Position)> = editor_state.blocks.iter().map(|b| (b.id, b.position)).collect();

    (0.0, 0.0, (0.0, 0.0), initial_positions)
}

fn start_block_drag(editor_state: &mut EditorState, block_id: BlockId, canvas_pos: (f32, f32), ctrl_key: bool) {
    let Some(block) = editor_state.get_block(block_id).cloned() else {
        return;
    };

    editor_state.selection.group_initial_positions.clear();
    editor_state.drag.dragging_group.clear();

    let (selected_blocks, new_selection) = {
        let is_selected = editor_state.selection.selected_blocks.contains(&block_id);

        if is_selected && ctrl_key {
            editor_state.selection.selected_blocks.remove(&block_id);
            (editor_state.selection.selected_blocks.clone(), None)
        } else if !is_selected {
            (HashSet::from([block_id]), Some(block_id))
        } else {
            (editor_state.selection.selected_blocks.clone(), None)
        }
    };

    let initial_pos: Vec<(BlockId, Position)> =
        selected_blocks.iter().filter_map(|id| editor_state.get_block(*id).map(|b| (*id, b.position))).collect();

    editor_state.drag.dragging_group = selected_blocks;
    editor_state.selection.group_initial_positions = initial_pos;

    editor_state
        .drag
        .with_drag_block_offset(block_id, (canvas_pos.0 - block.position.0, canvas_pos.1 - block.position.1));

    if let Some(block) = new_selection {
        if !ctrl_key {
            editor_state.selection.selected_blocks.clear();
        }
        editor_state.selection.selected_blocks.insert(block);
    }

    editor_state.selection.group_anchor_mouse = canvas_pos;
}

fn compute_drag_move_params(editor_state: &EditorState, canvas_x: f32, canvas_y: f32) -> Option<MoveBlockParams> {
    let block_id = editor_state.drag.block_id?;
    if editor_state.drag.dragging_group.contains(&block_id)
        && !editor_state.selection.group_initial_positions.is_empty()
    {
        Some((
            canvas_x,
            canvas_y,
            editor_state.selection.group_anchor_mouse,
            editor_state.selection.group_initial_positions.clone(),
        ))
    } else {
        editor_state.get_block(block_id).map(|block| {
            (canvas_x, canvas_y, editor_state.selection.group_anchor_mouse, vec![(block_id, block.position)])
        })
    }
}

fn screen_from_world(position: Position, canvas_offset: Position, zoom_factor: f32) -> Position {
    ((position.0 * zoom_factor) + canvas_offset.0, (position.1 * zoom_factor) + canvas_offset.1)
}

fn world_from_screen(position: Position, canvas_offset: Position, zoom_factor: f32) -> Position {
    ((position.0 - canvas_offset.0) / zoom_factor, (position.1 - canvas_offset.1) / zoom_factor)
}

fn clamp_zoom_factor(zoom_factor: f32) -> f32 { zoom_factor.clamp(MIN_ZOOM_FACTOR, MAX_ZOOM_FACTOR) }

fn initial_layout_view_transform() -> (Position, f32) { ((0.0, 0.0), 1.0) }

fn reset_layout_view(editor_state: &mut EditorState) {
    let (offset, zoom) = initial_layout_view_transform();
    editor_state.canvas_offset = offset;
    editor_state.zoom_factor = zoom;
}

fn apply_zoom_at_screen_point(editor_state: &mut EditorState, next_zoom: f32, anchor_screen: Position) -> bool {
    let next_zoom = clamp_zoom_factor(next_zoom);
    if (next_zoom - editor_state.zoom_factor).abs() < f32::EPSILON {
        return false;
    }

    let world_anchor = world_from_screen(anchor_screen, editor_state.canvas_offset, editor_state.zoom_factor);
    editor_state.zoom_factor = next_zoom;
    editor_state.canvas_offset =
        (anchor_screen.0 - (world_anchor.0 * next_zoom), anchor_screen.1 - (world_anchor.1 * next_zoom));
    true
}

/// The instance a new block starts with. A plugin tile's block already names
/// its plugin, so its form opens with the plugin's own fields.
fn create_instance(spec: &BlockSpec) -> BlockInstance {
    match spec.block_type {
        BlockType::InputXtream => BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::Xtream))),
        BlockType::InputM3u => BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::M3u))),
        BlockType::InputLibrary => BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::Library))),
        BlockType::InputMusicLibrary => {
            BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::MusicLibrary)))
        }
        BlockType::InputMusicRadio => {
            BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::MusicRadio)))
        }
        BlockType::InputTvChannel => BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::TvChannel))),
        BlockType::InputMediaServer => {
            BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::Jellyfin)))
        }
        BlockType::InputStalker => BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::Stalker))),
        BlockType::InputStaged => BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(InputType::Staged))),
        BlockType::InputPlugin => {
            let mut input = ConfigInputDto::new_with_type(InputType::Plugin);
            input.plugin = spec.plugin.as_deref().map(Arc::from);
            BlockInstance::Input(Rc::new(input))
        }
        BlockType::EpgSource => BlockInstance::EpgSource(Rc::new(NamedEpgSourceDto::default())),
        BlockType::Target => {
            let dto = ConfigTargetDto { name: String::new(), ..ConfigTargetDto::default() };
            BlockInstance::Target(Rc::new(dto))
        }
        BlockType::OutputM3u => BlockInstance::Output(Rc::new(TargetOutputDto::M3u(M3uTargetOutputDto::default()))),
        BlockType::OutputXtream => {
            BlockInstance::Output(Rc::new(TargetOutputDto::Xtream(XtreamTargetOutputDto::default())))
        }
        BlockType::OutputHdHomeRun => {
            BlockInstance::Output(Rc::new(TargetOutputDto::HdHomeRun(HdHomeRunTargetOutputDto::default())))
        }
        BlockType::OutputStrm => BlockInstance::Output(Rc::new(TargetOutputDto::Strm(StrmTargetOutputDto::default()))),
        BlockType::OutputPlugin => BlockInstance::Output(Rc::new(TargetOutputDto::Plugin(PluginTargetOutputDto {
            plugin: spec.plugin.clone().unwrap_or_default(),
            ..PluginTargetOutputDto::default()
        }))),
        BlockType::OutputSubsonic => {
            BlockInstance::Output(Rc::new(TargetOutputDto::Subsonic(SubsonicTargetOutputDto::default())))
        }
        BlockType::OutputStremio => {
            BlockInstance::Output(Rc::new(TargetOutputDto::Stremio(StremioTargetOutputDto::default())))
        }
    }
}

fn create_block(block_id: BlockId, block_type: BlockType, instance: BlockInstance) -> Block {
    Block { id: block_id, block_type, position: (0.0, 0.0), instance }
}

fn create_output_instance(output: &TargetOutputDto) -> (BlockInstance, BlockType) {
    match output {
        TargetOutputDto::Xtream(dto) => {
            (BlockInstance::Output(Rc::new(TargetOutputDto::Xtream(dto.clone()))), BlockType::OutputXtream)
        }
        TargetOutputDto::M3u(dto) => {
            (BlockInstance::Output(Rc::new(TargetOutputDto::M3u(dto.clone()))), BlockType::OutputM3u)
        }
        TargetOutputDto::Strm(dto) => {
            (BlockInstance::Output(Rc::new(TargetOutputDto::Strm(dto.clone()))), BlockType::OutputStrm)
        }
        TargetOutputDto::HdHomeRun(dto) => {
            (BlockInstance::Output(Rc::new(TargetOutputDto::HdHomeRun(dto.clone()))), BlockType::OutputHdHomeRun)
        }
        TargetOutputDto::Plugin(dto) => {
            (BlockInstance::Output(Rc::new(TargetOutputDto::Plugin(dto.clone()))), BlockType::OutputPlugin)
        }
        TargetOutputDto::Subsonic(dto) => {
            (BlockInstance::Output(Rc::new(TargetOutputDto::Subsonic(dto.clone()))), BlockType::OutputSubsonic)
        }
        TargetOutputDto::Stremio(dto) => {
            (BlockInstance::Output(Rc::new(TargetOutputDto::Stremio(dto.clone()))), BlockType::OutputStremio)
        }
    }
}

fn normalize_input_type_by_url(input: &mut ConfigInputDto, block_type: BlockType) {
    let is_batch_url = input.url.trim().starts_with(BATCH_SCHEME_PREFIX) || input.is_inline_batch();
    match block_type {
        BlockType::InputXtream => {
            input.input_type = if is_batch_url { InputType::XtreamBatch } else { InputType::Xtream };
        }
        BlockType::InputM3u => {
            input.input_type = if is_batch_url { InputType::M3uBatch } else { InputType::M3u };
        }
        BlockType::InputLibrary => {
            input.input_type = InputType::Library;
        }
        BlockType::InputMusicLibrary => {
            input.input_type = InputType::MusicLibrary;
        }
        BlockType::InputMusicRadio => {
            input.input_type = InputType::MusicRadio;
        }
        BlockType::InputTvChannel => {
            input.input_type = InputType::TvChannel;
        }
        BlockType::InputMediaServer => {
            if !input.input_type.is_media_server() {
                input.input_type = InputType::Jellyfin;
            }
        }
        BlockType::InputStaged => {
            input.input_type = InputType::Staged;
        }
        BlockType::InputPlugin => {
            input.input_type = InputType::Plugin;
        }
        _ => {}
    }
}

fn is_valid_staged_provider_block_type(block_type: BlockType) -> bool { block_type.is_chainable_input() }

fn is_staged_provider_connection(from_block: &Block, to_block: &Block) -> bool {
    matches!(from_block.block_type, BlockType::InputStaged) && is_valid_staged_provider_block_type(to_block.block_type)
}

/// Builds a collision-free `<base>_copy` name (then `_copy_2`, `_copy_3`, ...) for a duplicated block.
/// Returns an empty string for an empty base so unnamed blocks stay unnamed.
fn unique_copy_name(base: &str, existing: &HashSet<String>) -> String {
    let base = base.trim();
    if base.is_empty() {
        return String::new();
    }
    let first = format!("{base}_copy");
    if !existing.contains(&first) {
        return first;
    }
    let mut counter = 2;
    loop {
        let candidate = format!("{base}_copy_{counter}");
        if !existing.contains(&candidate) {
            return candidate;
        }
        counter += 1;
    }
}

fn input_dedupe_key(input_config: &ConfigInputDto) -> Option<String> {
    if input_config.id > 0 {
        Some(format!("id:{}", input_config.id))
    } else if !input_config.name.is_empty() {
        Some(format!("name:{}", input_config.name))
    } else {
        None
    }
}

fn output_has_target_curation(state: &EditorState, output_id: BlockId) -> bool {
    state.connections.iter().filter(|connection| connection.to == output_id).any(|connection| {
        state
            .get_block(connection.from)
            .is_some_and(|block| matches!(&block.instance, BlockInstance::Target(target) if target.curation.is_some()))
    })
}

fn output_target_name(state: &EditorState, output_id: BlockId) -> Option<String> {
    state.connections.iter().filter(|connection| connection.to == output_id).find_map(|connection| {
        state.get_block(connection.from).and_then(|block| match &block.instance {
            BlockInstance::Target(target) => {
                let trimmed = target.name.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            _ => None,
        })
    })
}

fn editor_state_to_sources_config(base_sources: &SourcesConfigDto, editor_state: &EditorState) -> SourcesConfigDto {
    let mut sources_config = base_sources.clone();
    let mut gen_sources: Vec<ConfigSourceDto> = Vec::new();
    let mut gen_inputs: Vec<ConfigInputDto> = Vec::new();
    let mut input_index_by_block_id: HashMap<BlockId, usize> = HashMap::new();

    // find all input blocks first
    let input_blocks: Vec<&Block> = editor_state.blocks.iter().filter(|b| b.block_type.is_input()).collect();
    for block in input_blocks {
        if let BlockInstance::Input(input) = &block.instance {
            let mut normalized_input = input.as_ref().clone();
            normalize_input_type_by_url(&mut normalized_input, block.block_type);
            let next_index = gen_inputs.len();
            gen_inputs.push(normalized_input);
            input_index_by_block_id.insert(block.id, next_index);
        }
    }

    // Staged provider relation is driven by staged-input -> provider-input graph links.
    for conn in &editor_state.connections {
        let (Some(from_block), Some(to_block)) = (editor_state.get_block(conn.from), editor_state.get_block(conn.to))
        else {
            continue;
        };
        if !is_staged_provider_connection(from_block, to_block) {
            continue;
        }

        let Some(from_input_index) = input_index_by_block_id.get(&from_block.id).copied() else {
            continue;
        };

        let provider_name = if let BlockInstance::Input(provider_input) = &to_block.instance {
            let name = provider_input.name.trim();
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        } else {
            None
        };

        if let Some(provider_name) = provider_name {
            let staged = gen_inputs[from_input_index].staged.get_or_insert_with(ConfigInputStagedDto::default);
            staged.for_input = Some(provider_name.into());
        }
    }

    // If a staged input has no provider link, clear the provider to keep UI graph authoritative.
    for (block_id, input_index) in &input_index_by_block_id {
        let Some(block) = editor_state.get_block(*block_id) else {
            continue;
        };
        if !matches!(block.block_type, BlockType::InputStaged) {
            continue;
        }
        let has_provider_link = editor_state.connections.iter().any(|conn| {
            if conn.from != *block_id {
                return false;
            }
            let Some(to_block) = editor_state.get_block(conn.to) else {
                return false;
            };
            is_staged_provider_connection(block, to_block)
        });
        if !has_provider_link {
            if let Some(staged) = gen_inputs[*input_index].staged.as_mut() {
                staged.for_input = None;
            }
        }
    }

    // each target block becomes one source entry
    let target_blocks: Vec<&Block> = editor_state.blocks.iter().filter(|b| b.block_type.is_target()).collect();
    for target_block in target_blocks {
        if let BlockInstance::Target(target_dto) = &target_block.instance {
            let mut source_dto = ConfigSourceDto { targets: vec![(**target_dto).clone()], inputs: Vec::new() };

            // map incoming input links to input names
            for conn in &editor_state.connections {
                if conn.to == target_block.id {
                    if let Some(input_block) = editor_state.get_block(conn.from) {
                        if input_block.block_type.is_input()
                            && !matches!(input_block.block_type, BlockType::InputStaged)
                        {
                            if let BlockInstance::Input(input_dto) = &input_block.instance {
                                source_dto.inputs.push(input_dto.name.clone());
                            }
                        }
                    }
                }
            }

            // collect all output blocks connected to this target
            let mut outputs = Vec::new();
            for conn in &editor_state.connections {
                if conn.from == target_block.id {
                    if let Some(output_block) = editor_state.get_block(conn.to) {
                        if output_block.block_type.is_output() {
                            if let BlockInstance::Output(output_dto) = &output_block.instance {
                                outputs.push((**output_dto).clone());
                            }
                        }
                    }
                }
            }

            if let Some(target) = source_dto.targets.get_mut(0) {
                target.output = outputs;
            }

            gen_sources.push(source_dto);
        }
    }

    // Aggregate per-input providers into the source-level provider list.
    // If any input has provider overrides, build from input-level providers only.
    // Otherwise keep existing source-level providers untouched.
    let has_input_provider_overrides = gen_inputs.iter().any(|input| input.provider.is_some());
    let mut all_providers: Vec<shared::model::ConfigProviderDto> =
        if has_input_provider_overrides { Vec::new() } else { sources_config.provider.take().unwrap_or_default() };
    let mut provider_index_by_name: HashMap<String, usize> =
        all_providers.iter().enumerate().map(|(idx, provider)| (provider.name.to_string(), idx)).collect();
    for input in &gen_inputs {
        if let Some(input_providers) = &input.provider {
            for provider in input_providers {
                let provider_name = provider.name.to_string();
                if let Some(existing_idx) = provider_index_by_name.get(&provider_name).copied() {
                    all_providers[existing_idx] = provider.clone();
                } else {
                    provider_index_by_name.insert(provider_name, all_providers.len());
                    all_providers.push(provider.clone());
                }
            }
        }
    }
    // Keep providers only at source-level to avoid duplicating provider definitions under each input.
    for input in &mut gen_inputs {
        input.provider = None;
    }
    sources_config.provider = if all_providers.is_empty() { None } else { Some(all_providers) };

    let epg_sources: Vec<NamedEpgSourceDto> = editor_state
        .blocks
        .iter()
        .filter_map(|block| match &block.instance {
            BlockInstance::EpgSource(source) => Some(source.as_ref().clone()),
            _ => None,
        })
        .collect();
    sources_config.epg_sources = (!epg_sources.is_empty()).then_some(epg_sources);

    sources_config.inputs = gen_inputs;
    sources_config.sources = gen_sources;
    sources_config
}

// ----------------- Component -----------------
#[component]
pub fn SourceEditor(props: &SourceEditorProps) -> Html {
    let canvas_ref = use_node_ref();
    let playlist_ctx = use_context::<PlaylistContext>().expect("Playlist context not found");
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let dialog = use_context::<DialogService>().expect("Dialog service not found");
    let services = use_service_context();
    let can_write_sources = services.auth.has_permission(Permission::SourceWrite);
    let translate = use_translation();
    let plugin_ui = use_plugin_ui();

    let force_update = use_state(|| 0);
    // ----------------- virtual canvas offset -----------------
    let editor_state_ref = use_mut_ref(EditorState::default);
    let initialized_from_playlist = use_state(|| false);
    let is_local_mode = props.on_sources_change.is_some();
    // Tracks unsaved editor changes for the beforeunload guard
    let is_dirty = use_state(|| false);
    // Monotonic edit revision; a save only clears is_dirty when no edit happened while it was in flight
    let edit_revision = use_mut_ref(|| 0u64);
    let saved_edit_revision = use_mut_ref(|| 0u64);
    let source_revision = use_mut_ref(|| None::<String>);
    // Delete mode toggle
    let delete_mode = use_state(|| false);
    let cursor_grabbing = use_state(|| false);
    let is_mobile = use_state(|| false);
    let sidebar_collapsed = use_state(|| false);
    let zoom_indicator_visible = use_state(|| false);
    let zoom_indicator_timeout = use_mut_ref(|| None::<Timeout>);
    let subsonic_hint = use_mut_ref(SubsonicApiHint::new);

    let check_mobile_state = {
        let is_mobile = is_mobile.clone();
        let sidebar_collapsed = sidebar_collapsed.clone();
        Callback::from(move |()| {
            let Some(browser_window) = window() else {
                return;
            };
            if let Ok(inner_width) = browser_window.inner_width() {
                let mobile_view = inner_width.as_f64().unwrap_or(0.0) < 780.0;
                if mobile_view != *is_mobile {
                    is_mobile.set(mobile_view);
                    sidebar_collapsed.set(mobile_view);
                }
            }
        })
    };

    {
        let check_mobile_state = check_mobile_state.clone();
        use_effect_with((), move |()| {
            check_mobile_state.emit(());
            || {}
        });
    }

    let resize_callback_handle = use_mut_ref(|| None::<Closure<dyn FnMut(Event)>>);

    {
        let resize_callback_handle = resize_callback_handle.clone();
        let check_mobile_state = check_mobile_state.clone();
        use_effect_with(check_mobile_state, move |check_mobile_state| {
            let check_mobile_state = check_mobile_state.clone();
            let closure = Closure::<dyn FnMut(Event)>::wrap(Box::new(move |_event: Event| check_mobile_state.emit(())));

            let browser_window = window();
            if let Some(browser_window) = browser_window.as_ref() {
                let _ = browser_window.add_event_listener_with_callback("resize", closure.as_ref().unchecked_ref());
            }
            *resize_callback_handle.borrow_mut() = Some(closure);

            move || {
                if let Some(closure) = resize_callback_handle.borrow_mut().take() {
                    if let Some(browser_window) = browser_window.as_ref() {
                        let _ = browser_window
                            .remove_event_listener_with_callback("resize", closure.as_ref().unchecked_ref());
                    }
                }
            }
        });
    }

    let emit_sources_change = {
        let on_sources_change = props.on_sources_change.clone();
        let editor_state_ref = editor_state_ref.clone();
        let config_ctx = config_ctx.clone();
        let is_dirty = is_dirty.clone();
        let edit_revision = edit_revision.clone();
        Callback::from(move |()| {
            *edit_revision.borrow_mut() += 1;
            is_dirty.set(true);
            if let Some(on_sources_change) = on_sources_change.as_ref() {
                let base_sources = config_ctx.config.as_ref().map(|c| c.sources.clone()).unwrap_or_default();
                let editor_state = editor_state_ref.borrow();
                let dto = editor_state_to_sources_config(&base_sources, &editor_state);
                on_sources_change.emit(dto);
            }
        })
    };

    // Warn before the browser unloads while the editor holds unsaved changes.
    use_unsaved_changes_guard(*is_dirty && !is_local_mode);

    {
        let playlists = playlist_ctx.clone();
        let config_ctx = config_ctx.clone();
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        let initialized_from_playlist = initialized_from_playlist.clone();
        let services = services.clone();
        let edit_revision = edit_revision.clone();
        let saved_edit_revision = saved_edit_revision.clone();
        let source_revision = source_revision.clone();
        use_effect_with(
            (playlists.sources.clone(), config_ctx.config.clone(), is_local_mode, *initialized_from_playlist),
            move |(sources, app_config, local_mode, initialized)| {
                if !(*local_mode && *initialized) && *edit_revision.borrow() == *saved_edit_revision.borrow() {
                    if let Some(entries) = sources.as_ref() {
                        let mut current_id = 1;
                        let mut gen_blocks = Vec::new();
                        let mut gen_connections = Vec::new();
                        let mut added_inputs = HashMap::<String, BlockId>::new();
                        for (inputs, targets) in entries.as_ref() {
                            let mut input_ids = vec![];
                            for input_row in inputs {
                                match input_row.as_ref() {
                                    InputRow::Input(input_config) => {
                                        let dedupe_key = input_dedupe_key(input_config);

                                        let block_id = if let Some(key) = dedupe_key {
                                            if let Some(&existing_id) = added_inputs.get(&key) {
                                                existing_id
                                            } else {
                                                let id = current_id;
                                                current_id += 1;
                                                added_inputs.insert(key, id);
                                                gen_blocks.push(create_block(
                                                    id,
                                                    BlockType::from(input_config.input_type),
                                                    BlockInstance::Input(input_config.clone()),
                                                ));
                                                id
                                            }
                                        } else {
                                            let id = current_id;
                                            current_id += 1;
                                            gen_blocks.push(create_block(
                                                id,
                                                BlockType::from(input_config.input_type),
                                                BlockInstance::Input(input_config.clone()),
                                            ));
                                            id
                                        };
                                        input_ids.push(block_id);
                                    }
                                    InputRow::Alias(_, _) => {}
                                }
                            }
                            for target_config in targets {
                                let target_id = current_id;
                                current_id += 1;
                                gen_blocks.push(create_block(
                                    target_id,
                                    BlockType::Target,
                                    BlockInstance::Target(target_config.clone()),
                                ));
                                input_ids.iter().for_each(|input_id| {
                                    gen_connections.push(Connection { from: *input_id, to: target_id });
                                });

                                for output in &target_config.output {
                                    let (block_instance, block_type) = create_output_instance(output);
                                    let output_id = current_id;
                                    current_id += 1;
                                    let block = create_block(output_id, block_type, block_instance);
                                    gen_blocks.push(block);
                                    gen_connections.push(Connection { from: target_id, to: output_id });
                                }
                            }
                        }

                        // Also include standalone inputs from sources.yml that are currently not wired to any source.
                        if let Some(cfg) = app_config.as_ref() {
                            for input_config in &cfg.sources.inputs {
                                let dedupe_key = input_dedupe_key(input_config);
                                if let Some(ref key) = dedupe_key {
                                    if added_inputs.contains_key(key) {
                                        continue;
                                    }
                                }

                                let block_id = current_id;
                                current_id += 1;
                                if let Some(key) = dedupe_key {
                                    added_inputs.insert(key, block_id);
                                }
                                gen_blocks.push(create_block(
                                    block_id,
                                    BlockType::from(input_config.input_type),
                                    BlockInstance::Input(Rc::new(input_config.clone())),
                                ));
                            }
                        }

                        let named = app_config.as_ref().and_then(|cfg| cfg.sources.epg_sources.clone());
                        for source in move_epg_sources(&mut gen_blocks, named) {
                            let instance = BlockInstance::EpgSource(Rc::new(source));
                            gen_blocks.push(create_block(current_id, BlockType::EpgSource, instance));
                            current_id += 1;
                        }
                        sync_epg_connections(&gen_blocks, &mut gen_connections);

                        // Rebuild staged provider links from config (staged input -> provider input).
                        let input_name_to_id: HashMap<String, BlockId> = gen_blocks
                            .iter()
                            .filter_map(|block| {
                                if let BlockInstance::Input(input) = &block.instance {
                                    let name = input.name.trim();
                                    if name.is_empty() {
                                        None
                                    } else {
                                        Some((name.to_string(), block.id))
                                    }
                                } else {
                                    None
                                }
                            })
                            .collect();
                        let mut existing_connections: HashSet<(BlockId, BlockId)> =
                            gen_connections.iter().map(|c| (c.from, c.to)).collect();
                        for block in &gen_blocks {
                            if let BlockInstance::Input(input) = &block.instance {
                                if !matches!(block.block_type, BlockType::InputStaged) {
                                    continue;
                                }
                                let Some(provider_name) = input
                                    .staged
                                    .as_ref()
                                    .and_then(|staged| staged.for_input.as_deref())
                                    .map(str::trim)
                                    .filter(|provider| !provider.is_empty())
                                else {
                                    continue;
                                };
                                let Some(provider_id) = input_name_to_id.get(provider_name).copied() else {
                                    continue;
                                };
                                if provider_id == block.id {
                                    continue;
                                }
                                let Some(provider_block) = gen_blocks.iter().find(|b| b.id == provider_id) else {
                                    continue;
                                };
                                if !is_staged_provider_connection(block, provider_block) {
                                    continue;
                                }
                                if existing_connections.insert((block.id, provider_id)) {
                                    gen_connections.push(Connection { from: block.id, to: provider_id });
                                }
                            }
                        }

                        if !gen_blocks.is_empty() {
                            layout(&mut gen_blocks, &gen_connections);
                        }
                        {
                            let mut editor_state = editor_state_ref.borrow_mut();
                            reset_layout_view(&mut editor_state);
                            editor_state.pinch_distance = None;
                            editor_state.pan_start = (0.0, 0.0);
                            editor_state.drag.reset_dragging();
                            editor_state.selection.reset_selection();
                            editor_state.clear_pending();
                            editor_state.is_panning = false;
                            editor_state.blocks = gen_blocks;
                            editor_state.connections = gen_connections;
                            editor_state.next_id = current_id;
                        }
                        force_update.set(*force_update + 1);
                        *source_revision.borrow_mut() =
                            app_config.as_ref().and_then(|config| services.config.sources_revision_for(config));
                        initialized_from_playlist.set(true);
                    }
                }

                || {}
            },
        );
    }

    {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        let emit_sources_change = emit_sources_change.clone();
        let services = services.clone();
        let translate = translate.clone();
        use_key_down((can_write_sources, *force_update), move |event: &KeyboardEvent| {
            if !can_write_sources || event.key() != "Delete" {
                return;
            }
            // Ignore the key while the user is typing in a form field.
            if is_text_input_focused(event) {
                return;
            }

            let mut editor_state = editor_state_ref.borrow_mut();
            let ids: Vec<BlockId> = editor_state.selection.selected_blocks.iter().copied().collect();
            if ids.is_empty() {
                return;
            }
            let blocked = epg_sources_without_account(&editor_state.blocks, &ids);
            if !blocked.is_empty() {
                services.toastr.error(format!("{} {}", translate.t(EPG_ACCOUNT_IN_USE), blocked.join(", ")));
                return;
            }
            // Every selected block goes first; only surviving
            // targets are re-evaluated afterwards, so blocks the
            // same gesture deletes never raise unlink warnings.
            let (changed, unlinked) = remove_blocks_from_graph(&mut editor_state, &ids);

            editor_state.selection.reset_selection();
            editor_state.block_elements.clear();
            editor_state.connection_elements.clear();
            drop(editor_state);

            if changed {
                event.prevent_default();
                force_update.set(*force_update + 1);
                emit_sources_change.emit(());
            }
            if let Some(text) = auto_unlink_toast_text(&unlinked, |key| translate.t(key)) {
                services.toastr.warning(text);
            }
        });
    }

    // Duplicate selected blocks (Ctrl/Cmd+D)
    {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        let emit_sources_change = emit_sources_change.clone();
        let services = services.clone();
        let translate = translate.clone();
        use_key_down((can_write_sources, *force_update), move |event: &KeyboardEvent| {
            if !can_write_sources || !event.key().eq_ignore_ascii_case("d") || !(event.ctrl_key() || event.meta_key()) {
                return;
            }
            // Ignore the key while the user is typing in a form field.
            if is_text_input_focused(event) {
                return;
            }

            let mut editor_state = editor_state_ref.borrow_mut();
            let (duplicated, unlinked) = duplicate_selection_in_graph(&mut editor_state);
            drop(editor_state);
            if !duplicated {
                return;
            }

            event.prevent_default();
            force_update.set(*force_update + 1);
            emit_sources_change.emit(());
            if let Some(text) = auto_unlink_toast_text(&unlinked, |key| translate.t(key)) {
                services.toastr.warning(text);
            }
        });
    }

    let collect_block_elements = {
        let editor_state_ref = editor_state_ref.clone();

        Callback::from(move |block_ids: HashSet<BlockId>| {
            let mut editor_state = editor_state_ref.borrow_mut();
            if !editor_state.block_elements.is_empty() {
                return;
            }
            let Some(window) = web_sys::window() else {
                return;
            };
            let Some(document) = window.document() else {
                return;
            };

            for block_id in &block_ids {
                if let Some(el) = document.get_element_by_id(&format!("block-{block_id}")) {
                    if let Ok(div) = el.dyn_into::<HtmlElement>() {
                        editor_state.block_elements.insert(*block_id, div);
                    }
                }

                let mut connections = HashMap::new();
                for conn in &editor_state.connections {
                    if *block_id == conn.from
                        || *block_id == conn.to
                        || block_ids.contains(&conn.from)
                        || block_ids.contains(&conn.to)
                    {
                        if let Some(el) = document.get_element_by_id(&format!("conn-{}-{}", conn.from, conn.to)) {
                            if let Ok(path_el) = el.dyn_into::<Element>() {
                                connections.insert((conn.from, conn.to), path_el);
                            }
                        }
                    }
                }
                for (key, elem) in connections {
                    editor_state.connection_elements.insert(key, elem);
                }
            }
        })
    };

    let handle_layout = {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        Callback::from(move |_| {
            let mut editor_state = editor_state_ref.borrow_mut();
            let connections = editor_state.connections.clone();
            layout(&mut editor_state.blocks, &connections);
            reset_layout_view(&mut editor_state);
            editor_state.pinch_distance = None;
            editor_state.pan_start = (0.0, 0.0);

            force_update.set(*force_update + 1);
        })
    };

    let handle_toggle_sidebar = {
        let sidebar_collapsed = sidebar_collapsed.clone();
        Callback::from(move |_| sidebar_collapsed.set(!*sidebar_collapsed))
    };

    let show_zoom_indicator = {
        let zoom_indicator_visible = zoom_indicator_visible.clone();
        let zoom_indicator_timeout = zoom_indicator_timeout.clone();
        Callback::from(move |()| {
            zoom_indicator_visible.set(true);
            if let Some(timeout) = zoom_indicator_timeout.borrow_mut().take() {
                timeout.cancel();
            }

            let zoom_indicator_visible = zoom_indicator_visible.clone();
            *zoom_indicator_timeout.borrow_mut() = Some(Timeout::new(ZOOM_INDICATOR_TIMEOUT_MS, move || {
                zoom_indicator_visible.set(false);
            }));
        })
    };

    let maybe_subsonic_hint = {
        let subsonic_hint = subsonic_hint.clone();
        let config_ctx = config_ctx.clone();
        let services = services.clone();
        let translate = translate.clone();
        Callback::from(move |block_type: BlockType| {
            let Some(config) = config_ctx.config.as_ref() else {
                return;
            };
            if subsonic_hint.borrow_mut().take(block_type, config.is_subsonic_enabled()) {
                services.toastr.info(translate.t("MESSAGES.SUBSONIC_API_DISABLED_HINT"));
            }
        })
    };

    let add_block_at_position = {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        let emit_sources_change = emit_sources_change.clone();
        let maybe_subsonic_hint = maybe_subsonic_hint.clone();
        Callback::from(move |(spec, position): BlockCreatePosition| {
            if !can_write_sources {
                return;
            }

            let block_type = spec.block_type;
            let mut editor_state = editor_state_ref.borrow_mut();
            let next_id = editor_state.next_id;
            editor_state.blocks.push(Block { id: next_id, block_type, position, instance: create_instance(&spec) });
            editor_state.next_id += 1;
            drop(editor_state);

            force_update.set(*force_update + 1);
            emit_sources_change.emit(());
            maybe_subsonic_hint.emit(block_type);
        })
    };

    let handle_save = {
        let config_ctx = config_ctx.clone();
        let editor_state_ref = editor_state_ref.clone();
        let services = services.clone();
        let translate = translate.clone();
        let is_dirty = is_dirty.clone();
        let edit_revision = edit_revision.clone();
        let saved_edit_revision = saved_edit_revision.clone();
        let source_revision = source_revision.clone();
        Callback::from(move |()| {
            let base_sources = config_ctx.config.as_ref().map(|c| c.sources.clone()).unwrap_or_default();
            let editor_state = editor_state_ref.borrow();
            let sources_config = editor_state_to_sources_config(&base_sources, &editor_state);
            let mut sources_to_validate = sources_config.clone();
            let hdhr_overview = config_ctx.config.as_ref().and_then(|cfg| cfg.config.get_hdhr_device_overview());
            let global_templates =
                config_ctx.config.as_ref().and_then(|cfg| cfg.templates.as_ref().map(|defs| defs.templates.as_slice()));
            if let Err(err) = sources_to_validate.prepare(false, hdhr_overview.as_ref(), global_templates) {
                services.toastr.error(err.to_string());
                return;
            }

            let services = services.clone();
            let translate = translate.clone();
            let is_dirty = is_dirty.clone();
            let edit_revision = edit_revision.clone();
            let saved_revision = *edit_revision.borrow();
            let saved_edit_revision = saved_edit_revision.clone();
            let source_revision = source_revision.clone();
            let revision = source_revision.borrow().clone();
            wasm_bindgen_futures::spawn_local(async move {
                match services.config.save_sources(sources_config, revision).await {
                    Ok(revision) => {
                        *saved_edit_revision.borrow_mut() = saved_revision;
                        *source_revision.borrow_mut() = revision;
                        // Preserve the dirty flag if the editor changed while the save was in flight
                        if *edit_revision.borrow() == saved_revision {
                            is_dirty.set(false);
                        }
                        services.toastr.success(translate.t("MESSAGES.SAVE.SOURCES_CONFIG.SUCCESS"));
                    }
                    Err(err) => services.toastr.error(err.to_string()),
                }
            });
        })
    };

    let perform_confirm_save = {
        let confirm = dialog.clone();
        let on_save = handle_save.clone();
        let translator = translate.clone();
        Callback::from(move |()| {
            let confirm = confirm.clone();
            let on_save = on_save.clone();
            let translator = translator.clone();
            spawn_local(async move {
                let result = confirm.confirm(&translator.t("MESSAGES.CONFIRM_SOURCES_SAVE")).await;
                if result == DialogResult::Ok {
                    on_save.emit(());
                }
            });
        })
    };

    let handle_confirm_save = {
        let perform_confirm_save = perform_confirm_save.clone();
        Callback::from(move |_s: String| {
            perform_confirm_save.emit(());
        })
    };

    // Save changes shortcut (Ctrl/Cmd+S)
    {
        let perform_confirm_save = perform_confirm_save.clone();
        let show_save_button = props.show_save_button;
        use_key_down((can_write_sources, show_save_button), move |event: &KeyboardEvent| {
            if !can_write_sources || !show_save_button {
                return;
            }
            if event.key().eq_ignore_ascii_case("s") && (event.ctrl_key() || event.meta_key()) {
                event.prevent_default();
                perform_confirm_save.emit(());
            }
        });
    }

    // ----------------- Drag Start from Sidebar -----------------
    let handle_drag_start = {
        let editor_state_ref = editor_state_ref.clone();
        let cursor_grabbing = cursor_grabbing.clone();
        Callback::from(move |e: DragEvent| {
            if !can_write_sources {
                return;
            }
            editor_state_ref.borrow_mut().selection.reset_selection();
            if let Some(target) = e.target_dyn_into::<HtmlElement>() {
                let block_type = BlockType::from(target.get_attribute("data-block-type").unwrap_or_default());
                let spec = match target.get_attribute("data-plugin") {
                    Some(plugin_id) => BlockSpec::with_plugin(block_type, &plugin_id),
                    None => BlockSpec::of(block_type),
                };
                if let Some(data_transfer) = e.data_transfer() {
                    let _ = data_transfer.set_data("text/plain", &spec.to_drag_data());
                }
                // Store mouse offset inside the element
                let rect = target.get_bounding_client_rect();
                let offset_x = e.client_x() as f32 - rect.left() as f32;
                let offset_y = e.client_y() as f32 - rect.top() as f32;
                editor_state_ref.borrow_mut().drag.sidebar_drag_offset = (offset_x, offset_y);
                cursor_grabbing.set(true);
            }
        })
    };

    // ----------------- Drop on Canvas -----------------
    let handle_drop = {
        let editor_state_ref = editor_state_ref.clone();
        let canvas_ref = canvas_ref.clone();
        let cursor_grabbing = cursor_grabbing.clone();
        let add_block_at_position = add_block_at_position.clone();

        Callback::from(move |e: DragEvent| {
            if !can_write_sources {
                return;
            }
            e.prevent_default();
            e.stop_propagation();
            cursor_grabbing.set(false);
            if let Some(canvas) = canvas_ref.cast::<HtmlElement>() {
                if let Some(data_transfer) = e.data_transfer() {
                    if let Ok(data) = data_transfer.get_data("text/plain") {
                        let rect = canvas.get_bounding_client_rect();
                        let mouse_x = e.client_x() as f32 - rect.left() as f32;
                        let mouse_y = e.client_y() as f32 - rect.top() as f32;
                        let ((canvas_ox, canvas_oy), (offset_x, offset_y)) = {
                            let editor_state = editor_state_ref.borrow();
                            (editor_state.canvas_offset, editor_state.drag.sidebar_drag_offset)
                        };

                        let spec = BlockSpec::from_drag_data(&data);
                        add_block_at_position
                            .emit((spec, (mouse_x - offset_x - canvas_ox, mouse_y - offset_y - canvas_oy)));
                    }
                }
            }
        })
    };

    let handle_drag_over = Callback::from(|e: DragEvent| {
        e.prevent_default();
        e.stop_propagation();
    });
    let handle_drag_end = {
        let cursor_grabbing = cursor_grabbing.clone();
        Callback::from(move |e: DragEvent| {
            cursor_grabbing.set(false);
            e.prevent_default();
            e.stop_propagation();
        })
    };

    let handle_add_sidebar_block = {
        let editor_state_ref = editor_state_ref.clone();
        let canvas_ref = canvas_ref.clone();
        let add_block_at_position = add_block_at_position.clone();
        let sidebar_collapsed = sidebar_collapsed.clone();
        let is_mobile = is_mobile.clone();

        Callback::from(move |spec: BlockSpec| {
            let position = if let Some(canvas) = canvas_ref.cast::<HtmlElement>() {
                let rect = canvas.get_bounding_client_rect();
                let (canvas_offset, zoom_factor) = {
                    let editor_state = editor_state_ref.borrow();
                    (editor_state.canvas_offset, editor_state.zoom_factor)
                };
                world_from_screen(
                    ((rect.width() as f32 - BLOCK_WIDTH) / 2.0, (rect.height() as f32 - BLOCK_HEIGHT) / 2.0),
                    canvas_offset,
                    zoom_factor,
                )
            } else {
                (0.0, 0.0)
            };

            add_block_at_position.emit((spec, position));
            if *is_mobile {
                sidebar_collapsed.set(true);
            }
        })
    };

    // ----------------- Connection logic -----------------
    let handle_connection_start = {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        Callback::from(move |from_id: BlockId| {
            if !can_write_sources {
                return;
            }
            let pending_line = {
                let editor_state = editor_state_ref.borrow();
                if let Some(block) = editor_state.get_block(from_id) {
                    let (canvas_ox, canvas_oy) = editor_state.canvas_offset;
                    let zoom_factor = editor_state.zoom_factor;
                    let x = (block.position.0 * zoom_factor) + (BLOCK_WIDTH * zoom_factor) + canvas_ox;
                    let y = (block.position.1 * zoom_factor) + (BLOCK_MIDDLE_Y * zoom_factor) + canvas_oy;
                    Some(((x, y), (x, y)))
                } else {
                    None
                }
            };
            {
                let mut editor_state = editor_state_ref.borrow_mut();
                editor_state.pending_connection = Some(from_id);
                editor_state.pending_line = pending_line;
                editor_state.pending_line_element = None;
            }
            if pending_line.is_some() {
                // Render once so ports + pending line are present in DOM.
                force_update.set(*force_update + 1);
            }
        })
    };

    let handle_connection_drop = {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        let emit_sources_change = emit_sources_change.clone();
        let maybe_subsonic_hint = maybe_subsonic_hint.clone();
        Callback::from(move |to_id: BlockId| {
            if !can_write_sources {
                return;
            }
            let mut changed = false;
            let pending_connection = editor_state_ref.borrow().pending_connection;
            if let Some(from_id) = pending_connection {
                if from_id != to_id {
                    if let (Some(from_block), Some(to_block)) = {
                        let editor_state = editor_state_ref.borrow();
                        (editor_state.get_block(from_id).cloned(), editor_state.get_block(to_id).cloned())
                    } {
                        // Check connection rules before adding
                        let connection = {
                            let editor_state = editor_state_ref.borrow();
                            if can_connect(&from_block, &to_block, &editor_state.connections, &editor_state.blocks) {
                                Some(Connection { from: from_id, to: to_id })
                            } else {
                                None
                            }
                        };
                        if let Some(con) = connection {
                            let mut editor_state = editor_state_ref.borrow_mut();
                            if let Some(name) = epg_source_name(&from_block) {
                                if let Some(input) = editor_state.get_block_mut(to_id) {
                                    add_link(input, name);
                                }
                            }
                            editor_state.connections.push(con);
                            drop(editor_state);
                            changed = true;
                            maybe_subsonic_hint.emit(from_block.block_type);
                            maybe_subsonic_hint.emit(to_block.block_type);
                        }
                    }
                }
            }
            {
                editor_state_ref.borrow_mut().clear_pending();
                force_update.set(*force_update + 1);
            }
            if changed {
                emit_sources_change.emit(());
            }
        })
    };

    // ----------------- Drag block logic  -----------------
    let start_block_drag_action = {
        let editor_state_ref = editor_state_ref.clone();
        let canvas_ref = canvas_ref.clone();
        let cursor_grabbing = cursor_grabbing.clone();

        move |block_id: BlockId, client_x: f32, client_y: f32, ctrl_key: bool| {
            if !can_write_sources || editor_state_ref.borrow().pending_line.is_some() {
                return;
            }
            if let Some(canvas) = canvas_ref.cast::<HtmlElement>() {
                cursor_grabbing.set(true);
                let rect = canvas.get_bounding_client_rect();
                let canvas_x = client_x - rect.left() as f32;
                let canvas_y = client_y - rect.top() as f32;

                let mut editor_state = editor_state_ref.borrow_mut();
                start_block_drag(&mut editor_state, block_id, (canvas_x, canvas_y), ctrl_key);
            }
        }
    };

    let handle_block_mouse_down = {
        let start_block_drag_action = start_block_drag_action.clone();
        Callback::from(move |(block_id, e): (BlockId, MouseEvent)| {
            e.prevent_default();
            e.stop_propagation();
            start_block_drag_action(block_id, e.client_x() as f32, e.client_y() as f32, e.ctrl_key());
        })
    };

    let handle_block_touch_start = {
        let start_block_drag_action = start_block_drag_action;
        Callback::from(move |(block_id, e): (BlockId, TouchEvent)| {
            e.stop_propagation();
            if let Some(touch) = e.touches().item(0) {
                start_block_drag_action(block_id, touch.client_x() as f32, touch.client_y() as f32, false);
            }
        })
    };

    // ----------------- Canvas mouse down (start panning or marquee selection) -----------------
    let handle_canvas_mouse_down = {
        let editor_state_ref = editor_state_ref.clone();
        let canvas_ref = canvas_ref.clone();
        let cursor_grabbing = cursor_grabbing.clone();

        Callback::from(move |e: MouseEvent| {
            let mouse_button = e.button();
            if mouse_button != 0 && mouse_button != 2 {
                return;
            }
            if is_canvas_background(
                e.target_dyn_into::<web_sys::Element>().as_ref(),
                canvas_ref.cast::<web_sys::Element>().as_ref(),
            ) {
                e.prevent_default();
                e.stop_propagation();
                let mut editor_state = editor_state_ref.borrow_mut();
                if e.button() == 0 {
                    // left button
                    if editor_state.selection.is_selecting {
                        editor_state.selection.reset_selection();
                    } else if let Some(rect_el) = canvas_ref.cast::<HtmlElement>() {
                        // selection area mode
                        let rect = rect_el.get_bounding_client_rect();
                        let mouse_x = e.client_x() as f32 - rect.left() as f32;
                        let mouse_y = e.client_y() as f32 - rect.top() as f32;
                        if e.ctrl_key() {
                            editor_state.selection.with_selecting_start_and_rect(
                                true,
                                (mouse_x, mouse_y),
                                Some((mouse_x, mouse_y, 0.0, 0.0)),
                            );
                        } else {
                            editor_state.selection.with_selecting_start_rect_and_clear_blocks(
                                true,
                                (mouse_x, mouse_y),
                                Some((mouse_x, mouse_y, 0.0, 0.0)),
                            );
                        }
                    }
                } else if e.button() == 2 {
                    // right button panning
                    start_canvas_pan(&mut editor_state, e.client_x() as f32, e.client_y() as f32);
                    cursor_grabbing.set(true);
                }
            }
        })
    };

    let move_blocks = {
        let editor_state_ref = editor_state_ref.clone();
        Callback::from(move |(mouse_x, mouse_y, offset, initial_positions): MoveBlockParams| {
            {
                let to_collect: HashSet<BlockId> = initial_positions.iter().map(|(block_id, _)| *block_id).collect();
                collect_block_elements.emit(to_collect);
            }

            let mut moved_block_ids = HashSet::new();
            let (anchor_x, anchor_y) = offset;
            let dx = mouse_x - anchor_x;
            let dy = mouse_y - anchor_y;

            let mut editor_state = editor_state_ref.borrow_mut();
            let zoom_factor = editor_state.zoom_factor;
            for (id, (ix, iy)) in initial_positions {
                if let Some(b) = editor_state.get_block_mut(id) {
                    b.position = (ix + (dx / zoom_factor), iy + (dy / zoom_factor));
                    moved_block_ids.insert(b.id);
                }
            }

            if !moved_block_ids.is_empty() {
                let (canvas_ox, canvas_oy) = editor_state.canvas_offset;
                let zoom_factor = editor_state.zoom_factor;

                for block_id in &moved_block_ids {
                    if let Some(div) = editor_state.block_elements.get(block_id) {
                        if let Some(block) = editor_state.get_block(*block_id) {
                            let (x, y) = screen_from_world(block.position, (canvas_ox, canvas_oy), zoom_factor);
                            let _ = div.style().set_property(
                                "transform",
                                &format!("translate3d({x}px,{y}px, 0) scale({zoom_factor})"),
                            );
                            let _ = div.style().set_property("transform-origin", "top left");
                        }
                    }
                }

                let mut move_connections = HashMap::<(BlockId, BlockId), (BlockId, BlockId)>::new();
                for conn in &editor_state.connections {
                    if moved_block_ids.contains(&conn.from) || moved_block_ids.contains(&conn.to) {
                        move_connections.insert((conn.from, conn.to), (conn.from, conn.to));
                    }
                }
                let update_delete_circles = !editor_state.is_panning;
                let document = if update_delete_circles { window().and_then(|w| w.document()) } else { None };
                for (from, to) in move_connections.values() {
                    if let Some(path_el) = editor_state.connection_elements.get(&(*from, *to)) {
                        if let (Some(from_block), Some(to_block)) =
                            (&editor_state.get_block(*from), &editor_state.get_block(*to))
                        {
                            let (d, (fx, fy, tx, ty)) =
                                update_connection(canvas_ox, canvas_oy, zoom_factor, from_block, to_block);
                            let _ = path_el.set_attribute("d", &d);
                            if update_delete_circles {
                                if let Some(doc) = &document {
                                    if let Some(circle_el) = doc.get_element_by_id(&format!("conn-del-{from}-{to}")) {
                                        let mid_x = f32::midpoint(fx, tx);
                                        let mid_y = f32::midpoint(fy, ty);
                                        let _ = circle_el.set_attribute("cx", &mid_x.to_string());
                                        let _ = circle_el.set_attribute("cy", &mid_y.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        })
    };

    // ----------------- Mouse move for pending line, block drag, canvas panning, marquee update -----------------
    let handle_canvas_mouse_move = {
        let editor_state_ref = editor_state_ref.clone();
        let canvas_ref = canvas_ref.clone();
        let last_frame = RefCell::new(0.0);
        let move_blocks = move_blocks.clone();
        let force_update = force_update.clone();

        Callback::from(move |e: MouseEvent| {
            let now = web_sys::js_sys::Date::now();
            if now - *last_frame.borrow() < 16.0 {
                return;
            }
            *last_frame.borrow_mut() = now;
            let mut needs_render = false;

            let client_x = e.client_x();
            let client_y = e.client_y();

            let is_panning = { editor_state_ref.borrow().is_panning };

            if is_panning {
                let move_params = pan_canvas(&mut editor_state_ref.borrow_mut(), client_x as f32, client_y as f32);
                // Keep panning smooth by moving already-rendered nodes directly.
                move_blocks.emit(move_params);
                return;
            }

            if let Some(canvas) = canvas_ref.cast::<HtmlElement>() {
                let rect = canvas.get_bounding_client_rect();
                let mouse_x = client_x as f32 - rect.left() as f32;
                let mouse_y = client_y as f32 - rect.top() as f32;

                {
                    let mut editor_state = editor_state_ref.borrow_mut();
                    // Pending line snap
                    if let Some(((from_x, from_y), _)) = editor_state.pending_line {
                        let mut snapped = (mouse_x, mouse_y);
                        let (canvas_ox, canvas_oy) = editor_state.canvas_offset;
                        let zoom_factor = editor_state.zoom_factor;
                        for block in &editor_state.blocks {
                            if let Some(port_snap) = compute_port_snap_distance(
                                block.position,
                                mouse_x,
                                mouse_y,
                                canvas_ox,
                                canvas_oy,
                                zoom_factor,
                            ) {
                                snapped = port_snap;
                                break;
                            }
                        }
                        editor_state.pending_line = Some(((from_x, from_y), snapped));
                        if editor_state.pending_line_element.is_none() {
                            if let Some(window) = web_sys::window() {
                                if let Some(document) = window.document() {
                                    if let Some(el) = document.get_element_by_id(PENDING_LINE) {
                                        editor_state.pending_line_element = Some(el);
                                    }
                                }
                            }
                        }
                        if let Some(line_el) = editor_state.pending_line_element.as_ref() {
                            let _ = update_pending_line(line_el, (from_x, from_y), snapped);
                        } else {
                            // Fallback for rare cases where pending line was not yet in DOM.
                            needs_render = true;
                        }
                    }
                }

                let (is_selecting, selection_start, canvas_offset, zoom_factor) = {
                    let editor_state = editor_state_ref.borrow();
                    (
                        editor_state.selection.is_selecting,
                        editor_state.selection.selection_start,
                        editor_state.canvas_offset,
                        editor_state.zoom_factor,
                    )
                };

                if is_selecting {
                    let (x, y, w, h) = compute_normalized_selection_rect(selection_start, mouse_x, mouse_y);
                    let ctrl_key = e.ctrl_key();

                    // Update selected_blocks: block intersects rect?
                    let selected_blocks: Vec<BlockId> = {
                        editor_state_ref
                            .borrow()
                            .blocks
                            .iter()
                            .filter(|b| b.intersects_rect((x, y), (x + w, y + h), canvas_offset, zoom_factor))
                            .map(|b| b.id)
                            .collect()
                    };

                    {
                        let mut editor_state = editor_state_ref.borrow_mut();
                        if !ctrl_key {
                            editor_state.selection.selected_blocks.clear();
                        }
                        editor_state.selection.selected_blocks.extend(selected_blocks);

                        editor_state.selection.selection_rect = Some((x, y, w, h));
                        if editor_state.selection.select_rect_elem.is_none() {
                            if let Some(window) = web_sys::window() {
                                if let Some(document) = window.document() {
                                    if let Some(el) = document.get_element_by_id(SELECTION_RECT) {
                                        editor_state.selection.select_rect_elem = Some(el);
                                    }
                                }
                            }
                        }
                        if let Some(rect) = &editor_state.selection.select_rect_elem {
                            let _ = update_selection_rect(rect, x, y, w, h);
                        }
                    }
                }

                // Bind first: an if-let scrutinee temporary would keep the borrow alive
                // across move_blocks.emit, which needs borrow_mut.
                let move_params = compute_drag_move_params(&editor_state_ref.borrow(), mouse_x, mouse_y);
                if let Some(move_it) = move_params {
                    move_blocks.emit(move_it);
                    // Drag updates are applied directly to DOM for smoothness.
                    // Avoid full re-render on every mouse move while dragging blocks.
                    if !needs_render {
                        return;
                    }
                }
                if needs_render {
                    force_update.set(*force_update + 1);
                }
            }
        })
    };

    let end_active_interaction = {
        let editor_state_ref = editor_state_ref.clone();
        let cursor_grabbing = cursor_grabbing.clone();
        let force_update = force_update.clone();
        Rc::new(move || {
            let mut editor_state = editor_state_ref.borrow_mut();
            let had_active_interaction = clear_active_interaction(&mut editor_state);
            cursor_grabbing.set(false);
            if had_active_interaction {
                force_update.set(*force_update + 1);
            }
        })
    };

    let handle_canvas_mouse_up = {
        let end_active_interaction = end_active_interaction.clone();
        Callback::from(move |_e: MouseEvent| end_active_interaction())
    };

    let handle_canvas_touch_start = {
        let editor_state_ref = editor_state_ref.clone();
        let canvas_ref = canvas_ref.clone();
        let cursor_grabbing = cursor_grabbing.clone();
        let show_zoom_indicator = show_zoom_indicator.clone();

        Callback::from(move |e: TouchEvent| {
            if e.touches().length() == 2 {
                if let (Some(first), Some(second)) = (e.touches().item(0), e.touches().item(1)) {
                    e.stop_propagation();
                    let dx = second.client_x() as f32 - first.client_x() as f32;
                    let dy = second.client_y() as f32 - first.client_y() as f32;
                    let distance = (dx * dx + dy * dy).sqrt();
                    let mut editor_state = editor_state_ref.borrow_mut();
                    editor_state.selection.reset_selection();
                    editor_state.is_panning = false;
                    editor_state.drag.reset_dragging();
                    editor_state.pinch_distance = Some(distance);
                    cursor_grabbing.set(false);
                    show_zoom_indicator.emit(());
                }
                return;
            }
            if is_canvas_background(
                e.target_dyn_into::<web_sys::Element>().as_ref(),
                canvas_ref.cast::<web_sys::Element>().as_ref(),
            ) {
                if let Some(touch) = e.touches().item(0) {
                    e.stop_propagation();
                    let mut editor_state = editor_state_ref.borrow_mut();
                    start_canvas_pan(&mut editor_state, touch.client_x() as f32, touch.client_y() as f32);
                    cursor_grabbing.set(true);
                }
            }
        })
    };

    let handle_canvas_touch_move = {
        let editor_state_ref = editor_state_ref.clone();
        let canvas_ref = canvas_ref.clone();
        let last_frame = RefCell::new(0.0);
        let move_blocks = move_blocks.clone();
        let force_update = force_update.clone();
        let show_zoom_indicator = show_zoom_indicator.clone();

        Callback::from(move |e: TouchEvent| {
            let now = web_sys::js_sys::Date::now();
            if now - *last_frame.borrow() < 16.0 {
                return;
            }
            *last_frame.borrow_mut() = now;

            if e.touches().length() == 2 {
                if let (Some(first), Some(second), Some(canvas)) =
                    (e.touches().item(0), e.touches().item(1), canvas_ref.cast::<HtmlElement>())
                {
                    e.stop_propagation();
                    let rect = canvas.get_bounding_client_rect();
                    let mid_x = ((first.client_x() + second.client_x()) as f32 / 2.0) - rect.left() as f32;
                    let mid_y = ((first.client_y() + second.client_y()) as f32 / 2.0) - rect.top() as f32;
                    let dx = second.client_x() as f32 - first.client_x() as f32;
                    let dy = second.client_y() as f32 - first.client_y() as f32;
                    let distance = (dx * dx + dy * dy).sqrt();
                    let mut editor_state = editor_state_ref.borrow_mut();
                    let previous_distance = editor_state.pinch_distance.unwrap_or(distance);
                    if previous_distance > 0.0 {
                        let next_zoom = editor_state.zoom_factor * (distance / previous_distance);
                        if apply_zoom_at_screen_point(&mut editor_state, next_zoom, (mid_x, mid_y)) {
                            show_zoom_indicator.emit(());
                            force_update.set(*force_update + 1);
                        }
                    }
                    editor_state.pinch_distance = Some(distance);
                }
                return;
            }

            if let Some(touch) = e.touches().item(0) {
                let client_x = touch.client_x() as f32;
                let client_y = touch.client_y() as f32;

                let is_panning = editor_state_ref.borrow().is_panning;
                if is_panning {
                    e.stop_propagation();
                    let move_params = pan_canvas(&mut editor_state_ref.borrow_mut(), client_x, client_y);
                    move_blocks.emit(move_params);
                } else if editor_state_ref.borrow().drag.block_id.is_some() {
                    e.stop_propagation();

                    if let Some(canvas) = canvas_ref.cast::<HtmlElement>() {
                        let rect = canvas.get_bounding_client_rect();
                        let touch_x = client_x - rect.left() as f32;
                        let touch_y = client_y - rect.top() as f32;

                        let move_params = compute_drag_move_params(&editor_state_ref.borrow(), touch_x, touch_y);
                        if let Some(move_it) = move_params {
                            move_blocks.emit(move_it);
                        } else {
                            force_update.set(*force_update + 1);
                        }
                    }
                }
            }
        })
    };

    let handle_canvas_touch_end = {
        let end_active_interaction = end_active_interaction.clone();
        Callback::from(move |_e: TouchEvent| end_active_interaction())
    };

    let handle_canvas_wheel = {
        let editor_state_ref = editor_state_ref.clone();
        let canvas_ref = canvas_ref.clone();
        let move_blocks = move_blocks.clone();
        let force_update = force_update.clone();
        let show_zoom_indicator = show_zoom_indicator.clone();
        Callback::from(move |e: WheelEvent| {
            e.prevent_default();
            e.stop_propagation();
            let mut editor_state = editor_state_ref.borrow_mut();

            if e.ctrl_key() {
                if let Some(canvas) = canvas_ref.cast::<HtmlElement>() {
                    let rect = canvas.get_bounding_client_rect();
                    let anchor = (e.client_x() as f32 - rect.left() as f32, e.client_y() as f32 - rect.top() as f32);
                    let delta = if e.delta_y() < 0.0 { 0.05 } else { -0.05 };
                    let next_zoom = editor_state.zoom_factor + delta;
                    if apply_zoom_at_screen_point(&mut editor_state, next_zoom, anchor) {
                        show_zoom_indicator.emit(());
                        drop(editor_state);
                        force_update.set(*force_update + 1);
                    }
                    return;
                }
            }

            let delta_y = e.delta_y() as f32;
            let (canvas_ox, canvas_oy) = editor_state.canvas_offset;
            editor_state.canvas_offset = (canvas_ox, canvas_oy - delta_y);

            let initial_positions: Vec<(BlockId, Position)> =
                editor_state.blocks.iter().map(|b| (b.id, b.position)).collect();

            // Use the move_blocks logic to update current positions in the DOM for smoothness
            drop(editor_state);
            move_blocks.emit((0.0, 0.0, (0.0, 0.0), initial_positions));
        })
    };

    // Ensure interaction state is cleaned up even when mouseup or touchend/touchcancel happens outside the canvas.
    {
        let end_active_interaction = end_active_interaction.clone();
        use_effect(move || {
            let handler = Closure::wrap(Box::new(move |_event: web_sys::Event| {
                end_active_interaction();
            }) as Box<dyn FnMut(_)>);

            const EVENTS: [&str; 3] = ["mouseup", "touchend", "touchcancel"];
            if let Some(browser_window) = window() {
                for event_name in EVENTS {
                    let _ =
                        browser_window.add_event_listener_with_callback(event_name, handler.as_ref().unchecked_ref());
                }
            }

            move || {
                if let Some(browser_window) = window() {
                    for event_name in EVENTS {
                        let _ = browser_window
                            .remove_event_listener_with_callback(event_name, handler.as_ref().unchecked_ref());
                    }
                }
            }
        });
    }

    let handle_canvas_right_click = {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        Callback::from(move |e: MouseEvent| {
            e.prevent_default(); // prevent default browser context menu
            e.stop_propagation();
            let had_pending = {
                let editor_state = editor_state_ref.borrow();
                editor_state.pending_connection.is_some() || editor_state.pending_line.is_some()
            };
            editor_state_ref.borrow_mut().clear_pending();
            if had_pending {
                force_update.set(*force_update + 1);
            }
        })
    };

    // ----------------- Delete handlers -----------------
    let handle_toggle_delete_mode = {
        let delete_mode = delete_mode.clone();
        Callback::from(move |_| {
            if can_write_sources {
                delete_mode.set(!*delete_mode);
            }
        })
    };

    // Deleting a Block means updating the following block ids,
    // because a BlockId is the index in the blocks list.
    let handle_delete_block = {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        let emit_sources_change = emit_sources_change.clone();
        let services = services.clone();
        let translate = translate.clone();
        Callback::from(move |block_id: BlockId| {
            if !can_write_sources {
                return;
            }
            let blocked = epg_sources_without_account(&editor_state_ref.borrow().blocks, &[block_id]);
            if !blocked.is_empty() {
                services.toastr.error(format!("{} {}", translate.t(EPG_ACCOUNT_IN_USE), blocked.join(", ")));
                return;
            }
            let mut editor_state = editor_state_ref.borrow_mut();
            let (changed, unlinked) = remove_block_from_graph(&mut editor_state, block_id);
            editor_state.selection.with_cleared_blocks(block_id);
            drop(editor_state);
            force_update.set(*force_update + 1);
            if changed {
                emit_sources_change.emit(());
            }
            if let Some(text) = auto_unlink_toast_text(&unlinked, |key| translate.t(key)) {
                services.toastr.warning(text);
            }
        })
    };

    let handle_delete_connection = {
        let editor_state_ref = editor_state_ref.clone();
        let force_update = force_update.clone();
        let emit_sources_change = emit_sources_change.clone();
        let services = services.clone();
        let translate = translate.clone();
        Callback::from(move |(from, to): (BlockId, BlockId)| {
            if !can_write_sources {
                return;
            }
            let mut editor_state = editor_state_ref.borrow_mut();
            let (changed, unlinked) = remove_connection_from_graph(&mut editor_state, from, to);
            drop(editor_state);
            force_update.set(*force_update + 1);
            if changed {
                emit_sources_change.emit(());
            }
            if let Some(text) = auto_unlink_toast_text(&unlinked, |key| translate.t(key)) {
                services.toastr.warning(text);
            }
        })
    };

    let get_port_status = {
        |block: &Block| {
            if let Some(from_id) = editor_state_ref.borrow().pending_connection {
                let editor_state = editor_state_ref.borrow();
                if let Some(from_block) = editor_state.get_block(from_id) {
                    return if can_connect(from_block, block, &editor_state.connections, &editor_state.blocks) {
                        PortStatus::Valid
                    } else {
                        PortStatus::Invalid
                    };
                }
            }
            PortStatus::Inactive
        }
    };

    let form_changed = {
        let editor_state_ref = editor_state_ref.clone();
        let emit_sources_change = emit_sources_change.clone();
        let services = services.clone();
        let translate = translate.clone();
        Callback::<(BlockId, BlockInstance)>::from(move |(block_id, instance): (BlockId, BlockInstance)| {
            if !can_write_sources {
                return;
            }
            let mut editor_state = editor_state_ref.borrow_mut();
            let unlinked = apply_block_instance(&mut editor_state, block_id, instance);
            drop(editor_state);
            emit_sources_change.emit(());
            if let Some(text) = auto_unlink_toast_text(&unlinked, |key| translate.t(key)) {
                services.toastr.warning(text);
            }
        })
    };

    let edit_mode = use_state(|| EditMode::Inactive);
    let target_bouquet = use_state(|| Option::<String>::None);
    let bouquet_revision = use_state(|| 0_u64);

    let open_target_bouquet = {
        let target_bouquet = target_bouquet.clone();
        Callback::from(move |target_name: String| target_bouquet.set(Some(target_name)))
    };

    let close_target_bouquet = {
        let target_bouquet = target_bouquet.clone();
        let bouquet_revision = bouquet_revision.clone();
        Callback::from(move |()| {
            target_bouquet.set(None);
            bouquet_revision.set(bouquet_revision.wrapping_add(1));
        })
    };

    let handle_block_edit = {
        let edit_mode_set = edit_mode.clone();
        let editor_state_ref = editor_state_ref.clone();
        Callback::from(move |block_id: BlockId| {
            let mut editor_state = editor_state_ref.borrow_mut();
            if let Some(block) = editor_state.get_block(block_id) {
                edit_mode_set.set(EditMode::Active(block.clone()));
                editor_state.selection.reset_selection();
            }
        })
    };

    let epg_accounts = Rc::new(epg_accounts(&editor_state_ref.borrow().blocks));
    let other_epg_sources = {
        let edited_id = match &*edit_mode {
            EditMode::Active(block) => Some(block.id),
            EditMode::Inactive => None,
        };
        let editor_state = editor_state_ref.borrow();
        let others = editor_state.blocks.iter().filter(|block| Some(block.id) != edited_id);
        Rc::new(others.filter_map(epg_source_name).map(ToString::to_string).collect::<Vec<_>>())
    };

    let editor_context = SourceEditorContext {
        other_epg_sources,
        epg_accounts,
        on_form_change: form_changed,
        open_target_bouquet,
        bouquet_revision: *bouquet_revision,
        output_curation_managed: match &*edit_mode {
            EditMode::Active(block) => output_has_target_curation(&editor_state_ref.borrow(), block.id),
            EditMode::Inactive => false,
        },
        target_music_only: match &*edit_mode {
            EditMode::Active(block) if block.block_type.is_target() => {
                let state = editor_state_ref.borrow();
                target_is_music_only(&state.blocks, &state.connections, block.id)
            }
            _ => false,
        },
        output_target_name: match &*edit_mode {
            EditMode::Active(block) if block.block_type.is_output() => {
                output_target_name(&editor_state_ref.borrow(), block.id)
            }
            _ => None,
        },
        edit_mode: edit_mode.clone(),
        allow_write: can_write_sources,
    };

    let edited_block_id = match *edit_mode {
        EditMode::Inactive => 0,
        EditMode::Active(ref b) => b.id,
    };
    let grabbed = *cursor_grabbing;

    let editor_state = editor_state_ref.borrow();
    let ((canvas_off_x, canvas_off_y), zoom_factor, pending_line) = {
        let canvas_offset = editor_state.canvas_offset; // Apply virtual canvas offset
        (canvas_offset, editor_state.zoom_factor, editor_state.pending_line)
    };
    let (selected_input_blocks, selected_target_blocks, selected_output_blocks) = {
        let mut inputs = HashSet::<BlockId>::new();
        let mut targets = HashSet::<BlockId>::new();
        let mut outputs = HashSet::<BlockId>::new();
        for selected_id in &editor_state.selection.selected_blocks {
            if let Some(block) = editor_state.get_block(*selected_id) {
                if block.block_type.is_input() {
                    inputs.insert(*selected_id);
                } else if block.block_type.is_target() {
                    targets.insert(*selected_id);
                } else if block.block_type.is_output() {
                    outputs.insert(*selected_id);
                }
            }
        }
        (inputs, targets, outputs)
    };
    let render_block = |b: &Block| {
        let port_status = get_port_status(b);
        let mut shifted_block = b.clone();
        let block_id = shifted_block.id;
        shifted_block.position = screen_from_world(b.position, (canvas_off_x, canvas_off_y), zoom_factor);
        let is_block_selected = editor_state.selection.selected_blocks.contains(&block_id);
        let (plugin_label, plugin_issue) = match (PluginTileKind::of(b.block_type), block_plugin_id(b)) {
            (Some(kind), Some(plugin_id)) => (
                plugin_block_label(plugin_ui.as_ref(), kind, plugin_id),
                plugin_ref_issue(plugin_ui.as_ref(), kind, plugin_id)
                    .map(|issue| plugin_issue_text(&translate, kind, &issue)),
            ),
            _ => (None, None),
        };
        let warning = block_warning_key(&editor_state.blocks, &editor_state.connections, b).map(|key| translate.t(key));
        html! {
            <BlockView
                key={block_id}
                block={shifted_block}
                zoom_factor={zoom_factor}
                edited={edited_block_id == block_id}
                selected={is_block_selected}
                delete_mode={*delete_mode}
                delete_block={handle_delete_block.clone()}
                port_status={port_status}
                on_edit={handle_block_edit.clone()}
                on_mouse_down={handle_block_mouse_down.clone()}
                on_touch_start={handle_block_touch_start.clone()}
                on_connection_drop={handle_connection_drop.clone()}
                on_connection_start={handle_connection_start.clone()}
                plugin_label={plugin_label}
                plugin_issue={plugin_issue}
                warning={warning}
            />
        }
    };
    let sidebar_media_kind = match &*edit_mode {
        EditMode::Active(block) if block.block_type.is_target() => {
            target_media_kind(&editor_state.blocks, &editor_state.connections, block.id)
        }
        _ => TargetMediaKind::None,
    };
    let zoom_percent = (zoom_factor * 100.0).round();

    // ----------------- Render -----------------
    html! {
        <ContextProvider<SourceEditorContext> context={editor_context}>
        <div class={classes!("tp__source-editor", if *is_mobile { "mobile" } else { "" })}>
            <PageHeader title={translate.t(LABEL_SOURCE_EDITOR)}>
                if props.show_save_button && services.auth.has_permission(Permission::SourceWrite) {
                    <TextButton name="sources_save" class="primary" icon="Save"
                        title={translate.t(LABEL_SAVE)} onclick={handle_confirm_save.clone()} />
                }
            </PageHeader>
        <div class="tp__source-editor__content">
            <SourceEditorSidebar
                allow_write={can_write_sources}
                collapsed={*sidebar_collapsed}
                is_mobile={*is_mobile}
                delete_mode={*delete_mode}
                on_drag_start={handle_drag_start.clone()}
                on_add_block={handle_add_sidebar_block.clone()}
                on_toggle_sidebar={handle_toggle_sidebar.clone()}
                on_toggle_delete={handle_toggle_delete_mode.clone()}
                on_layout={handle_layout.clone()}
                media_kind={sidebar_media_kind}
            />
            // Canvas
            <div class="tp__source-editor__canvas-wrapper">
            {
                if *zoom_indicator_visible {
                    html! {
                        <div class="tp__source-editor__zoom-indicator">{ format!("{zoom_percent:.0}%") }</div>
                    }
                } else {
                    html! {}
                }
            }
            <div
                ref={canvas_ref.clone()}
                class={classes!("tp__source-editor__canvas", "graph-paper-advanced",
                      if grabbed {"grabbed"} else {""},
                      if editor_state.selection.is_selecting {"selection_mode"} else {""})}
                ondrop={handle_drop.clone()}
                ondragend={handle_drag_end.clone()}
                ondragover={handle_drag_over.clone()}
                onmousemove={handle_canvas_mouse_move.clone()}
                onwheel={handle_canvas_wheel.clone()}
                onmousedown={handle_canvas_mouse_down.clone()}
                onmouseup={handle_canvas_mouse_up.clone()}
                ontouchstart={handle_canvas_touch_start.clone()}
                ontouchmove={handle_canvas_touch_move.clone()}
                ontouchend={handle_canvas_touch_end.clone()}
                ontouchcancel={handle_canvas_touch_end.clone()}
                oncontextmenu={handle_canvas_right_click.clone()}>

                // SVG for connections
                <svg class={classes!("tp__source-editor__connections",
                               if grabbed {"grabbed"} else {""},
                               if editor_state.selection.is_selecting {"selection_mode"} else {""})}>
                    for (c, d, from_x, from_y, to_x, to_y, connection_color) in editor_state
                        .connections
                        .iter()
                        .filter_map(|c| {
                            let from_block = editor_state.get_block(c.from)?;
                            let to_block = editor_state.get_block(c.to)?;
                            let (d, (from_x, from_y, to_x, to_y)) =
                                update_connection(canvas_off_x, canvas_off_y, zoom_factor, from_block, to_block);
                            let is_active_connection = selected_input_blocks.contains(&c.from)
                                || selected_target_blocks.contains(&c.from)
                                || selected_target_blocks.contains(&c.to)
                                || selected_output_blocks.contains(&c.to);
                            let connection_color = if is_active_connection {
                                "var(--source-editor-active-line-color)"
                            } else {
                                "var(--source-editor-line-color)"
                            };
                            Some((c, d, from_x, from_y, to_x, to_y, connection_color))
                        })
                    {
                        <g>
                            <path id={format!("conn-{}-{}", c.from, c.to)} d={d} stroke={connection_color} fill="transparent" stroke-width="2"/>
                            { if *delete_mode && !editor_state.is_panning {
                                let mid_x = f32::midpoint(from_x, to_x);
                                let mid_y = f32::midpoint(from_y, to_y);
                                let on_delete_connection = handle_delete_connection.clone();
                                html! {
                                    <circle id={format!("conn-del-{}-{}", c.from, c.to)} cx={mid_x.to_string()} cy={mid_y.to_string()} r="6" fill="var(--source-editor-delete-color)" class="clickable"
                                        onclick={
                                            let from = c.from;
                                            let to = c.to;
                                            Callback::from(move |_| on_delete_connection.emit((from, to)))
                                        }
                                    />
                                }
                            } else {
                                html!{}
                            } }
                        </g>
                    }

                    // Pending line straight
                    { if let Some(((x1, y1), (x2, y2))) = pending_line {
                        html! {
                            <line id={PENDING_LINE}
                                x1={x1.to_string()} y1={y1.to_string()}
                                x2={x2.to_string()} y2={y2.to_string()}
                                stroke="var(--source-editor-pending-line-color)"
                                stroke-width="2"
                                stroke-dasharray="4 2" />
                        }
                    } else { html!{} } }

                    // Selection rectangle overlay
                    <rect
                        id={SELECTION_RECT}
                        class="tp__source-editor__selection-rect-svg"
                        x="0"
                        y="0"
                        width="0"
                        height="0" />
                </svg>

                // Render blocks with canvas offset
                for b in editor_state.blocks.iter() {
                    { render_block(b) }
                }

                // The canvas block of the plugins that contribute a source editor tile.
                if plugin_ui.as_ref().is_some_and(|ui| ui.has_contributions(PluginSlotDto::SourceEditorTile)) {
                    <PluginTileView
                        position={screen_from_world(plugin_tile_origin(&editor_state.blocks), (canvas_off_x, canvas_off_y), zoom_factor)}
                        zoom_factor={zoom_factor}
                    />
                }
            </div>
            </div>
            <SourceEditorForm />
          </div>
          if let Some(target_name) = target_bouquet.as_ref() {
              <div class="tp__source-editor__stack-layer">
                  <TargetBouquetView target_name={target_name.clone()} on_back={close_target_bouquet} />
              </div>
          }
        </div>
        </ContextProvider<SourceEditorContext>>
    }
}

fn update_connection(
    ox: f32,
    oy: f32,
    zoom_factor: f32,
    from_block: &Block,
    to_block: &Block,
) -> (String, (f32, f32, f32, f32)) {
    let from_x = (from_block.position.0 * zoom_factor) + (BLOCK_WIDTH * zoom_factor) + ox;
    let from_y = (from_block.position.1 * zoom_factor) + (BLOCK_MIDDLE_Y * zoom_factor) + oy;
    let to_x = (to_block.position.0 * zoom_factor) + ox;
    let to_y = (to_block.position.1 * zoom_factor) + (BLOCK_MIDDLE_Y * zoom_factor) + oy;
    let dx = to_x - from_x;
    let ctrl = dx * 0.5;
    (
        format!("M {} {} C {} {}, {} {}, {} {}", from_x, from_y, from_x + ctrl, from_y, to_x - ctrl, to_y, to_x, to_y),
        (from_x, from_y, to_x, to_y),
    )
}

fn hide_selection_rect(rect: &Element) -> Result<(), wasm_bindgen::JsValue> {
    rect.set_attribute("width", "0")?;
    rect.set_attribute("height", "0")
}

fn update_selection_rect(rect: &Element, x: f32, y: f32, w: f32, h: f32) -> Result<(), wasm_bindgen::JsValue> {
    rect.set_attribute("x", &x.to_string())?;
    rect.set_attribute("y", &y.to_string())?;
    rect.set_attribute("width", &w.to_string())?;
    rect.set_attribute("height", &h.to_string())
}

fn compute_normalized_selection_rect(selection_start: Position, mouse_x: f32, mouse_y: f32) -> (f32, f32, f32, f32) {
    // compute normalized rect
    let (start_x, start_y) = selection_start;
    let x = start_x.min(mouse_x);
    let y = start_y.min(mouse_y);
    let w = (mouse_x - start_x).abs();
    let h = (mouse_y - start_y).abs();
    (x, y, w, h)
}

fn compute_port_snap_distance(
    block_position: Position,
    mouse_x: f32,
    mouse_y: f32,
    canvas_ox: f32,
    canvas_oy: f32,
    zoom_factor: f32,
) -> Option<Position> {
    let port_x = (block_position.0 * zoom_factor) + canvas_ox;
    let port_y = (block_position.1 * zoom_factor) + (BLOCK_MIDDLE_Y * zoom_factor) + canvas_oy;
    let dx = mouse_x - port_x;
    let dy = mouse_y - port_y;
    let dist_sq = dx * dx + dy * dy;
    if dist_sq < PORT_SNAP_THRESHOLD {
        Some((port_x, port_y))
    } else {
        None
    }
}

fn update_pending_line(line: &Element, from: Position, to: Position) -> Result<(), wasm_bindgen::JsValue> {
    line.set_attribute("x1", &from.0.to_string())?;
    line.set_attribute("y1", &from.1.to_string())?;
    line.set_attribute("x2", &to.0.to_string())?;
    line.set_attribute("y2", &to.1.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_editor_preserves_yaml_curation_when_rebuilding_target_outputs() {
        let target: ConfigTargetDto = serde_json::from_value(serde_json::json!({"name": "discovery", "curation": {"enabled": false, "catalog_selection": "curated", "tmdb": {"enabled": false, "api": {"access_token": "test-token"}, "trending": [
            {"kind": "movie", "time_window": "week", "limit": 37, "category_name": "Saved", "create_xtream_category": false},
            {"kind": "tv", "time_window": "day", "limit": 100, "category_name": "Shows"},
            {"kind": "movie", "time_window": "day", "category_name": "Movies"}
        ]}}})).unwrap();
        let mut state = EditorState::default();
        state.blocks.push(create_block(1, BlockType::Target, BlockInstance::Target(Rc::new(target.clone()))));
        state.blocks.push(create_block(
            2,
            BlockType::OutputXtream,
            create_instance(&BlockSpec::of(BlockType::OutputXtream)),
        ));
        state.connections.push(Connection { from: 1, to: 2 });
        assert!(output_has_target_curation(&state, 2), "disabled declarations still own policy");
        assert!(!output_has_target_curation(&state, 1));
        let result = editor_state_to_sources_config(&SourcesConfigDto::default(), &state);
        let saved = &result.sources[0].targets[0];
        assert_eq!(saved.curation, target.curation);
        assert!(matches!(&saved.output[0], TargetOutputDto::Xtream(output) if output.trakt.is_none()));
        let restored: SourcesConfigDto = serde_json::from_value(serde_json::to_value(&result).unwrap()).unwrap();
        assert_eq!(restored.sources[0].targets[0].curation, target.curation);
    }

    #[test]
    fn media_server_block_creates_jellyfin_input_type() {
        let BlockInstance::Input(input) = create_instance(&BlockSpec::of(BlockType::InputMediaServer)) else {
            panic!("media_server block should create an input instance");
        };
        assert_eq!(input.input_type, InputType::Jellyfin);
    }

    #[test]
    fn a_plugin_tile_creates_a_block_bound_to_its_plugin() {
        let BlockInstance::Input(input) =
            create_instance(&BlockSpec::with_plugin(BlockType::InputPlugin, "youtube-input"))
        else {
            panic!("an input plugin tile creates an input");
        };
        assert_eq!(input.input_type, InputType::Plugin);
        assert_eq!(input.plugin.as_deref(), Some("youtube-input"));

        let BlockInstance::Output(output) =
            create_instance(&BlockSpec::with_plugin(BlockType::OutputPlugin, "csv-out"))
        else {
            panic!("an output plugin tile creates an output");
        };
        assert!(matches!(output.as_ref(), TargetOutputDto::Plugin(dto) if dto.plugin == "csv-out"));

        let BlockInstance::Input(generic) = create_instance(&BlockSpec::of(BlockType::InputPlugin)) else {
            panic!("the generic plugin tile creates an input");
        };
        assert_eq!(generic.plugin, None, "the generic tile leaves the choice to the form");
    }

    #[test]
    fn plugin_input_block_keeps_its_plugin_reference_on_save() {
        let input = ConfigInputDto {
            name: "youtube-news".into(),
            url: "https://www.youtube.com/@tagesschau".to_string(),
            plugin: Some("youtube-input".into()),
            plugin_config: serde_json::Map::from_iter([(
                "mode".to_string(),
                serde_json::Value::String("live_only".to_string()),
            )]),
            ..ConfigInputDto::new_with_type(InputType::Plugin)
        };
        let mut state = EditorState::default();
        state.blocks.push(create_block(1, BlockType::InputPlugin, BlockInstance::Input(Rc::new(input))));
        state.blocks.push(create_block(
            2,
            BlockType::Target,
            BlockInstance::Target(Rc::new(ConfigTargetDto {
                name: "tivione".to_string(),
                ..ConfigTargetDto::default()
            })),
        ));
        state.connections.push(Connection { from: 1, to: 2 });

        let saved = editor_state_to_sources_config(&SourcesConfigDto::default(), &state);

        assert_eq!(saved.inputs.len(), 1);
        assert_eq!(saved.inputs[0].input_type, InputType::Plugin);
        assert_eq!(saved.inputs[0].plugin.as_deref(), Some("youtube-input"));
        assert_eq!(
            saved.inputs[0].plugin_config.get("mode"),
            Some(&serde_json::Value::String("live_only".to_string())),
            "the plugin's per-input settings survive the editor"
        );
        assert_eq!(saved.sources[0].inputs.len(), 1);
    }

    #[test]
    fn plugin_block_normalization_keeps_plugin_type_on_batch_url() {
        let mut input = ConfigInputDto {
            input_type: InputType::M3u,
            url: "batch://should-not-become-m3u-batch".to_string(),
            ..ConfigInputDto::default()
        };

        normalize_input_type_by_url(&mut input, BlockType::InputPlugin);

        assert_eq!(input.input_type, InputType::Plugin);
    }

    #[test]
    fn plugin_output_becomes_a_plugin_output_block() {
        let (instance, block_type) = create_output_instance(&TargetOutputDto::Plugin(PluginTargetOutputDto::default()));

        assert_eq!(block_type, BlockType::OutputPlugin);
        let BlockInstance::Output(output) = instance else { panic!("expected an output instance") };
        assert!(matches!(&*output, TargetOutputDto::Plugin(_)));
    }

    #[test]
    fn plugin_output_block_keeps_its_dto_on_save() {
        let output = PluginTargetOutputDto {
            plugin: "csv-writer".to_string(),
            format: Some("csv".to_string()),
            filename: Some("channels.csv".to_string()),
            plugin_config: serde_json::Map::from_iter([(
                "delimiter".to_string(),
                serde_json::Value::String(";".to_string()),
            )]),
            filter: Some("Group ~ \".*\"".to_string()),
            t_filter: None,
        };
        let mut state = EditorState::default();
        state.blocks.push(create_block(
            1,
            BlockType::Target,
            BlockInstance::Target(Rc::new(ConfigTargetDto { name: "csv".to_string(), ..ConfigTargetDto::default() })),
        ));
        state.blocks.push(create_block(
            2,
            BlockType::OutputPlugin,
            BlockInstance::Output(Rc::new(TargetOutputDto::Plugin(output.clone()))),
        ));
        state.connections.push(Connection { from: 1, to: 2 });

        let saved = editor_state_to_sources_config(&SourcesConfigDto::default(), &state);

        let TargetOutputDto::Plugin(saved_output) = &saved.sources[0].targets[0].output[0] else {
            panic!("plugin output block was not saved as a plugin output")
        };
        assert_eq!(saved_output, &output);
    }

    #[test]
    fn media_server_block_normalization_preserves_input_type() {
        let cases = [InputType::Emby, InputType::Jellyfin, InputType::Silo, InputType::Plex];

        for expected_input_type in cases {
            let mut input = ConfigInputDto {
                input_type: expected_input_type,
                url: "batch://should-not-convert-media-server".to_string(),
                ..ConfigInputDto::default()
            };

            normalize_input_type_by_url(&mut input, BlockType::InputMediaServer);

            assert_eq!(input.input_type, expected_input_type);
        }

        // Non-media-server input defaults to Jellyfin
        let mut non_ms = ConfigInputDto {
            input_type: InputType::Xtream,
            url: "http://example.com/stream".to_string(),
            ..ConfigInputDto::default()
        };
        normalize_input_type_by_url(&mut non_ms, BlockType::InputMediaServer);
        assert_eq!(non_ms.input_type, InputType::Jellyfin);
    }

    #[test]
    fn media_server_inputs_round_trip_through_editor_preserving_type() {
        for input_type in [InputType::Emby, InputType::Jellyfin, InputType::Silo, InputType::Plex] {
            let input = ConfigInputDto {
                name: format!("{input_type}-source").into(),
                url: format!("http://localhost:8096/{input_type}"),
                media_server: Some(shared::model::MediaServerInputConfigDto {
                    token: Some("secret-token".to_string()),
                    libraries: vec![shared::model::MediaServerLibrarySelector::Name("Movies".to_string())],
                    ..shared::model::MediaServerInputConfigDto::default()
                }),
                ..ConfigInputDto::new_with_type(input_type)
            };

            // Loading from config: InputType -> BlockType
            let block_type = BlockType::from(input.input_type);
            assert_eq!(block_type, BlockType::InputMediaServer);

            let mut state = EditorState::default();
            state.blocks.push(create_block(1, block_type, BlockInstance::Input(Rc::new(input.clone()))));
            state.blocks.push(create_block(
                2,
                BlockType::Target,
                BlockInstance::Target(Rc::new(ConfigTargetDto {
                    name: "test-target".to_string(),
                    ..ConfigTargetDto::default()
                })),
            ));
            state.connections.push(Connection { from: 1, to: 2 });

            let saved = editor_state_to_sources_config(&SourcesConfigDto::default(), &state);
            assert_eq!(saved.inputs.len(), 1);
            assert_eq!(saved.inputs[0].input_type, input_type);
            assert_eq!(saved.inputs[0].name, input.name);
            assert_eq!(saved.inputs[0].url, input.url);
            assert_eq!(saved.inputs[0].media_server, input.media_server);
        }
    }

    #[test]
    fn initial_layout_view_matches_manual_layout_origin() {
        assert_eq!(initial_layout_view_transform(), ((0.0, 0.0), 1.0));
    }

    #[test]
    fn start_canvas_pan_and_pan_canvas_update_offsets_and_positions() {
        let mut state = EditorState {
            blocks: vec![
                Block {
                    id: 1,
                    block_type: BlockType::InputM3u,
                    position: (10.0, 20.0),
                    instance: create_instance(&BlockSpec::of(BlockType::InputM3u)),
                },
                Block {
                    id: 2,
                    block_type: BlockType::InputM3u,
                    position: (30.0, 40.0),
                    instance: create_instance(&BlockSpec::of(BlockType::InputM3u)),
                },
            ],
            ..EditorState::default()
        };

        start_canvas_pan(&mut state, 100.0, 200.0);
        assert!(state.is_panning);
        assert_eq!(state.pan_start, (100.0, 200.0));

        let params = pan_canvas(&mut state, 150.0, 260.0);
        assert_eq!(state.canvas_offset, (50.0, 60.0));
        assert_eq!(state.pan_start, (150.0, 260.0));
        assert_eq!(params.3, vec![(1, (10.0, 20.0)), (2, (30.0, 40.0))]);
    }

    #[test]
    fn start_block_drag_handles_single_drag_and_group_drag_params() {
        let mut state = EditorState {
            blocks: vec![
                Block {
                    id: 1,
                    block_type: BlockType::InputM3u,
                    position: (100.0, 100.0),
                    instance: create_instance(&BlockSpec::of(BlockType::InputM3u)),
                },
                Block {
                    id: 2,
                    block_type: BlockType::InputM3u,
                    position: (200.0, 200.0),
                    instance: create_instance(&BlockSpec::of(BlockType::InputM3u)),
                },
            ],
            ..EditorState::default()
        };

        // Start dragging block 1 without ctrl (touch or regular click)
        start_block_drag(&mut state, 1, (110.0, 115.0), false);
        assert_eq!(state.drag.block_id, Some(1));
        assert_eq!(state.drag.drag_offset, (10.0, 15.0));
        assert!(state.selection.selected_blocks.contains(&1));
        assert_eq!(state.selection.group_anchor_mouse, (110.0, 115.0));
        assert_eq!(state.selection.group_initial_positions, vec![(1, (100.0, 100.0))]);

        // Computing drag move parameters
        let drag_params = compute_drag_move_params(&state, 150.0, 160.0);
        assert_eq!(drag_params, Some((150.0, 160.0, (110.0, 115.0), vec![(1, (100.0, 100.0))])));
    }

    #[test]
    fn start_block_drag_handles_ctrl_selection_toggle() {
        let mut state = EditorState {
            blocks: vec![
                Block {
                    id: 1,
                    block_type: BlockType::InputM3u,
                    position: (100.0, 100.0),
                    instance: create_instance(&BlockSpec::of(BlockType::InputM3u)),
                },
                Block {
                    id: 2,
                    block_type: BlockType::InputM3u,
                    position: (200.0, 200.0),
                    instance: create_instance(&BlockSpec::of(BlockType::InputM3u)),
                },
            ],
            ..EditorState::default()
        };

        // Select block 1
        start_block_drag(&mut state, 1, (105.0, 105.0), false);
        assert_eq!(state.selection.selected_blocks, HashSet::from([1]));

        // Ctrl-click block 2 adds it to selection
        start_block_drag(&mut state, 2, (205.0, 205.0), true);
        assert_eq!(state.selection.selected_blocks, HashSet::from([1, 2]));

        // Ctrl-click block 1 removes it from selection
        start_block_drag(&mut state, 1, (105.0, 105.0), true);
        assert_eq!(state.selection.selected_blocks, HashSet::from([2]));
    }

    #[test]
    fn clear_active_interaction_resets_panning_dragging_selection_and_pinch() {
        let mut state = EditorState { is_panning: true, pinch_distance: Some(42.0), ..EditorState::default() };
        state.drag.block_id = Some(1);
        state.selection.is_selecting = true;

        assert!(clear_active_interaction(&mut state));
        assert!(!state.is_panning);
        assert!(state.drag.block_id.is_none());
        assert!(!state.selection.is_selecting);
        assert!(state.pinch_distance.is_none());

        // Calling again with no active interaction returns false
        assert!(!clear_active_interaction(&mut state));
    }

    fn media_input_block(id: BlockId, input_type: InputType) -> Block {
        create_block(
            id,
            BlockType::from(input_type),
            BlockInstance::Input(Rc::new(ConfigInputDto::new_with_type(input_type))),
        )
    }

    fn media_target_block(id: BlockId, name: &str) -> Block {
        create_block(
            id,
            BlockType::Target,
            BlockInstance::Target(Rc::new(ConfigTargetDto { name: name.to_string(), ..ConfigTargetDto::default() })),
        )
    }

    // Xtream + music_library inputs into target 3 with m3u (4) and subsonic (5) outputs.
    fn mixed_media_state() -> EditorState {
        let mut state = EditorState::default();
        state.blocks.push(media_input_block(1, InputType::Xtream));
        state.blocks.push(media_input_block(2, InputType::MusicLibrary));
        state.blocks.push(media_target_block(3, "main"));
        state.blocks.push(create_block(4, BlockType::OutputM3u, create_instance(&BlockSpec::of(BlockType::OutputM3u))));
        state.blocks.push(create_block(
            5,
            BlockType::OutputSubsonic,
            create_instance(&BlockSpec::of(BlockType::OutputSubsonic)),
        ));
        state.connections = vec![
            Connection { from: 1, to: 3 },
            Connection { from: 2, to: 3 },
            Connection { from: 3, to: 4 },
            Connection { from: 3, to: 5 },
        ];
        state.next_id = 6;
        state
    }

    #[test]
    fn deleting_blocks_together_never_unlinks_blocks_deleted_in_the_same_gesture() {
        // Music input (2), target (3) and subsonic output (5) go
        // together: no surviving target needs an unlink warning.
        let mut state = mixed_media_state();
        let (changed, unlinked) = remove_blocks_from_graph(&mut state, &[2, 3, 5]);
        assert!(changed);
        assert_eq!(unlinked, Vec::new());
        assert_eq!(state.blocks.iter().map(|block| block.id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(state.connections, Vec::new());
        assert_eq!(state.next_id, 3);

        // Music input and subsonic output go while the target and
        // its m3u output survive: still nothing to warn about.
        let mut state = mixed_media_state();
        let (changed, unlinked) = remove_blocks_from_graph(&mut state, &[2, 5]);
        assert!(changed);
        assert_eq!(unlinked, Vec::new());
        assert_eq!(state.connections, vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }]);
    }

    #[test]
    fn deleting_the_music_input_block_unlinks_subsonic_and_keeps_m3u() {
        let mut state = mixed_media_state();

        let (changed, unlinked) = remove_block_from_graph(&mut state, 2);

        assert!(changed);
        assert_eq!(unlinked.len(), 1);
        assert_eq!(unlinked[0].target_name, "main");
        assert_eq!(unlinked[0].output_id, 4, "subsonic block renumbered from 5 to 4");
        assert_eq!(unlinked[0].violation, OutputMediaViolation::SubsonicWithoutMusicInput);
        assert_eq!(state.connections, vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }]);
        assert_eq!(state.blocks.iter().map(|block| block.id).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        assert_eq!(state.next_id, 5);
    }

    #[test]
    fn deleting_the_last_iptv_input_block_unlinks_m3u_and_keeps_subsonic() {
        let mut state = mixed_media_state();

        let (changed, unlinked) = remove_block_from_graph(&mut state, 1);

        assert!(changed);
        assert_eq!(unlinked.len(), 1);
        assert_eq!(unlinked[0].output_id, 3, "m3u block renumbered from 4 to 3");
        assert_eq!(unlinked[0].violation, OutputMediaViolation::IptvOutputOnMusicOnly(shared::model::TargetType::M3u));
        assert!(state.connections.contains(&Connection { from: 2, to: 4 }), "subsonic stays connected");
    }

    #[test]
    fn deleting_a_radio_input_keeps_subsonic_on_a_radio_and_library_target() {
        let mut state = EditorState::default();
        state.blocks.push(media_input_block(1, InputType::MusicRadio));
        state.blocks.push(media_input_block(2, InputType::MusicLibrary));
        state.blocks.push(media_target_block(3, "music"));
        state.blocks.push(create_block(4, BlockType::OutputM3u, create_instance(&BlockSpec::of(BlockType::OutputM3u))));
        state.blocks.push(create_block(
            5,
            BlockType::OutputSubsonic,
            create_instance(&BlockSpec::of(BlockType::OutputSubsonic)),
        ));
        state.connections = vec![
            Connection { from: 1, to: 3 },
            Connection { from: 2, to: 3 },
            Connection { from: 3, to: 4 },
            Connection { from: 3, to: 5 },
        ];
        state.next_id = 6;

        let (changed, unlinked) = remove_block_from_graph(&mut state, 1);

        assert!(changed);
        assert_eq!(unlinked.len(), 1, "only the m3u output loses its IPTV feeder");
        assert_eq!(unlinked[0].output_id, 3);
        assert!(state.connections.contains(&Connection { from: 2, to: 4 }), "subsonic stays connected");
    }

    #[test]
    fn deleting_an_input_connection_unlinks_the_output_that_stops_fitting() {
        let mut state = mixed_media_state();

        let (changed, unlinked) = remove_connection_from_graph(&mut state, 2, 3);

        assert!(changed);
        assert_eq!(unlinked.len(), 1);
        assert_eq!(unlinked[0].output_id, 5);
        assert_eq!(unlinked[0].violation, OutputMediaViolation::SubsonicWithoutMusicInput);
        assert_eq!(state.connections, vec![Connection { from: 1, to: 3 }, Connection { from: 3, to: 4 }],);
    }

    #[test]
    fn deleting_an_output_connection_unlinks_nothing() {
        let mut state = mixed_media_state();

        let (changed, unlinked) = remove_connection_from_graph(&mut state, 3, 4);

        assert!(changed);
        assert_eq!(unlinked, Vec::<AutoUnlinkedOutput>::new());
        assert_eq!(state.connections.len(), 3);
    }

    #[test]
    fn an_input_form_change_re_evaluates_the_fed_target() {
        // A loaded violation: music_library input with an m3u output. Touching
        // the input through the form path unlinks the output.
        let mut state = EditorState::default();
        state.blocks.push(media_input_block(1, InputType::MusicLibrary));
        state.blocks.push(media_target_block(2, "music"));
        state.blocks.push(create_block(3, BlockType::OutputM3u, create_instance(&BlockSpec::of(BlockType::OutputM3u))));
        state.connections = vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }];
        state.next_id = 4;

        let mut changed_input = ConfigInputDto::new_with_type(InputType::MusicLibrary);
        changed_input.url = "https://example.invalid/list.m3u".to_string();
        let unlinked = apply_block_instance(&mut state, 1, BlockInstance::Input(Rc::new(changed_input)));

        assert_eq!(unlinked.len(), 1);
        assert_eq!(unlinked[0].target_name, "music");
        assert_eq!(state.connections, vec![Connection { from: 1, to: 2 }]);
        let BlockInstance::Input(input) = &state.blocks[0].instance else {
            panic!("input block keeps an input instance");
        };
        assert_eq!(input.url, "https://example.invalid/list.m3u");
    }

    #[test]
    fn a_target_form_change_does_not_unlink_loaded_violations() {
        let mut state = EditorState::default();
        state.blocks.push(media_input_block(1, InputType::MusicLibrary));
        state.blocks.push(media_target_block(2, "music"));
        state.blocks.push(create_block(3, BlockType::OutputM3u, create_instance(&BlockSpec::of(BlockType::OutputM3u))));
        state.connections = vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }];
        state.next_id = 4;

        let renamed = ConfigTargetDto { name: "renamed".to_string(), ..ConfigTargetDto::default() };
        let unlinked = apply_block_instance(&mut state, 2, BlockInstance::Target(Rc::new(renamed)));

        assert_eq!(unlinked, Vec::<AutoUnlinkedOutput>::new());
        assert_eq!(state.connections.len(), 2, "only input changes re-evaluate a target");
    }

    #[test]
    fn duplicate_selection_replaces_stale_auto_unlink_assumption() {
        // Auto-unlink still runs when inputs change, while Ctrl+D keeps cloned connections.
        let mut state = EditorState::default();
        state.blocks.push(media_input_block(1, InputType::MusicLibrary));
        state.blocks.push(media_target_block(2, "music"));
        state.blocks.push(create_block(
            3,
            BlockType::OutputSubsonic,
            create_instance(&BlockSpec::of(BlockType::OutputSubsonic)),
        ));
        state.blocks.push(create_block(
            4,
            BlockType::OutputSubsonic,
            create_instance(&BlockSpec::of(BlockType::OutputSubsonic)),
        ));
        state.connections =
            vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }, Connection { from: 2, to: 4 }];
        state.next_id = 5;

        let unlinked = auto_unlink_targets(&mut state, &[2]);

        assert_eq!(unlinked.len(), 1);
        assert_eq!(unlinked[0].target_name, "music");
        assert_eq!(unlinked[0].violation, OutputMediaViolation::MultipleSubsonicOutputs);
        assert!(state.connections.contains(&Connection { from: 2, to: 3 }), "the first subsonic stays");
    }

    #[test]
    fn auto_unlink_toast_lists_every_disconnected_output_once() {
        let unlinked = vec![
            AutoUnlinkedOutput {
                target_name: "main".to_string(),
                output_id: 5,
                violation: OutputMediaViolation::SubsonicWithoutMusicInput,
            },
            AutoUnlinkedOutput {
                target_name: "video".to_string(),
                output_id: 9,
                violation: OutputMediaViolation::IptvOutputOnMusicOnly(shared::model::TargetType::Xtream),
            },
        ];
        let translate = |key: &str| match key {
            TOAST_SUBSONIC_AUTO_UNLINKED => {
                "Subsonic output disconnected from target {target}: no music input".to_string()
            }
            TOAST_IPTV_AUTO_UNLINKED => "{output} output disconnected from target {target}: no IPTV input".to_string(),
            TOAST_MULTIPLE_SUBSONIC_AUTO_UNLINKED => {
                "Subsonic output disconnected from target {target}: only one subsonic output per target".to_string()
            }
            "SOURCE_EDITOR.BRICK_OutputXtream" => "Xtream".to_string(),
            other => panic!("unexpected key {other}"),
        };

        assert_eq!(
            auto_unlink_toast_text(&unlinked, translate).expect("two disconnections form one toast"),
            "Subsonic output disconnected from target main: no music input; \
             Xtream output disconnected from target video: no IPTV input",
        );
        assert_eq!(auto_unlink_toast_text(&[], std::string::ToString::to_string), None);
    }

    #[test]
    fn duplicate_selection_keeps_cloned_target_outputs_without_inputs() {
        let mut state = EditorState::default();
        state.blocks.push(media_input_block(1, InputType::Xtream));
        state.blocks.push(media_target_block(2, "main"));
        state.blocks.push(create_block(3, BlockType::OutputM3u, create_instance(&BlockSpec::of(BlockType::OutputM3u))));
        state.connections = vec![Connection { from: 1, to: 2 }, Connection { from: 2, to: 3 }];
        state.next_id = 4;
        state.selection.selected_blocks = HashSet::from([2, 3]);

        let (duplicated, unlinked) = duplicate_selection_in_graph(&mut state);
        assert!(duplicated);
        assert_eq!(unlinked, Vec::<AutoUnlinkedOutput>::new());
        assert_eq!(state.connections.len(), 3);
        assert!(state.connections.contains(&Connection { from: 4, to: 5 }));
    }

    /// An EPG source (1) linked by two inputs (2 and 3).
    fn epg_scene() -> EditorState {
        let mut state = EditorState::default();
        let source =
            NamedEpgSourceDto { name: "guide".into(), url: "http://a.invalid/x.xml".into(), ..Default::default() };
        state.blocks.push(create_block(1, BlockType::EpgSource, BlockInstance::EpgSource(Rc::new(source))));
        for (id, name) in [(2, "one"), (3, "two")] {
            let mut input = ConfigInputDto::new_with_type(InputType::Xtream);
            input.name = name.into();
            let mut block = create_block(id, BlockType::InputXtream, BlockInstance::Input(Rc::new(input)));
            add_link(&mut block, "guide");
            state.blocks.push(block);
        }
        sync_epg_connections(&state.blocks, &mut state.connections);
        state.next_id = 4;
        state
    }

    #[test]
    fn an_auto_source_follows_its_input_and_blocks_its_deletion() {
        let auto = |input: &str| NamedEpgSourceDto {
            name: "guide".into(),
            url: "auto".into(),
            input: Some(input.into()),
            ..Default::default()
        };
        let accounts = |state: &EditorState| -> Vec<Option<String>> {
            let saved = editor_state_to_sources_config(&SourcesConfigDto::default(), state).epg_sources;
            saved.unwrap().into_iter().map(|source| source.input).collect()
        };
        let mut state = epg_scene();
        apply_block_instance(&mut state, 1, BlockInstance::EpgSource(Rc::new(auto("one"))));
        assert_eq!(epg_sources_without_account(&state.blocks, &[2, 3]), ["guide"]);
        assert_eq!(epg_sources_without_account(&state.blocks, &[3]), Vec::<String>::new());
        assert_eq!(epg_sources_without_account(&state.blocks, &[1, 2]), Vec::<String>::new());

        let mut renamed = ConfigInputDto::new_with_type(InputType::Xtream);
        renamed.name = "main".into();
        apply_block_instance(&mut state, 2, BlockInstance::Input(Rc::new(renamed)));
        assert_eq!(accounts(&state), [Some("main".to_string())]);

        state.selection.selected_blocks = HashSet::from([1, 2]);
        assert!(duplicate_selection_in_graph(&mut state).0);
        assert_eq!(accounts(&state), [Some("main".to_string()), Some("main_copy".to_string())]);
    }

    /// The linked names per input as they are saved.
    fn saved_links(state: &EditorState) -> Vec<Vec<String>> {
        editor_state_to_sources_config(&SourcesConfigDto::default(), state)
            .inputs
            .iter()
            .map(|input| {
                let sources = input.epg.iter().flat_map(|epg| epg.sources.iter().flatten());
                sources.filter_map(|source| source.link_name().map(ToString::to_string)).collect()
            })
            .collect()
    }

    #[test]
    fn renaming_an_epg_source_renames_its_links() {
        let mut state = epg_scene();
        let renamed =
            NamedEpgSourceDto { name: "main".into(), url: "http://a.invalid/x.xml".into(), ..Default::default() };
        apply_block_instance(&mut state, 1, BlockInstance::EpgSource(Rc::new(renamed.clone())));
        assert_eq!(saved_links(&state), [["main"], ["main"]]);
        assert_eq!(state.connections.len(), 2);
        let saved = editor_state_to_sources_config(&SourcesConfigDto::default(), &state);
        assert_eq!(saved.epg_sources, Some(vec![renamed]));
    }

    #[test]
    fn deleting_a_connection_or_an_epg_source_removes_the_links() {
        let mut state = epg_scene();
        remove_connection_from_graph(&mut state, 1, 2);
        assert_eq!(saved_links(&state), [Vec::<String>::new(), vec!["guide".to_string()]]);

        remove_block_from_graph(&mut state, 1);
        assert_eq!(saved_links(&state), [Vec::<String>::new(), Vec::new()]);
        assert_eq!(state.connections, Vec::<Connection>::new());
        assert_eq!(editor_state_to_sources_config(&SourcesConfigDto::default(), &state).epg_sources, None);
    }

    #[test]
    fn a_copied_input_follows_its_copied_epg_source() {
        let mut state = epg_scene();
        state.selection.selected_blocks = HashSet::from([1, 2]);
        assert!(duplicate_selection_in_graph(&mut state).0);
        assert_eq!(saved_links(&state), [["guide"], ["guide"], ["guide_copy"]]);
        assert_eq!(state.connections.len(), 3);

        // Alone, the copy keeps the source of the original.
        let mut state = epg_scene();
        state.selection.selected_blocks = HashSet::from([2]);
        assert!(duplicate_selection_in_graph(&mut state).0);
        assert_eq!(saved_links(&state), [["guide"], ["guide"], ["guide"]]);
        assert_eq!(state.connections.len(), 3);
    }
}
