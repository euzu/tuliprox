use super::model::{HomeAction, HomeCardEntry};
use crate::app::components::AppIcon;
use std::rc::Rc;
use yew::prelude::*;

#[derive(Properties, Clone)]
pub struct HomeCardProps {
    pub entry: Rc<HomeCardEntry>,
    pub index: usize,
    pub on_activate: Callback<HomeAction>,
    pub on_keydown: Callback<(usize, KeyboardEvent)>,
}

impl PartialEq for HomeCardProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.entry, &other.entry)
            && self.index == other.index
            && self.on_activate == other.on_activate
            && self.on_keydown == other.on_keydown
    }
}

/// One home card. It only redraws when its own entry or callbacks change.
#[component]
pub fn HomeCard(props: &HomeCardProps) -> Html {
    let broken = use_state(|| false);
    {
        let broken = broken.clone();
        use_effect_with(props.entry.data.image_url.clone(), move |_| {
            broken.set(false);
            || ()
        });
    }

    let data = &props.entry.data;
    let label =
        data.subtitle.as_ref().map_or_else(|| data.title.clone(), |subtitle| format!("{}, {subtitle}", data.title));
    let onclick = {
        let on_activate = props.on_activate.clone();
        let action = props.entry.action.clone();
        Callback::from(move |_: MouseEvent| on_activate.emit(action.clone()))
    };
    let onkeydown = {
        let on_keydown = props.on_keydown.clone();
        let index = props.index;
        Callback::from(move |event: KeyboardEvent| on_keydown.emit((index, event)))
    };
    let onerror = {
        let broken = broken.clone();
        Callback::from(move |_: Event| broken.set(true))
    };

    let image_class = if data.landscape {
        if data.channel {
            "tp__web-player-home__image tp__web-player-home__image--landscape tp__web-player-home__image--channel"
        } else {
            "tp__web-player-home__image tp__web-player-home__image--landscape"
        }
    } else {
        "tp__web-player-home__image"
    };
    let fallback = if data.channel {
        html! { <AppIcon name="Live" /> }
    } else {
        html! { <AppIcon name="Movie" /> }
    };

    let card_class = if data.landscape {
        "tp__web-player-home__card tp__web-player-home__card--landscape"
    } else {
        "tp__web-player-home__card"
    };

    html! {
        <button
            type="button"
            class={card_class}
            aria-label={label}
            {onclick}
            {onkeydown}
        >
            <div class={image_class}>
                if let Some(url) = data.image_url.as_deref().filter(|_| !*broken) {
                    <img src={url.to_string()} alt="" loading="lazy" decoding="async" {onerror} />
                } else {
                    <div class="tp__web-player-home__fallback" aria-hidden="true">{ fallback }</div>
                }
                if let Some(percent) = data.progress_percent {
                    <div class="tp__web-player-home__progress" aria-hidden="true">
                        <div class="tp__web-player-home__progress-fill" style={format!("width:{percent}%")} />
                    </div>
                }
            </div>
            <span class="tp__web-player-home__card-title" aria-hidden="true">{ &data.title }</span>
            if let Some(subtitle) = data.subtitle.as_deref() {
                <span class="tp__web-player-home__card-subtitle" aria-hidden="true">{ subtitle }</span>
            }
        </button>
    }
}
