use gloo_events::{EventListener, EventListenerOptions};
use gloo_render::{request_animation_frame, AnimationFrame};
use std::{cell::RefCell, collections::HashSet, rc::Rc};
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, PointerEvent};
use yew::{
    hook, use_effect, use_effect_with, use_mut_ref, use_node_ref, use_state_eq, Callback, KeyboardEvent, NodeRef,
    UseStateHandle,
};

/// Minimum vertical pointer travel in pixels before a pointer press becomes an active drag.
pub const DRAG_THRESHOLD_PX: f64 = 5.0;

/// Distance in pixels from the scroll container edge that triggers auto-scroll.
pub const AUTO_SCROLL_EDGE_PX: f64 = 32.0;

/// Scroll step in pixels per animation frame during edge auto-scroll.
pub const AUTO_SCROLL_STEP_PX: i32 = 8;

/// Generic pointer-drag tracking state for a vertically reordered row.
#[derive(Clone, Debug, Default)]
pub struct PointerRowDrag {
    pub pointer: Option<i32>,
    pub start_y: f64,
    pub current_y: f64,
    pub active: bool,
    pub dirty: bool,
    pub scroll: i32,
    pub row: Option<HtmlElement>,
    pub grab_offset: f64,
    pub translation: f64,
}

impl PointerRowDrag {
    /// Creates a new pointer-drag state initialized from a pointer-down event.
    #[must_use]
    pub fn start(pointer: i32, client_y: f64, row: Option<HtmlElement>) -> Self {
        let grab_offset = row.as_ref().map_or(0.0, |row| client_y - row.get_bounding_client_rect().top());
        Self { pointer: Some(pointer), start_y: client_y, current_y: client_y, row, grab_offset, ..Default::default() }
    }

    /// Translates the dragged row vertically so it follows `current_y` while staying clamped within `list`.
    pub fn follow_pointer(&mut self, list: &HtmlElement) {
        let Some(row) = self.row.as_ref().filter(|_| self.active) else {
            return;
        };
        let bounds = row.get_bounding_client_rect();
        let list_bounds = list.get_bounding_client_rect();
        let top = (self.current_y - self.grab_offset)
            .clamp(list_bounds.top(), (list_bounds.bottom() - bounds.height()).max(list_bounds.top()));
        let translation = top - (bounds.top() - self.translation);
        let _ = row.style().set_property("transform", &format!("translateY({translation}px)"));
        self.translation = translation;
    }

    /// Clears the inline `transform` applied while dragging.
    pub fn clear_visual(&self) {
        if let Some(row) = self.row.as_ref() {
            let _ = row.style().remove_property("transform");
        }
    }
}

/// Returns `true` once vertical pointer travel reaches `DRAG_THRESHOLD_PX`.
#[must_use]
pub fn exceeds_drag_threshold(start_y: f64, current_y: f64) -> bool { (current_y - start_y).abs() >= DRAG_THRESHOLD_PX }

/// Computes the per-frame vertical scroll delta when `y` is near `top` or `bottom`.
#[must_use]
pub fn auto_scroll_step(y: f64, top: f64, bottom: f64) -> i32 {
    if y < top + AUTO_SCROLL_EDGE_PX {
        -AUTO_SCROLL_STEP_PX
    } else if y > bottom - AUTO_SCROLL_EDGE_PX {
        AUTO_SCROLL_STEP_PX
    } else {
        0
    }
}

/// Clamps the lower auto-scroll boundary to an overlaying sticky footer or toolbar top edge when present.
#[must_use]
pub fn effective_scroll_bottom(container_bottom: f64, overlay_top: Option<f64>) -> f64 {
    overlay_top.map_or(container_bottom, |top| top.min(container_bottom))
}

/// Returns the target insertion index among non-dragged rows in `midpoints` for pointer `y`.
#[must_use]
pub fn drop_position<S: AsRef<str>>(midpoints: &[(S, f64)], dragged: &str, y: f64) -> usize {
    let mut index = 0;
    for (id, mid_y) in midpoints {
        if id.as_ref() == dragged {
            continue;
        }
        if y <= *mid_y {
            return index;
        }
        index += 1;
    }
    index
}

/// Maps `midpoints` drop placement into `order` (with `dragged` removed), preserving unlisted items.
#[must_use]
pub fn drop_position_in_order<S: AsRef<str>>(
    order: &[String],
    midpoints: &[(S, f64)],
    dragged: &str,
    y: f64,
) -> Option<usize> {
    let pos = drop_position(midpoints, dragged, y);
    let mut non_dragged = midpoints.iter().map(|(id, _)| id.as_ref()).filter(|id| *id != dragged);
    if let Some(before) = non_dragged.clone().nth(pos) {
        order.iter().filter(|candidate| candidate.as_str() != dragged).position(|candidate| candidate == before)
    } else {
        let last = non_dragged.next_back()?;
        order
            .iter()
            .filter(|candidate| candidate.as_str() != dragged)
            .position(|candidate| candidate == last)
            .map(|idx| idx + 1)
    }
}

fn collect_row_midpoints(list: &Element, attr: &str) -> Option<Vec<(String, f64)>> {
    let selector = format!("[{attr}]");
    let nodes = list.query_selector_all(&selector).ok()?;
    let mut midpoints = Vec::with_capacity(usize::try_from(nodes.length()).unwrap_or(0));
    for i in 0..nodes.length() {
        let row = nodes.item(i)?.dyn_into::<Element>().ok()?;
        let id = row.get_attribute(attr)?;
        let rect = row.get_bounding_client_rect();
        midpoints.push((id, rect.top() + rect.height() / 2.0));
    }
    Some(midpoints)
}

/// Schedules a repeating animation-frame loop until `frame` is dropped.
pub fn schedule_drag_frame(frame: &Rc<RefCell<Option<AnimationFrame>>>, tick: Rc<dyn Fn()>) {
    let next_frame = Rc::downgrade(frame);
    *frame.borrow_mut() = Some(request_animation_frame(move |_| {
        if let Some(frame) = next_frame.upgrade() {
            tick();
            schedule_drag_frame(&frame, tick);
        }
    }));
}

/// Moves the item at `from` to `to` when both indices are valid and distinct.
#[must_use]
pub fn move_item(order: &[String], from: usize, to: usize) -> Option<Vec<String>> {
    if from >= order.len() || to >= order.len() || from == to {
        return None;
    }
    let mut next = order.to_vec();
    let item = next.remove(from);
    next.insert(to, item);
    Some(next)
}

/// Keyboard interaction recognized on a reorder handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardReorderAction {
    ToggleGrab,
    MoveUp,
    MoveDown,
    Cancel,
}

/// Maps a `KeyboardEvent::key()` value to a reorder action.
#[must_use]
pub fn keyboard_reorder_action(key: &str) -> Option<KeyboardReorderAction> {
    match key {
        " " | "Enter" => Some(KeyboardReorderAction::ToggleGrab),
        "ArrowUp" => Some(KeyboardReorderAction::MoveUp),
        "ArrowDown" => Some(KeyboardReorderAction::MoveDown),
        "Escape" => Some(KeyboardReorderAction::Cancel),
        _ => None,
    }
}

/// Computes the next order when moving `id` one step up or down among `shown` items, preserving unlisted items in `order`.
#[must_use]
pub fn keyboard_move_in_order<S: AsRef<str>>(
    order: &[String],
    shown: &[S],
    id: &str,
    action: KeyboardReorderAction,
) -> Option<Vec<String>> {
    let shown_pos = shown.iter().position(|candidate| candidate.as_ref() == id)?;
    let target_shown_pos = match action {
        KeyboardReorderAction::MoveUp => shown_pos.checked_sub(1)?,
        KeyboardReorderAction::MoveDown => shown_pos.checked_add(1).filter(|&next| next < shown.len())?,
        KeyboardReorderAction::ToggleGrab | KeyboardReorderAction::Cancel => return None,
    };
    let target_id = shown[target_shown_pos].as_ref();
    let from = order.iter().position(|candidate| candidate == id)?;
    let to = order.iter().position(|candidate| candidate == target_id)?;
    move_item(order, from, to)
}

/// Computes the next order for `dragged` at pointer `y` from row `midpoints`, or `None` when unchanged.
#[must_use]
pub fn reorder_by_midpoints<S: AsRef<str>>(
    order: &[String],
    midpoints: &[(S, f64)],
    dragged: &str,
    y: f64,
) -> Option<Vec<String>> {
    let to = drop_position_in_order(order, midpoints, dragged, y)?;
    let from = order.iter().position(|candidate| candidate == dragged)?;
    move_item(order, from, to)
}

/// Computes the next order for `dragged` at pointer `y` inside `list`, or `None` when unchanged.
#[must_use]
pub fn reorder_by_pointer(list: &Element, attr: &str, order: &[String], dragged: &str, y: f64) -> Option<Vec<String>> {
    let midpoints = collect_row_midpoints(list, attr)?;
    reorder_by_midpoints(order, &midpoints, dragged, y)
}

/// Returns the ids that move together when `grabbed` is dragged: the whole `selected` set in its
/// current `order` when the grabbed row is selected, otherwise only the grabbed row.
#[must_use]
pub fn effective_drag_block(order: &[String], selected: Option<&HashSet<String>>, grabbed: &str) -> Vec<String> {
    match selected {
        Some(selected) if selected.contains(grabbed) => {
            order.iter().filter(|id| selected.contains(*id)).cloned().collect()
        }
        _ => vec![grabbed.to_string()],
    }
}

/// Moves `block` (kept in the given relative order) to insertion index `to` of `order` with the
/// block removed. Returns `None` when the block is empty, is not a subset of `order`, `to` is out
/// of bounds, or the result equals `order`.
#[must_use]
pub fn move_block(order: &[String], block: &[String], to: usize) -> Option<Vec<String>> {
    if block.is_empty() {
        return None;
    }
    let block_set: HashSet<&str> = block.iter().map(String::as_str).collect();
    if block_set.len() != block.len() {
        return None;
    }
    let mut remaining = Vec::with_capacity(order.len() - block.len().min(order.len()));
    for id in order {
        if !block_set.contains(id.as_str()) {
            remaining.push(id.clone());
        }
    }
    if remaining.len() + block.len() != order.len() || to > remaining.len() {
        return None;
    }
    let mut next = Vec::with_capacity(order.len());
    next.extend_from_slice(&remaining[..to]);
    next.extend(block.iter().cloned());
    next.extend_from_slice(&remaining[to..]);
    (next != order).then_some(next)
}

/// Maps `midpoints` block placement to an insertion index in `order` with `block` removed,
/// preserving unlisted items. Returns `None` when no non-block row is rendered.
#[must_use]
pub fn block_drop_insertion_in_order<S: AsRef<str>>(
    order: &[String],
    midpoints: &[(S, f64)],
    block: &[String],
    y: f64,
) -> Option<usize> {
    let block_set: HashSet<&str> = block.iter().map(String::as_str).collect();
    let non_block: Vec<&str> =
        midpoints.iter().map(|(id, _)| id.as_ref()).filter(|id| !block_set.contains(id)).collect();
    if non_block.is_empty() {
        return None;
    }
    let mut pos = 0;
    for (id, mid_y) in midpoints {
        if block_set.contains(id.as_ref()) {
            continue;
        }
        if y <= *mid_y {
            break;
        }
        pos += 1;
    }
    let in_remaining =
        |target: &str| order.iter().filter(|id| !block_set.contains(id.as_str())).position(|id| id == target);
    if let Some(before) = non_block.get(pos).copied() {
        in_remaining(before)
    } else {
        in_remaining(non_block[non_block.len() - 1]).map(|idx| idx + 1)
    }
}

/// Computes the next order for `block` at pointer `y` from row `midpoints`, or `None` when unchanged.
#[must_use]
pub fn reorder_block_by_midpoints<S: AsRef<str>>(
    order: &[String],
    midpoints: &[(S, f64)],
    block: &[String],
    y: f64,
) -> Option<Vec<String>> {
    let to = block_drop_insertion_in_order(order, midpoints, block, y)?;
    move_block(order, block, to)
}

/// Computes the next order when moving `block` one step up or down among `shown` items, preserving
/// unlisted items in `order`. The block lands directly before (up) or after (down) the nearest
/// shown non-block row next to the block.
#[must_use]
pub fn keyboard_move_block_in_order<S: AsRef<str>>(
    order: &[String],
    shown: &[S],
    block: &[String],
    action: KeyboardReorderAction,
) -> Option<Vec<String>> {
    if block.is_empty() || matches!(action, KeyboardReorderAction::ToggleGrab | KeyboardReorderAction::Cancel) {
        return None;
    }
    let block_set: HashSet<&str> = block.iter().map(String::as_str).collect();
    let shown_block_positions: Vec<usize> =
        shown.iter().enumerate().filter(|(_, id)| block_set.contains(id.as_ref())).map(|(pos, _)| pos).collect();
    if shown_block_positions.is_empty() {
        return None;
    }
    let remaining_index_of =
        |target: &str| order.iter().filter(|id| !block_set.contains(id.as_str())).position(|id| id == target);
    let insertion = match action {
        KeyboardReorderAction::MoveUp => {
            let first = shown_block_positions[0];
            let neighbor = shown[..first].iter().rev().find(|id| !block_set.contains(id.as_ref()))?;
            remaining_index_of(neighbor.as_ref())?
        }
        KeyboardReorderAction::MoveDown => {
            let last = shown_block_positions[shown_block_positions.len() - 1];
            let neighbor = shown[last + 1..].iter().find(|id| !block_set.contains(id.as_ref()))?;
            remaining_index_of(neighbor.as_ref())? + 1
        }
        KeyboardReorderAction::ToggleGrab | KeyboardReorderAction::Cancel => return None,
    };
    move_block(order, block, insertion)
}

/// Moves `block` so its first item ends at 1-based `position` of the final order, clamped to the
/// valid range. Returns `None` when the move is invalid or leaves `order` unchanged.
#[must_use]
pub fn move_block_to_position(order: &[String], block: &[String], position: usize) -> Option<Vec<String>> {
    if block.is_empty() || block.len() > order.len() {
        return None;
    }
    let remaining_len = order.len() - block.len();
    let insertion = position.saturating_sub(1).min(remaining_len);
    move_block(order, block, insertion)
}

/// Moves `block` to the start of `order`.
#[must_use]
pub fn move_block_to_top(order: &[String], block: &[String]) -> Option<Vec<String>> {
    move_block_to_position(order, block, 1)
}

/// Moves `block` to the end of `order`.
#[must_use]
pub fn move_block_to_bottom(order: &[String], block: &[String]) -> Option<Vec<String>> {
    move_block(order, block, order.len().saturating_sub(block.len()))
}

/// Optional configuration for [`use_pointer_reorder_with`].
#[derive(Clone, Default)]
pub struct PointerReorderOptions {
    /// Scroll container used for edge auto-scroll; defaults to the nearest scrollable ancestor (or `list_ref`) when `None`.
    pub scroll_ref: Option<NodeRef>,
    /// CSS selector inside the scroll container whose top edge bounds the lower auto-scroll zone.
    pub scroll_bottom_selector: Option<&'static str>,
    /// Invoked synchronously when a pointer or keyboard grab begins.
    pub on_drag_start: Option<Callback<()>>,
    /// Invoked after an active drag is canceled and `on_reorder` restores the pre-drag order.
    pub on_cancel: Option<Callback<()>>,
    /// Invoked after a keyboard `ArrowUp` or `ArrowDown` move changes the order, with `(moved_id, next_order)`.
    pub on_keyboard_move: Option<Callback<(String, Vec<String>)>>,
    /// Selected row ids. When the grabbed row is part of the selection, the whole selection moves
    /// as one block; otherwise only the grabbed row moves. `None` keeps the single-row behavior.
    pub selected_ids: Option<Rc<HashSet<String>>>,
}

struct ActiveDrag {
    id: String,
    block: Vec<String>,
    original: Vec<String>,
    row_drag: PointerRowDrag,
    // Scroll container resolved once the drag became active. A resolved `None` is kept
    // so the ancestor walk does not repeat during the same drag.
    scroll_element: Option<HtmlElement>,
    scroll_resolved: bool,
}

#[derive(Default)]
struct DragController {
    drag: Option<ActiveDrag>,
    frame: Option<Rc<RefCell<Option<AnimationFrame>>>>,
    loop_seq: u64,
}

fn take_and_clear_drag(controller: &Rc<RefCell<DragController>>, list_ref: &NodeRef) -> Option<ActiveDrag> {
    let (frame, drag) = {
        let mut ctrl = controller.borrow_mut();
        (ctrl.frame.take(), ctrl.drag.take())
    };
    if let Some(frame) = frame {
        *frame.borrow_mut() = None;
    }
    let drag = drag?;
    drag.row_drag.clear_visual();
    if let Some(pid) = drag.row_drag.pointer {
        if let Some(list) = list_ref.cast::<Element>() {
            let _ = list.release_pointer_capture(pid);
        }
    }
    Some(drag)
}

fn emit_order_change(
    live_ids: &Rc<RefCell<Rc<Vec<String>>>>,
    on_reorder: &Rc<RefCell<Callback<Vec<String>>>>,
    next: Vec<String>,
) {
    if **live_ids.borrow() != next {
        *live_ids.borrow_mut() = Rc::new(next.clone());
        let callback = on_reorder.borrow().clone();
        callback.emit(next);
    }
}

fn apply_pointer_reorder(
    list: &Element,
    row_attr: &str,
    dragged: &str,
    block: &[String],
    y: f64,
    live_ids: &Rc<RefCell<Rc<Vec<String>>>>,
    on_reorder: &Rc<RefCell<Callback<Vec<String>>>>,
) {
    let next = {
        let current = live_ids.borrow();
        if block.len() > 1 {
            collect_row_midpoints(list, row_attr)
                .and_then(|midpoints| reorder_block_by_midpoints(&current, &midpoints, block, y))
        } else {
            reorder_by_pointer(list, row_attr, &current, dragged, y)
        }
    };
    if let Some(next) = next {
        emit_order_change(live_ids, on_reorder, next);
    }
}

fn cancel_active_drag(
    controller: &Rc<RefCell<DragController>>,
    list_ref: &NodeRef,
    live_ids: &Rc<RefCell<Rc<Vec<String>>>>,
    latest_on_reorder: &Rc<RefCell<Callback<Vec<String>>>>,
    latest_options: &Rc<RefCell<PointerReorderOptions>>,
    dragging_state: &UseStateHandle<Option<String>>,
    pointer_loop: &UseStateHandle<Option<u64>>,
) -> bool {
    let Some(drag) = take_and_clear_drag(controller, list_ref) else {
        return false;
    };
    emit_order_change(live_ids, latest_on_reorder, drag.original);
    let on_cancel = latest_options.borrow().on_cancel.clone();
    if let Some(cb) = on_cancel {
        cb.emit(());
    }
    pointer_loop.set(None);
    dragging_state.set(None);
    true
}

fn rebase_drag_original(dragged_id: &str, next_ids: &[String]) -> Option<Vec<String>> {
    next_ids.iter().any(|candidate| candidate == dragged_id).then(|| next_ids.to_vec())
}

fn is_scrollable_overflow_y(overflow_y: &str) -> bool { matches!(overflow_y.trim(), "auto" | "scroll") }

fn find_scrollable_container(list: &HtmlElement) -> HtmlElement {
    let Some(window) = web_sys::window() else {
        return list.clone();
    };
    let mut current: Option<Element> = Some(list.clone().into());
    while let Some(element) = current {
        let parent = element.parent_element();
        let scrollable = window
            .get_computed_style(&element)
            .ok()
            .flatten()
            .and_then(|style| style.get_property_value("overflow-y").ok())
            .is_some_and(|value| is_scrollable_overflow_y(value.as_str()));
        if scrollable {
            if let Ok(html_el) = element.dyn_into::<HtmlElement>() {
                return html_el;
            }
        }
        current = parent;
    }
    list.clone()
}

fn resolve_scroll_element(options: &Rc<RefCell<PointerReorderOptions>>, list_ref: &NodeRef) -> Option<HtmlElement> {
    let explicit_ref = options.borrow().scroll_ref.clone();
    if let Some(scroll_ref) = explicit_ref {
        return scroll_ref.cast::<HtmlElement>().or_else(|| list_ref.cast::<HtmlElement>());
    }
    list_ref.cast::<HtmlElement>().map(|list| find_scrollable_container(&list))
}

fn has_explicit_scroll_ref(options: &Rc<RefCell<PointerReorderOptions>>) -> bool {
    options.borrow().scroll_ref.is_some()
}

/// Returns `true` when the cached scroll element must be resolved again: the drag has not
/// resolved one yet, or the stored element is no longer connected to the document. A resolved
/// `None` (no element stored) never needs a new resolution during the same drag.
fn scroll_cache_needs_resolve(resolved: bool, has_element: bool, connected: bool) -> bool {
    !resolved || (has_element && !connected)
}

/// Returns the stored scroll element, resolving it first when the cache is empty or stale.
/// Only used without an explicit `scroll_ref`, which callers resolve fresh as before.
fn cached_scroll_element(drag: &mut ActiveDrag, list_ref: &NodeRef) -> Option<HtmlElement> {
    let connected = drag.scroll_element.as_ref().is_some_and(|element| element.is_connected());
    if scroll_cache_needs_resolve(drag.scroll_resolved, drag.scroll_element.is_some(), connected) {
        let resolved = list_ref.cast::<HtmlElement>().map(|list| find_scrollable_container(&list));
        drag.scroll_element = resolved.clone();
        drag.scroll_resolved = true;
        resolved
    } else {
        drag.scroll_element.clone()
    }
}

fn scroll_bounds(scroll_el: &Element, bottom_selector: Option<&str>) -> (f64, f64) {
    let bounds = scroll_el.get_bounding_client_rect();
    let overlay_top = bottom_selector
        .and_then(|selector| scroll_el.query_selector(selector).ok().flatten())
        .map(|el| el.get_bounding_client_rect().top());
    (bounds.top(), effective_scroll_bottom(bounds.bottom(), overlay_top))
}

fn rendered_row_ids(list_ref: &NodeRef, attr: &str) -> Option<Vec<String>> {
    let list = list_ref.cast::<Element>()?;
    let selector = format!("[{attr}]");
    let nodes = list.query_selector_all(&selector).ok()?;
    let len = usize::try_from(nodes.length()).unwrap_or(0);
    if len == 0 {
        return None;
    }
    let mut ids = Vec::with_capacity(len);
    for i in 0..nodes.length() {
        let row = nodes.item(i)?.dyn_into::<Element>().ok()?;
        ids.push(row.get_attribute(attr)?);
    }
    Some(ids)
}

fn focus_row_handle(list: &Element, row_attr: &str, target_id: &str) {
    let selector = format!("[{row_attr}]");
    let Ok(nodes) = list.query_selector_all(&selector) else {
        return;
    };
    for i in 0..nodes.length() {
        let Some(row) = nodes.item(i).and_then(|node| node.dyn_into::<Element>().ok()) else {
            continue;
        };
        if row.get_attribute(row_attr).as_deref() == Some(target_id) {
            // A row can start with other buttons, so a marked handle comes first.
            let focusable = ["[data-reorder-handle]", "button, [tabindex]"]
                .iter()
                .find_map(|handle| row.query_selector(handle).ok().flatten())
                .and_then(|el| el.dyn_into::<HtmlElement>().ok());
            if let Some(focusable) = focusable {
                let _ = focusable.focus();
            }
            return;
        }
    }
}

fn focus_handle_and_find_row(event: &PointerEvent, row_attr: &str) -> Option<HtmlElement> {
    let target = event.target().and_then(|target| target.dyn_into::<Element>().ok())?;
    let selector = format!("[{row_attr}]");
    let row = target.closest(&selector).ok().flatten().and_then(|row| row.dyn_into::<HtmlElement>().ok());
    if let Some(handle) = target
        .closest("button, [tabindex]")
        .ok()
        .flatten()
        .filter(|handle| row.as_ref().is_none_or(|row_el| row_el.contains(Some(handle))))
    {
        if let Some(element) = handle.dyn_ref::<HtmlElement>() {
            let _ = element.focus();
        }
    }
    row
}

fn start_pointer_frame_loop(
    controller: &Rc<RefCell<DragController>>,
    list_ref: &NodeRef,
    latest_options: &Rc<RefCell<PointerReorderOptions>>,
    live_ids: &Rc<RefCell<Rc<Vec<String>>>>,
    on_reorder: &Rc<RefCell<Callback<Vec<String>>>>,
    row_attr: &'static str,
) -> Option<Rc<RefCell<Option<AnimationFrame>>>> {
    if controller.borrow().drag.as_ref().is_none_or(|drag| !drag.row_drag.active || drag.row_drag.pointer.is_none()) {
        return None;
    }
    let frame = Rc::new(RefCell::new(None));
    let tick = {
        let controller = controller.clone();
        let list_ref = list_ref.clone();
        let latest_options = latest_options.clone();
        let live_ids = live_ids.clone();
        let on_reorder = on_reorder.clone();
        Rc::new(move || {
            let step = {
                let mut ctrl = controller.borrow_mut();
                if let Some(drag) =
                    ctrl.drag.as_mut().filter(|drag| drag.row_drag.active && drag.row_drag.pointer.is_some())
                {
                    let scroll = drag.row_drag.scroll;
                    let should_update = drag.row_drag.dirty || scroll != 0;
                    drag.row_drag.dirty = false;
                    should_update.then(|| (drag.id.clone(), drag.block.clone(), drag.row_drag.current_y, scroll))
                } else {
                    None
                }
            };
            if let Some((id, block, current_y, scroll)) = step {
                if scroll != 0 {
                    let scroll_el = if has_explicit_scroll_ref(&latest_options) {
                        resolve_scroll_element(&latest_options, &list_ref)
                    } else {
                        let mut ctrl = controller.borrow_mut();
                        ctrl.drag
                            .as_mut()
                            .filter(|drag| drag.row_drag.active && drag.row_drag.pointer.is_some())
                            .and_then(|drag| cached_scroll_element(drag, &list_ref))
                    };
                    if let Some(scroll_el) = scroll_el {
                        scroll_el.set_scroll_top(scroll_el.scroll_top() + scroll);
                    }
                }
                if let Some(list) = list_ref.cast::<HtmlElement>() {
                    apply_pointer_reorder(&list, row_attr, &id, &block, current_y, &live_ids, &on_reorder);
                    if let Some(drag) = controller.borrow_mut().drag.as_mut().filter(|drag| drag.row_drag.active) {
                        drag.row_drag.follow_pointer(&list);
                    }
                }
            }
        })
    };
    schedule_drag_frame(&frame, tick);
    controller.borrow_mut().frame = Some(frame.clone());
    Some(frame)
}

/// Callbacks and state returned by [`use_pointer_reorder`] and [`use_pointer_reorder_with`].
#[derive(Clone)]
pub struct PointerReorderHandle {
    pub list_ref: NodeRef,
    pub dragging: Option<String>,
    pub on_pointer_move: Callback<PointerEvent>,
    pub on_pointer_up: Callback<PointerEvent>,
    pub on_pointer_cancel: Callback<PointerEvent>,
    row_attr: &'static str,
    controller: Rc<RefCell<DragController>>,
    pending_focus: Rc<RefCell<Option<String>>>,
    live_ids: Rc<RefCell<Rc<Vec<String>>>>,
    latest_on_reorder: Rc<RefCell<Callback<Vec<String>>>>,
    latest_options: Rc<RefCell<PointerReorderOptions>>,
    dragging_state: UseStateHandle<Option<String>>,
    pointer_loop: UseStateHandle<Option<u64>>,
}

impl PointerReorderHandle {
    /// Cancels an active drag, restoring the pre-drag order. Returns `true` if a drag was active.
    pub fn cancel(&self) -> bool {
        cancel_active_drag(
            &self.controller,
            &self.list_ref,
            &self.live_ids,
            &self.latest_on_reorder,
            &self.latest_options,
            &self.dragging_state,
            &self.pointer_loop,
        )
    }

    /// Stops any active drag, animation frame, and pointer capture without reverting the live order.
    pub fn clear(&self) {
        if take_and_clear_drag(&self.controller, &self.list_ref).is_some() {
            self.pointer_loop.set(None);
            self.dragging_state.set(None);
        }
    }

    /// Builds the `onpointerdown` handler for the drag handle of row `id`.
    #[must_use]
    pub fn handle_pointerdown(&self, id: impl Into<String>) -> Callback<PointerEvent> {
        let id = id.into();
        let row_attr = self.row_attr;
        let list_ref = self.list_ref.clone();
        let controller = self.controller.clone();
        let live_ids = self.live_ids.clone();
        let latest_options = self.latest_options.clone();
        let dragging_state = self.dragging_state.clone();
        Callback::from(move |event: PointerEvent| {
            if event.button() != 0 || !event.is_primary() || controller.borrow().drag.is_some() {
                return;
            }
            let (original, block) = {
                let current = live_ids.borrow();
                if !current.iter().any(|candidate| candidate == &id) {
                    return;
                }
                let selected = latest_options.borrow().selected_ids.clone();
                let block = effective_drag_block(&current, selected.as_deref(), &id);
                ((**current).clone(), block)
            };
            event.prevent_default();
            if let Some(list) = list_ref.cast::<Element>() {
                let _ = list.set_pointer_capture(event.pointer_id());
            }
            let row = focus_handle_and_find_row(&event, row_attr);
            let row_drag = PointerRowDrag::start(event.pointer_id(), f64::from(event.client_y()), row);
            controller.borrow_mut().drag = Some(ActiveDrag {
                id: id.clone(),
                block,
                original,
                row_drag,
                scroll_element: None,
                scroll_resolved: false,
            });
            let on_start = latest_options.borrow().on_drag_start.clone();
            if let Some(cb) = on_start {
                cb.emit(());
            }
            dragging_state.set(Some(id.clone()));
        })
    }

    /// Builds the `onkeydown` handler (Space/Enter grab/drop, ArrowUp/Down move, Escape cancel) for row `id`.
    #[must_use]
    pub fn handle_keydown(&self, id: impl Into<String>) -> Callback<KeyboardEvent> {
        let id = id.into();
        let row_attr = self.row_attr;
        let list_ref = self.list_ref.clone();
        let controller = self.controller.clone();
        let pending_focus = self.pending_focus.clone();
        let live_ids = self.live_ids.clone();
        let latest_on_reorder = self.latest_on_reorder.clone();
        let latest_options = self.latest_options.clone();
        let dragging_state = self.dragging_state.clone();
        let pointer_loop = self.pointer_loop.clone();
        Callback::from(move |event: KeyboardEvent| match keyboard_reorder_action(event.key().as_str()) {
            Some(KeyboardReorderAction::Cancel) => {
                if controller.borrow().drag.is_some() {
                    event.prevent_default();
                    event.stop_propagation();
                    cancel_active_drag(
                        &controller,
                        &list_ref,
                        &live_ids,
                        &latest_on_reorder,
                        &latest_options,
                        &dragging_state,
                        &pointer_loop,
                    );
                }
            }
            Some(KeyboardReorderAction::ToggleGrab) => {
                event.prevent_default();
                event.stop_propagation();
                if take_and_clear_drag(&controller, &list_ref).is_some() {
                    pointer_loop.set(None);
                    dragging_state.set(None);
                } else {
                    let (original, block) = {
                        let current = live_ids.borrow();
                        if !current.iter().any(|candidate| candidate == &id) {
                            return;
                        }
                        let selected = latest_options.borrow().selected_ids.clone();
                        let block = effective_drag_block(&current, selected.as_deref(), &id);
                        ((**current).clone(), block)
                    };
                    controller.borrow_mut().drag = Some(ActiveDrag {
                        id: id.clone(),
                        block,
                        original,
                        row_drag: PointerRowDrag { active: true, ..Default::default() },
                        scroll_element: None,
                        scroll_resolved: false,
                    });
                    let on_start = latest_options.borrow().on_drag_start.clone();
                    if let Some(cb) = on_start {
                        cb.emit(());
                    }
                    dragging_state.set(Some(id.clone()));
                }
            }
            Some(action @ (KeyboardReorderAction::MoveUp | KeyboardReorderAction::MoveDown)) => {
                let is_keyboard_grab = controller
                    .borrow()
                    .drag
                    .as_ref()
                    .is_some_and(|drag| drag.id == id && drag.row_drag.pointer.is_none());
                if is_keyboard_grab {
                    event.prevent_default();
                    event.stop_propagation();
                    let block = controller
                        .borrow()
                        .drag
                        .as_ref()
                        .filter(|drag| drag.id == id)
                        .map_or_else(Vec::new, |drag| drag.block.clone());
                    let next = rendered_row_ids(&list_ref, row_attr).and_then(|dom_ids| {
                        let current = live_ids.borrow();
                        let shown: Vec<&str> = current
                            .iter()
                            .map(String::as_str)
                            .filter(|candidate| dom_ids.iter().any(|dom_id| dom_id == candidate))
                            .collect();
                        if block.len() > 1 {
                            keyboard_move_block_in_order(&current, &shown, &block, action)
                        } else {
                            keyboard_move_in_order(&current, &shown, &id, action)
                        }
                    });
                    if let Some(next) = next {
                        *pending_focus.borrow_mut() = Some(id.clone());
                        emit_order_change(&live_ids, &latest_on_reorder, next.clone());
                        let on_move = latest_options.borrow().on_keyboard_move.clone();
                        if let Some(cb) = on_move {
                            cb.emit((id.clone(), next));
                        }
                    }
                }
            }
            None => {}
        })
    }
}

/// Reusable pointer and keyboard list-reordering hook with default options.
#[hook]
pub fn use_pointer_reorder(
    ids: Rc<Vec<String>>,
    row_attr: &'static str,
    scroll_ref: Option<NodeRef>,
    on_reorder: Callback<Vec<String>>,
) -> PointerReorderHandle {
    use_pointer_reorder_with(ids, row_attr, PointerReorderOptions { scroll_ref, ..Default::default() }, on_reorder)
}

/// Reusable pointer and keyboard list-reordering hook with configurable scroll and lifecycle callbacks.
#[hook]
pub fn use_pointer_reorder_with(
    ids: Rc<Vec<String>>,
    row_attr: &'static str,
    options: PointerReorderOptions,
    on_reorder: Callback<Vec<String>>,
) -> PointerReorderHandle {
    let list_ref = use_node_ref();
    let dragging_state = use_state_eq(|| None::<String>);
    let pointer_loop = use_state_eq(|| None::<u64>);
    let controller = use_mut_ref(DragController::default);
    let pending_focus = use_mut_ref(|| None::<String>);
    let prev_ids = use_mut_ref(|| ids.clone());
    let live_ids = use_mut_ref(|| ids.clone());
    let latest_options = use_mut_ref(|| options.clone());
    *latest_options.borrow_mut() = options;
    let latest_on_reorder = use_mut_ref(|| on_reorder.clone());
    *latest_on_reorder.borrow_mut() = on_reorder;

    if **prev_ids.borrow() != *ids {
        let external_change = **live_ids.borrow() != *ids;
        *prev_ids.borrow_mut() = ids.clone();
        *live_ids.borrow_mut() = ids.clone();
        if external_change {
            let missing_dragged = {
                let mut ctrl = controller.borrow_mut();
                if let Some(drag) = ctrl.drag.as_mut() {
                    if let Some(rebased) = rebase_drag_original(&drag.id, &ids) {
                        drag.original = rebased;
                        drag.block.retain(|id| ids.contains(id));
                        false
                    } else {
                        true
                    }
                } else {
                    false
                }
            };
            if missing_dragged && take_and_clear_drag(&controller, &list_ref).is_some() {
                pointer_loop.set(None);
                dragging_state.set(None);
            }
        }
    }

    {
        let controller = controller.clone();
        let list_ref = list_ref.clone();
        let live_ids = live_ids.clone();
        let latest_on_reorder = latest_on_reorder.clone();
        let latest_options = latest_options.clone();
        let dragging_state = dragging_state.clone();
        let pointer_loop = pointer_loop.clone();
        use_effect_with(dragging_state.is_some(), move |active| {
            // Reordering moves row nodes, which can shift focus off the handle, so Escape is caught on the document.
            let listener = active.then(|| {
                EventListener::new_with_options(
                    &gloo_utils::document(),
                    "keydown",
                    EventListenerOptions::enable_prevent_default(),
                    move |event| {
                        if event.dyn_ref::<KeyboardEvent>().is_some_and(|event| event.key() == "Escape") {
                            event.prevent_default();
                            event.stop_propagation();
                            cancel_active_drag(
                                &controller,
                                &list_ref,
                                &live_ids,
                                &latest_on_reorder,
                                &latest_options,
                                &dragging_state,
                                &pointer_loop,
                            );
                        }
                    },
                )
            });
            move || drop(listener)
        });
    }

    {
        let controller = controller.clone();
        let list_ref = list_ref.clone();
        let latest_options = latest_options.clone();
        let live_ids = live_ids.clone();
        let latest_on_reorder = latest_on_reorder.clone();
        use_effect_with(*pointer_loop, move |active| {
            let frame = if active.is_some() {
                start_pointer_frame_loop(
                    &controller,
                    &list_ref,
                    &latest_options,
                    &live_ids,
                    &latest_on_reorder,
                    row_attr,
                )
            } else {
                None
            };
            move || {
                if let Some(frame) = frame {
                    *frame.borrow_mut() = None;
                }
            }
        });
    }

    {
        let controller = controller.clone();
        let list_ref = list_ref.clone();
        let pending_focus = pending_focus.clone();
        use_effect(move || {
            let moved_id = pending_focus.borrow_mut().take();
            if let Some(list) = list_ref.cast::<HtmlElement>() {
                if let Some(id) = moved_id.as_deref() {
                    focus_row_handle(&list, row_attr, id);
                }
                if let Some(drag) = controller
                    .borrow_mut()
                    .drag
                    .as_mut()
                    .filter(|drag| drag.row_drag.active && drag.row_drag.pointer.is_some())
                {
                    drag.row_drag.follow_pointer(&list);
                }
            }
            || ()
        });
    }

    {
        let controller = controller.clone();
        let list_ref = list_ref.clone();
        use_effect_with((), move |()| {
            move || {
                let _ = take_and_clear_drag(&controller, &list_ref);
            }
        });
    }

    let on_pointer_move = {
        let controller = controller.clone();
        let list_ref = list_ref.clone();
        let latest_options = latest_options.clone();
        let pointer_loop = pointer_loop.clone();
        Callback::from(move |event: PointerEvent| {
            let y = f64::from(event.client_y());
            let explicit_scroll = has_explicit_scroll_ref(&latest_options);
            let bottom_selector = latest_options.borrow().scroll_bottom_selector;
            let started_seq = {
                let mut ctrl = controller.borrow_mut();
                let newly_active = {
                    let Some(drag) =
                        ctrl.drag.as_mut().filter(|drag| drag.row_drag.pointer == Some(event.pointer_id()))
                    else {
                        return;
                    };
                    if !drag.row_drag.active && !exceeds_drag_threshold(drag.row_drag.start_y, y) {
                        return;
                    }
                    let scroll_el = if explicit_scroll {
                        resolve_scroll_element(&latest_options, &list_ref)
                    } else {
                        cached_scroll_element(drag, &list_ref)
                    };
                    let Some(scroll_el) = scroll_el else {
                        return;
                    };
                    let (top, bottom) = scroll_bounds(&scroll_el, bottom_selector);
                    drag.row_drag.current_y = y;
                    drag.row_drag.dirty = true;
                    drag.row_drag.scroll = auto_scroll_step(y, top, bottom);
                    let newly_active = !drag.row_drag.active;
                    drag.row_drag.active = true;
                    newly_active
                };
                if newly_active {
                    ctrl.loop_seq = ctrl.loop_seq.wrapping_add(1);
                    Some(ctrl.loop_seq)
                } else {
                    None
                }
            };
            if let Some(seq) = started_seq {
                pointer_loop.set(Some(seq));
            }
        })
    };

    let on_pointer_up = {
        let controller = controller.clone();
        let list_ref = list_ref.clone();
        let live_ids = live_ids.clone();
        let latest_on_reorder = latest_on_reorder.clone();
        let dragging_state = dragging_state.clone();
        let pointer_loop = pointer_loop.clone();
        Callback::from(move |event: PointerEvent| {
            let owns_drag =
                controller.borrow().drag.as_ref().is_some_and(|drag| drag.row_drag.pointer == Some(event.pointer_id()));
            if !owns_drag {
                return;
            }
            if let Some(drag) = take_and_clear_drag(&controller, &list_ref) {
                if drag.row_drag.active {
                    if let Some(list) = list_ref.cast::<Element>() {
                        apply_pointer_reorder(
                            &list,
                            row_attr,
                            &drag.id,
                            &drag.block,
                            f64::from(event.client_y()),
                            &live_ids,
                            &latest_on_reorder,
                        );
                    }
                }
                pointer_loop.set(None);
                dragging_state.set(None);
            }
        })
    };

    let on_pointer_cancel = {
        let controller = controller.clone();
        let list_ref = list_ref.clone();
        let live_ids = live_ids.clone();
        let latest_on_reorder = latest_on_reorder.clone();
        let latest_options = latest_options.clone();
        let dragging_state = dragging_state.clone();
        let pointer_loop = pointer_loop.clone();
        Callback::from(move |event: PointerEvent| {
            let owns_drag =
                controller.borrow().drag.as_ref().is_some_and(|drag| drag.row_drag.pointer == Some(event.pointer_id()));
            if owns_drag {
                cancel_active_drag(
                    &controller,
                    &list_ref,
                    &live_ids,
                    &latest_on_reorder,
                    &latest_options,
                    &dragging_state,
                    &pointer_loop,
                );
            }
        })
    };

    PointerReorderHandle {
        list_ref,
        dragging: (*dragging_state).clone(),
        on_pointer_move,
        on_pointer_up,
        on_pointer_cancel,
        row_attr,
        controller,
        pending_focus,
        live_ids,
        latest_on_reorder,
        latest_options,
        dragging_state,
        pointer_loop,
    }
}

#[cfg(test)]
#[path = "pointer_reorder.test.rs"]
mod tests;
