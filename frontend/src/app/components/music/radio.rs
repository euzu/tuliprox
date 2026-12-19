use super::{
    cards::{SkeletonCards, StationCard},
    music_tab::MusicPageProps,
};
use crate::{app::components::NoContent, hooks::use_service_context, i18n::use_translation};
use gloo_timers::callback::Interval;
use shared::model::MusicRadioStationDto;
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

/// Refresh cadence of the station list while the page stays open,
/// matching the player live-metadata poll.
const RADIO_REFRESH_INTERVAL_MS: u32 = 15_000;

/// Claims the single in-flight station load. A plain refresh is
/// skipped while a load runs; a retry supersedes the running load
/// by taking a newer generation.
fn claim_radio_load(in_flight: &mut Option<u64>, generation: u64, supersede: bool) -> bool {
    if in_flight.is_some() && !supersede {
        return false;
    }
    *in_flight = Some(generation);
    true
}

/// Whether a load result may still be published: it must carry
/// the current generation, so a late answer of a superseded or
/// unmounted load changes nothing.
fn radio_load_is_current(held: u64, current: u64) -> bool { held == current }

/// The radio page: every station of the user target as a large
/// card with its now playing track. The list refreshes while the
/// page is open so a station card follows track changes; a
/// refresh keeps the loaded cards on screen.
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
    let load_generation = use_mut_ref(|| 0u64);
    let load_in_flight = use_mut_ref(|| None::<u64>);

    let load_stations = {
        let stations = stations.clone();
        let failed = failed.clone();
        let music = Rc::clone(&services.music);
        let load_generation = load_generation.clone();
        let load_in_flight = load_in_flight.clone();
        Callback::from(move |clear_first: bool| {
            if !clear_first && load_in_flight.borrow().is_some() {
                return;
            }
            let generation = {
                let mut gen = load_generation.borrow_mut();
                *gen += 1;
                *gen
            };
            if !claim_radio_load(&mut load_in_flight.borrow_mut(), generation, clear_first) {
                return;
            }
            if clear_first {
                stations.set(None);
                failed.set(false);
            }
            let stations = stations.clone();
            let failed = failed.clone();
            let music = music.clone();
            let load_generation = load_generation.clone();
            let load_in_flight = load_in_flight.clone();
            spawn_local(async move {
                let result = music.get_radio().await;
                if *load_in_flight.borrow() == Some(generation) {
                    *load_in_flight.borrow_mut() = None;
                }
                if !radio_load_is_current(generation, *load_generation.borrow()) {
                    return;
                }
                match result {
                    Ok(Some(list)) => {
                        stations.set(Some(Rc::new(list)));
                        failed.set(false);
                    }
                    _ => {
                        // A failed refresh keeps the loaded cards;
                        // only a load without cards shows the
                        // retry state.
                        if clear_first {
                            failed.set(true);
                        }
                    }
                }
            });
        })
    };

    {
        let load_stations = load_stations.clone();
        let load_generation = load_generation.clone();
        let load_in_flight = load_in_flight.clone();
        use_effect_with((), move |()| {
            load_stations.emit(true);
            let interval = {
                let load_stations = load_stations.clone();
                Interval::new(RADIO_REFRESH_INTERVAL_MS, move || load_stations.emit(false))
            };
            move || {
                drop(interval);
                *load_generation.borrow_mut() += 1;
                *load_in_flight.borrow_mut() = None;
            }
        });
    }

    let on_retry = {
        let load_stations = load_stations.clone();
        Callback::from(move |()| load_stations.emit(true))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radio_refresh_skips_while_a_load_is_in_flight_but_retry_supersedes() {
        let mut in_flight = None;
        assert!(claim_radio_load(&mut in_flight, 1, false));
        assert_eq!(in_flight, Some(1));
        assert!(!claim_radio_load(&mut in_flight, 2, false), "a plain refresh must not pile onto a running load");
        assert_eq!(in_flight, Some(1));
        assert!(claim_radio_load(&mut in_flight, 3, true), "a retry supersedes the running load");
        assert_eq!(in_flight, Some(3));
    }

    #[test]
    fn radio_load_completion_only_applies_for_the_current_generation() {
        assert!(radio_load_is_current(3, 3));
        assert!(!radio_load_is_current(2, 3), "a superseded load must not publish");
        assert!(!radio_load_is_current(3, 4), "an unmounted page generation must not publish");
    }
}
