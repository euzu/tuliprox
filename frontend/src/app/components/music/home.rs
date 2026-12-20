use super::{
    cards::{AlbumCard, ShelfHeading, SkeletonRows, StationCard, TrackGrid},
    menus::{reconcile_star_overrides_at, use_star_overrides},
    model::{home_has_history, home_has_music},
    music_tab::MusicPageProps,
};
use crate::{
    app::components::{NoContent, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::{MusicHomeDto, MusicRadioStationDto};
use std::{cell::RefCell, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

/// Whether the home page can render: the home payload loaded, or
/// the radio stations arrived on their own call. A failed or
/// pending home call must not hide loaded stations.
fn home_page_ready(home_loaded: bool, has_stations: bool) -> bool { home_loaded || has_stations }

/// Whether the home error and its retry action render: the home
/// call failed and no payload replaced it. Stations may still
/// render beside the retry.
fn home_retry_visible(failed: bool, home_loaded: bool) -> bool { failed && !home_loaded }

/// The music home page: the ranked shelves of one home call.
/// Quick picks and forgotten favourites are song grids, listen
/// again and recently added are album card scrollers, and the
/// genres are chips into their genre pages.
#[derive(Properties, PartialEq)]
pub struct HomePageProps {
    pub page_props: MusicPageProps,
}

#[component]
pub fn HomePage(props: &HomePageProps) -> Html {
    let props = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let home = use_state(|| None::<Rc<MusicHomeDto>>);
    let stations = use_state(Vec::<MusicRadioStationDto>::new);
    let failed = use_state(|| false);
    let retry = use_state(|| 0u32);
    // One star owner for every shelf of the page. Each accepted
    // home response reconciles its own items at fetch completion.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    {
        let home = home.clone();
        let stations = stations.clone();
        let failed = failed.clone();
        let music = Rc::clone(&services.music);
        let star_live = star_live.clone();
        let on_star_overrides = on_star_overrides.clone();
        use_effect_with(*retry, move |_| {
            home.set(None);
            failed.set(false);
            let fetch_revision = star_live.write_revision();
            let music_radio = music.clone();
            let music = music.clone();
            let home = home.clone();
            let failed = failed.clone();
            let on_star_overrides = on_star_overrides.clone();
            spawn_local(async move {
                match music.get_home().await {
                    Ok(Some(dto)) => {
                        let fresh: Vec<(String, bool)> = dto
                            .quick_picks
                            .iter()
                            .chain(dto.forgotten_favourites.iter())
                            .map(|track| (track.id.clone(), track.starred))
                            .chain(
                                dto.listen_again
                                    .iter()
                                    .chain(dto.recently_added.iter())
                                    .map(|album| (album.id.clone(), album.starred)),
                            )
                            .collect();
                        reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                        home.set(Some(dto));
                    }
                    _ => failed.set(true),
                }
            });
            spawn_local(async move {
                if let Ok(Some(list)) = music_radio.get_radio().await {
                    stations.set(list);
                }
            });
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };

    let stations_shelf: Html = if (*stations).is_empty() {
        html! {}
    } else {
        html! {
            <section class="tp__music-tab__shelf">
                <ShelfHeading title={translate.t("LABEL.MUSIC_RADIO")} />
                <div class="tp__music-tab__card-scroller">
                    { for (*stations).iter().map(|station| html! {
                        <StationCard station={station.clone()} />
                    }) }
                </div>
            </section>
        }
    };

    let loaded_home = (*home).clone();
    let show_home_retry = home_retry_visible(*failed, loaded_home.is_some());
    if !home_page_ready(loaded_home.is_some(), !(*stations).is_empty()) {
        if show_home_retry {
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
                <SkeletonRows count={8} />
            </div>
        };
    }
    let Some(home) = loaded_home else {
        return html! {
            <div class="tp__music-tab__page">
                { stations_shelf }
                if show_home_retry {
                    <NoContent
                        icon="Music"
                        text={translate.t("LABEL.MUSIC_LOAD_FAILED")}
                        hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")}
                        action_label={translate.t("LABEL.RETRY")}
                        action_icon="Refresh"
                        onaction={on_retry.clone()}
                    />
                }
            </div>
        };
    };

    if !home_has_music(&home) && stations.is_empty() {
        return html! {
            <div class="tp__music-tab__page">
                <NoContent
                    icon="Music"
                    text={translate.t("LABEL.MUSIC_BROWSE_NO_MUSIC")}
                    hint={translate.t("LABEL.MUSIC_BROWSE_NO_MUSIC_HINT")}
                />
            </div>
        };
    }

    let quick_picks = Rc::new(RefCell::new(home.quick_picks.clone()));
    let forgotten = Rc::new(RefCell::new(home.forgotten_favourites.clone()));
    let listen_again = Rc::new(home.listen_again.clone());
    let recently_added = Rc::new(home.recently_added.clone());

    html! {
        <div class="tp__music-tab__page">
            { stations_shelf }
            if !home_has_history(&home) {
                <p class="tp__music-tab__hint">{ translate.t("LABEL.MUSIC_BROWSE_NO_HISTORY") }</p>
            }
            if !quick_picks.borrow().is_empty() {
                <section class="tp__music-tab__shelf">
                    <ShelfHeading title={translate.t("LABEL.MUSIC_QUICK_PICKS")} />
                    <TrackGrid
                        tracks={quick_picks}
                        rows={4}
                        on_add_to_playlist={props.on_add_to_playlist.clone()}
                        on_open_album={props.on_open_album.clone()}
                        on_open_artist={props.on_open_artist.clone()}
                        overrides={star_overrides.clone()}
                        on_overrides={on_star_overrides.clone()}
                    />
                </section>
            }
            if !listen_again.is_empty() {
                <section class="tp__music-tab__shelf">
                    <ShelfHeading title={translate.t("LABEL.MUSIC_LISTEN_AGAIN")} />
                    <div class="tp__music-tab__card-scroller">
                        { for listen_again.iter().map(|album| html! {
                            <AlbumCard
                                album={album.clone()}
                                on_open_album={props.on_open_album.clone()}
                                on_open_artist={props.on_open_artist.clone()}
                                overrides={star_overrides.clone()}
                                on_overrides={on_star_overrides.clone()}
                            />
                        }) }
                    </div>
                </section>
            }
            if !recently_added.is_empty() {
                <section class="tp__music-tab__shelf">
                    <ShelfHeading title={translate.t("LABEL.MUSIC_RECENTLY_ADDED")} />
                    <div class="tp__music-tab__card-scroller">
                        { for recently_added.iter().map(|album| html! {
                            <AlbumCard
                                album={album.clone()}
                                on_open_album={props.on_open_album.clone()}
                                on_open_artist={props.on_open_artist.clone()}
                                overrides={star_overrides.clone()}
                                on_overrides={on_star_overrides.clone()}
                            />
                        }) }
                    </div>
                </section>
            }
            if !forgotten.borrow().is_empty() {
                <section class="tp__music-tab__shelf">
                    <ShelfHeading title={translate.t("LABEL.MUSIC_FORGOTTEN_FAVOURITES")} />
                    <TrackGrid
                        tracks={forgotten}
                        rows={2}
                        on_add_to_playlist={props.on_add_to_playlist.clone()}
                        on_open_album={props.on_open_album.clone()}
                        on_open_artist={props.on_open_artist.clone()}
                        overrides={star_overrides.clone()}
                        on_overrides={on_star_overrides.clone()}
                    />
                </section>
            }
            if !home.genres.is_empty() {
                <section class="tp__music-tab__shelf">
                    <ShelfHeading title={translate.t("LABEL.MUSIC_GENRES")} />
                    <div class="tp__music-tab__genre-chips">
                        { for home.genres.iter().map(|genre| {
                            let on_open_genre = props.on_open_genre.clone();
                            let name = genre.name.clone();
                            html! {
                                <TextButton
                                    key={genre.name.clone()}
                                    name={format!("genre-chip-{}", genre.name)}
                                    class="tertiary tp__music-tab__genre-chip"
                                    title={genre.name.clone()}
                                    aria_label={Some(genre.name.clone())}
                                    onclick={Callback::from(move |_: String| on_open_genre.emit(name.clone()))}
                                />
                            }
                        }) }
                    </div>
                </section>
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_page_renders_stations_without_home_payload() {
        assert!(home_page_ready(true, false), "a loaded home payload renders");
        assert!(home_page_ready(false, true), "loaded stations render while home is pending or failed");
        assert!(!home_page_ready(false, false), "nothing loaded keeps the loading or failed page");
    }

    #[test]
    fn failed_home_keeps_its_retry_beside_loaded_stations() {
        assert!(home_retry_visible(true, false), "failed home without payload shows the retry");
        assert!(!home_retry_visible(true, true), "a loaded payload replaces the retry");
        assert!(!home_retry_visible(false, false), "a pending home shows loading, not the retry");
    }
}
