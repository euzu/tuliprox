use super::{
    cards::{SkeletonCards, StationCard},
    music_tab::MusicPageProps,
};
use crate::{app::components::NoContent, hooks::use_service_context, i18n::use_translation};
use shared::model::MusicRadioStationDto;
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

/// The radio page: every station of the user target as a large
/// card with its now playing track.
#[derive(Properties, PartialEq)]
pub struct RadioPageProps {
    pub page_props: MusicPageProps,
}

#[component]
pub fn RadioPage(props: &RadioPageProps) -> Html {
    let _ = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let stations = use_state(|| None::<Rc<Vec<MusicRadioStationDto>>>);
    let failed = use_state(|| false);
    let retry = use_state(|| 0u32);

    {
        let stations = stations.clone();
        let failed = failed.clone();
        let music = Rc::clone(&services.music);
        use_effect_with(*retry, move |_| {
            stations.set(None);
            failed.set(false);
            spawn_local(async move {
                match music.get_radio().await {
                    Ok(Some(list)) => stations.set(Some(Rc::new(list))),
                    _ => failed.set(true),
                }
            });
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };

    let Some(stations) = (*stations).clone() else {
        if *failed {
            return html! {
                <NoContent
                    icon="Music"
                    text={translate.t("LABEL.MUSIC_LOAD_FAILED")}
                    hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    onaction={on_retry}
                />
            };
        }
        return html! {
            <div class="tp__music-tab__page">
                <p class="tp__music-tab__loading-hint">{ translate.t("LABEL.MUSIC_LOADING") }</p>
                <SkeletonCards count={4} />
            </div>
        };
    };

    if stations.is_empty() {
        return html! {
            <div class="tp__music-tab__page">
                <NoContent
                    icon="Music"
                    text={translate.t("LABEL.MUSIC_RADIO_EMPTY")}
                    hint={translate.t("LABEL.MUSIC_RADIO_EMPTY_HINT")}
                />
            </div>
        };
    }

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__station-grid">
                { for stations.iter().map(|station| html! {
                    <StationCard station={station.clone()} large={true} />
                }) }
            </div>
        </div>
    }
}
