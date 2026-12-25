use super::{
    super::{PlayRequest, WebPlayerWatching},
    RecordingsView,
};
use yew::prelude::*;

/// Recordings of the web player. A started one covers the list, which keeps its place underneath.
#[component]
pub fn WebPlayerRecordings() -> Html {
    let playing = use_state(|| None::<PlayRequest>);
    let on_play = {
        let playing = playing.setter();
        use_callback((), move |request, ()| playing.set(Some(request)))
    };
    let on_back = {
        let playing = playing.setter();
        use_callback((), move |(), ()| playing.set(None))
    };
    html! {
        <div class="tp__web-player-page">
            <div class="tp__web-player-page__catalog" hidden={playing.is_some()}>
                <RecordingsView {on_play} covered={playing.is_some()} />
            </div>
            if let Some(request) = &*playing {
                <WebPlayerWatching request={request.clone()} {on_back} />
            }
        </div>
    }
}
