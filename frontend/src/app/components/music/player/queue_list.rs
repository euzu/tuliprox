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
/// highlighted and every row can leave the queue. Rows key by
/// server entry id; an optimistic row keys by its temporary
/// key until its creating edit remaps it.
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
    let rows = (*props.rows).clone();
    let len = rows.len();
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
        Callback::from(move |event: Event| {
            let Some(el) = event.target().and_then(|target| target.dyn_into::<HtmlElement>().ok()) else { return };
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
    html! {
        <div class={classes!("tp__music-queue-list", props.class.clone())} onscroll={on_scroll}>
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
            <ul class="tp__music-queue-list__rows">
                { for rows.iter().enumerate().map(|(index, row)| {
                    let track = &row.track;
                    let row_key = if row.entry_id > 0 {
                        format!("e{}", row.entry_id)
                    } else {
                        format!("t{}", row.local_key)
                    };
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
                            event.prevent_default();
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
