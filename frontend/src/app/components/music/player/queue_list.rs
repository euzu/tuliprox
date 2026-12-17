use super::{
    engine::MusicPlayerEngine,
    queue::{alt_move_target, queue_has_upcoming, QueuedTrack},
};
use crate::{
    app::components::{AppIcon, IconButton, TextButton},
    i18n::use_translation,
};
use std::rc::Rc;
use wasm_bindgen::JsCast;
use web_sys::{DragEvent, Event, HtmlElement, KeyboardEvent, MouseEvent};
use yew::prelude::*;

/// The queue list shared by the player bar panel and the up next
/// tab: click a row to play it, drag it to reorder, or focus it
/// and press Alt+ArrowUp or Alt+ArrowDown. The current row stays
/// highlighted and every row can leave the queue. Only the rows
/// under the viewport plus overscan render; the rest of the
/// list is padding, so a long queue stays cheap. Rows key by
/// server entry id; an optimistic row keys by its temporary
/// key until its creating edit remaps it.
/// Row pitch guess before the first measurement: the row
/// height plus its small gap.
const ROW_PITCH_ESTIMATE: f64 = 40.0;
/// Rows rendered past each viewport edge.
const ROW_OVERSCAN: usize = 8;
/// Viewport height guess before the first scroll reading.
const DEFAULT_VIEWPORT_HEIGHT: f64 = 480.0;

/// The row range to render for one scroll position: the rows
/// under the viewport plus overscan on both sides, clamped to
/// the list. An unknown pitch renders everything, so a list
/// that never measured still shows every row.
pub fn visible_range(
    scroll_top: f64,
    viewport_height: f64,
    row_pitch: f64,
    total: usize,
    overscan: usize,
) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    if !row_pitch.is_finite() || row_pitch <= 0.0 {
        return (0, total);
    }
    let scroll = if scroll_top.is_finite() && scroll_top > 0.0 { scroll_top } else { 0.0 };
    let viewport = if viewport_height.is_finite() && viewport_height > 0.0 { viewport_height } else { 0.0 };
    let first = ((scroll / row_pitch).floor() as usize).min(total);
    let start = first.saturating_sub(overscan);
    let visible_end = ((scroll + viewport) / row_pitch).ceil() as usize;
    let end = visible_end.saturating_add(overscan).min(total);
    (start, end.max(start))
}

/// The anchor to record for one scroll position: the window
/// offset, the key of the row under the scroll top, and that
/// row's pixel offset inside the viewport. Recording runs on
/// scroll changes only, so a window slide that prepends rows
/// never re-reads the anchor at the stale pixel position.
pub fn anchor_at(
    rows: &[QueuedTrack],
    scroll_top: f64,
    row_pitch: f64,
    queue_offset: usize,
) -> (usize, Option<String>, f64) {
    if rows.is_empty() || !row_pitch.is_finite() || row_pitch <= 0.0 {
        return (queue_offset, None, 0.0);
    }
    let first = ((scroll_top / row_pitch).floor() as usize).min(rows.len() - 1);
    (queue_offset, rows.get(first).map(queued_row_key), (scroll_top - first as f64 * row_pitch).max(0.0))
}

/// The stable key of one queue row: its server entry id, or
/// its temporary local key until the creating edit lands.
fn queued_row_key(row: &QueuedTrack) -> String {
    if row.entry_id > 0 {
        format!("e{}", row.entry_id)
    } else {
        format!("t{}", row.local_key)
    }
}

/// The scroll top that keeps an anchored row at its pixel
/// offset after the loaded window slides. `None` keeps the
/// current scroll: the window start did not move, the pitch is
/// unknown, or the anchor row left the new window.
pub fn window_shift_scroll_top(
    previous_offset: usize,
    new_offset: usize,
    row_pitch: f64,
    anchor_index_in_new: Option<usize>,
    anchor_pixel_offset: f64,
) -> Option<f64> {
    if previous_offset == new_offset || !row_pitch.is_finite() || row_pitch <= 0.0 {
        return None;
    }
    let offset = if anchor_pixel_offset.is_finite() && anchor_pixel_offset > 0.0 { anchor_pixel_offset } else { 0.0 };
    anchor_index_in_new.map(|index| index as f64 * row_pitch + offset)
}

#[derive(Properties)]
pub struct QueueListProps {
    pub engine: Rc<MusicPlayerEngine>,
    pub rows: Rc<Vec<QueuedTrack>>,
    pub queue_offset: usize,
    pub queue_total: usize,
    pub current_index: Option<usize>,
    #[prop_or_default]
    pub show_clear: bool,
    #[prop_or_default]
    pub class: Classes,
}

impl PartialEq for QueueListProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.engine, &other.engine)
            && (Rc::ptr_eq(&self.rows, &other.rows) || self.rows == other.rows)
            && self.queue_offset == other.queue_offset
            && self.queue_total == other.queue_total
            && self.current_index == other.current_index
            && self.show_clear == other.show_clear
            && self.class == other.class
    }
}

#[component]
pub fn QueueList(props: &QueueListProps) -> Html {
    let translate = use_translation();
    let engine = props.engine.clone();
    let drag_index = use_state(|| None::<usize>);
    let drag_over = use_state(|| None::<usize>);
    // Rows render through the shared snapshot without a clone;
    // only the visible slice plus overscan reaches the DOM.
    let rows = &props.rows;
    let len = rows.len();
    let scroll_top = use_state(|| 0.0f64);
    let viewport_height = use_state(|| DEFAULT_VIEWPORT_HEIGHT);
    let row_pitch = use_state(|| ROW_PITCH_ESTIMATE);
    let list_ref = use_node_ref();
    let scroll_ref = use_node_ref();
    // The row holding the viewport top in the current window,
    // with its pixel offset: the anchor a sliding window keeps
    // in place. Declared before the recording effect below so
    // a slide adjusts from the previous window's anchor.
    let anchor = use_mut_ref(|| (0usize, None::<String>, 0.0f64));
    let (visible_start, visible_end) = visible_range(*scroll_top, *viewport_height, *row_pitch, len, ROW_OVERSCAN);
    {
        let anchor = anchor.clone();
        let rows_now = props.rows.clone();
        let scroll_top_handle = scroll_top.clone();
        let row_pitch_handle = row_pitch.clone();
        let scroll_ref = scroll_ref.clone();
        let new_offset = props.queue_offset;
        use_effect_with(new_offset, move |current_offset| {
            let (previous_offset, anchor_key, pixel_offset) = anchor.borrow().clone();
            let found = anchor_key.and_then(|key| rows_now.iter().position(|row| queued_row_key(row) == key));
            if let Some(new_top) =
                window_shift_scroll_top(previous_offset, *current_offset, *row_pitch_handle, found, pixel_offset)
            {
                scroll_top_handle.set(new_top);
                if let Some(element) = scroll_ref.cast::<HtmlElement>() {
                    element.set_scroll_top(new_top as i32);
                }
            }
            || ()
        });
    }
    {
        // Record on scroll changes only. A window slide changes
        // the row count without moving the scroll top, and
        // re-reading the anchor then would name the wrong row
        // at the stale pixel position.
        let anchor = anchor.clone();
        let rows_now = props.rows.clone();
        let scroll_top_handle = scroll_top.clone();
        let row_pitch_handle = row_pitch.clone();
        let recorded_offset = props.queue_offset;
        use_effect_with(*scroll_top, move |_| {
            let top = *scroll_top_handle;
            *anchor.borrow_mut() = anchor_at(&rows_now, top, *row_pitch_handle, recorded_offset);
            || ()
        });
    }
    {
        let list_ref = list_ref.clone();
        let row_pitch = row_pitch.clone();
        use_effect_with((visible_start, visible_end, len), move |_| {
            if let Some(list) = list_ref.cast::<HtmlElement>() {
                let children = list.children();
                if children.length() >= 2 {
                    let first = children.item(0).and_then(|node| node.dyn_into::<HtmlElement>().ok());
                    let second = children.item(1).and_then(|node| node.dyn_into::<HtmlElement>().ok());
                    if let (Some(first), Some(second)) = (first, second) {
                        let measured = f64::from(second.offset_top() - first.offset_top());
                        if measured > 0.0 && (measured - *row_pitch).abs() > 0.5 {
                            row_pitch.set(measured);
                        }
                    }
                }
            }
            || ()
        });
    }
    let current_index = props.current_index;
    let has_upcoming = queue_has_upcoming(props.queue_offset, current_index, props.queue_total);

    let clear = {
        let engine = engine.clone();
        Callback::from(move |_: String| engine.clear_upcoming())
    };

    if rows.is_empty() {
        return html! {
            <div class={classes!("tp__music-queue-list", props.class.clone())}>
                <span>{ translate.t("LABEL.MUSIC_QUEUE_EMPTY") }</span>
            </div>
        };
    }

    let on_scroll = {
        let engine = engine.clone();
        let scroll_top = scroll_top.clone();
        let viewport_height = viewport_height.clone();
        Callback::from(move |event: Event| {
            let Some(el) = event.target().and_then(|target| target.dyn_into::<HtmlElement>().ok()) else { return };
            scroll_top.set(f64::from(el.scroll_top()));
            viewport_height.set(f64::from(el.client_height()));
            let at_bottom = el.scroll_top() + el.client_height() >= el.scroll_height() - 24;
            let at_top = el.scroll_top() <= 24;
            if at_bottom {
                engine.load_queue_down();
            } else if at_top {
                engine.load_queue_up();
            }
        })
    };
    let title = translate.t("LABEL.MUSIC_QUEUE");
    let visible_rows = rows.get(visible_start..visible_end).unwrap_or(&[]);
    let list_style = format!(
        "padding-top: {}px; padding-bottom: {}px;",
        visible_start as f64 * *row_pitch,
        (len - visible_end) as f64 * *row_pitch
    );
    html! {
        <div ref={scroll_ref.clone()} class={classes!("tp__music-queue-list", props.class.clone())} onscroll={on_scroll}>
            <div class="tp__music-queue-list__header">
                <span class="tp__music-queue-list__title">{ title }</span>
                if props.show_clear {
                    <TextButton
                        name="queue-clear-upcoming"
                        class="secondary tp__music-queue-list__clear"
                        title={translate.t("LABEL.MUSIC_CLEAR_UPCOMING")}
                        disabled={!has_upcoming}
                        onclick={clear}
                    />
                }
            </div>
            <p class="tp__music-queue-list__hint">{ translate.t("LABEL.MUSIC_QUEUE_REORDER_HINT") }</p>
            <ul ref={list_ref.clone()} class="tp__music-queue-list__rows" style={list_style}>
                { for visible_rows.iter().enumerate().map(|(offset, row)| {
                    let index = visible_start + offset;
                    let track = &row.track;
                    let row_key = queued_row_key(row);
                    let engine = engine.clone();
                    let drag_index = drag_index.clone();
                    let drag_over = drag_over.clone();
                    let is_current = current_index == Some(index);
                    let is_drag_over = *drag_over == Some(index);
                    let label = match track.artist.as_deref() {
                        Some(artist) if !artist.is_empty() => format!("{} - {}", track.title, artist),
                        _ => track.title.clone(),
                    };
                    let remove_label = format!("{}: {}", translate.t("LABEL.MUSIC_REMOVE_FROM_QUEUE"), label);
                    let row_label = format!("{}, {}", label, translate.t("LABEL.MUSIC_QUEUE"));
                    let on_drag_start = {
                        let drag_index = drag_index.clone();
                        Callback::from(move |event: DragEvent| {
                            // No prevent_default here: cancelling
                            // dragstart aborts the whole drag. The
                            // row index rides along as drag data.
                            if let Some(transfer) = event.data_transfer() {
                                let _ = transfer.set_data("text/plain", &index.to_string());
                            }
                            drag_index.set(Some(index));
                        })
                    };
                    let on_drag_over = {
                        let drag_over = drag_over.clone();
                        Callback::from(move |event: DragEvent| {
                            event.prevent_default();
                            drag_over.set(Some(index));
                        })
                    };
                    let on_drop = {
                        let engine = engine.clone();
                        let drag_index = drag_index.clone();
                        let drag_over = drag_over.clone();
                        Callback::from(move |event: DragEvent| {
                            event.prevent_default();
                            if let Some(from) = *drag_index {
                                engine.move_in_queue(from, index);
                            }
                            drag_index.set(None);
                            drag_over.set(None);
                        })
                    };
                    let on_drag_end = {
                        let drag_index = drag_index.clone();
                        let drag_over = drag_over.clone();
                        Callback::from(move |event: DragEvent| {
                            event.prevent_default();
                            drag_index.set(None);
                            drag_over.set(None);
                        })
                    };
                    let on_key_down = {
                        let engine = engine.clone();
                        Callback::from(move |event: KeyboardEvent| {
                            if let Some(target) = alt_move_target(index, &event.key(), event.alt_key(), len) {
                                event.prevent_default();
                                engine.move_in_queue(index, target);
                            }
                        })
                    };
                    let on_remove = {
                        let engine = engine.clone();
                        Callback::from(move |_: (String, MouseEvent)| engine.remove_from_queue(index))
                    };
                    html! {
                        <li
                            key={row_key}
                            class={classes!(
                                is_current.then_some("tp__music-queue-list__row--current"),
                                is_drag_over.then_some("tp__music-queue-list__row--drag-over"),
                            )}
                            draggable="true"
                            tabindex="0"
                            aria_label={row_label}
                            aria-current={if is_current { "true" } else { "false" }}
                            aria-grabbed={(*drag_index == Some(index)).to_string()}
                            ondragstart={on_drag_start}
                            ondragover={on_drag_over}
                            ondrop={on_drop}
                            ondragend={on_drag_end}
                            onkeydown={on_key_down}
                        >
                            <span class="tp__music-queue-list__grip" aria-hidden="true"><AppIcon name="DragHandle" /></span>
                            <TextButton
                                name={index.to_string()}
                                title={label.clone()}
                                aria_label={label}
                                onclick={Callback::from(move |name: String| {
                                    if let Ok(index) = name.parse::<usize>() {
                                        engine.play_at(index);
                                    }
                                })}
                            />
                            <IconButton name={format!("queue-remove-{index}")} icon="Delete" hint={remove_label.clone()} aria_label={remove_label} onclick={on_remove} />
                        </li>
                    }
                }) }
            </ul>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_range_covers_the_viewport_plus_overscan() {
        assert_eq!(visible_range(0.0, 400.0, 40.0, 100, 5), (0, 15), "the top shows ten rows plus overscan");
        assert_eq!(visible_range(400.0, 400.0, 40.0, 100, 5), (5, 25), "one viewport down shifts by ten rows");
        assert_eq!(visible_range(410.0, 400.0, 40.0, 100, 5), (5, 26), "a partial row counts as visible");
        assert_eq!(visible_range(0.0, 400.0, 40.0, 8, 5), (0, 8), "a short list clamps to its length");
        assert_eq!(visible_range(0.0, 400.0, 40.0, 0, 5), (0, 0));
        assert_eq!(visible_range(100_000.0, 400.0, 40.0, 50, 5), (45, 50), "scrolled past the end ends at the tail");
        assert_eq!(visible_range(0.0, 0.0, 10.0, 100, 3), (0, 3), "an unmeasured viewport renders overscan only");
        assert_eq!(visible_range(0.0, 400.0, 0.0, 7, 5), (0, 7), "an unknown pitch renders everything");
        assert_eq!(visible_range(-50.0, 400.0, 40.0, 100, 5), (0, 15), "a negative scroll reads as the top");
        assert_eq!(visible_range(f64::NAN, 400.0, 40.0, 100, 5), (0, 15));
    }

    #[test]
    fn anchor_at_names_the_row_under_the_scroll_top() {
        let rows: Vec<QueuedTrack> = (1..=5)
            .map(|entry_id| QueuedTrack {
                entry_id,
                local_key: 0,
                track: shared::model::MusicTrackDto {
                    id: format!("t{entry_id}"),
                    title: "T".to_string(),
                    artist: None,
                    album: None,
                    album_id: None,
                    artist_id: None,
                    duration_secs: None,
                    track_no: None,
                    disc_no: None,
                    year: None,
                    genre: None,
                    starred: false,
                    rating: 0,
                    play_count: 0,
                    cover_id: None,
                    suffix: None,
                    content_type: None,
                    bitrate: None,
                    cover_url: None,
                },
            })
            .collect();
        assert_eq!(anchor_at(&rows, 85.0, 40.0, 10), (10, Some("e3".to_string()), 5.0));
        assert_eq!(anchor_at(&rows, 0.0, 40.0, 0), (0, Some("e1".to_string()), 0.0));
        assert_eq!(anchor_at(&rows, 85.0, 0.0, 10), (10, None, 0.0), "an unknown pitch records no anchor row");
        assert_eq!(anchor_at(&[], 85.0, 40.0, 3), (3, None, 0.0), "an empty window records no anchor row");
    }

    #[test]
    fn a_sliding_window_keeps_the_anchor_row_at_the_same_offset() {
        assert_eq!(
            window_shift_scroll_top(0, 0, 40.0, Some(5), 12.0),
            None,
            "an append that keeps the start never moves"
        );
        assert_eq!(
            window_shift_scroll_top(0, 100, 40.0, Some(5), 12.0),
            Some(212.0),
            "the anchor row keeps its pixel offset in the new window"
        );
        assert_eq!(window_shift_scroll_top(100, 0, 40.0, Some(105), 0.0), Some(4200.0), "sliding up anchors too");
        assert_eq!(window_shift_scroll_top(0, 100, 40.0, None, 12.0), None, "a dropped anchor leaves the scroll alone");
        assert_eq!(window_shift_scroll_top(0, 100, 0.0, Some(5), 12.0), None, "an unknown pitch never moves");
        assert_eq!(window_shift_scroll_top(0, 100, f64::NAN, Some(5), 12.0), None);
    }
}
