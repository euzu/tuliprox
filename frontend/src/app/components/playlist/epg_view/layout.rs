pub(super) const TIME_BLOCK_MINS: i64 = 30;
pub(super) const DEFAULT_PIXELS_PER_MIN: f64 = 7.0; // 210px / 30min
pub(super) const MIN_PIXELS_PER_MIN: f64 = 2.0;
pub(super) const MAX_PIXELS_PER_MIN: f64 = 28.0;
/// Zoom per wheel pixel: one mouse notch (about 100 px) zooms by about 12 %.
const WHEEL_ZOOM_PER_PX: f64 = 0.0012;
/// Upper bound of the zoom change from a single wheel event.
const WHEEL_ZOOM_MAX_STEP: f64 = 1.25;
const WHEEL_LINE_PX: f64 = 16.0;
pub(super) const ZOOM_EQUALITY_TOLERANCE: f64 = 0.01;
pub(super) const FALLBACK_ROW_HEIGHT_PX: f64 = 64.0;
pub(super) const FALLBACK_HEADER_HEIGHT_PX: f64 = 40.0;

#[derive(Clone, Copy)]
pub(super) struct TimelineZoom(f64);

impl TimelineZoom {
    pub(super) fn new(pixels_per_min: f64) -> Self {
        Self(pixels_per_min.clamp(MIN_PIXELS_PER_MIN, MAX_PIXELS_PER_MIN))
    }

    pub(super) fn value(self) -> f64 { self.0 }
}

impl PartialEq for TimelineZoom {
    fn eq(&self, other: &Self) -> bool { (self.0 - other.0).abs() < ZOOM_EQUALITY_TOLERANCE }
}

/// Zoom factor for one wheel event, or `None` when the event is a horizontal scroll (or
/// empty) and should scroll natively. `delta_mode`: 0 = pixels, 1 = lines, 2 = pages.
pub(super) fn wheel_zoom_factor(delta_x: f64, delta_y: f64, delta_mode: u32, page_height: f64) -> Option<f64> {
    if delta_y == 0.0 || delta_x.abs() > delta_y.abs() {
        return None;
    }
    let delta_px = match delta_mode {
        1 => delta_y * WHEEL_LINE_PX,
        2 => delta_y * page_height,
        _ => delta_y,
    };
    Some((-delta_px * WHEEL_ZOOM_PER_PX).exp().clamp(1.0 / WHEEL_ZOOM_MAX_STEP, WHEEL_ZOOM_MAX_STEP))
}

/// Zoom anchor: the minute (relative to the window start) that stays under the pointer at
/// `viewport_x` (pointer x relative to the scroll container). It is valid for every zoom
/// level, so it survives several zoom steps before the DOM has caught up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ZoomAnchor {
    pub viewport_x: f64,
    pub minute: f64,
}

/// Minute at `viewport_x` for a scroll position. Programme content starts after the sticky
/// channel column of width `channels_width`.
pub(super) fn minute_at(scroll_left: f64, viewport_x: f64, channels_width: f64, pixels_per_min: f64) -> f64 {
    (scroll_left + viewport_x - channels_width).max(0.0) / pixels_per_min.max(f64::EPSILON)
}

/// Scroll position that puts the anchor minute under its viewport x at the given zoom.
pub(super) fn anchor_scroll_left(anchor: ZoomAnchor, channels_width: f64, pixels_per_min: f64) -> f64 {
    (anchor.minute * pixels_per_min + channels_width - anchor.viewport_x).max(0.0)
}

/// Moves an existing anchor to a new pointer position, measured at the zoom it was set for.
pub(super) fn shift_anchor(anchor: ZoomAnchor, viewport_x: f64, pixels_per_min: f64) -> ZoomAnchor {
    ZoomAnchor {
        viewport_x,
        minute: anchor.minute + (viewport_x - anchor.viewport_x) / pixels_per_min.max(f64::EPSILON),
    }
}

pub(super) fn compute_panned_scroll(start_scroll: i32, start_pointer: i32, current_pointer: i32) -> i32 {
    start_scroll - (current_pointer - start_pointer)
}

pub(super) fn min_to_px(min: i64, pixels_per_min: f64) -> i64 { (min as f64 * pixels_per_min).round() as i64 }

pub(super) const ROW_OVERSCAN: usize = 3;
/// Horizontal overscan per side, as a fraction of the visible programme width.
pub(super) const HORIZONTAL_OVERSCAN_FACTOR: f64 = 0.5;
/// Time window bounds are rounded to this many minutes, so small horizontal scrolls keep
/// the same window and do not re-render the rows.
pub(super) const MINUTE_QUANTUM: i64 = 60;

/// Rows and minutes (relative to the window start) that are rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Viewport {
    pub row_start: usize,
    pub row_end: usize,
    pub from_min: i64,
    pub to_min: i64,
}

impl Default for Viewport {
    fn default() -> Self { Self { row_start: 0, row_end: 20, from_min: 0, to_min: 240 } }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Geometry {
    pub row_height: f64,
    pub header_height: f64,
    pub channels_width: f64,
    pub pixels_per_min: f64,
    pub total_rows: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ScrollState {
    pub scroll_top: f64,
    pub scroll_left: f64,
    pub client_height: f64,
    pub client_width: f64,
}

/// Least scroll that shows the cell in `row` clear of the sticky header and channel column, as
/// `(scroll_left, scroll_top)`. `span` holds the pixels of a programme from the start of the timeline;
/// a wide one that shows a quarter of the view stays where it is. A channel cell never moves the time.
pub(super) fn reveal_cell(s: &ScrollState, g: &Geometry, row: usize, span: Option<(f64, f64)>) -> (f64, f64) {
    let row_top = row as f64 * g.row_height;
    let lowest_top = row_top + g.header_height + g.row_height - s.client_height;
    let top = s.scroll_top.max(lowest_top).min(row_top);
    let Some((start, end)) = span else { return (s.scroll_left, top) };
    let view = (s.client_width - g.channels_width).max(0.0);
    let shown = end.min(s.scroll_left + view) - start.max(s.scroll_left);
    let left = if shown >= (end - start).min(view / 4.0) {
        s.scroll_left
    } else if start < s.scroll_left {
        start
    } else {
        (end - view).min(start)
    };
    (left.max(0.0), top)
}

pub(super) fn compute_viewport(s: &ScrollState, g: &Geometry) -> Viewport {
    let row_height = g.row_height.max(1.0);
    let content_top = (s.scroll_top - g.header_height).max(0.0);
    let first = (content_top / row_height).floor() as usize;
    let last = ((content_top + s.client_height) / row_height).ceil() as usize;
    let row_start = first.saturating_sub(ROW_OVERSCAN).min(g.total_rows);
    let row_end = (last + ROW_OVERSCAN).min(g.total_rows).max(row_start);

    let ppm = g.pixels_per_min.max(f64::EPSILON);
    let visible_w = (s.client_width - g.channels_width).max(0.0);
    let overscan_w = visible_w * HORIZONTAL_OVERSCAN_FACTOR;
    let from = ((s.scroll_left - overscan_w) / ppm).floor() as i64;
    let to = ((s.scroll_left + visible_w + overscan_w) / ppm).ceil() as i64;
    let from_min = from.div_euclid(MINUTE_QUANTUM) * MINUTE_QUANTUM;
    let to_min = (to + MINUTE_QUANTUM - 1).div_euclid(MINUTE_QUANTUM) * MINUTE_QUANTUM;
    Viewport { row_start, row_end, from_min: from_min.max(0), to_min }
}

/// One key that moves the focus inside the grid. Page keys stay with the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GridKey {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

impl GridKey {
    pub(super) fn from_key_name(key: &str) -> Option<Self> {
        Some(match key {
            "ArrowLeft" => Self::Left,
            "ArrowRight" => Self::Right,
            "ArrowUp" => Self::Up,
            "ArrowDown" => Self::Down,
            "Home" => Self::Home,
            "End" => Self::End,
            _ => return None,
        })
    }
}

/// Focused cell: a programme by its index in the row, or the channel cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GridPos {
    pub row: usize,
    pub programme: Option<usize>,
}

/// Programme of `times` closest to `current`: the largest overlap wins, then the
/// smallest gap, then a programme that starts near `current`.
fn nearest_programme(times: &[(i64, i64)], current: (i64, i64)) -> usize {
    let overlap = |prog: &(i64, i64)| (prog.1.min(current.1) - prog.0.max(current.0)).max(0);
    let distance = |prog: &(i64, i64)| {
        if prog.1 <= current.0 {
            current.0 - prog.1
        } else if prog.0 >= current.1 {
            prog.0 - current.1
        } else {
            0
        }
    };
    let mut best = 0;
    for candidate in 1..times.len() {
        let (cand, held) = (&times[candidate], &times[best]);
        let better = overlap(cand) > overlap(held)
            || (overlap(cand) == overlap(held)
                && (distance(cand) < distance(held)
                    || (distance(cand) == distance(held) && cand.0 >= current.0 && held.0 < current.0)));
        if better {
            best = candidate;
        }
    }
    best
}

/// Indices of the programmes a row can draw. One outside the loaded time is cut down to nothing,
/// and so is one that ended at or before the window start 0: no viewport ever draws it.
fn drawn_programmes(times: &[(i64, i64)]) -> Vec<usize> {
    times.iter().enumerate().filter(|(_, (start, stop))| *stop > *start && *stop > 0).map(|(index, _)| index).collect()
}

/// Index of the drawn programme nearest to `time`, or `None` when the row draws none.
pub(super) fn programme_near_time(times: &[(i64, i64)], time: (i64, i64)) -> Option<usize> {
    let existing = drawn_programmes(times);
    let shown: Vec<(i64, i64)> = existing.iter().map(|&index| times[index]).collect();
    existing.get(nearest_programme(&shown, time)).copied()
}

/// Where `key` moves the focus in a grid of `rows` rows. `times` gives the `(start, stop)` minutes of
/// one row; only the rows the key touches are asked for. The focus only lands on cells that exist. From
/// the channel cell the focus enters the row at `from_min`, the first minute in view. Programmes stand from left
/// to right in every language, so Right always leads to the next one. Out-of-range positions clamp to the nearest cell.
pub(super) fn move_focus(
    rows: usize,
    times: impl Fn(usize) -> Vec<(i64, i64)>,
    pos: GridPos,
    key: GridKey,
    from_min: i64,
) -> GridPos {
    if rows == 0 {
        return pos;
    }
    let row = pos.row.min(rows - 1);
    let programmes = times(row);
    let programme = pos.programme.filter(|&index| index < programmes.len());
    let here = GridPos { row, programme };
    let existing = drawn_programmes(&programmes);
    match key {
        GridKey::Right => match programme {
            None => {
                let in_view = existing.iter().copied().find(|&index| programmes[index].1 > from_min);
                GridPos { row, programme: in_view.or_else(|| existing.last().copied()) }
            }
            Some(index) => GridPos { row, programme: existing.iter().copied().find(|&i| i > index).or(programme) },
        },
        GridKey::Left => match programme {
            None => here,
            Some(index) => GridPos { row, programme: existing.iter().copied().rev().find(|&i| i < index) },
        },
        GridKey::Home => GridPos { row, programme: existing.first().copied() },
        GridKey::End => GridPos { row, programme: existing.last().copied() },
        GridKey::Up | GridKey::Down => {
            let target = if key == GridKey::Up { row.saturating_sub(1) } else { (row + 1).min(rows - 1) };
            if target == row {
                return here;
            }
            match programme {
                None => GridPos { row: target, programme: None },
                Some(index) => {
                    let target_programmes = times(target);
                    let target_existing = drawn_programmes(&target_programmes);
                    if target_existing.is_empty() {
                        GridPos { row: target, programme: None }
                    } else {
                        let shown: Vec<(i64, i64)> = target_existing.iter().map(|&i| target_programmes[i]).collect();
                        GridPos {
                            row: target,
                            programme: Some(target_existing[nearest_programme(&shown, programmes[index])]),
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        anchor_scroll_left, compute_panned_scroll, compute_viewport, min_to_px, minute_at, move_focus,
        programme_near_time, reveal_cell, shift_anchor, wheel_zoom_factor, Geometry, GridKey, GridPos, ScrollState,
        TimelineZoom, Viewport, ZoomAnchor, MINUTE_QUANTUM, MIN_PIXELS_PER_MIN, ROW_OVERSCAN,
    };

    #[test]
    fn timeline_zoom_new_clamps_bounds() {
        assert_eq!(TimelineZoom::new(0.5).value(), 2.0);
        assert_eq!(TimelineZoom::new(999.0).value(), 28.0);
        assert_eq!(TimelineZoom::new(7.0).value(), 7.0);
    }

    #[test]
    fn anchor_keeps_minute_under_pointer_at_any_zoom() {
        // far into the EPG: day 3 under the pointer
        let (scroll, viewport_x, channels) = (30_000.0, 700.0, 300.0);
        let anchor = ZoomAnchor { viewport_x, minute: minute_at(scroll, viewport_x, channels, 7.0) };
        for zoom in [7.7, 6.3, 2.0, 28.0] {
            let next_scroll = anchor_scroll_left(anchor, channels, zoom);
            assert!((minute_at(next_scroll, viewport_x, channels, zoom) - anchor.minute).abs() < 1e-9, "zoom {zoom}");
        }
    }

    #[test]
    fn anchor_stays_valid_when_dom_lags_behind() {
        // Logged failure: zoom 14.129 -> 12.322 rendered, its scroll not yet applied, next step to
        // 9.373 computed from the stale DOM. With an anchor the stale DOM is never read.
        let (viewport_x, channels) = (990.0, 300.0);
        let anchor = ZoomAnchor { viewport_x, minute: minute_at(43_545.0, viewport_x, channels, 14.129) };
        for zoom in [12.322, 9.373, 7.129] {
            let scroll = anchor_scroll_left(anchor, channels, zoom);
            assert!((minute_at(scroll, viewport_x, channels, zoom) - anchor.minute).abs() < 1e-9);
        }
    }

    #[test]
    fn shifted_anchor_follows_pointer_without_moving_content() {
        let channels = 300.0;
        let zoom = 7.0;
        let scroll = 12_000.0;
        let anchor = ZoomAnchor { viewport_x: 500.0, minute: minute_at(scroll, 500.0, channels, zoom) };
        let moved = shift_anchor(anchor, 800.0, zoom);
        assert!((moved.minute - minute_at(scroll, 800.0, channels, zoom)).abs() < 1e-9);
        assert!((anchor_scroll_left(moved, channels, zoom) - scroll).abs() < 1e-9);
    }

    #[test]
    fn anchor_scroll_clamps_at_start() {
        let anchor = ZoomAnchor { viewport_x: 400.0, minute: 10.0 };
        assert_eq!(anchor_scroll_left(anchor, 300.0, 2.0), 0.0);
    }

    #[test]
    fn wheel_zoom_factor_direction_and_magnitude() {
        let zoom_in = wheel_zoom_factor(0.0, -100.0, 0, 800.0).expect("vertical wheel zooms");
        let zoom_out = wheel_zoom_factor(0.0, 100.0, 0, 800.0).expect("vertical wheel zooms");
        assert!(zoom_in > 1.1 && zoom_in < 1.15);
        assert!((zoom_in * zoom_out - 1.0).abs() < 1e-9);
        // small trackpad deltas give small steps
        let small = wheel_zoom_factor(0.0, -4.0, 0, 800.0).expect("vertical wheel zooms");
        assert!(small > 1.0 && small < 1.01);
    }

    #[test]
    fn wheel_zoom_factor_ignores_horizontal_and_empty_scrolls() {
        assert_eq!(wheel_zoom_factor(30.0, 0.0, 0, 800.0), None);
        assert_eq!(wheel_zoom_factor(40.0, 10.0, 0, 800.0), None);
        assert_eq!(wheel_zoom_factor(0.0, 0.0, 0, 800.0), None);
    }

    #[test]
    fn wheel_zoom_factor_normalizes_line_and_page_mode_and_caps_steps() {
        let lines = wheel_zoom_factor(0.0, -3.0, 1, 800.0).expect("line mode zooms");
        let pixels = wheel_zoom_factor(0.0, -48.0, 0, 800.0).expect("pixel mode zooms");
        assert!((lines - pixels).abs() < 1e-12);
        assert_eq!(wheel_zoom_factor(0.0, -1.0, 2, 800.0), Some(1.25));
    }

    #[test]
    fn compute_panned_scroll_moves_in_drag_direction() {
        assert_eq!(compute_panned_scroll(300, 100, 140), 260);
        assert_eq!(compute_panned_scroll(300, 100, 60), 340);
    }

    #[test]
    fn min_to_px_rounds() {
        assert_eq!(min_to_px(30, 7.0), 210);
    }

    fn scroll() -> ScrollState {
        ScrollState { scroll_top: 0.0, scroll_left: 0.0, client_height: 640.0, client_width: 1300.0 }
    }

    fn geo() -> Geometry {
        Geometry { row_height: 64.0, header_height: 40.0, channels_width: 300.0, pixels_per_min: 7.0, total_rows: 1000 }
    }

    #[test]
    fn viewport_rows_at_top() {
        let v = compute_viewport(&scroll(), &geo());
        assert_eq!((v.row_start, v.row_end), (0, 10 + ROW_OVERSCAN)); // ceil(640/64)=10
    }

    #[test]
    fn viewport_rows_account_for_header_and_clamp() {
        // max scroll = 40 header + 1000 * 64 - 640 = 63_440; content_top = 63_400 -> first row 990
        let v = compute_viewport(&ScrollState { scroll_top: 63_440.0, ..scroll() }, &geo());
        assert_eq!((v.row_start, v.row_end), (990 - ROW_OVERSCAN, 1000));
    }

    #[test]
    fn viewport_uses_given_row_height() {
        // after a resize to the mobile breakpoint (48px rows) the same scroll shows later rows
        let at = ScrollState { scroll_top: 6_440.0, ..scroll() };
        let desktop = compute_viewport(&at, &geo());
        let mobile = compute_viewport(&at, &Geometry { row_height: 48.0, ..geo() });
        assert!(mobile.row_start > desktop.row_start);
    }

    #[test]
    fn viewport_minutes_cover_visible_plus_half_screen_each_side_and_are_quantized() {
        // visible programme width = 1300-300 = 1000px = ~143 min at 7 px/min; half = ~71 min
        let v = compute_viewport(&ScrollState { scroll_left: 7.0 * 600.0, ..scroll() }, &geo());
        assert_eq!(v.from_min % MINUTE_QUANTUM, 0);
        assert_eq!(v.to_min % MINUTE_QUANTUM, 0);
        assert!(v.from_min <= 600 - 71);
        assert!(v.to_min >= 600 + 143 + 71);
        assert_eq!((v.from_min, v.to_min), (480, 840));
    }

    #[test]
    fn small_horizontal_scroll_keeps_same_viewport() {
        let a = compute_viewport(&ScrollState { scroll_left: 7.0 * 600.0, ..scroll() }, &geo());
        let b = compute_viewport(&ScrollState { scroll_left: 7.0 * 610.0, ..scroll() }, &geo());
        assert_eq!(a, b);
    }

    /// Upper bound of rendered programme boxes if every programme lasts `programme_min`.
    fn max_programmes(v: &Viewport, programme_min: i64) -> usize {
        (v.row_end - v.row_start) * ((v.to_min - v.from_min) / programme_min + 1) as usize
    }

    #[test]
    fn dom_budget_at_min_zoom() {
        let min_zoom = Geometry { pixels_per_min: MIN_PIXELS_PER_MIN, ..geo() };
        let mid = ScrollState { scroll_top: 6_440.0, scroll_left: MIN_PIXELS_PER_MIN * 3000.0, ..scroll() };
        // 1300 x 640: 16 rows x 37 programmes = 592
        assert!(max_programmes(&compute_viewport(&mid, &min_zoom), 30) <= 1000);
        // 1920 x 1080: 23 rows x 57 programmes = 1311
        let full_hd = ScrollState { client_height: 1080.0, client_width: 1920.0, ..mid };
        assert!(max_programmes(&compute_viewport(&full_hd, &min_zoom), 30) <= 1500);
    }

    #[test]
    fn a_focused_cell_is_revealed_with_the_least_scroll() {
        let grid = Geometry {
            row_height: 50.0,
            header_height: 40.0,
            channels_width: 100.0,
            pixels_per_min: 2.0,
            total_rows: 100,
        };
        // 200 px of rows and 400 px of time in view.
        let at = |scroll_left, scroll_top| ScrollState {
            scroll_top,
            scroll_left,
            client_height: 240.0,
            client_width: 500.0,
        };
        assert_eq!(reveal_cell(&at(300.0, 100.0), &grid, 3, None), (300.0, 100.0), "in view");
        assert_eq!(reveal_cell(&at(300.0, 100.0), &grid, 1, None), (300.0, 50.0), "above, behind the header");
        assert_eq!(reveal_cell(&at(300.0, 100.0), &grid, 6, None), (300.0, 150.0), "below");
        let left = |scroll_left, span| reveal_cell(&at(scroll_left, 0.0), &grid, 0, Some(span)).0;
        assert!((left(300.0, (320.0, 380.0)) - 300.0).abs() < 0.01, "in view");
        assert!((left(300.0, (200.0, 260.0)) - 200.0).abs() < 0.01, "before the view");
        assert!((left(300.0, (800.0, 860.0)) - 460.0).abs() < 0.01, "after the view, its end is shown");
        assert!((left(300.0, (0.0, 450.0)) - 300.0).abs() < 0.01, "a running programme shows enough");
        assert!((left(300.0, (690.0, 2000.0)) - 690.0).abs() < 0.01, "wider than the view, its start is shown");
    }

    fn pos(row: usize, programme: Option<usize>) -> GridPos { GridPos { row, programme } }

    fn moved(rows: &[Vec<(i64, i64)>], pos: GridPos, key: GridKey) -> GridPos {
        move_focus(rows.len(), |row| rows[row].clone(), pos, key, 0)
    }

    #[test]
    fn focus_moves_across_programmes_and_the_channel_cell() {
        let rows = vec![vec![(0, 30), (30, 60), (90, 120)]];
        assert_eq!(moved(&rows, pos(0, None), GridKey::Right), pos(0, Some(0)));
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Right), pos(0, Some(1)));
        assert_eq!(moved(&rows, pos(0, Some(1)), GridKey::Left), pos(0, Some(0)));
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Left), pos(0, None));
        assert_eq!(moved(&rows, pos(0, None), GridKey::Left), pos(0, None));
        assert_eq!(moved(&rows, pos(0, Some(2)), GridKey::Home), pos(0, Some(0)));
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::End), pos(0, Some(2)));
        assert_eq!(moved(&rows, pos(0, None), GridKey::End), pos(0, Some(2)));
        assert_eq!(moved(&rows, pos(0, Some(2)), GridKey::Right), pos(0, Some(2)));
    }

    #[test]
    fn focus_enters_a_row_at_the_first_programme_in_view() {
        let rows = [vec![(0, 30), (30, 60), (90, 120)]];
        let enter = |from_min| {
            move_focus(rows.len(), |row| rows[row].clone(), pos(0, None), GridKey::Right, from_min).programme
        };
        assert_eq!(enter(0), Some(0));
        assert_eq!(enter(30), Some(1), "a programme that ends at the edge is out of view");
        assert_eq!(enter(70), Some(2), "a gap leads to the next programme");
        assert_eq!(enter(500), Some(2), "after the last programme the last one is taken");
    }

    #[test]
    fn focus_skips_programmes_that_are_cut_down_to_nothing() {
        let rows = vec![vec![(0, 0), (0, 30), (30, 60), (90, 90)], vec![(0, 0), (90, 90)]];
        assert_eq!(moved(&rows, pos(0, None), GridKey::Right), pos(0, Some(1)));
        assert_eq!(moved(&rows, pos(0, Some(1)), GridKey::Left), pos(0, None));
        assert_eq!(moved(&rows, pos(0, Some(2)), GridKey::Right), pos(0, Some(2)));
        assert_eq!(moved(&rows, pos(0, Some(2)), GridKey::Home), pos(0, Some(1)));
        assert_eq!(moved(&rows, pos(0, None), GridKey::End), pos(0, Some(2)));
        assert_eq!(moved(&rows, pos(0, Some(1)), GridKey::Down), pos(1, None));
    }

    #[test]
    fn focus_stays_at_first_and_last_row() {
        let rows = vec![vec![(0, 30)], vec![(0, 30)]];
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Up), pos(0, Some(0)));
        assert_eq!(moved(&rows, pos(0, None), GridKey::Up), pos(0, None));
        assert_eq!(moved(&rows, pos(1, Some(0)), GridKey::Down), pos(1, Some(0)));
        assert_eq!(moved(&rows, pos(1, None), GridKey::Down), pos(1, None));
        assert_eq!(moved(&rows, pos(9, None), GridKey::Down), pos(1, None));
    }

    #[test]
    fn focus_handles_rows_without_programmes() {
        let rows = vec![vec![(0, 30), (30, 60)], vec![], vec![(10, 40)]];
        assert_eq!(moved(&rows, pos(0, Some(1)), GridKey::Down), pos(1, None));
        assert_eq!(moved(&rows, pos(1, None), GridKey::Down), pos(2, None));
        assert_eq!(moved(&rows, pos(1, None), GridKey::Right), pos(1, None));
        assert_eq!(moved(&rows, pos(1, None), GridKey::Home), pos(1, None));
        assert_eq!(moved(&rows, pos(2, None), GridKey::Right), pos(2, Some(0)));
        assert_eq!(moved(&rows, pos(2, Some(0)), GridKey::Up), pos(1, None));
        assert_eq!(moved(&[], pos(5, Some(2)), GridKey::Down), pos(5, Some(2)));
    }

    #[test]
    fn focus_matches_programmes_with_differing_times_and_gaps() {
        // Overlap wins: (150, 250) overlaps (100, 200) by 50, (0, 90) by none.
        let rows = vec![vec![(100, 200)], vec![(0, 90), (150, 250)]];
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Down), pos(1, Some(1)));
        // Largest overlap: 50 against 20.
        let rows = vec![vec![(100, 200)], vec![(0, 150), (180, 300)]];
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Down), pos(1, Some(0)));
        // Gap before: (0, 50) is 50 away, (200, 300) is 80 away.
        let rows = vec![vec![(100, 120)], vec![(0, 50), (200, 300)]];
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Down), pos(1, Some(0)));
        // Gap after: (130, 300) starts 10 past the end.
        let rows = vec![vec![(100, 120)], vec![(0, 50), (130, 300)]];
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Down), pos(1, Some(1)));
    }

    #[test]
    fn arrow_right_follows_the_next_programme_in_every_language() {
        // Programme boxes sit at growing offsets from the left in every language,
        // so Right points at the visually next programme and Left at the previous one.
        let rows = vec![vec![(0, 30), (30, 60)]];
        assert_eq!(moved(&rows, pos(0, None), GridKey::Right), pos(0, Some(0)));
        assert_eq!(moved(&rows, pos(0, None), GridKey::Left), pos(0, None));
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Right), pos(0, Some(1)));
        assert_eq!(moved(&rows, pos(0, Some(1)), GridKey::Left), pos(0, Some(0)));
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Left), pos(0, None));
    }

    #[test]
    fn focus_skips_programmes_that_ended_before_the_window() {
        // (-90, -30) ended before the window start 0, so no viewport ever draws it.
        let rows = vec![vec![(-90, -30), (-30, 30), (30, 60)]];
        assert_eq!(moved(&rows, pos(0, Some(1)), GridKey::Home), pos(0, Some(1)));
        assert_eq!(moved(&rows, pos(0, None), GridKey::Right), pos(0, Some(1)));
        assert_eq!(moved(&rows, pos(0, Some(1)), GridKey::Left), pos(0, None));
        // A row with only such programmes is entered at its channel cell.
        let rows = vec![vec![(0, 30)], vec![(-90, -30)]];
        assert_eq!(moved(&rows, pos(0, Some(0)), GridKey::Down), pos(1, None));
    }

    #[test]
    fn programme_near_time_matches_the_time_not_the_index() {
        // The programme at (30, 90) is index 1 here, not index 0 as in the row above the page border.
        let times = [(0, 30), (30, 90), (90, 120)];
        assert_eq!(programme_near_time(&times, (30, 90)), Some(1));
        assert_eq!(programme_near_time(&times, (100, 130)), Some(2));
        assert_eq!(programme_near_time(&times, (500, 540)), Some(2));
        // A row whose programmes all ended before the window has no target.
        assert_eq!(programme_near_time(&[(-90, -30)], (30, 90)), None);
        assert_eq!(programme_near_time(&[], (30, 90)), None);
    }

    #[test]
    fn grid_key_names_map_only_navigation_keys() {
        assert_eq!(GridKey::from_key_name("ArrowDown"), Some(GridKey::Down));
        assert_eq!(GridKey::from_key_name("Home"), Some(GridKey::Home));
        assert_eq!(GridKey::from_key_name("PageDown"), None);
        assert_eq!(GridKey::from_key_name(" "), None);
    }
}
