use super::{
    cards::{AlbumCard, ArtistCard, SkeletonRows, TrackGrid},
    menus::{reconcile_star_overrides_at, use_star_overrides},
    model::SearchGuard,
    music_tab::MusicPageProps,
};
use crate::{
    app::components::{input::Input, LoadingIndicator, NoContent},
    hooks::use_service_context,
    i18n::use_translation,
};
use gloo_timers::callback::Timeout;
use shared::model::MusicSearchDto;
use std::{cell::RefCell, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

/// Debounce of the search input in milliseconds.
pub const SEARCH_DEBOUNCE_MS: u32 = 250;
/// Page size of one search call.
pub const SEARCH_LIMIT: usize = 50;

#[derive(Properties, PartialEq)]
pub struct SearchPageProps {
    pub page_props: MusicPageProps,
}

/// The music search page: a debounced input with a stale-response
/// guard, and the hits as song, album, and artist sections. Enter
/// plays the first song hit.
#[component]
pub fn SearchPage(props: &SearchPageProps) -> Html {
    let nav = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let query = use_state(String::new);
    let results = use_state(|| None::<Rc<MusicSearchDto>>);
    let searching = use_state(|| false);
    let guard = use_mut_ref(SearchGuard::new);
    // One star owner for every hit section. Each accepted search
    // response reconciles its own items at fetch completion.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    {
        let guard = guard.clone();
        let results = results.clone();
        let searching = searching.clone();
        let service = Rc::clone(&services.music);
        let star_live = star_live.clone();
        let on_star_overrides = on_star_overrides.clone();
        let query_value = (*query).clone();
        use_effect_with(query_value.clone(), move |query_value| {
            let query_value = query_value.clone();
            if query_value.trim().is_empty() {
                guard.borrow_mut().invalidate();
                results.set(None);
                searching.set(false);
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            }
            searching.set(true);
            let generation = guard.borrow_mut().begin();
            let service = service.clone();
            let guard = guard.clone();
            let results = results.clone();
            let searching = searching.clone();
            let star_live = star_live.clone();
            let on_star_overrides = on_star_overrides.clone();
            let timeout = Timeout::new(SEARCH_DEBOUNCE_MS, move || {
                let service = service.clone();
                let guard = guard.clone();
                let results = results.clone();
                let searching = searching.clone();
                let on_star_overrides = on_star_overrides.clone();
                // The revision reads the live owner at dispatch,
                // after the debounce, not the snapshot from when
                // this effect ran.
                let fetch_revision = star_live.write_revision();
                let query_value = query_value.clone();
                spawn_local(async move {
                    let fetched = service.search(&query_value, 0, SEARCH_LIMIT).await;
                    if !guard.borrow().is_current(generation) {
                        return;
                    }
                    searching.set(false);
                    match fetched {
                        Ok(Some(dto)) => {
                            let fresh: Vec<(String, bool)> = dto
                                .songs
                                .iter()
                                .map(|track| (track.id.clone(), track.starred))
                                .chain(dto.albums.iter().map(|album| (album.id.clone(), album.starred)))
                                .chain(dto.artists.iter().map(|artist| (artist.id.clone(), artist.starred)))
                                .collect();
                            reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                            results.set(Some(dto));
                        }
                        _ => results.set(None),
                    }
                });
            });
            Box::new(move || drop(timeout)) as Box<dyn FnOnce()>
        });
    }

    let on_change = {
        let query = query.clone();
        Callback::from(move |value: String| query.set(value))
    };

    let on_keydown = {
        let results = results.clone();
        let engine = engine.clone();
        Callback::from(move |event: KeyboardEvent| {
            if event.key() == "Enter" {
                if let Some(dto) = (*results).clone() {
                    if !dto.songs.is_empty() {
                        engine.play_now(dto.songs.clone(), 0);
                    }
                }
            }
        })
    };

    let sections = match &*results {
        Some(dto) if !dto.songs.is_empty() || !dto.albums.is_empty() || !dto.artists.is_empty() => {
            let songs = Rc::new(RefCell::new(dto.songs.clone()));
            html! {
                <>
                    if !dto.songs.is_empty() {
                        <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_SONGS") }</h2>
                        <TrackGrid
                            tracks={songs}
                            rows={2}
                            on_add_to_playlist={nav.on_add_to_playlist.clone()}
                            on_open_album={Some(nav.on_open_album.clone())}
                            on_open_artist={Some(nav.on_open_artist.clone())}
                            overrides={star_overrides.clone()}
                            on_overrides={on_star_overrides.clone()}
                        />
                    }
                    if !dto.albums.is_empty() {
                        <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_ALBUMS") }</h2>
                        <div class="tp__music-tab__card-grid">
                            { for dto.albums.iter().map(|album| html! {
                                <AlbumCard
                                    key={album.id.clone()}
                                    album={album.clone()}
                                    on_open_album={nav.on_open_album.clone()}
                                    on_open_artist={Some(nav.on_open_artist.clone())}
                                    overrides={star_overrides.clone()}
                                    on_overrides={on_star_overrides.clone()}
                                />
                            }) }
                        </div>
                    }
                    if !dto.artists.is_empty() {
                        <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_ARTISTS") }</h2>
                        <div class="tp__music-tab__card-grid">
                            { for dto.artists.iter().map(|artist| html! {
                                <ArtistCard
                                    key={artist.id.clone()}
                                    artist={artist.clone()}
                                    on_open_artist={nav.on_open_artist.clone()}
                                    overrides={star_overrides.clone()}
                                    on_overrides={on_star_overrides.clone()}
                                />
                            }) }
                        </div>
                    }
                </>
            }
        }
        Some(_) => html! {
            <NoContent
                icon="Search"
                text={translate.t("LABEL.MUSIC_BROWSE_SEARCH_EMPTY").replace("{query}", &(*query).clone())}
                hint={translate.t("LABEL.MUSIC_BROWSE_SEARCH_EMPTY_HINT")}
            />
        },
        None if (*query).trim().is_empty() => html! {
            <NoContent icon="Search" text={translate.t("LABEL.MUSIC_BROWSE_SEARCH_HINT")} />
        },
        None if *searching => html! { <SkeletonRows count={6} /> },
        None => html! {
            <NoContent
                icon="Search"
                text={translate.t("LABEL.MUSIC_BROWSE_SEARCH_EMPTY").replace("{query}", &(*query).clone())}
                hint={translate.t("LABEL.MUSIC_BROWSE_SEARCH_EMPTY_HINT")}
            />
        },
    };

    html! {
        <div class="tp__music-tab__page">
            <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.SEARCH") }</h2>
            <div class="tp__music-tab__search-field">
                <Input
                    name="music-search"
                    label={Some(translate.t("LABEL.MUSIC_BROWSE_SEARCH_LABEL"))}
                    value={(*query).clone()}
                    placeholder={Some(translate.t("LABEL.MUSIC_BROWSE_SEARCH_PLACEHOLDER"))}
                    hint_key={Some("LABEL.MUSIC_BROWSE_SEARCH_HINT_ENTER".to_string())}
                    aria_label={Some(translate.t("LABEL.MUSIC_BROWSE_SEARCH_LABEL"))}
                    on_change={Some(on_change)}
                    onkeydown={Some(on_keydown)}
                />
                <LoadingIndicator loading={*searching} />
            </div>
            { sections }
        </div>
    }
}
