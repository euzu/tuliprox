use super::{PlayRequest, TitlesView, WebPlayerStage};
use crate::{app::components::TextButton, i18n::use_translation, services::TitleKind};
use yew::prelude::*;

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerTitlesProps {
    pub kind: TitleKind,
}

/// Movies or series of the web player. A started title covers the catalog, which keeps its place underneath.
#[component]
pub fn WebPlayerTitles(props: &WebPlayerTitlesProps) -> Html {
    let translate = use_translation();
    let playing = use_state(|| None::<PlayRequest>);
    let on_play = {
        let playing = playing.setter();
        use_callback((), move |request, ()| playing.set(Some(request)))
    };
    let on_back = {
        let playing = playing.setter();
        Callback::from(move |_| playing.set(None))
    };
    html! {
        <div class="tp__web-player-page">
            <div class="tp__web-player-page__catalog" hidden={playing.is_some()}>
                <TitlesView kind={props.kind} {on_play} />
            </div>
            if let Some(request) = &*playing {
                <div class="tp__web-player-page__watching">
                    <div class="tp__web-player-page__title">
                        <TextButton name="back" icon="Back" title={translate.t("LABEL.BACK")} autofocus={true} onclick={on_back} />
                        <h2>{ &request.title }</h2>
                    </div>
                    <WebPlayerStage virtual_id={request.virtual_id} />
                </div>
            }
        </div>
    }
}
