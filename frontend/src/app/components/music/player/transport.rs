use super::{engine::MusicPlayerEngine, queue::format_track_time};
use crate::{
    app::components::{IconButton, NumericRangeSlider},
    i18n::use_translation,
};
use std::rc::Rc;
use web_sys::{FocusEvent, MouseEvent, PointerEvent};
use yew::prelude::*;

/// The transport buttons shared by the player bar and the now
/// playing view: previous, play and pause, next, and shuffle.
/// The wrapper class differs per surface; the optional spans
/// only collapse inside the bar.
#[derive(Properties)]
pub struct TransportButtonsProps {
    pub engine: Rc<MusicPlayerEngine>,
    pub playing: bool,
    pub shuffle: bool,
    /// Live radio shows only play and pause: a stream has no
    /// previous, next or shuffle.
    #[prop_or_default]
    pub live: bool,
    #[prop_or_default]
    pub class: Classes,
}

impl PartialEq for TransportButtonsProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.engine, &other.engine)
            && self.playing == other.playing
            && self.shuffle == other.shuffle
            && self.live == other.live
            && self.class == other.class
    }
}

#[component]
pub fn TransportButtons(props: &TransportButtonsProps) -> Html {
    let translate = use_translation();
    let engine = props.engine.clone();
    let previous = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.previous())
    };
    let toggle_play = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.toggle_play_pause())
    };
    let next = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.next())
    };
    let shuffle = props.shuffle;
    let toggle_shuffle = Callback::from(move |_: (String, MouseEvent)| engine.set_shuffle(!shuffle));
    let play_label = translate.t(if props.playing { "LABEL.MUSIC_PAUSE" } else { "LABEL.MUSIC_PLAY" });
    html! {
        <div class={classes!("tp__music-transport__controls", props.class.clone())}>
            if !props.live {
                <span class="tp__music-player-bar__optional">
                    <IconButton name="music-previous" icon="SkipPrevious" hint={translate.t("LABEL.MUSIC_PREVIOUS_TRACK")} aria_label={translate.t("LABEL.MUSIC_PREVIOUS_TRACK")} onclick={previous} />
                </span>
            }
            <IconButton name="music-play-pause" icon={if props.playing { "Pause" } else { "Play" }} hint={play_label.clone()} aria_label={play_label} onclick={toggle_play} />
            if !props.live {
                <IconButton name="music-next" icon="SkipNext" hint={translate.t("LABEL.MUSIC_NEXT_TRACK")} aria_label={translate.t("LABEL.MUSIC_NEXT_TRACK")} onclick={next} />
                <span class="tp__music-player-bar__optional">
                    <IconButton name="music-shuffle" icon="Shuffle" class={if props.shuffle { "active" } else { "" }} hint={translate.t("LABEL.MUSIC_SHUFFLE")} aria_label={translate.t("LABEL.MUSIC_SHUFFLE")} onclick={toggle_shuffle} />
                </span>
            }
        </div>
    }
}

/// The seek row shared by the bar and the now playing view: the
/// current position, the slider, and the duration. Dragging only
/// previews the position; releasing seeks.
#[derive(Properties)]
pub struct SeekBarProps {
    pub engine: Rc<MusicPlayerEngine>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub aria_value_text: String,
    /// Live radio has no position: the seek row shows a Live badge.
    #[prop_or_default]
    pub live: bool,
    #[prop_or_default]
    pub class: Classes,
}

impl PartialEq for SeekBarProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.engine, &other.engine)
            && self.position_secs == other.position_secs
            && self.duration_secs == other.duration_secs
            && self.aria_value_text == other.aria_value_text
            && self.live == other.live
            && self.class == other.class
    }
}

#[component]
pub fn SeekBar(props: &SeekBarProps) -> Html {
    let translate = use_translation();
    let engine = props.engine.clone();
    let seek = Callback::from(move |value: f64| engine.seek_to(value));
    let seek_preview = {
        let engine = props.engine.clone();
        Callback::from(move |value: f64| engine.preview_position(value))
    };
    // A drag released on its start value (or a blur mid-drag)
    // fires no change event, so the preview clears here instead.
    // A real release still seeks through the change callback.
    let clear_preview_pointer = {
        let engine = props.engine.clone();
        Callback::from(move |_: PointerEvent| engine.clear_position_preview())
    };
    let clear_preview_focus = {
        let engine = props.engine.clone();
        Callback::from(move |_: FocusEvent| engine.clear_position_preview())
    };
    let aria_text = props.aria_value_text.clone();
    if props.live {
        return html! {
            <div class={classes!("tp__music-transport__seek", props.class.clone())}>
                <span class="tp__music-transport__live-badge">{ translate.t("LABEL.MUSIC_LIVE") }</span>
            </div>
        };
    }
    html! {
        <div class={classes!("tp__music-transport__seek", props.class.clone())}>
            <span class="tp__music-transport__time">{ format_track_time(props.position_secs) }</span>
            <span class="tp__music-transport__seek-slider" onpointerup={clear_preview_pointer} onfocusout={clear_preview_focus}>
                <NumericRangeSlider
                    name="music-seek"
                    value={props.position_secs}
                    min={0.0}
                    max={props.duration_secs.max(1.0)}
                    integer={true}
                    disabled={props.duration_secs <= 0.0}
                    aria_label={translate.t("LABEL.MUSIC_SEEK")}
                    aria_valuetext={aria_text}
                    on_change={seek}
                    on_input={Some(seek_preview)}
                />
            </span>
            <span class="tp__music-transport__time">{ format_track_time(props.duration_secs) }</span>
        </div>
    }
}

/// The mute button and volume slider shared by the bar and the
/// now playing view.
#[derive(Properties)]
pub struct VolumeControlProps {
    pub engine: Rc<MusicPlayerEngine>,
    pub volume: f64,
    pub muted: bool,
    #[prop_or_default]
    pub class: Classes,
}

impl PartialEq for VolumeControlProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.engine, &other.engine)
            && self.volume == other.volume
            && self.muted == other.muted
            && self.class == other.class
    }
}

#[component]
pub fn VolumeControl(props: &VolumeControlProps) -> Html {
    let translate = use_translation();
    let engine = props.engine.clone();
    let toggle_mute = Callback::from(move |_: (String, MouseEvent)| engine.toggle_mute());
    let volume = {
        let engine = props.engine.clone();
        Callback::from(move |value: f64| engine.set_volume(value / 100.0))
    };
    let mute_label = translate.t(if props.muted { "LABEL.MUSIC_UNMUTE" } else { "LABEL.MUSIC_MUTE" });
    html! {
        <div class={classes!("tp__music-transport__volume", props.class.clone())}>
            <IconButton name="music-mute" icon={if props.muted || props.volume == 0.0 { "VolumeOff" } else { "Volume" }} hint={mute_label.clone()} aria_label={mute_label} onclick={toggle_mute} />
            <span class="tp__music-transport__volume-slider">
                <NumericRangeSlider
                    name="music-volume"
                    value={(props.volume * 100.0).round()}
                    min={0.0}
                    max={100.0}
                    integer={true}
                    aria_label={translate.t("LABEL.MUSIC_VOLUME")}
                    aria_valuetext={format!("{:.0}%", props.volume * 100.0)}
                    on_change={volume}
                />
            </span>
        </div>
    }
}
