use gloo_render::{request_animation_frame, AnimationFrame};
use std::{cell::RefCell, rc::Rc};
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement};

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

/// Queries rows carrying `attr` inside `list` and computes the target insertion index in `order`.
#[must_use]
pub fn pointer_drop_position(list: &Element, attr: &str, order: &[String], dragged: &str, y: f64) -> Option<usize> {
    let selector = format!("[{attr}]");
    let nodes = list.query_selector_all(&selector).ok()?;
    let mut midpoints = Vec::with_capacity(usize::try_from(nodes.length()).unwrap_or(0));
    for i in 0..nodes.length() {
        let row = nodes.item(i)?.dyn_into::<Element>().ok()?;
        let id = row.get_attribute(attr)?;
        let rect = row.get_bounding_client_rect();
        midpoints.push((id, rect.top() + rect.height() / 2.0));
    }
    drop_position_in_order(order, &midpoints, dragged, y)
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

#[cfg(test)]
#[path = "pointer_reorder.test.rs"]
mod tests;
