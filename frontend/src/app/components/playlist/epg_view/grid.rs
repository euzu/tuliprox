use super::{
    layout::{
        anchor_scroll_left, compute_panned_scroll, compute_viewport, min_to_px, minute_at, move_focus,
        programme_near_time, reveal_cell, shift_anchor, wheel_zoom_factor, Geometry, GridKey, GridPos, ScrollState,
        TimelineZoom, Viewport, ZoomAnchor, DEFAULT_PIXELS_PER_MIN, FALLBACK_HEADER_HEIGHT_PX, FALLBACK_ROW_HEIGHT_PX,
        TIME_BLOCK_MINS, ZOOM_EQUALITY_TOLERANCE,
    },
    model::{visible_programme_range, EpgGridModel, ModelRef},
    row::{channel_cell_id, EpgRow},
};
use crate::{
    app::components::web_player::is_playable_past,
    i18n::use_translation,
    utils::{read_css_var_px, set_timeout},
};
use chrono::{Datelike, Local, TimeZone, Utc};
use gloo_timers::callback::Interval;
use shared::concat_string;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use wasm_bindgen::{prelude::Closure, JsCast};
use web_sys::{window, Element, FocusOptions, HtmlElement, KeyboardEvent, MouseEvent, TouchEvent, WheelEvent};
use yew::{
    classes, component, html, use_callback, use_effect, use_effect_with, use_memo, use_mut_ref, use_node_ref,
    use_state, use_state_eq, AttrValue, Callback, Html, NodeRef, Properties, UseStateSetter,
};

#[derive(Properties)]
pub struct EpgGridProps {
    pub model: Option<ModelRef>,
    pub visible: Rc<Vec<usize>>,
    pub can_record: bool,
    /// `(channel key, programme index)`
    pub on_record: Callback<(usize, usize)>,
    /// `(channel key, Some(programme index))`, or `(channel key, None)` for the channel itself.
    pub on_focus: Callback<(usize, Option<usize>)>,
    /// `(channel key, programme index)` of a playable past programme. Set: such programmes
    /// are marked and their click or Enter goes here. Unset: they behave like every programme.
    #[prop_or_default]
    pub on_archive: Option<Callback<(usize, usize)>>,
    /// Key of the channel to mark, for example the one that plays.
    #[prop_or_default]
    pub active: Option<usize>,
    /// The drawn rows come near the last one: the parent may add channels to the model. A model that only adds
    /// channels keeps scroll position and zoom.
    #[prop_or_default]
    pub on_end: Option<Callback<()>>,
    /// Parent increments this after a size change so the grid recomputes its viewport.
    #[prop_or_default]
    pub resize_tick: u64,
    /// Parent increments this to bring the current time back into view.
    #[prop_or_default]
    pub now_tick: u64,
    /// Shown inside the container while no model is loaded.
    #[prop_or_default]
    pub children: Html,
}

impl std::fmt::Debug for EpgGridProps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpgGridProps")
            .field("model", &self.model.as_ref().map(|m| Rc::as_ptr(&m.0)))
            .field("visible", &self.visible)
            .field("can_record", &self.can_record)
            .field("on_archive", &self.on_archive.as_ref().map(|_| "set"))
            .field("active", &self.active)
            .field("resize_tick", &self.resize_tick)
            .finish_non_exhaustive()
    }
}

impl PartialEq for EpgGridProps {
    fn eq(&self, other: &Self) -> bool {
        self.model == other.model
            && Rc::ptr_eq(&self.visible, &other.visible)
            && self.can_record == other.can_record
            && self.on_record == other.on_record
            && self.on_focus == other.on_focus
            && self.on_archive == other.on_archive
            && self.active == other.active
            && self.on_end == other.on_end
            && self.resize_tick == other.resize_tick
            && self.now_tick == other.now_tick
            && self.children == other.children
    }
}

const PROGRAM_GRID_PANNING_CLASS: &str = "tp__epg__program-grid-panning";
/// Rows below the drawn ones that are asked for ahead of time.
const END_MARGIN_ROWS: usize = 15;
const TIMELINE_PANNING_CLASS: &str = "tp__epg__timeline-shell-panning";

type MouseHandle = Rc<RefCell<Option<Closure<dyn FnMut(MouseEvent)>>>>;
type PanListeners = Rc<RefCell<Option<(MouseHandle, MouseHandle)>>>;
type RafClosure = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

fn register_mouse_pan(
    on_move: Box<dyn FnMut(MouseEvent)>,
    on_up: Box<dyn FnMut(MouseEvent)>,
) -> Option<(MouseHandle, MouseHandle)> {
    let win = window()?;
    let mouse_move = Closure::wrap(on_move);
    let _ = win.add_event_listener_with_callback("mousemove", mouse_move.as_ref().unchecked_ref());
    let mouse_up = Closure::wrap(on_up);
    let _ = win.add_event_listener_with_callback("mouseup", mouse_up.as_ref().unchecked_ref());
    Some((Rc::new(RefCell::new(Some(mouse_move))), Rc::new(RefCell::new(Some(mouse_up)))))
}

/// A move without the primary button held means the release happened outside the
/// window, so the pan has to end here.
fn is_primary_button_held(e: &MouseEvent) -> bool { e.buttons() & 1 != 0 }

/// Ends a pan: removes the panning class and the window listeners. The listener closures may be
/// executing right now (this is called from `mouseup`/`mousemove`), so they are dropped later.
fn end_pan(listeners: &PanListeners, element: Option<HtmlElement>, panning_class: &str) {
    if let Some(element) = element {
        let _ = element.class_list().remove_1(panning_class);
    }
    let Some((move_handle, up_handle)) = listeners.borrow_mut().take() else { return };
    if let Some(win) = window() {
        if let Some(mouse_move) = move_handle.borrow().as_ref() {
            let _ = win.remove_event_listener_with_callback("mousemove", mouse_move.as_ref().unchecked_ref());
        }
        if let Some(mouse_up) = up_handle.borrow().as_ref() {
            let _ = win.remove_event_listener_with_callback("mouseup", mouse_up.as_ref().unchecked_ref());
        }
    }
    set_timeout(move || drop((move_handle, up_handle)), 0);
}

#[derive(Clone, Copy)]
struct TimelinePinchState {
    distance: f64,
    /// Pinch midpoint relative to the scroll container.
    anchor_viewport_x: f64,
    pixels_per_min: f64,
}

#[derive(Clone, Copy)]
struct ProgramPanState {
    pointer_x: i32,
    pointer_y: i32,
    scroll_left: i32,
    scroll_top: i32,
}

#[derive(Clone, Copy)]
struct TimelinePanState {
    pointer_x: i32,
    scroll_left: i32,
}

/// `(start, stop, start_window_min)` of the loaded EPG.
type EpgWindow = Option<(i64, i64, i64)>;

fn update_now_line(
    container_ref: &NodeRef,
    now_line_ref: &NodeRef,
    epg_window: EpgWindow,
    pixels_per_min: f64,
    channels_ref: &NodeRef,
    recenter: bool,
) {
    let Some((start, stop, start_window_min)) = epg_window else { return };
    let (Some(div), Some(now_line)) = (container_ref.cast::<HtmlElement>(), now_line_ref.cast::<HtmlElement>()) else {
        return;
    };
    let now = Utc::now().timestamp();
    if now_in_window(now, start, stop) {
        let now_line_pos = min_to_px(now / 60 - start_window_min, pixels_per_min);
        let _ = now_line.style().set_property("width", &format!("{now_line_pos}px"));
        let _ = now_line.style().set_property("display", "block");
        if recenter {
            // A quarter of the programmes in view lies in the past, the rest shows what comes.
            let channels_width = channels_ref.cast::<HtmlElement>().map_or(0, |channels| channels.offset_width());
            let programmes_width = (div.client_width() - channels_width).max(0);
            let scroll_pos = (now_line_pos as i32 - programmes_width / 4).max(0);
            div.set_scroll_left(scroll_pos);
        }
    } else {
        let _ = now_line.style().set_property("display", "none");
    }
}

/// Whether the grid keeps scroll position and zoom when it goes from `previous` to `current`.
fn continues_load(previous: Option<&ModelRef>, current: Option<&ModelRef>) -> bool {
    match (previous, current) {
        (None, None) => true,
        (Some(previous), Some(current)) => previous == current || current.0.continues(&previous.0),
        _ => false,
    }
}

fn now_minute(start_window_min: i64) -> i64 { Utc::now().timestamp() / 60 - start_window_min }

/// Whether now lies in the loaded window; outside it the now line stays hidden and nothing recenters.
fn now_in_window(now: i64, start: i64, stop: i64) -> bool { now >= start && now <= stop }

/// The current minute, so renders within it pass equal archive times to the rows.
fn archive_now() -> i64 { Utc::now().timestamp() / 60 * 60 }

/// The playable past programme at `pos`, when the cell holds one.
fn archive_target(model: &EpgGridModel, visible: &[usize], pos: GridPos) -> Option<(usize, usize)> {
    let index = pos.programme?;
    let channel = model.channels.get(*visible.get(pos.row)?)?;
    let programme = channel.programmes.get(index)?;
    let playable =
        is_playable_past(channel.has_catchup, channel.catchup_days, programme.start, programme.stop, archive_now());
    playable.then_some((channel.key, index))
}

fn recompute_viewport(
    container_ref: &NodeRef,
    channels_ref: &NodeRef,
    geometry: &RefCell<Geometry>,
    set_viewport: &UseStateSetter<Viewport>,
) {
    let Some(div) = container_ref.cast::<HtmlElement>() else { return };
    if let Some(channels) = channels_ref.cast::<HtmlElement>() {
        geometry.borrow_mut().channels_width = f64::from(channels.offset_width());
    }
    set_viewport.set(compute_viewport(&scroll_state(&div), &geometry.borrow()));
}

fn scroll_state(container: &HtmlElement) -> ScrollState {
    ScrollState {
        scroll_top: f64::from(container.scroll_top()),
        scroll_left: f64::from(container.scroll_left()),
        client_height: f64::from(container.client_height()),
        client_width: f64::from(container.client_width()),
    }
}

/// `(channel key, programme index)` a cell click or activation reports.
type CellTarget = (usize, Option<usize>);
/// Latest archive callback of the grid, when the parent set one.
type ArchiveCallback = Rc<RefCell<Option<Callback<(usize, usize)>>>>;
/// Visible row indices of the grid.
type VisibleList = Rc<Vec<usize>>;
/// A focus target not yet drawn, with the time it was picked at when the target row is still
/// loading: the next page lands on the programme at that time, not at that index.
type PendingCell = Rc<RefCell<Option<(GridPos, Option<(i64, i64)>)>>>;
/// Viewport recompute of the grid, called by the stable callbacks.
type RecomputeFn = Rc<dyn Fn()>;

/// Latest values the stable grid callbacks read, so they never capture a stale render.
struct FocusContext {
    model: Rc<RefCell<Option<ModelRef>>>,
    visible: Rc<RefCell<VisibleList>>,
    on_focus: Rc<RefCell<Callback<CellTarget>>>,
    on_archive: ArchiveCallback,
    on_end: Rc<RefCell<Option<Callback<()>>>>,
    recompute: Rc<RefCell<RecomputeFn>>,
    focus: Rc<RefCell<Option<GridPos>>>,
    pending: PendingCell,
    pending_end_total: Rc<RefCell<Option<usize>>>,
    container: NodeRef,
    geometry: Rc<RefCell<Geometry>>,
}

fn cell_selector(pos: GridPos) -> String {
    format!("[data-epg-row=\"{}\"][data-epg-prog=\"{}\"]", pos.row, pos.programme.map_or(-1, |i| i as i64))
}

fn cell_element(container_ref: &NodeRef, pos: GridPos) -> Option<HtmlElement> {
    let root = container_ref.cast::<Element>()?;
    let element = root.query_selector(&cell_selector(pos)).ok().flatten()?;
    element.dyn_into::<HtmlElement>().ok()
}

/// Whether a press landed outside the grid, so pending keyboard focus is cancelled.
fn press_is_outside_grid(container_ref: &NodeRef, target: Option<Element>) -> bool {
    let Some(target) = target else { return false };
    match container_ref.cast::<Element>() {
        Some(root) => !root.contains(Some(&target)),
        None => true,
    }
}

/// Whether a late focus may take the focus: nothing has it, or a grid cell has it. A field inside
/// the grid, like a record button, keeps it.
fn focus_held_by_grid(active_is_body: bool, active_is_grid_cell: bool) -> bool { active_is_body || active_is_grid_cell }

/// Whether the grid may move the focus: it has it on a cell, or nothing has it because the focused
/// cell is no longer drawn. A field the user went to in the meantime keeps it.
fn holds_focus(container_ref: &NodeRef) -> bool {
    let Some(active) = window().and_then(|w| w.document()).and_then(|d| d.active_element()) else { return true };
    let is_cell = active.has_attribute("data-epg-row")
        && container_ref.cast::<Element>().is_some_and(|root| root.contains(Some(&active)));
    focus_held_by_grid(active.tag_name().eq_ignore_ascii_case("body"), is_cell)
}

/// Gives `next` the roving tabindex and the DOM focus. Runs without a render, so
/// arrow moves redraw no row. The browser must not scroll: it would put the cell under
/// the sticky header. Returns false when the cell is not drawn.
fn apply_roving(container_ref: &NodeRef, next: GridPos) -> bool {
    let Some(element) = cell_element(container_ref, next) else { return false };
    if let Some(root) = container_ref.cast::<Element>() {
        if let Ok(held) = root.query_selector_all("[data-epg-row][tabindex='0']") {
            for index in 0..held.length() {
                if let Some(other) = held.item(index).and_then(|node| node.dyn_into::<HtmlElement>().ok()) {
                    other.set_tab_index(-1);
                }
            }
        }
    }
    element.set_tab_index(0);
    let options = FocusOptions::new();
    options.set_prevent_scroll(true);
    let _ = element.focus_with_options(&options);
    true
}

/// Scrolls the container as little as needed to show the cell at `pos`.
fn scroll_to_cell(container_ref: &NodeRef, geometry: &Geometry, model: &EpgGridModel, visible: &[usize], pos: GridPos) {
    let Some(container) = container_ref.cast::<HtmlElement>() else { return };
    let channel = visible.get(pos.row).and_then(|&idx| model.channels.get(idx));
    let programme = channel.zip(pos.programme).and_then(|(channel, index)| channel.programmes.get(index));
    let to_px = |minutes| min_to_px(minutes, geometry.pixels_per_min) as f64;
    let span = programme.map(|programme| (to_px(programme.left_min), to_px(programme.right_min)));
    let (left, top) = reveal_cell(&scroll_state(&container), geometry, pos.row, span);
    container.set_scroll_left(left.round() as i32);
    container.set_scroll_top(top.round() as i32);
}

/// The stored cell clamped to the loaded rows: the active channel first, then row 0.
fn clamp_grid_pos(model: &EpgGridModel, visible: &[usize], stored: Option<GridPos>, active: Option<usize>) -> GridPos {
    let initial = || {
        let row = active
            .and_then(|key| visible.iter().position(|&idx| model.channels.get(idx).is_some_and(|c| c.key == key)))
            .unwrap_or(0);
        GridPos { row, programme: None }
    };
    let Some(pos) = stored else { return initial() };
    let Some(&idx) = visible.get(pos.row) else { return initial() };
    let Some(channel) = model.channels.get(idx) else { return initial() };
    let programme = match pos.programme {
        None => None,
        Some(_) if channel.programmes.is_empty() => None,
        Some(index) => Some(index.min(channel.programmes.len() - 1)),
    };
    GridPos { row: pos.row, programme }
}

/// The cell the key-down started on, from its data attributes.
fn event_target_pos(event: &KeyboardEvent) -> Option<GridPos> {
    let target = event.target()?.dyn_into::<Element>().ok()?;
    let cell = target.closest("[data-epg-row]").ok().flatten()?;
    let row: usize = cell.get_attribute("data-epg-row")?.parse().ok()?;
    let raw = cell.get_attribute("data-epg-prog")?;
    let programme = if raw == "-1" { None } else { Some(raw.parse().ok()?) };
    Some(GridPos { row, programme })
}

/// Grid keys on the container: arrows and Home/End only move the focus, Enter and
/// Space activate like a click. Both claim the press with `prevent_default`, so the
/// player keys behind the grid (Space pauses, Page keys change channel) stay calm.
fn handle_grid_key(event: KeyboardEvent, ctx: &FocusContext) {
    let key_name = event.key();
    if key_name == "Tab" {
        // Leaving the grid: a late render must not pull the focus back.
        *ctx.pending.borrow_mut() = None;
        *ctx.pending_end_total.borrow_mut() = None;
        return;
    }
    let activate = key_name == "Enter" || key_name == " " || key_name == "Spacebar";
    let grid_key = GridKey::from_key_name(&key_name);
    let combined = event.ctrl_key() || event.alt_key() || event.meta_key();
    if combined || event.default_prevented() || (!activate && grid_key.is_none()) {
        return;
    }
    let Some(target) = event_target_pos(&event) else { return };
    let model_ref = ctx.model.borrow().clone();
    let Some(model) = model_ref.as_ref() else { return };
    let visible = ctx.visible.borrow().clone();
    if visible.is_empty() {
        return;
    }
    let current = clamp_grid_pos(&model.0, &visible, Some(target), None);
    if activate {
        event.prevent_default();
        *ctx.focus.borrow_mut() = Some(current);
        apply_roving(&ctx.container, current);
        let channel_key = model.0.channels[visible[current.row]].key;
        let on_archive = ctx.on_archive.borrow().clone();
        if let Some(on_archive) = on_archive {
            if let Some(target) = archive_target(&model.0, &visible, current) {
                on_archive.emit(target);
                return;
            }
        }
        ctx.on_focus.borrow().emit((channel_key, current.programme));
        return;
    }
    let Some(key) = grid_key else { return };
    event.prevent_default();
    *ctx.pending.borrow_mut() = None;
    let times = |row: usize| {
        let programmes = &model.0.channels[visible[row]].programmes;
        programmes.iter().map(|programme| (programme.left_min, programme.right_min)).collect()
    };
    let from_min = ctx.container.cast::<HtmlElement>().map_or(0, |container| {
        (f64::from(container.scroll_left()) / ctx.geometry.borrow().pixels_per_min).floor() as i64
    });
    let next = move_focus(visible.len(), times, current, key, from_min);
    if next == current {
        // Past the last loaded row: ask for the next page and land on it when it arrives.
        if key == GridKey::Down && current.row + 1 == visible.len() {
            // Ask on every press: a page that failed or was dropped is asked for again,
            // the parent ignores the ask while a page is already on its way.
            *ctx.pending_end_total.borrow_mut() = Some(visible.len());
            if let Some(on_end) = ctx.on_end.borrow().clone() {
                on_end.emit(());
            }
            // The next page has other programmes, so it lands at this time, not this index.
            let time = current.programme.and_then(|index| {
                model.0.channels[visible[current.row]].programmes.get(index).map(|p| (p.left_min, p.right_min))
            });
            *ctx.pending.borrow_mut() = Some((GridPos { row: current.row + 1, programme: current.programme }, time));
        }
        return;
    }
    *ctx.focus.borrow_mut() = Some(next);
    let geometry = *ctx.geometry.borrow();
    scroll_to_cell(&ctx.container, &geometry, &model.0, &visible, next);
    if !apply_roving(&ctx.container, next) {
        *ctx.pending.borrow_mut() = Some((next, None));
        (ctx.recompute.borrow())();
    }
}

/// Scrollable EPG grid: channel column, timeline and programme rows with zoom and panning.
#[component]
pub fn EpgGrid(props: &EpgGridProps) -> Html {
    let container_ref = use_node_ref();
    let channels_ref = use_node_ref();
    let grid_ref = use_node_ref();
    let now_line_ref = use_node_ref();
    let timeline_ref = use_node_ref();
    let pixels_per_min = use_state(|| TimelineZoom::new(DEFAULT_PIXELS_PER_MIN));
    // Zoom anchor not yet fully applied to the DOM. Yew may run effects later than the next
    // zoom frame, so the anchor (valid for every zoom) is kept until the target zoom is rendered.
    let pending_anchor = use_mut_ref(|| None::<ZoomAnchor>);
    // Recenter on the now line once the next loaded EPG has been rendered.
    let pending_recenter = use_mut_ref(|| false);
    let shown_now_tick = use_mut_ref(|| props.now_tick);
    // Minute ticker for the now line, with the EPG window it was started for.
    let now_ticker = use_mut_ref(|| None::<(EpgWindow, Interval)>);
    let pending_zoom = use_mut_ref(|| None::<(f64, f64)>);
    // Zoom the last zoom frame applied. Event handlers and the zoom frame read this instead of
    // the render snapshot, which lags behind when several wheel events arrive before a render.
    let zoom_target = use_mut_ref(|| DEFAULT_PIXELS_PER_MIN);
    let raf_id = use_mut_ref(|| None::<i32>);
    let raf_closure: RafClosure = use_mut_ref(|| None);
    let pinch_state = use_mut_ref(|| None::<TimelinePinchState>);
    let program_pan_state = use_mut_ref(|| None::<ProgramPanState>);
    let timeline_pan_state = use_mut_ref(|| None::<TimelinePanState>);
    let program_pan_listeners: PanListeners = use_mut_ref(|| None);
    let timeline_pan_listeners: PanListeners = use_mut_ref(|| None);
    // Model and visible-list identity seen by the last effect run.
    let prev_model = use_mut_ref(|| None::<ModelRef>);
    let prev_visible = use_mut_ref(|| 0usize);
    let geometry = use_mut_ref(|| Geometry {
        row_height: read_css_var_px("--epg-row-height", FALLBACK_ROW_HEIGHT_PX),
        header_height: read_css_var_px("--epg-header-height", FALLBACK_HEADER_HEIGHT_PX),
        channels_width: 0.0,
        pixels_per_min: DEFAULT_PIXELS_PER_MIN,
        total_rows: 0,
    });
    // Render copy of the row height; listeners read `geometry`, the render reads this.
    let row_height = use_state_eq(|| geometry.borrow().row_height);
    let viewport = use_state_eq(Viewport::default);
    let now_min = use_state_eq(|| 0i64);
    let translate = use_translation();
    // Keyboard focus of the grid: the roving cell by visible position, a target the
    // scroll has yet to draw, and the latest values the stable callbacks read.
    let focus_cell = use_mut_ref(|| None::<GridPos>);
    let pending_focus: PendingCell = use_mut_ref(|| None);
    let pending_end_total = use_mut_ref(|| None::<usize>);
    let latest_model = use_mut_ref(|| None::<ModelRef>);
    let latest_visible: Rc<RefCell<VisibleList>> = use_mut_ref(|| Rc::new(Vec::new()));
    let latest_on_focus: Rc<RefCell<Callback<CellTarget>>> = use_mut_ref(Callback::<CellTarget>::noop);
    let latest_on_archive = use_mut_ref(|| None::<Callback<(usize, usize)>>);
    let latest_on_end = use_mut_ref(|| None::<Callback<()>>);
    let latest_recompute: Rc<RefCell<RecomputeFn>> = use_mut_ref(|| Rc::new(|| {}) as RecomputeFn);

    let epg_window: EpgWindow = props.model.as_ref().map(|m| (m.0.start, m.0.stop, m.0.start_window_min));
    let num_blocks = props.model.as_ref().map_or(0, |m| m.0.num_blocks);
    let start_window_min = epg_window.map_or(0, |(_, _, start_window_min)| start_window_min);
    let same_load = continues_load(prev_model.borrow().as_ref(), props.model.as_ref());
    let visible_ptr = Rc::as_ptr(&props.visible) as usize;
    let timeline_zoom = *pixels_per_min;
    {
        let mut geo = geometry.borrow_mut();
        geo.pixels_per_min = timeline_zoom.value();
        geo.total_rows = props.visible.len();
    }

    let recompute = {
        let container_ref = container_ref.clone();
        let channels_ref = channels_ref.clone();
        let geometry = geometry.clone();
        let set_viewport = viewport.setter();
        Rc::new(move || recompute_viewport(&container_ref, &channels_ref, &geometry, &set_viewport))
    };

    *latest_model.borrow_mut() = props.model.clone();
    *latest_visible.borrow_mut() = Rc::clone(&props.visible);
    *latest_on_focus.borrow_mut() = props.on_focus.clone();
    *latest_on_archive.borrow_mut() = props.on_archive.clone();
    *latest_on_end.borrow_mut() = props.on_end.clone();
    *latest_recompute.borrow_mut() = {
        let inner = Rc::clone(&recompute);
        Rc::new(move || inner()) as Rc<dyn Fn()>
    };
    // The roving cell of this render, clamped to the loaded rows.
    let focus_pos: Option<GridPos> = match &props.model {
        Some(model_ref) if !props.visible.is_empty() => {
            let clamped = clamp_grid_pos(&model_ref.0, &props.visible, *focus_cell.borrow(), props.active);
            let mut stored = focus_cell.borrow_mut();
            if *stored != Some(clamped) {
                *stored = Some(clamped);
            }
            Some(clamped)
        }
        _ => None,
    };
    let focus_ctx = FocusContext {
        model: Rc::clone(&latest_model),
        visible: Rc::clone(&latest_visible),
        on_focus: Rc::clone(&latest_on_focus),
        on_archive: Rc::clone(&latest_on_archive),
        on_end: Rc::clone(&latest_on_end),
        recompute: Rc::clone(&latest_recompute),
        focus: Rc::clone(&focus_cell),
        pending: Rc::clone(&pending_focus),
        pending_end_total: Rc::clone(&pending_end_total),
        container: container_ref.clone(),
        geometry: Rc::clone(&geometry),
    };
    let on_grid_keydown = {
        let shared = Rc::new(focus_ctx);
        use_callback((), move |event: KeyboardEvent, ()| handle_grid_key(event, &shared))
    };
    let on_cell_pressed = {
        let (model_ref, visible_ref) = (Rc::clone(&latest_model), Rc::clone(&latest_visible));
        let (focus_ref, pending_ref, container_ref) =
            (Rc::clone(&focus_cell), Rc::clone(&pending_focus), container_ref.clone());
        use_callback((), move |(key, programme): (usize, Option<usize>), ()| {
            let model_ref = model_ref.borrow().clone();
            let visible = visible_ref.borrow().clone();
            let Some(model) = model_ref.as_ref() else { return };
            let row =
                visible.iter().position(|&idx| model.0.channels.get(idx).is_some_and(|channel| channel.key == key));
            let Some(row) = row else { return };
            let next = GridPos { row, programme };
            *focus_ref.borrow_mut() = Some(next);
            *pending_ref.borrow_mut() = None;
            apply_roving(&container_ref, next);
        })
    };

    // Block labels only change with the data; the zoom only changes their width.
    let timeline_labels = use_memo(props.model.clone(), move |_| {
        (0..num_blocks)
            .map(|i| {
                let block_secs = (start_window_min + i * TIME_BLOCK_MINS).saturating_mul(60);
                Utc.timestamp_opt(block_secs, 0).single().map(|utc| {
                    let local = utc.with_timezone(&Local);
                    (local.format("%H:%M").to_string(), format!("{:02}.{:02}", local.day(), local.month()))
                })
            })
            .collect::<Vec<_>>()
    });

    let timeline_html = use_memo((props.model.clone(), timeline_zoom), move |(_, zoom)| {
        let labels = &timeline_labels;
        if labels.is_empty() {
            return html! {};
        }
        let block_width = zoom.value() * TIME_BLOCK_MINS as f64;
        let block_style = format!("width:{block_width}px; min-width:{block_width}px; max-width:{block_width}px");
        html! {
            <div class="tp__epg__timeline">
                { for labels.iter().map(|label| match label {
                    Some((hour_min, day_month)) => html! {
                        <div class="tp__epg__timeline-block" style={block_style.clone()}>
                            <div class="tp__epg__timeline-block-time">{ hour_min }</div>
                            <div class="tp__epg__timeline-block-date">{ day_month }</div>
                        </div>
                    },
                    None => html! { <div class="tp__epg__timeline-block" style={block_style.clone()}></div> },
                }) }
            </div>
        }
    });

    {
        let raf_id = raf_id.clone();
        let raf_closure = raf_closure.clone();
        let program_pan_listeners = program_pan_listeners.clone();
        let timeline_pan_listeners = timeline_pan_listeners.clone();
        let now_ticker = now_ticker.clone();
        use_effect_with((), move |()| {
            move || {
                now_ticker.borrow_mut().take();
                if let Some(id) = raf_id.borrow_mut().take() {
                    if let Some(win) = window() {
                        let _ = win.cancel_animation_frame(id);
                    }
                }
                *raf_closure.borrow_mut() = None;
                end_pan(&program_pan_listeners, None, PROGRAM_GRID_PANNING_CLASS);
                end_pan(&timeline_pan_listeners, None, TIMELINE_PANNING_CLASS);
            }
        });
    }

    // Pending DOM work after every render. Dependency-keyed effects are not used here: Yew may
    // run them only after the next zoom frame, so each step checks what this render needs.
    {
        let container_ref = container_ref.clone();
        let channels_ref = channels_ref.clone();
        let now_line_ref = now_line_ref.clone();
        let pending_anchor = pending_anchor.clone();
        let pending_recenter = pending_recenter.clone();
        let shown_now_tick = shown_now_tick.clone();
        let now_tick = props.now_tick;
        let pending_zoom = pending_zoom.clone();
        let zoom_target = zoom_target.clone();
        let now_ticker = now_ticker.clone();
        let raf_id = raf_id.clone();
        let raf_closure = raf_closure.clone();
        let prev_model = prev_model.clone();
        let prev_visible = prev_visible.clone();
        let model = props.model.clone();
        let pending_focus_ref = pending_focus.clone();
        let pending_end_ref = pending_end_total.clone();
        let focus_cell_ref = focus_cell.clone();
        let geometry_ref = geometry.clone();
        let visible_render = Rc::clone(&props.visible);
        let on_end_render = props.on_end.clone();
        let set_viewport = viewport.setter();
        let set_now_min = now_min.setter();
        let recompute = recompute.clone();
        let rendered_zoom = timeline_zoom.value();
        use_effect(move || {
            // 0. A new model or filter list starts like a fresh load: scroll and viewport
            // reset, pending zoom dropped, and a loaded model recenters on the now line.
            let same_load = continues_load(prev_model.borrow().as_ref(), model.as_ref());
            if !same_load {
                *pending_focus_ref.borrow_mut() = None;
                *pending_end_ref.borrow_mut() = None;
                *pending_recenter.borrow_mut() = model.is_some();
                *pending_anchor.borrow_mut() = None;
                *pending_zoom.borrow_mut() = None;
                if let Some(id) = raf_id.borrow_mut().take() {
                    if let Some(win) = window() {
                        let _ = win.cancel_animation_frame(id);
                    }
                }
                *raf_closure.borrow_mut() = None;
                set_viewport.set(Viewport::default());
                if let Some(el) = container_ref.cast::<HtmlElement>() {
                    el.set_scroll_top(0);
                    el.set_scroll_left(0);
                }
            }
            if shown_now_tick.replace(now_tick) != now_tick {
                *pending_recenter.borrow_mut() = true;
            }
            let added_channels = same_load && *prev_model.borrow() != model;
            (*prev_model.borrow_mut()).clone_from(&model);
            if *prev_visible.borrow() != visible_ptr {
                *prev_visible.borrow_mut() = visible_ptr;
                if added_channels {
                    // The rows before stay where they are.
                } else if let Some(el) = container_ref.cast::<HtmlElement>() {
                    el.set_scroll_top(0);
                }
            }

            // 1. Keep the zoom anchor under the pointer for the zoom this render shows.
            let anchor = *pending_anchor.borrow();
            if let (Some(anchor), Some(container)) = (anchor, container_ref.cast::<HtmlElement>()) {
                let channels_width = channels_ref.cast::<HtmlElement>().map_or(0.0, |c| f64::from(c.offset_width()));
                let scroll_left = anchor_scroll_left(anchor, channels_width, rendered_zoom).round() as i32;
                container.set_scroll_left(scroll_left);
                if (rendered_zoom - *zoom_target.borrow()).abs() < ZOOM_EQUALITY_TOLERANCE {
                    *pending_anchor.borrow_mut() = None;
                }
            }

            // 2. Now line, recenter after a load, minute ticker per loaded EPG.
            let recenter = epg_window.is_some() && std::mem::take(&mut *pending_recenter.borrow_mut());
            update_now_line(&container_ref, &now_line_ref, epg_window, rendered_zoom, &channels_ref, recenter);
            let ticker_window = now_ticker.borrow().as_ref().map(|(window, _)| *window);
            if ticker_window != Some(epg_window) {
                if let Some((_, _, start_window_min)) = epg_window {
                    set_now_min.set(now_minute(start_window_min));
                }
                let interval = {
                    let container_ref = container_ref.clone();
                    let channels_ref = channels_ref.clone();
                    let now_line_ref = now_line_ref.clone();
                    let zoom_target = zoom_target.clone();
                    let set_now_min = set_now_min.clone();
                    Interval::new(60_000, move || {
                        update_now_line(
                            &container_ref,
                            &now_line_ref,
                            epg_window,
                            *zoom_target.borrow(),
                            &channels_ref,
                            false,
                        );
                        if let Some((_, _, start_window_min)) = epg_window {
                            set_now_min.set(now_minute(start_window_min));
                        }
                    })
                };
                *now_ticker.borrow_mut() = Some((epg_window, interval));
            }

            // 3. Rendered rows and minutes for the current scroll, zoom and filter.
            recompute();

            // 4. A focus target the scroll has yet to draw: focus it once its cell exists.
            if let Some(model_ref) = model.as_ref() {
                if pending_focus_ref.borrow().is_some() && !holds_focus(&container_ref) {
                    *pending_focus_ref.borrow_mut() = None;
                }
                let pending = *pending_focus_ref.borrow();
                if let Some((target, time)) = pending {
                    if target.row >= visible_render.len() {
                        if *pending_end_ref.borrow() != Some(visible_render.len()) {
                            *pending_end_ref.borrow_mut() = Some(visible_render.len());
                            if let Some(on_end) = on_end_render.as_ref() {
                                on_end.emit(());
                            }
                        }
                    } else {
                        // A target picked before its page loaded lands at its time, not its index.
                        let clamped = match time {
                            Some(time) => {
                                let times: Vec<(i64, i64)> = model_ref.0.channels[visible_render[target.row]]
                                    .programmes
                                    .iter()
                                    .map(|programme| (programme.left_min, programme.right_min))
                                    .collect();
                                GridPos { row: target.row, programme: programme_near_time(&times, time) }
                            }
                            None => clamp_grid_pos(&model_ref.0, &visible_render, Some(target), None),
                        };
                        // Scroll first: a cell can be drawn yet sit below or past the fold.
                        let geometry = *geometry_ref.borrow();
                        scroll_to_cell(&container_ref, &geometry, &model_ref.0, &visible_render, clamped);
                        if apply_roving(&container_ref, clamped) {
                            *focus_cell_ref.borrow_mut() = Some(clamped);
                            *pending_focus_ref.borrow_mut() = None;
                            *pending_end_ref.borrow_mut() = None;
                        } else {
                            recompute();
                        }
                    }
                }
            }
            || ()
        });
    }

    // Scroll: one viewport update per animation frame.
    {
        let container_ref = container_ref.clone();
        let recompute = recompute.clone();
        use_effect_with((), move |()| {
            let pending_frame = Rc::new(Cell::new(None::<i32>));
            let frame_closure: Rc<Closure<dyn FnMut(f64)>> = {
                let pending_frame = pending_frame.clone();
                Rc::new(Closure::wrap(Box::new(move |_ts: f64| {
                    pending_frame.set(None);
                    recompute();
                }) as Box<dyn FnMut(f64)>))
            };
            let onscroll = {
                let pending_frame = pending_frame.clone();
                let frame_closure = frame_closure.clone();
                Closure::wrap(Box::new(move |_event: web_sys::Event| {
                    if pending_frame.get().is_some() {
                        return;
                    }
                    if let Some(win) = window() {
                        if let Ok(id) = win.request_animation_frame((*frame_closure).as_ref().unchecked_ref()) {
                            pending_frame.set(Some(id));
                        }
                    }
                }) as Box<dyn FnMut(web_sys::Event)>)
            };
            if let Some(div) = container_ref.cast::<HtmlElement>() {
                if let Err(err) = div.add_event_listener_with_callback("scroll", onscroll.as_ref().unchecked_ref()) {
                    log::error!("Failed to register EPG scroll listener: {err:?}");
                }
            }
            move || {
                if let Some(id) = pending_frame.take() {
                    if let Some(win) = window() {
                        let _ = win.cancel_animation_frame(id);
                    }
                }
                // Detach before dropping the closure so a live element cannot invoke a destroyed callback
                if let Some(div) = container_ref.cast::<HtmlElement>() {
                    let _ = div.remove_event_listener_with_callback("scroll", onscroll.as_ref().unchecked_ref());
                }
                drop(onscroll);
                drop(frame_closure);
            }
        });
    }

    // Resize (including the mobile breakpoint): re-measure, then recompute with the new values.
    {
        let geometry = geometry.clone();
        let set_row_height = row_height.setter();
        let recompute = recompute.clone();
        use_effect_with((), move |()| {
            let onresize = Closure::wrap(Box::new(move |_event: web_sys::Event| {
                let row_height = read_css_var_px("--epg-row-height", FALLBACK_ROW_HEIGHT_PX);
                {
                    let mut geo = geometry.borrow_mut();
                    geo.row_height = row_height;
                    geo.header_height = read_css_var_px("--epg-header-height", FALLBACK_HEADER_HEIGHT_PX);
                }
                set_row_height.set(row_height);
                recompute();
            }) as Box<dyn FnMut(web_sys::Event)>);
            if let Some(win) = window() {
                let _ = win.add_event_listener_with_callback("resize", onresize.as_ref().unchecked_ref());
            }
            move || {
                if let Some(win) = window() {
                    let _ = win.remove_event_listener_with_callback("resize", onresize.as_ref().unchecked_ref());
                }
                drop(onresize);
            }
        });
    }

    // A press outside the grid cancels pending keyboard focus, so a late render
    // does not pull the focus back into the grid.
    {
        let container_ref = container_ref.clone();
        let pending_focus_ref = pending_focus.clone();
        let pending_end_ref = pending_end_total.clone();
        use_effect_with((), move |()| {
            let make_press = |container_ref: NodeRef, pending: PendingCell, pending_end: Rc<RefCell<Option<usize>>>| {
                move |target: Option<Element>| {
                    if press_is_outside_grid(&container_ref, target) {
                        *pending.borrow_mut() = None;
                        *pending_end.borrow_mut() = None;
                    }
                }
            };
            let on_mousedown = {
                let press = make_press(container_ref.clone(), pending_focus_ref.clone(), pending_end_ref.clone());
                Closure::wrap(Box::new(move |event: MouseEvent| {
                    press(event.target().and_then(|t| t.dyn_into::<Element>().ok()));
                }) as Box<dyn FnMut(MouseEvent)>)
            };
            let on_touchstart = {
                let press = make_press(container_ref.clone(), pending_focus_ref.clone(), pending_end_ref.clone());
                Closure::wrap(Box::new(move |event: TouchEvent| {
                    press(event.target().and_then(|t| t.dyn_into::<Element>().ok()));
                }) as Box<dyn FnMut(TouchEvent)>)
            };
            if let Some(win) = window() {
                let _ = win.add_event_listener_with_callback("mousedown", on_mousedown.as_ref().unchecked_ref());
                let _ = win.add_event_listener_with_callback("touchstart", on_touchstart.as_ref().unchecked_ref());
            }
            move || {
                if let Some(win) = window() {
                    // Detach before dropping the closures, as with the scroll listener.
                    let _ = win.remove_event_listener_with_callback("mousedown", on_mousedown.as_ref().unchecked_ref());
                    let _ =
                        win.remove_event_listener_with_callback("touchstart", on_touchstart.as_ref().unchecked_ref());
                }
                drop(on_mousedown);
                drop(on_touchstart);
            }
        });
    }

    let apply_timeline_zoom = {
        let pending_zoom = pending_zoom.clone();
        let zoom_target = zoom_target.clone();
        let raf_id = raf_id.clone();
        let raf_closure = raf_closure.clone();
        let pixels_per_min = pixels_per_min.clone();
        let container_ref = container_ref.clone();
        let channels_ref = channels_ref.clone();
        let pending_anchor = pending_anchor.clone();
        // Input: (target zoom, pointer x relative to the scroll container).
        Callback::from(move |(next_pixels_per_min, anchor_viewport_x): (f64, f64)| {
            let next_pixels_per_min = TimelineZoom::new(next_pixels_per_min).value();
            *pending_zoom.borrow_mut() = Some((next_pixels_per_min, anchor_viewport_x));

            // If RAF already scheduled, it will pick up the latest pending_zoom
            if raf_id.borrow().is_some() {
                return;
            }

            let Some(win) = window() else { return };

            let pending_zoom_r = pending_zoom.clone();
            let zoom_target_r = zoom_target.clone();
            let raf_id_r = raf_id.clone();
            let pixels_per_min_r = pixels_per_min.clone();
            let container_ref_r = container_ref.clone();
            let channels_ref_r = channels_ref.clone();
            let pending_anchor_r = pending_anchor.clone();

            let closure = Closure::wrap(Box::new(move |_ts: f64| {
                *raf_id_r.borrow_mut() = None;
                let Some((next_ppm, anchor_viewport_x)) = pending_zoom_r.borrow_mut().take() else {
                    return;
                };
                let current_ppm = *zoom_target_r.borrow();
                if (next_ppm - current_ppm).abs() < ZOOM_EQUALITY_TOLERANCE {
                    return;
                }
                // The minute under the pointer comes from the pending anchor while the DOM has not
                // caught up with the last zoom; only a settled DOM is measured.
                let pending = *pending_anchor_r.borrow();
                let anchor = if let Some(pending) = pending {
                    shift_anchor(pending, anchor_viewport_x, current_ppm)
                } else {
                    let scroll_left = container_ref_r.cast::<HtmlElement>().map_or(0.0, |c| f64::from(c.scroll_left()));
                    let channels_width =
                        channels_ref_r.cast::<HtmlElement>().map_or(0.0, |c| f64::from(c.offset_width()));
                    ZoomAnchor {
                        viewport_x: anchor_viewport_x,
                        minute: minute_at(scroll_left, anchor_viewport_x, channels_width, current_ppm),
                    }
                };
                *zoom_target_r.borrow_mut() = next_ppm;
                *pending_anchor_r.borrow_mut() = Some(anchor);
                pixels_per_min_r.set(TimelineZoom::new(next_ppm));
            }) as Box<dyn FnMut(f64)>);

            if let Ok(id) = win.request_animation_frame(closure.as_ref().unchecked_ref()) {
                *raf_id.borrow_mut() = Some(id);
                *raf_closure.borrow_mut() = Some(closure);
            }
        })
    };

    let handle_timeline_wheel = {
        let container_ref = container_ref.clone();
        let apply_timeline_zoom = apply_timeline_zoom.clone();
        let pending_zoom = pending_zoom.clone();
        let zoom_target = zoom_target.clone();
        Callback::from(move |e: WheelEvent| {
            // The time header is the only place the wheel zooms; elsewhere, and for horizontal
            // wheel or trackpad scrolls on the header, the container scrolls natively.
            let Some(container) = container_ref.cast::<HtmlElement>() else { return };
            let Some(factor) =
                wheel_zoom_factor(e.delta_x(), e.delta_y(), e.delta_mode(), f64::from(container.client_height()))
            else {
                return;
            };
            e.prevent_default();
            e.stop_propagation();
            let anchor_viewport_x = f64::from(e.client_x()) - container.get_bounding_client_rect().left();
            // Several wheel events within one frame accumulate on the not yet applied zoom.
            let base = pending_zoom.borrow().map_or_else(|| *zoom_target.borrow(), |(zoom, _)| zoom);
            apply_timeline_zoom.emit((base * factor, anchor_viewport_x));
        })
    };

    let handle_timeline_touch_start = {
        let container_ref = container_ref.clone();
        let pinch_state = pinch_state.clone();
        let timeline_pan_state = timeline_pan_state.clone();
        let zoom_target = zoom_target.clone();
        Callback::from(move |e: TouchEvent| {
            let touch_count = e.touches().length();
            if touch_count == 2 {
                let Some(first) = e.touches().item(0) else {
                    return;
                };
                let Some(second) = e.touches().item(1) else {
                    return;
                };
                let Some(container) = container_ref.cast::<HtmlElement>() else {
                    return;
                };

                e.prevent_default();
                e.stop_propagation();

                *timeline_pan_state.borrow_mut() = None;

                let rect = container.get_bounding_client_rect();
                let dx = f64::from(second.client_x() - first.client_x());
                let dy = f64::from(second.client_y() - first.client_y());
                let distance = (dx * dx + dy * dy).sqrt();
                let midpoint_x = f64::midpoint(f64::from(first.client_x()), f64::from(second.client_x()));

                *pinch_state.borrow_mut() = Some(TimelinePinchState {
                    distance,
                    anchor_viewport_x: midpoint_x - rect.left(),
                    pixels_per_min: *zoom_target.borrow(),
                });
            } else if touch_count == 1 {
                let Some(container) = container_ref.cast::<HtmlElement>() else {
                    return;
                };
                let Some(touch) = e.touches().item(0) else {
                    return;
                };
                e.prevent_default();
                e.stop_propagation();
                *pinch_state.borrow_mut() = None;
                *timeline_pan_state.borrow_mut() =
                    Some(TimelinePanState { pointer_x: touch.client_x(), scroll_left: container.scroll_left() });
            }
        })
    };

    let handle_timeline_touch_move = {
        let pinch_state = pinch_state.clone();
        let timeline_pan_state = timeline_pan_state.clone();
        let container_ref = container_ref.clone();
        let apply_timeline_zoom = apply_timeline_zoom.clone();
        Callback::from(move |e: TouchEvent| {
            if e.touches().length() == 2 {
                let Some(initial) = *pinch_state.borrow() else {
                    return;
                };
                let Some(first) = e.touches().item(0) else {
                    return;
                };
                let Some(second) = e.touches().item(1) else {
                    return;
                };

                e.prevent_default();
                e.stop_propagation();

                let dx = f64::from(second.client_x() - first.client_x());
                let dy = f64::from(second.client_y() - first.client_y());
                let distance = (dx * dx + dy * dy).sqrt();
                if initial.distance <= 0.0 {
                    return;
                }

                apply_timeline_zoom
                    .emit((initial.pixels_per_min * (distance / initial.distance), initial.anchor_viewport_x));
            } else if e.touches().length() == 1 {
                let Some(pan_state) = *timeline_pan_state.borrow() else {
                    return;
                };
                let Some(container) = container_ref.cast::<HtmlElement>() else {
                    return;
                };
                let Some(touch) = e.touches().item(0) else {
                    return;
                };
                e.prevent_default();
                e.stop_propagation();
                container.set_scroll_left(compute_panned_scroll(
                    pan_state.scroll_left,
                    pan_state.pointer_x,
                    touch.client_x(),
                ));
            }
        })
    };

    let handle_timeline_touch_end = {
        let pinch_state = pinch_state.clone();
        let timeline_pan_state = timeline_pan_state.clone();
        Callback::from(move |_e: TouchEvent| {
            *pinch_state.borrow_mut() = None;
            *timeline_pan_state.borrow_mut() = None;
        })
    };

    // Mouse panning keeps its state in refs and toggles the cursor class directly, so a click
    // on the grid never re-renders the view.
    let handle_timeline_mouse_down = {
        let container_ref = container_ref.clone();
        let timeline_ref = timeline_ref.clone();
        let timeline_pan_state = timeline_pan_state.clone();
        let listeners = timeline_pan_listeners.clone();
        Callback::from(move |e: MouseEvent| {
            if e.button() != 0 {
                return;
            }
            let Some(container) = container_ref.cast::<HtmlElement>() else {
                return;
            };
            e.prevent_default();
            e.stop_propagation();
            end_pan(&listeners, timeline_ref.cast::<HtmlElement>(), TIMELINE_PANNING_CLASS);
            *timeline_pan_state.borrow_mut() =
                Some(TimelinePanState { pointer_x: e.client_x(), scroll_left: container.scroll_left() });
            if let Some(timeline) = timeline_ref.cast::<HtmlElement>() {
                let _ = timeline.class_list().add_1(TIMELINE_PANNING_CLASS);
            }
            let on_move = {
                let container_ref = container_ref.clone();
                let timeline_ref = timeline_ref.clone();
                let timeline_pan_state = timeline_pan_state.clone();
                let listeners = listeners.clone();
                Box::new(move |e: MouseEvent| {
                    if !is_primary_button_held(&e) {
                        *timeline_pan_state.borrow_mut() = None;
                        end_pan(&listeners, timeline_ref.cast::<HtmlElement>(), TIMELINE_PANNING_CLASS);
                        return;
                    }
                    let Some(pan_state) = *timeline_pan_state.borrow() else { return };
                    let Some(container) = container_ref.cast::<HtmlElement>() else { return };
                    e.prevent_default();
                    container.set_scroll_left(compute_panned_scroll(
                        pan_state.scroll_left,
                        pan_state.pointer_x,
                        e.client_x(),
                    ));
                }) as Box<dyn FnMut(MouseEvent)>
            };
            let on_up = {
                let timeline_ref = timeline_ref.clone();
                let timeline_pan_state = timeline_pan_state.clone();
                let listeners = listeners.clone();
                Box::new(move |_e: MouseEvent| {
                    *timeline_pan_state.borrow_mut() = None;
                    end_pan(&listeners, timeline_ref.cast::<HtmlElement>(), TIMELINE_PANNING_CLASS);
                }) as Box<dyn FnMut(MouseEvent)>
            };
            *listeners.borrow_mut() = register_mouse_pan(on_move, on_up);
        })
    };

    let handle_programs_mouse_down = {
        let container_ref = container_ref.clone();
        let grid_ref = grid_ref.clone();
        let program_pan_state = program_pan_state.clone();
        let listeners = program_pan_listeners.clone();
        Callback::from(move |e: MouseEvent| {
            if e.button() != 0 {
                return;
            }
            let Some(container) = container_ref.cast::<HtmlElement>() else {
                return;
            };
            e.prevent_default();
            e.stop_propagation();
            end_pan(&listeners, grid_ref.cast::<HtmlElement>(), PROGRAM_GRID_PANNING_CLASS);
            *program_pan_state.borrow_mut() = Some(ProgramPanState {
                pointer_x: e.client_x(),
                pointer_y: e.client_y(),
                scroll_left: container.scroll_left(),
                scroll_top: container.scroll_top(),
            });
            if let Some(grid) = grid_ref.cast::<HtmlElement>() {
                let _ = grid.class_list().add_1(PROGRAM_GRID_PANNING_CLASS);
            }
            let on_move = {
                let container_ref = container_ref.clone();
                let grid_ref = grid_ref.clone();
                let program_pan_state = program_pan_state.clone();
                let listeners = listeners.clone();
                Box::new(move |e: MouseEvent| {
                    if !is_primary_button_held(&e) {
                        *program_pan_state.borrow_mut() = None;
                        end_pan(&listeners, grid_ref.cast::<HtmlElement>(), PROGRAM_GRID_PANNING_CLASS);
                        return;
                    }
                    let Some(pan_state) = *program_pan_state.borrow() else { return };
                    let Some(container) = container_ref.cast::<HtmlElement>() else { return };
                    e.prevent_default();
                    container.set_scroll_left(compute_panned_scroll(
                        pan_state.scroll_left,
                        pan_state.pointer_x,
                        e.client_x(),
                    ));
                    container.set_scroll_top(compute_panned_scroll(
                        pan_state.scroll_top,
                        pan_state.pointer_y,
                        e.client_y(),
                    ));
                }) as Box<dyn FnMut(MouseEvent)>
            };
            let on_up = {
                let grid_ref = grid_ref.clone();
                let program_pan_state = program_pan_state.clone();
                let listeners = listeners.clone();
                Box::new(move |_e: MouseEvent| {
                    *program_pan_state.borrow_mut() = None;
                    end_pan(&listeners, grid_ref.cast::<HtmlElement>(), PROGRAM_GRID_PANNING_CLASS);
                }) as Box<dyn FnMut(MouseEvent)>
            };
            *listeners.borrow_mut() = register_mouse_pan(on_move, on_up);
        })
    };

    // The first render of a new model still sees the old viewport state; draw the cleared
    // viewport until the effect above has applied the reset.
    let render_viewport = if same_load { *viewport } else { Viewport::default() };
    {
        let total = props.visible.len();
        let near_end = total > 0 && render_viewport.row_end + END_MARGIN_ROWS >= total;
        use_effect_with((near_end, total, props.on_end.clone()), |(near_end, _, on_end)| {
            if let Some(on_end) = on_end.as_ref().filter(|_| *near_end) {
                on_end.emit(());
            }
        });
    }
    let body = match &props.model {
        None => props.children.clone(),
        Some(model_ref) => {
            let model = &model_ref.0;
            let ppm = timeline_zoom.value();
            let rh = *row_height;
            let total = props.visible.len();
            let rows = render_viewport.row_start.min(total)..render_viewport.row_end.min(total);
            let top_spacer = format!("height:{}px", rows.start as f64 * rh);
            let bottom_spacer = format!("height:{}px", (total - rows.end) as f64 * rh);
            let content_width = min_to_px(model.num_blocks * TIME_BLOCK_MINS, ppm);
            let content_style =
                format!("width:{content_width}px; min-width:{content_width}px; max-width:{content_width}px");
            let channel_style = format!("max-height:{rh}px;min-height:{rh}px;height:{rh}px");
            let row_style = AttrValue::from(format!("{channel_style};width:{content_width}px"));
            // Roving tabindex: the focused cell, or the first drawn channel while it is off-window.
            let rows_start = rows.start;
            let focus_drawn = focus_pos.is_some_and(|fp| {
                rows.contains(&fp.row)
                    && match fp.programme {
                        None => true,
                        Some(index) => {
                            let channel = &model.channels[props.visible[fp.row]];
                            visible_programme_range(channel, render_viewport.from_min, render_viewport.to_min)
                                .contains(&index)
                                && channel
                                    .programmes
                                    .get(index)
                                    .is_some_and(|programme| programme.right_min > render_viewport.from_min)
                        }
                    }
            });
            let tabbable_channel_row = match focus_pos {
                Some(fp) if focus_drawn && fp.programme.is_none() => Some(fp.row),
                _ if !focus_drawn && rows.start < rows.end => Some(rows.start),
                _ => None,
            };
            let visible = &props.visible[rows];
            let archive_now_ts = archive_now();
            html! {
                <>
                <div class="tp__epg__channels" ref={channels_ref.clone()}>
                    <div class="tp__epg__channels-header"></div>
                    <div style={top_spacer.clone()}></div>
                    { for visible.iter().enumerate().map(|(offset, &idx)| {
                        let ch = &model.channels[idx];
                        let row_pos = rows_start + offset;
                        let tabindex = if tabbable_channel_row == Some(row_pos) { 0 } else { -1 };
                        html! {
                            <div key={ch.key}
                                 class={classes!("tp__epg__channel", (props.active == Some(ch.key)).then_some("tp__epg__channel-active"))}
                                 title={concat_string!(&ch.title, " (", &ch.epg_id, ")")}
                                 style={channel_style.clone()}
                                 tabindex={tabindex.to_string()} role="rowheader" id={channel_cell_id(row_pos)} aria-label={ch.title.to_string()}
                                 aria-rowindex={(row_pos + 1).to_string()} aria-colindex="1"
                                 data-epg-row={row_pos.to_string()} data-epg-prog="-1"
                                 onclick={{
                                     let on_focus = props.on_focus.clone();
                                     let key = ch.key;
                                     let on_cell_pressed = on_cell_pressed.clone();
                                     Callback::from(move |_: MouseEvent| {
                                         on_cell_pressed.emit((key, None));
                                         on_focus.emit((key, None));
                                     })
                                 }}>
                                <div class="tp__epg__channel-icon">
                                    { if let Some(icon) = &ch.icon {
                                        html! { <img src={icon.to_string()} alt={ch.title.to_string()} loading="lazy" decoding="async" /> }
                                      } else { html!{} }
                                    }
                                </div>
                                <div class="tp__epg__channel-title">{ &*ch.title }</div>
                            </div>
                        }
                    }) }
                    <div style={bottom_spacer.clone()}></div>
                </div>

                <div class="tp__epg__programs">
                    <div
                        class="tp__epg__timeline-shell"
                        ref={timeline_ref.clone()}
                        onmousedown={handle_timeline_mouse_down}
                        onwheel={handle_timeline_wheel}
                        ontouchstart={handle_timeline_touch_start}
                        ontouchmove={handle_timeline_touch_move}
                        ontouchend={handle_timeline_touch_end.clone()}
                        ontouchcancel={handle_timeline_touch_end}
                    >
                        { (*timeline_html).clone() }
                    </div>
                    <div
                        class="tp__epg__program-grid"
                        ref={grid_ref.clone()}
                        style={content_style}
                        onmousedown={handle_programs_mouse_down}
                    >
                        <div style={top_spacer}></div>
                        { for visible.iter().enumerate().map(|(offset, &idx)| {
                            let ch = &model.channels[idx];
                            let row_pos = rows_start + offset;
                            let tabbable_programme = match focus_pos {
                                Some(fp) if focus_drawn && fp.row == row_pos => fp.programme,
                                _ => None,
                            };
                            html! {
                                <EpgRow
                                    key={ch.key}
                                    channel={Rc::clone(ch)}
                                    from_min={render_viewport.from_min}
                                    to_min={render_viewport.to_min}
                                    pixels_per_min={ppm}
                                    now_min={*now_min}
                                    row_style={row_style.clone()}
                                    can_record={props.can_record}
                                    on_record={props.on_record.clone()}
                                    on_focus={props.on_focus.clone()}
                                    on_archive={props.on_archive.clone()}
                                    now_ts={archive_now_ts}
                                    row_index={row_pos}
                                    {tabbable_programme}
                                    on_cell_pressed={on_cell_pressed.clone()}
                                />
                            }
                        }) }
                        <div style={bottom_spacer}></div>
                        <div ref={now_line_ref.clone()} class="tp__epg__now-line"></div>
                    </div>
                </div>
                </>
            }
        }
    };

    html! {
        <div class="tp__epg__body" ref={container_ref}
             role={props.model.as_ref().map(|_| "grid")}
             aria-label={props.model.as_ref().map(|_| translate.t("LABEL.PLAYLIST_EPG"))}
             onkeydown={on_grid_keydown}>
            { body }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{super::model::EpgGridModel, *};
    use shared::model::EpgTv;

    fn model_ref() -> ModelRef { ModelRef(Rc::new(EpgGridModel::from_epg_tv(&EpgTv::new(vec![]), |_| 0))) }

    fn props(
        model: Option<ModelRef>,
        visible: Rc<Vec<usize>>,
        can_record: bool,
        on_record: Callback<(usize, usize)>,
        on_focus: Callback<(usize, Option<usize>)>,
        resize_tick: u64,
        children: Html,
    ) -> EpgGridProps {
        EpgGridProps {
            model,
            visible,
            can_record,
            on_record,
            on_focus,
            on_archive: None,
            active: None,
            on_end: None,
            resize_tick,
            now_tick: 0,
            children,
        }
    }

    #[test]
    fn grid_props_equal_when_all_fields_match() {
        let model = model_ref();
        let visible = Rc::new(vec![0, 1]);
        let on_record = Callback::from(|_: (usize, usize)| {});
        let on_focus = Callback::from(|_: (usize, Option<usize>)| {});
        let make = |children: Html| {
            props(Some(model.clone()), Rc::clone(&visible), true, on_record.clone(), on_focus.clone(), 3, children)
        };
        assert_eq!(make(html! { <div>{"msg"}</div> }), make(html! { <div>{"msg"}</div> }));
        assert_eq!(
            props(None, Rc::clone(&visible), false, on_record.clone(), on_focus.clone(), 0, html! {}),
            props(None, visible, false, on_record, on_focus, 0, html! {})
        );
    }

    #[test]
    fn grid_props_differ_when_any_field_differs() {
        let model = model_ref();
        let visible = Rc::new(vec![0, 1]);
        let on_record = Callback::from(|_: (usize, usize)| {});
        let on_focus = Callback::from(|_: (usize, Option<usize>)| {});
        let base = || {
            props(
                Some(model.clone()),
                Rc::clone(&visible),
                true,
                on_record.clone(),
                on_focus.clone(),
                3,
                html! { <div>{"msg"}</div> },
            )
        };
        let other_model = model_ref();
        assert_ne!(
            base(),
            props(
                Some(other_model),
                Rc::clone(&visible),
                true,
                on_record.clone(),
                on_focus.clone(),
                3,
                html! { <div>{"msg"}</div> }
            ),
            "model identity"
        );
        assert_ne!(
            base(),
            props(
                None,
                Rc::clone(&visible),
                true,
                on_record.clone(),
                on_focus.clone(),
                3,
                html! { <div>{"msg"}</div> }
            ),
            "model versus none"
        );
        assert_ne!(
            base(),
            props(
                Some(model.clone()),
                Rc::new(vec![0, 1]),
                true,
                on_record.clone(),
                on_focus.clone(),
                3,
                html! { <div>{"msg"}</div> }
            ),
            "visible identity"
        );
        assert_ne!(
            base(),
            props(
                Some(model.clone()),
                Rc::clone(&visible),
                false,
                on_record.clone(),
                on_focus.clone(),
                3,
                html! { <div>{"msg"}</div> }
            ),
            "can_record"
        );
        assert_ne!(
            base(),
            props(
                Some(model.clone()),
                Rc::clone(&visible),
                true,
                Callback::from(|_: (usize, usize)| {}),
                on_focus.clone(),
                3,
                html! { <div>{"msg"}</div> }
            ),
            "on_record"
        );
        assert_ne!(
            base(),
            props(
                Some(model.clone()),
                Rc::clone(&visible),
                true,
                on_record.clone(),
                Callback::from(|_: (usize, Option<usize>)| {}),
                3,
                html! { <div>{"msg"}</div> }
            ),
            "on_focus"
        );
        let mut with_archive = base();
        with_archive.on_archive = Some(Callback::from(|_: (usize, usize)| {}));
        assert_ne!(base(), with_archive, "on_archive");
        assert_ne!(
            base(),
            props(
                Some(model.clone()),
                Rc::clone(&visible),
                true,
                on_record.clone(),
                on_focus.clone(),
                4,
                html! { <div>{"msg"}</div> }
            ),
            "resize_tick"
        );
        assert_ne!(
            base(),
            props(
                Some(model.clone()),
                Rc::clone(&visible),
                true,
                on_record,
                on_focus,
                3,
                html! { <div>{"other"}</div> }
            ),
            "children"
        );
    }

    #[test]
    fn a_late_focus_may_only_take_the_focus_from_a_grid_cell_or_the_body() {
        assert!(focus_held_by_grid(true, false), "nothing focused");
        assert!(focus_held_by_grid(false, true), "a grid cell");
        assert!(!focus_held_by_grid(false, false), "a field inside the grid, like a record button");
    }

    #[test]
    fn now_outside_the_window_is_not_in_it() {
        assert!(now_in_window(100, 100, 200));
        assert!(now_in_window(200, 100, 200));
        assert!(now_in_window(150, 100, 200));
        assert!(!now_in_window(99, 100, 200));
        assert!(!now_in_window(201, 100, 200));
    }

    #[test]
    fn archive_target_is_only_a_finished_playable_programme() {
        use shared::model::{UserLiveGuideChannelDto, UserLiveGuideProgrammeDto};
        let now = archive_now();
        let programme = |start_ts: i64, stop_ts: i64| UserLiveGuideProgrammeDto {
            start: String::new(),
            start_ts,
            stop: String::new(),
            stop_ts,
            title: "P".to_string(),
            description: String::new(),
        };
        let row = UserLiveGuideChannelDto {
            virtual_id: 7,
            name: "Chan".to_string(),
            channel_no: 7,
            logo: String::new(),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup: true,
            catchup_days: Some(7),
            programmes: vec![
                programme(now - 7200, now - 3600),
                programme(now - 600, now + 600),
                programme(now + 3600, now + 7200),
            ],
        };
        let model = EpgGridModel::for_window(now - 7200, now + 7200).with_page(&[row], |_| 0);
        let visible = vec![0];
        let at = |programme: Option<usize>| GridPos { row: 0, programme };
        assert_eq!(archive_target(&model, &visible, at(Some(0))), Some((0, 0)), "past");
        assert_eq!(archive_target(&model, &visible, at(Some(1))), None, "running");
        assert_eq!(archive_target(&model, &visible, at(Some(2))), None, "future");
        assert_eq!(archive_target(&model, &visible, at(None)), None, "channel cell");
        assert_eq!(archive_target(&model, &visible, GridPos { row: 9, programme: Some(0) }), None, "no row");
    }
}
