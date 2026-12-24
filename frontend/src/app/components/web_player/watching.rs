use super::{PlayRequest, WebPlayerStage};
use crate::{app::components::TextButton, hooks::use_key_down, i18n::use_translation};
use yew::prelude::*;

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerWatchingProps {
    pub request: PlayRequest,
    pub on_back: Callback<()>,
}

/// Started title covering the page underneath, with the way back.
#[component]
pub fn WebPlayerWatching(props: &WebPlayerWatchingProps) -> Html {
    let translate = use_translation();
    {
        let on_back = props.on_back.clone();
        use_key_down(props.on_back.clone(), move |event: &KeyboardEvent| {
            if event.key() == "Escape" && !event.default_prevented() {
                event.prevent_default();
                on_back.emit(());
            }
        });
    }
    let on_back = {
        let on_back = props.on_back.clone();
        Callback::from(move |_: String| on_back.emit(()))
    };
    html! {
        <div class="tp__web-player-page__watching">
            <div class="tp__web-player-page__title">
                <TextButton name="back" icon="Back" title={translate.t("LABEL.BACK")} autofocus={true} onclick={on_back} />
                <h2>{ &props.request.title }</h2>
            </div>
            <WebPlayerStage virtual_id={props.request.virtual_id} progress={props.request.progress} />
        </div>
    }
}
