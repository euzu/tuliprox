use super::{PlayRequest, TitlesView, WebPlayerWatching};
use crate::services::TitleKind;
use yew::prelude::*;

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerTitlesProps {
    pub kind: TitleKind,
    /// Title whose details open first, by virtual id alone.
    #[prop_or_default]
    pub open_virtual_id: Option<u32>,
}

/// Movies or series of the web player. A started title covers the catalog, which keeps its place underneath.
#[component]
pub fn WebPlayerTitles(props: &WebPlayerTitlesProps) -> Html {
    let playing = use_state(|| None::<PlayRequest>);
    let progress_refresh_tick = use_state(|| 0u64);
    let on_play = {
        let playing = playing.setter();
        use_callback((), move |request, ()| playing.set(Some(request)))
    };
    let on_back = {
        let (playing, refresh_tick) = (playing.setter(), progress_refresh_tick.clone());
        Callback::from(move |()| {
            playing.set(None);
            refresh_tick.set((*refresh_tick).wrapping_add(1));
        })
    };
    html! {
        <div class="tp__web-player-page">
            <div class="tp__web-player-page__catalog" hidden={playing.is_some()}>
                <TitlesView
                    kind={props.kind}
                    on_play={on_play.clone()}
                    open_virtual_id={props.open_virtual_id}
                    progress_refresh_tick={*progress_refresh_tick}
                    covered={playing.is_some()}
                />
            </div>
            if let Some(request) = &*playing {
                <WebPlayerWatching request={request.clone()} {on_back} on_play={on_play.clone()} />
            }
        </div>
    }
}
