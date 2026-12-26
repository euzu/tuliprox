use super::{media, PlayRequest, WebPlayerStage};
use crate::{app::components::TextButton, hooks::use_key_down, i18n::use_translation};
use yew::prelude::*;

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerWatchingProps {
    pub request: PlayRequest,
    pub on_back: Callback<()>,
    /// Starts another title (the next episode) in place of this one.
    #[prop_or_default]
    pub on_play: Callback<PlayRequest>,
}

/// Started title covering the page underneath, with the way back.
#[component]
pub fn WebPlayerWatching(props: &WebPlayerWatchingProps) -> Html {
    let translate = use_translation();
    {
        let on_back = props.on_back.clone();
        use_key_down(props.on_back.clone(), move |event: &KeyboardEvent| {
            // In full screen Escape only leaves it; an open dialog closes itself.
            if event.key() == "Escape"
                && !event.repeat()
                && !event.default_prevented()
                && !media::is_fullscreen()
                && !media::dialog_open()
            {
                event.prevent_default();
                on_back.emit(());
            }
        });
    }
    let on_back = {
        let on_back = props.on_back.clone();
        Callback::from(move |_: String| on_back.emit(()))
    };
    let on_next = {
        let (on_play, next_episode) = (props.on_play.clone(), props.request.next_episode.clone());
        Callback::from(move |_: String| {
            if let Some(next) = &next_episode {
                on_play.emit((**next).clone());
            }
        })
    };
    html! {
        <div class="tp__web-player-page__watching">
            <div class="tp__web-player-page__title">
                <TextButton name="back" icon="Back" title={translate.t("LABEL.BACK")} autofocus={true} onclick={on_back} />
                <h2>{ &props.request.title }</h2>
                if props.request.next_episode.is_some() {
                    <TextButton
                        name="next-episode"
                        icon="SkipNext"
                        title={translate.t("LABEL.WEB_PLAYER_NEXT_EPISODE")}
                        onclick={on_next}
                    />
                }
            </div>
            <WebPlayerStage
                item={props.request.item.clone()}
                progress={props.request.progress}
                next_episode={props.request.next_episode.clone()}
                on_next_episode={props.on_play.clone()}
                on_stopped={props.on_back.clone()}
            />
        </div>
    }
}
