use super::{
    layout::min_to_px,
    model::{visible_programme_range, EpgGridChannel},
};
use crate::{
    app::components::{web_player::is_playable_past, AppIcon, IconButton},
    i18n::use_translation,
};
use std::rc::Rc;
use web_sys::MouseEvent;
use yew::{classes, component, html, AttrValue, Callback, Html, Properties};

/// Offset of the record button's left edge from the programme's right edge:
/// 4px box border, 2px gap, 18px button.
const RECORD_BUTTON_RIGHT_INSET: i64 = 24;
/// Smallest offset of the record button from the programme's left edge, so it
/// never starts before the programme it records.
const RECORD_BUTTON_LEFT_INSET: i64 = 4;

/// Element id of the channel cell of a row. The channels stand in a column of their own, so the row points at it.
pub(super) fn channel_cell_id(row: usize) -> String { format!("epg-channel-{row}") }

#[derive(Properties)]
pub(super) struct EpgRowProps {
    pub channel: Rc<EpgGridChannel>,
    pub from_min: i64,
    pub to_min: i64,
    pub pixels_per_min: f64,
    /// Current minute relative to the window start.
    pub now_min: i64,
    pub row_style: AttrValue,
    pub can_record: bool,
    /// `(channel key, programme index)`
    pub on_record: Callback<(usize, usize)>,
    /// `(channel key, Some(programme index))`: the programme the user clicked.
    pub on_focus: Callback<(usize, Option<usize>)>,
    /// `(channel key, programme index)` of a playable past programme; `None` marks nothing.
    pub on_archive: Option<Callback<(usize, usize)>>,
    /// Current minute as unix seconds; the playable rule reads it.
    pub now_ts: i64,
    /// Position of this row in the visible list, for the grid keyboard data.
    pub row_index: usize,
    /// Programme holding the roving tabindex 0 of this row, if any.
    pub tabbable_programme: Option<usize>,
    /// `(channel key, Some(programme index))`: the cell the focus follows.
    pub on_cell_pressed: Callback<(usize, Option<usize>)>,
}

impl PartialEq for EpgRowProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.channel, &other.channel)
            && self.from_min == other.from_min
            && self.to_min == other.to_min
            && self.pixels_per_min.to_bits() == other.pixels_per_min.to_bits()
            && self.now_min == other.now_min
            && self.row_style == other.row_style
            && self.can_record == other.can_record
            && self.on_record == other.on_record
            && self.on_focus == other.on_focus
            && self.on_archive == other.on_archive
            && self.now_ts == other.now_ts
            && self.row_index == other.row_index
            && self.tabbable_programme == other.tabbable_programme
            && self.on_cell_pressed == other.on_cell_pressed
    }
}

#[component]
pub(super) fn EpgRow(props: &EpgRowProps) -> Html {
    let translate = use_translation();
    let channel = &props.channel;
    let ppm = props.pixels_per_min;
    let programmes = visible_programme_range(channel, props.from_min, props.to_min)
        .filter(|&idx| channel.programmes[idx].right_min > props.from_min)
        .map(|idx| {
            let programme = &channel.programmes[idx];
            let left = min_to_px(programme.left_min, ppm);
            let right = min_to_px(programme.right_min, ppm);
            let width = (right - left).max(0);
            let is_active = programme.left_min <= props.now_min && props.now_min < programme.right_min;
            let is_past = programme.right_min <= props.now_min;
            // The record button sits beside the programme box rather than inside it: the box
            // clips its content, which hid the button on every programme narrower than the button.
            let record_button = if props.can_record && !is_past {
                let on_record = props.on_record.clone();
                let key = channel.key;
                let button_left = (right - RECORD_BUTTON_RIGHT_INSET).max(left + RECORD_BUTTON_LEFT_INSET);
                html! {
                    <div class="tp__epg__program-record" style={format!("left:{button_left}px")}
                        onmousedown={Callback::from(|e: MouseEvent| e.stop_propagation())}>
                        <IconButton
                            name="program_record"
                            icon="DVR"
                            class="tp__epg__program-menu"
                            onclick={Callback::from(move |_: (String, MouseEvent)| on_record.emit((key, idx)))}
                        />
                    </div>
                }
            } else {
                html! {}
            };
            let on_focus = props.on_focus.clone();
            let on_archive = props.on_archive.clone();
            let on_cell_pressed = props.on_cell_pressed.clone();
            let focus_key = channel.key;
            let tabindex = if props.tabbable_programme == Some(idx) { 0 } else { -1 };
            let playable = on_archive.is_some()
                && is_playable_past(
                    channel.has_catchup,
                    channel.catchup_days,
                    programme.start,
                    programme.stop,
                    props.now_ts,
                );
            let accessible_name = if playable {
                format!(
                    "{}, {}, {}",
                    programme.title,
                    programme.time_label,
                    translate.t("LABEL.WEB_PLAYER_PLAY_ARCHIVE")
                )
            } else {
                format!("{}, {}", programme.title, programme.time_label)
            };
            let row_index = props.row_index;
            html! {
                <>
                <div class={classes!("tp__epg__program", is_active.then_some("tp__epg__program-active"))}
                     style={format!("left:{left}px;width:{width}px")} title={programme.title.to_string()}
                     tabindex={tabindex.to_string()} role="gridcell" aria-label={accessible_name}
                     aria-rowindex={(row_index + 1).to_string()} aria-colindex={(idx + 2).to_string()}
                     data-epg-row={row_index.to_string()} data-epg-prog={idx.to_string()}
                     onclick={Callback::from(move |_: MouseEvent| {
                         on_cell_pressed.emit((focus_key, Some(idx)));
                         if playable {
                             if let Some(on_archive) = &on_archive {
                                 on_archive.emit((focus_key, idx));
                             }
                         } else {
                             on_focus.emit((focus_key, Some(idx)));
                         }
                     })}>
                    <div class="tp__epg__program-time">{ &*programme.time_label }</div>
                    <div class="tp__epg__program-title">
                        if playable {
                            <span class="tp__epg__program-archive" aria-hidden="true"><AppIcon name="Play" /></span>
                        }
                        <span class="tp__epg__program-title-text">{ &*programme.title }</span>
                    </div>
                </div>
                { record_button }
                </>
            }
        });
    html! {
        <div class="tp__epg__channel-programs" style={props.row_style.clone()} role="row"
             aria-rowindex={(props.row_index + 1).to_string()} aria-owns={channel_cell_id(props.row_index)}>{ for programmes }</div>
    }
}
