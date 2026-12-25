use super::{media, progress::format_playback_time};
use crate::{app::components::NumericRangeSlider, i18n::use_translation};
use gloo_timers::callback::Interval;
use shared::model::WebPlayerPartDto;
use yew::prelude::*;

const REFRESH_INTERVAL_MS: u32 = 1000;

fn whole_secs(value: f64) -> u32 { value.clamp(0.0, f64::from(u32::MAX)) as u32 }

#[derive(Properties, Clone, PartialEq)]
pub(super) struct PositionBarProps {
    pub position_secs: u32,
    /// Without a length only the time is shown.
    pub length_secs: Option<u32>,
    pub on_seek: Callback<u32>,
}

/// The position in a stream the browser knows only a part of. Dragging shows the time, letting go jumps there.
#[component]
pub(super) fn PositionBar(props: &PositionBarProps) -> Html {
    let translate = use_translation();
    // Position under the finger while the bar is dragged.
    let preview = use_state_eq(|| None::<u32>);
    let on_change = {
        let preview = preview.setter();
        props.on_seek.reform(move |secs: f64| {
            preview.set(None);
            whole_secs(secs)
        })
    };
    let on_input = {
        let preview = preview.setter();
        Callback::from(move |secs: f64| preview.set(Some(whole_secs(secs))))
    };
    // A bar released where it was picked up reports no change.
    let on_release = {
        let preview = preview.setter();
        Callback::from(move |_: PointerEvent| preview.set(None))
    };
    let on_blur = {
        let preview = preview.setter();
        Callback::from(move |_: FocusEvent| preview.set(None))
    };
    let shown_secs = preview.unwrap_or(props.position_secs);
    let shown = format_playback_time(shown_secs);
    html! {
        <div class="tp__web-player-position">
            <span class="tp__web-player-position__time">{ &shown }</span>
            if let Some(length_secs) = props.length_secs {
                <span class="tp__web-player-position__bar" onpointerup={on_release} onfocusout={on_blur}>
                    <NumericRangeSlider
                        name="player-position"
                        value={f64::from(shown_secs)}
                        min={0.0}
                        max={f64::from(length_secs)}
                        integer={true}
                        aria_label={translate.t("LABEL.WEB_PLAYER_POSITION")}
                        aria_valuetext={format!("{shown} / {}", format_playback_time(length_secs))}
                        on_change={on_change}
                        on_input={Some(on_input)}
                    />
                </span>
                <span class="tp__web-player-position__time">{ format_playback_time(length_secs) }</span>
            }
        </div>
    }
}

#[derive(Properties, Clone, PartialEq)]
pub(super) struct FilmBarProps {
    pub part: WebPlayerPartDto,
    pub video: NodeRef,
    pub on_seek: Callback<u32>,
}

/// The position in a film that arrives in parts. It asks the video itself, so the page around is not drawn every second.
#[component]
pub(super) fn FilmBar(props: &FilmBarProps) -> Html {
    let position = use_state_eq(|| props.part.offset_secs);
    {
        let (position, video) = (position.setter(), props.video.clone());
        use_effect_with(props.part, move |part| {
            let offset_secs = part.offset_secs;
            position.set(offset_secs);
            let interval = Interval::new(REFRESH_INTERVAL_MS, move || {
                if let Some(video) = video.cast::<web_sys::Element>() {
                    position.set(offset_secs.saturating_add(media::position(&video)));
                }
            });
            move || drop(interval)
        });
    }
    let on_seek = {
        let position = position.setter();
        props.on_seek.reform(move |secs: u32| {
            position.set(secs);
            secs
        })
    };
    let length_secs = props.part.duration_secs;
    let position_secs = length_secs.map_or(*position, |length| length.min(*position));
    html! { <PositionBar {position_secs} {length_secs} {on_seek} /> }
}
