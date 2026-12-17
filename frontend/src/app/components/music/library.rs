use super::{
    cards::{AlbumCard, ArtistCard, CoverImage, GenreCard, ShelfHeading, SkeletonCards, SkeletonRows},
    menus::{reconcile_star_overrides_at, use_star_overrides, TextInputDialog},
    model::{
        album_sort_label_key, append_page, failed_page_keeps_restart_pending, failed_restart_retry_offset,
        format_duration_secs, page_change_action, page_count, page_offset, page_restarts_exhausted, paged_window,
        paging_blocked_by_failed_restart, playlist_list_page_action, queue_from_offset, song_sort_state, LoadedPageKey,
        PageChangeAction, PageWindow, PlaylistListPageAction, SearchGuard, ALBUM_SORTS, LIBRARY_PAGE_LIMIT,
    },
    music_tab::MusicPageProps,
    spotify_import::SpotifyImportDialog,
    track_table::{TrackPagedTable, ARTIST_COLUMN_INDEX, TITLE_COLUMN_INDEX},
};
use crate::{
    app::components::{selection_first, DropDownOption, DropDownSelection, NoContent, Select, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::{MusicAlbumDto, MusicArtistDto, MusicGenreDto, MusicPlaylistDto, MusicTrackDto, SortOrder};
use std::rc::Rc;
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use yew::{platform::spawn_local, prelude::*};

/// Whether any observer entry intersects the viewport. The
/// observer also reports entries that left it, and those must
/// not load a page.
pub fn any_entry_intersecting(flags: &[bool]) -> bool { flags.iter().any(|flag| *flag) }

/// The intersecting flags of one observer callback value.
fn intersecting_flags(entries: &JsValue) -> Vec<bool> {
    let Ok(array) = entries.clone().dyn_into::<js_sys::Array>() else { return Vec::new() };
    let mut flags = Vec::with_capacity(array.length() as usize);
    for index in 0..array.length() {
        let entry = array.get(index);
        let flag = js_sys::Reflect::get(&entry, &JsValue::from("isIntersecting"))
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        flags.push(flag);
    }
    flags
}

/// Marker element that loads the next page when it scrolls into view.
#[derive(Properties, PartialEq)]
pub struct InfiniteScrollTriggerProps {
    pub on_reached: Callback<()>,
}

#[component]
pub fn InfiniteScrollTrigger(props: &InfiniteScrollTriggerProps) -> Html {
    let node_ref = use_node_ref();
    let callback_ref = use_mut_ref(|| props.on_reached.clone());

    {
        let callback_ref = callback_ref.clone();
        let next = props.on_reached.clone();
        use_effect_with(next, move |next| {
            *callback_ref.borrow_mut() = next.clone();
            || ()
        });
    }

    {
        let node_ref = node_ref.clone();
        let callback_ref = callback_ref.clone();
        use_effect_with((), move |()| {
            let Some(element) = node_ref.cast::<web_sys::Element>() else {
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            };
            let closure = Closure::wrap(Box::new(move |entries: JsValue, _: JsValue| {
                if any_entry_intersecting(&intersecting_flags(&entries)) {
                    callback_ref.borrow().emit(());
                }
            }) as Box<dyn FnMut(JsValue, JsValue)>);
            let cleanup: Box<dyn FnOnce()> = match web_sys::IntersectionObserver::new(closure.as_ref().unchecked_ref())
            {
                Ok(observer) => {
                    observer.observe(&element);
                    Box::new(move || {
                        observer.disconnect();
                        drop(closure);
                    })
                }
                Err(_) => Box::new(|| {}),
            };
            cleanup
        });
    }

    html! { <div ref={node_ref} class="tp__music-tab__sentinel" aria-hidden="true"></div> }
}

fn fetch_page<T: PartialEq>(
    result: Result<Option<shared::model::MusicPageDto<T>>, crate::error::Error>,
) -> Option<shared::model::MusicPageDto<T>> {
    match result {
        Ok(Some(page)) => Some(page),
        _ => None,
    }
}

/// The album library: a responsive grid over the size-300 covers,
/// sorted by the select, loading the next hundred albums whenever
/// the sentinel scrolls into view.
#[derive(Properties, PartialEq)]
pub struct AlbumsPageProps {
    pub page_props: MusicPageProps,
}

#[component]
pub fn AlbumsPage(props: &AlbumsPageProps) -> Html {
    let props = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let items = use_state(|| Rc::new(Vec::<MusicAlbumDto>::new()));
    let window = use_state(PageWindow::new);
    let loading = use_state(|| false);
    let failed = use_state(|| false);
    let sort = use_state(|| "name".to_string());
    let seed = use_state(|| None::<u64>);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the whole grid. Each accepted page
    // reconciles only its own items at fetch completion; items
    // retained from earlier pages keep their overlays.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    // Loads one page for explicit sort, offset, and seed values.
    // Every load takes a new generation, so the completion of a
    // request a sort change has retired applies nothing - not even
    // the loading flag of the request that replaced it.
    let load_page: Rc<dyn Fn(String, usize, Option<u64>)> = {
        let service = Rc::clone(&services.music);
        let items = items.clone();
        let window = window.clone();
        let loading = loading.clone();
        let failed = failed.clone();
        let seed_state = seed.clone();
        let generation = generation.clone();
        let star_live = star_live.clone();
        let on_star_overrides = on_star_overrides.clone();
        Rc::new(move |sort_value: String, offset: usize, seed_value: Option<u64>| {
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_live.write_revision();
            loading.set(true);
            let service = service.clone();
            let items = items.clone();
            let window = window.clone();
            let loading = loading.clone();
            let failed = failed.clone();
            let seed_state = seed_state.clone();
            let generation = generation.clone();
            let on_star_overrides = on_star_overrides.clone();
            spawn_local(async move {
                let page = fetch_page(service.get_albums(&sort_value, offset, LIBRARY_PAGE_LIMIT, seed_value).await);
                if !generation.borrow().is_current(gen) {
                    return;
                }
                match page {
                    Some(page) => {
                        if let Some(returned_seed) = page.seed {
                            seed_state.set(Some(returned_seed));
                        }
                        let fresh: Vec<(String, bool)> =
                            page.items.iter().map(|album| (album.id.clone(), album.starred)).collect();
                        reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                        let count = page.items.len();
                        if offset == 0 {
                            items.set(Rc::new(page.items));
                        } else {
                            let held = (*items).clone();
                            // Release the state reference first
                            // so the append reuses the buffer;
                            // no await separates the sets.
                            items.set(Rc::new(Vec::new()));
                            items.set(append_page(held, page.items, offset));
                        }
                        let next_window = paged_window(&window, count, page.total, offset);
                        window.set(next_window);
                    }
                    None => {
                        if offset == 0 {
                            failed.set(true);
                        }
                    }
                }
                loading.set(false);
            });
        })
    };

    {
        let load_page = load_page.clone();
        let items = items.clone();
        let window = window.clone();
        let loading = loading.clone();
        let failed = failed.clone();
        let seed = seed.clone();
        let generation = generation.clone();
        use_effect_with((*sort).clone(), move |sort_value| {
            generation.borrow_mut().invalidate();
            items.set(Rc::new(Vec::new()));
            window.set(PageWindow::new());
            failed.set(false);
            seed.set(None);
            loading.set(false);
            load_page(sort_value.clone(), 0, None);
            || ()
        });
    }

    let load_next: Rc<dyn Fn()> = {
        let load_page = load_page.clone();
        let window = window.clone();
        let loading = loading.clone();
        let sort = sort.clone();
        let seed = seed.clone();
        Rc::new(move || {
            if window.can_load(*loading) {
                load_page((*sort).clone(), window.next_offset(), *seed);
            }
        })
    };

    let on_reached = {
        let load_next = load_next.clone();
        Callback::from(move |()| load_next())
    };

    let on_sort_select = {
        let sort = sort.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let Some(id) = selection_first(&selection) {
                if album_sort_label_key(id).is_some() && id != *sort {
                    sort.set(id.to_string());
                }
            }
        })
    };

    let options: Rc<Vec<DropDownOption>> = Rc::new(
        ALBUM_SORTS.iter().map(|(id, key)| DropDownOption::new(id, html! { translate.t(key) }, *id == *sort)).collect(),
    );

    let on_retry = {
        let load_next = load_next.clone();
        let failed = failed.clone();
        Callback::from(move |()| {
            failed.set(false);
            load_next();
        })
    };

    let load_more = {
        let load_next = load_next.clone();
        Callback::from(move |_: String| load_next())
    };

    if items.is_empty() && *failed {
        return html! {
            <div class="tp__music-tab__page">
                <NoContent
                    icon="Record"
                    text={translate.t("LABEL.MUSIC_LOAD_FAILED")}
                    hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    onaction={on_retry}
                />
            </div>
        };
    }

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__toolbar-row">
                <ShelfHeading title={translate.t("LABEL.MUSIC_BROWSE_ALBUMS")} />
                <div class="tp__music-tab__sort">
                    <span id="music-album-sort-label">{ translate.t("LABEL.SORT") }</span>
                    <Select
                        name="music-album-sort"
                        options={options}
                        on_select={on_sort_select}
                        aria_describedby={Some("music-album-sort-label".to_string())}
                    />
                </div>
            </div>
            if items.is_empty() {
                if *loading {
                    <SkeletonCards count={12} />
                } else {
                    <NoContent icon="Record" text={translate.t("LABEL.MUSIC_BROWSE_ALBUMS_EMPTY")} hint={translate.t("LABEL.MUSIC_BROWSE_ALBUMS_EMPTY_HINT")} />
                }
            } else {
                <div class="tp__music-tab__card-grid">
                    { for items.iter().map(|album| html! {
                        <AlbumCard
                            key={album.id.clone()}
                            album={album.clone()}
                            on_open_album={props.on_open_album.clone()}
                            on_open_artist={props.on_open_artist.clone()}
                            overrides={star_overrides.clone()}
                            on_overrides={on_star_overrides.clone()}
                        />
                    }) }
                </div>
                <InfiniteScrollTrigger {on_reached} />
                if window.has_more() {
                    <div class="tp__music-tab__load-more">
                        <TextButton
                            name="music-albums-more"
                            class="secondary"
                            title={translate.t("LABEL.MUSIC_BROWSE_LOAD_MORE")}
                            disabled={*loading}
                            onclick={load_more}
                        />
                    </div>
                }
            }
        </div>
    }
}

/// The artist library: round cards in name order, infinite like the
/// album grid.
#[derive(Properties, PartialEq)]
pub struct ArtistsPageProps {
    pub page_props: MusicPageProps,
}

#[component]
pub fn ArtistsPage(props: &ArtistsPageProps) -> Html {
    let props = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let items = use_state(|| Rc::new(Vec::<MusicArtistDto>::new()));
    let window = use_state(PageWindow::new);
    let loading = use_state(|| false);
    let failed = use_state(|| false);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the whole grid. Each accepted page
    // reconciles only its own items at fetch completion; items
    // retained from earlier pages keep their overlays.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    let load_page: Rc<dyn Fn(usize)> = {
        let service = Rc::clone(&services.music);
        let items = items.clone();
        let window = window.clone();
        let loading = loading.clone();
        let failed = failed.clone();
        let generation = generation.clone();
        let star_live = star_live.clone();
        let on_star_overrides = on_star_overrides.clone();
        Rc::new(move |offset: usize| {
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_live.write_revision();
            loading.set(true);
            let service = service.clone();
            let items = items.clone();
            let window = window.clone();
            let loading = loading.clone();
            let failed = failed.clone();
            let generation = generation.clone();
            let on_star_overrides = on_star_overrides.clone();
            spawn_local(async move {
                let page = fetch_page(service.get_artists(offset, LIBRARY_PAGE_LIMIT).await);
                if !generation.borrow().is_current(gen) {
                    return;
                }
                match page {
                    Some(page) => {
                        let fresh: Vec<(String, bool)> =
                            page.items.iter().map(|artist| (artist.id.clone(), artist.starred)).collect();
                        reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                        let count = page.items.len();
                        if offset == 0 {
                            items.set(Rc::new(page.items));
                        } else {
                            let held = (*items).clone();
                            // Release the state reference first
                            // so the append reuses the buffer;
                            // no await separates the sets.
                            items.set(Rc::new(Vec::new()));
                            items.set(append_page(held, page.items, offset));
                        }
                        let next_window = paged_window(&window, count, page.total, offset);
                        window.set(next_window);
                    }
                    None => {
                        if offset == 0 {
                            failed.set(true);
                        }
                    }
                }
                loading.set(false);
            });
        })
    };

    let load_next: Rc<dyn Fn()> = {
        let load_page = load_page.clone();
        let window = window.clone();
        let loading = loading.clone();
        Rc::new(move || {
            if window.can_load(*loading) {
                load_page(window.next_offset());
            }
        })
    };

    {
        let load_page = load_page.clone();
        use_effect_with((), move |()| {
            load_page(0);
            || ()
        });
    }

    let on_reached = {
        let load_next = load_next.clone();
        Callback::from(move |()| load_next())
    };

    let on_retry = {
        let failed = failed.clone();
        let load_next = load_next.clone();
        Callback::from(move |()| {
            failed.set(false);
            load_next();
        })
    };

    if items.is_empty() && *failed {
        return html! {
            <div class="tp__music-tab__page">
                <NoContent
                    icon="User"
                    text={translate.t("LABEL.MUSIC_LOAD_FAILED")}
                    hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    onaction={on_retry}
                />
            </div>
        };
    }

    html! {
        <div class="tp__music-tab__page">
            <ShelfHeading title={translate.t("LABEL.MUSIC_BROWSE_ARTISTS")} />
            if items.is_empty() {
                if *loading {
                    <SkeletonCards count={12} round=true />
                } else {
                    <NoContent icon="User" text={translate.t("LABEL.MUSIC_BROWSE_ARTISTS_EMPTY")} hint={translate.t("LABEL.MUSIC_BROWSE_ARTISTS_EMPTY_HINT")} />
                }
            } else {
                <div class="tp__music-tab__card-grid">
                    { for items.iter().map(|artist| html! {
                        <ArtistCard
                            key={artist.id.clone()}
                            artist={artist.clone()}
                            on_open_artist={props.on_open_artist.clone()}
                            overrides={star_overrides.clone()}
                            on_overrides={on_star_overrides.clone()}
                        />
                    }) }
                </div>
                <InfiniteScrollTrigger {on_reached} />
            }
        </div>
    }
}

/// The songs library: the shared track table with server paging and
/// title and artist sorts. Rows play on double click.
#[derive(Properties, PartialEq)]
pub struct SongsPageProps {
    pub page_props: MusicPageProps,
}

#[component]
pub fn SongsPage(props: &SongsPageProps) -> Html {
    let props = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let items = use_state(|| Rc::new(Vec::<MusicTrackDto>::new()));
    let total = use_state(|| 0u64);
    let loading = use_state(|| false);
    let failed = use_state(|| false);
    let page = use_state(|| 1u32);
    let page_size = use_state(|| 50u16);
    let sort = use_state(|| "title".to_string());
    let retry = use_state(|| 0u32);
    let loaded_key = use_state(|| None::<LoadedPageKey>);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the table. Each accepted page reconciles
    // its own items at fetch completion.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    {
        let items = items.clone();
        let total = total.clone();
        let loading = loading.clone();
        let failed = failed.clone();
        let loaded_key = loaded_key.clone();
        let generation = generation.clone();
        let music = Rc::clone(&services.music);
        let star_live = star_live.clone();
        let on_star_overrides = on_star_overrides.clone();
        let sort_value = (*sort).clone();
        use_effect_with(
            (*page, *page_size, sort_value.clone(), *retry),
            move |(page, page_size, sort_value, _retry)| {
                let offset = page_offset(*page, *page_size);
                let limit = usize::from(*page_size);
                let key = LoadedPageKey { page: *page, page_size: *page_size, sort: sort_value.clone() };
                let gen = generation.borrow_mut().begin();
                let fetch_revision = star_live.write_revision();
                let music = music.clone();
                let items = items.clone();
                let total = total.clone();
                let loading = loading.clone();
                let failed = failed.clone();
                let loaded_key = loaded_key.clone();
                let generation = generation.clone();
                let on_star_overrides = on_star_overrides.clone();
                loading.set(true);
                spawn_local(async move {
                    let fetched = fetch_page(music.get_songs(&key.sort, offset, limit).await);
                    if !generation.borrow().is_current(gen) {
                        return;
                    }
                    match fetched {
                        Some(fetched) => {
                            let fresh: Vec<(String, bool)> =
                                fetched.items.iter().map(|track| (track.id.clone(), track.starred)).collect();
                            reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                            total.set(fetched.total as u64);
                            items.set(Rc::new(fetched.items));
                            loaded_key.set(Some(key));
                            failed.set(false);
                        }
                        None => failed.set(true),
                    }
                    loading.set(false);
                });
                || ()
            },
        );
    }

    let on_page_change = {
        let page_state = page.clone();
        let failed_state = failed.clone();
        let retry_state = retry.clone();
        Callback::from(move |next: u32| match page_change_action(*page_state, *failed_state, next.max(1)) {
            PageChangeAction::Retry => {
                failed_state.set(false);
                retry_state.set(*retry_state + 1);
            }
            PageChangeAction::Select(selected) => page_state.set(selected),
        })
    };
    let on_page_size_change = {
        let page_state = page.clone();
        let page_size_state = page_size.clone();
        let failed_state = failed.clone();
        let retry_state = retry.clone();
        Callback::from(move |size: u16| {
            let size = size.max(1);
            if *failed_state && size == *page_size_state {
                failed_state.set(false);
                retry_state.set(*retry_state + 1);
            } else {
                page_size_state.set(size);
                page_state.set(1);
            }
        })
    };
    let on_sort = {
        let sort_state = sort.clone();
        let page_state = page.clone();
        Callback::<Option<(usize, SortOrder)>, ()>::from(move |next| {
            let id = match next {
                Some((index, _)) if index == ARTIST_COLUMN_INDEX => "artist",
                _ => "title",
            };
            if id != *sort_state {
                sort_state.set(id.to_string());
            }
            page_state.set(1);
        })
    };

    let engine = super::player::provider::use_music_player();
    let on_play_from_offset = {
        let service = Rc::clone(&services.music);
        let engine = engine.clone();
        let items_state = items.clone();
        let loaded_key_state = loaded_key.clone();
        Callback::from(move |offset: usize| {
            // The offset belongs to the rows on screen, so sort and
            // page position come from the key that loaded them, not
            // from the page the user has since selected.
            let Some(key) = (*loaded_key_state).clone() else { return };
            let visible = (*items_state).clone();
            if visible.is_empty() {
                return;
            }
            let service = service.clone();
            let engine = engine.clone();
            let in_page = key.offset_in_page(offset);
            let intent = engine.begin_play_intent();
            spawn_local(async move {
                match service.get_songs(&key.sort, offset, 500).await {
                    Ok(Some(fetched)) if !fetched.items.is_empty() => {
                        let queue = queue_from_offset(&fetched.items, 0);
                        engine.play_now_if_current(intent, queue, 0);
                    }
                    _ => {
                        engine.play_now_if_current(intent, (*visible).clone(), in_page.min(visible.len() - 1));
                    }
                }
            });
        })
    };

    let total_pages = page_count(*total, *page_size);
    let on_retry = {
        let retry = retry.clone();
        let failed = failed.clone();
        Callback::from(move |()| {
            failed.set(false);
            retry.set(*retry + 1);
        })
    };
    let on_retry_click = {
        let retry = retry.clone();
        let failed = failed.clone();
        Callback::from(move |_: String| {
            failed.set(false);
            retry.set(*retry + 1);
        })
    };

    // Rows render only under the key that loaded them. While the
    // selected page loads, the previous rows stay hidden instead of
    // showing under the new page numbers; after a failed page
    // change they stay visible under their own numbers, with the
    // error and a working retry above them.
    let shown_key = (*loaded_key).clone();
    let rows_current = shown_key.as_ref().is_some_and(|key| key.matches(*page, *page_size, &sort));
    let display_key =
        shown_key.clone().unwrap_or(LoadedPageKey { page: *page, page_size: *page_size, sort: (*sort).clone() });
    let show_rows = !items.is_empty() && (rows_current || !*loading);

    html! {
        <div class="tp__music-tab__page">
            <ShelfHeading title={translate.t("LABEL.MUSIC_BROWSE_SONGS")} />
            if *failed && items.is_empty() && !*loading {
                <NoContent
                    icon="Headphones"
                    text={translate.t("LABEL.MUSIC_LOAD_FAILED")}
                    hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    onaction={on_retry}
                />
            } else if items.is_empty() && !*loading {
                <NoContent icon="Headphones" text={translate.t("LABEL.MUSIC_BROWSE_SONGS_EMPTY")} hint={translate.t("LABEL.MUSIC_BROWSE_SONGS_EMPTY_HINT")} />
            } else if !show_rows {
                <SkeletonRows count={10} />
            } else {
                <p class="tp__music-tab__count-hint">
                    { translate.t("LABEL.MUSIC_BROWSE_SONGS_COUNT").replace("{count}", &total.to_string()) }
                    { if total_pages > 1 { format!(" - {} {} / {}", translate.t("LABEL.PAGE"), display_key.page, total_pages) } else { String::new() } }
                </p>
                if *failed && !rows_current {
                    <div class="tp__music-tab__count-hint" role="alert">
                        <span>{ translate.t("LABEL.MUSIC_LOAD_FAILED") }</span>
                        <TextButton
                            name="music-songs-retry"
                            class="secondary"
                            title={translate.t("LABEL.RETRY")}
                            onclick={on_retry_click}
                        />
                    </div>
                }
                <TrackPagedTable
                    tracks={(*items).clone()}
                    first_number={display_key.first_number()}
                    total_items={*total}
                    page={display_key.page}
                    page_size={display_key.page_size}
                    on_page_change={on_page_change}
                    on_page_size_change={on_page_size_change}
                    on_add_to_playlist={props.on_add_to_playlist.clone()}
                    on_open_album={props.on_open_album.clone()}
                    on_open_artist={props.on_open_artist.clone()}
                    on_sort={on_sort}
                    controlled_sort={Some(song_sort_state(&display_key.sort, ARTIST_COLUMN_INDEX, TITLE_COLUMN_INDEX))}
                    on_play_from_offset={Some(on_play_from_offset.clone())}
                    overrides={star_overrides.clone()}
                    on_overrides={on_star_overrides.clone()}
                />
            }
        </div>
    }
}

/// The genres library: one card per genre with its counts.
#[derive(Properties, PartialEq)]
pub struct GenresPageProps {
    pub page_props: MusicPageProps,
}

#[component]
pub fn GenresPage(props: &GenresPageProps) -> Html {
    let props = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let genres = use_state(|| None::<Rc<Vec<MusicGenreDto>>>);
    let failed = use_state(|| false);
    let retry = use_state(|| 0u32);
    let generation = use_mut_ref(SearchGuard::new);

    {
        let genres = genres.clone();
        let failed = failed.clone();
        let generation = generation.clone();
        let music = Rc::clone(&services.music);
        use_effect_with(*retry, move |_| {
            genres.set(None);
            failed.set(false);
            let gen = generation.borrow_mut().begin();
            spawn_local(async move {
                let fetched = fetch_page(music.get_genres(0, LIBRARY_PAGE_LIMIT).await);
                if !generation.borrow().is_current(gen) {
                    return;
                }
                match fetched {
                    Some(page) => genres.set(Some(Rc::new(page.items))),
                    None => failed.set(true),
                }
            });
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };

    match &*genres {
        None if *failed => html! {
            <div class="tp__music-tab__page">
                <NoContent
                    icon="Music"
                    text={translate.t("LABEL.MUSIC_LOAD_FAILED")}
                    hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    onaction={on_retry}
                />
            </div>
        },
        None => html! {
            <div class="tp__music-tab__page">
                <ShelfHeading title={translate.t("LABEL.MUSIC_GENRES")} />
                <SkeletonCards count={8} />
            </div>
        },
        Some(genres) if genres.is_empty() => html! {
            <div class="tp__music-tab__page">
                <ShelfHeading title={translate.t("LABEL.MUSIC_GENRES")} />
                <NoContent icon="Music" text={translate.t("LABEL.MUSIC_BROWSE_GENRES_EMPTY")} hint={translate.t("LABEL.MUSIC_BROWSE_GENRES_EMPTY_HINT")} />
            </div>
        },
        Some(genres) => html! {
            <div class="tp__music-tab__page">
                <ShelfHeading title={translate.t("LABEL.MUSIC_GENRES")} />
                <div class="tp__music-tab__card-grid">
                    { for genres.iter().map(|genre| html! {
                        <GenreCard genre={genre.clone()} on_open_genre={props.on_open_genre.clone()} />
                    }) }
                </div>
            </div>
        },
    }
}

/// One playlist row of the playlists page: cover, name, owner,
/// counts, and a public badge.
#[derive(Properties, PartialEq)]
pub struct PlaylistCardProps {
    pub playlist: MusicPlaylistDto,
    pub on_open_playlist: Callback<MusicPlaylistDto>,
}

#[component]
pub fn PlaylistCard(props: &PlaylistCardProps) -> Html {
    let translate = use_translation();
    let playlist = &props.playlist;
    let open = {
        let playlist = playlist.clone();
        let on_open = props.on_open_playlist.clone();
        Callback::from(move |_: String| on_open.emit(playlist.clone()))
    };
    let subtitle = format!(
        "{} - {} - {}",
        playlist.owner,
        translate.t("LABEL.MUSIC_BROWSE_TRACK_COUNT").replace("{count}", &playlist.song_count.to_string()),
        format_duration_secs(Some(playlist.duration_secs))
    );

    html! {
        <div class="tp__music-tab__album-card" key={playlist.id.clone()}>
            <CoverImage cover_url={playlist.cover_url.clone()} size={super::model::COVER_SIZE_CARD} />
            <TextButton
                name={format!("playlist-title-{}", playlist.id)}
                class="tertiary tp__music-tab__tile-title"
                title={playlist.name.clone()}
                hint={Some(playlist.name.clone())}
                aria_label={Some(playlist.name.clone())}
                onclick={open}
            />
            <span class="tp__music-tab__tile-subtitle" title={subtitle.clone()}>{ subtitle }</span>
            <span class="tp__music-tab__badge">
                { translate.t(if playlist.public { "LABEL.MUSIC_BROWSE_PUBLIC" } else { "LABEL.MUSIC_BROWSE_PRIVATE" }) }
            </span>
        </div>
    }
}

/// The playlists page: own playlists first, then the public ones of
/// other users, with a new-playlist action.
#[derive(Properties, PartialEq)]
pub struct PlaylistsPageProps {
    pub page_props: MusicPageProps,
}

#[component]
pub fn PlaylistsPage(props: &PlaylistsPageProps) -> Html {
    let props = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let playlists = use_state(|| Rc::new(Vec::<MusicPlaylistDto>::new()));
    let window = use_state(PageWindow::new);
    let loading = use_state(|| false);
    let failed = use_state(|| false);
    // An offset-zero restart recovery failed: automatic paging
    // waits until the retry refreshes the list from zero.
    let restart_failed = use_state(|| false);
    let creating = use_state(|| false);
    let importing = use_state(|| false);
    let retry = use_state(|| 0u32);
    let generation = use_mut_ref(SearchGuard::new);
    let username = services.auth.get_username();

    // Loads one playlist page. Offset zero replaces the loaded
    // list; later offsets append into the held rows buffer.
    let load_page: Rc<dyn Fn(usize)> = {
        let music = Rc::clone(&services.music);
        let playlists = playlists.clone();
        let window = window.clone();
        let loading = loading.clone();
        let failed = failed.clone();
        let restart_failed = restart_failed.clone();
        let generation = generation.clone();
        Rc::new(move |offset: usize| {
            let gen = generation.borrow_mut().begin();
            loading.set(true);
            let music = music.clone();
            let playlists = playlists.clone();
            let window = window.clone();
            let loading = loading.clone();
            let failed = failed.clone();
            let restart_failed = restart_failed.clone();
            let generation = generation.clone();
            spawn_local(async move {
                // A total that moved between pages shifted the
                // offsets: restart from zero within a bounded
                // budget instead of appending past the shift or
                // marking the shifted list complete. Past the
                // budget the held list stays stale with Retry.
                let mut fetch_offset = offset;
                let mut restarts_used = 0u32;
                loop {
                    let fetched = fetch_page(music.get_playlists(fetch_offset, LIBRARY_PAGE_LIMIT).await);
                    if !generation.borrow().is_current(gen) {
                        return;
                    }
                    if let Some(page) = fetched {
                        let count = page.items.len();
                        let action = playlist_list_page_action(window.total(), page.total, count, fetch_offset);
                        if action == PlaylistListPageAction::Restart {
                            if page_restarts_exhausted(restarts_used) {
                                failed.set(true);
                                restart_failed.set(true);
                                break;
                            }
                            restarts_used += 1;
                            fetch_offset = 0;
                            continue;
                        }
                        if fetch_offset == 0 {
                            playlists.set(Rc::new(page.items));
                        } else {
                            let held = (*playlists).clone();
                            // Release the state reference first
                            // so the append reuses the buffer;
                            // no await separates the sets.
                            playlists.set(Rc::new(Vec::new()));
                            playlists.set(append_page(held, page.items, fetch_offset));
                        }
                        let next_window = paged_window(&window, count, page.total, fetch_offset);
                        window.set(next_window);
                        failed.set(false);
                        restart_failed.set(false);
                        break;
                    }
                    if fetch_offset == 0 {
                        failed.set(true);
                    }
                    // The restart stays pending until an offset
                    // zero page succeeds: a failed recovery (direct
                    // or retried) must leave Retry refreshing from
                    // zero instead of appending past the stale
                    // prefix at the loaded offset.
                    restart_failed.set(failed_page_keeps_restart_pending(*restart_failed, fetch_offset));
                    break;
                }
                loading.set(false);
            });
        })
    };

    {
        let load_page = load_page.clone();
        let playlists = playlists.clone();
        let window = window.clone();
        let loading = loading.clone();
        let failed = failed.clone();
        let restart_failed = restart_failed.clone();
        let generation = generation.clone();
        use_effect_with(*retry, move |_| {
            generation.borrow_mut().invalidate();
            playlists.set(Rc::new(Vec::new()));
            window.set(PageWindow::new());
            failed.set(false);
            restart_failed.set(false);
            loading.set(false);
            load_page(0);
            || ()
        });
    }

    let load_next: Rc<dyn Fn()> = {
        let load_page = load_page.clone();
        let window = window.clone();
        let loading = loading.clone();
        let restart_failed = restart_failed.clone();
        Rc::new(move || {
            if !paging_blocked_by_failed_restart(*restart_failed) && window.can_load(*loading) {
                load_page(window.next_offset());
            }
        })
    };

    let on_reached = {
        let load_next = load_next.clone();
        Callback::from(move |()| load_next())
    };

    let load_more = {
        let load_next = load_next.clone();
        Callback::from(move |_: String| load_next())
    };

    // Retry after a failed restart refreshes from offset zero
    // instead of appending to the stale prefix; any other failed
    // page retries at the loaded length. The restart flag stays
    // pending while the retry runs: only its success clears it,
    // so a repeated failure keeps the next retry at offset zero.
    let on_retry = {
        let load_page = load_page.clone();
        let window = window.clone();
        let failed = failed.clone();
        let restart_failed = restart_failed.clone();
        Callback::from(move |()| {
            let offset = failed_restart_retry_offset(*restart_failed, window.next_offset());
            failed.set(false);
            load_page(offset);
        })
    };

    let on_retry_clicked = {
        let load_page = load_page.clone();
        let window = window.clone();
        let failed = failed.clone();
        let restart_failed = restart_failed.clone();
        Callback::from(move |_: String| {
            let offset = failed_restart_retry_offset(*restart_failed, window.next_offset());
            failed.set(false);
            load_page(offset);
        })
    };

    let open_create = {
        let creating = creating.clone();
        Callback::from(move |_: String| creating.set(true))
    };

    let close_create = {
        let creating = creating.clone();
        Callback::from(move |()| creating.set(false))
    };

    let on_created = {
        let retry = retry.clone();
        let creating = creating.clone();
        Callback::from(move |_header: Rc<shared::model::MusicPlaylistDto>| {
            creating.set(false);
            retry.set(*retry + 1);
        })
    };

    let open_import = {
        let importing = importing.clone();
        Callback::from(move |_: String| importing.set(true))
    };

    let close_import = {
        let importing = importing.clone();
        Callback::from(move |()| importing.set(false))
    };

    let on_import_saved = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let retry = retry.clone();
        let on_open_playlist = props.on_open_playlist.clone();
        Callback::from(move |playlist_id: String| {
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let retry = retry.clone();
            let on_open_playlist = on_open_playlist.clone();
            spawn_local(async move {
                if let Ok(Some(detail)) = service.get_playlist(&playlist_id, 0, 1).await {
                    on_open_playlist.emit(detail.playlist.clone());
                } else {
                    toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED"));
                    retry.set(*retry + 1);
                }
            });
        })
    };

    let import_dialog = if *importing {
        html! {
            <SpotifyImportDialog
                on_close={close_import.clone()}
                on_saved={on_import_saved.clone()}
            />
        }
    } else {
        html! {}
    };

    let create_dialog = if *creating {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let submit_translate = translate.clone();
        let on_created = on_created.clone();
        let submit = Callback::from(move |name: String| {
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = submit_translate.clone();
            let on_created = on_created.clone();
            spawn_local(async move {
                let body = shared::model::MusicPlaylistCreateRequestDto { name, track_ids: Vec::new(), source: None };
                match service.create_playlist(&body).await {
                    Ok(Some(header)) => {
                        toastr.success(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_CREATED"));
                        on_created.emit(header);
                    }
                    _ => toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED")),
                }
            });
        });
        html! {
            <TextInputDialog
                title={translate.t("LABEL.MUSIC_BROWSE_NEW_PLAYLIST")}
                initial_value={String::new()}
                submit_label={translate.t("LABEL.MUSIC_BROWSE_CREATE_PLAYLIST")}
                field_label={translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_NAME")}
                on_submit={submit}
                on_close={close_create.clone()}
            />
        }
    } else {
        html! {}
    };

    let body = if playlists.is_empty() && *failed {
        html! {
            <NoContent
                icon="Playlist"
                text={translate.t("LABEL.MUSIC_LOAD_FAILED")}
                hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")}
                action_label={translate.t("LABEL.RETRY")}
                action_icon="Refresh"
                onaction={on_retry}
            />
        }
    } else if playlists.is_empty() && *loading {
        html! { <SkeletonCards count={6} /> }
    } else if playlists.is_empty() {
        html! {
            <NoContent icon="Playlist" text={translate.t("LABEL.MUSIC_BROWSE_PLAYLISTS_EMPTY")} hint={translate.t("LABEL.MUSIC_BROWSE_PLAYLISTS_EMPTY_HINT")} />
        }
    } else {
        let has_own = playlists.iter().any(|playlist| playlist.owner == username);
        let has_public = playlists.iter().any(|playlist| playlist.owner != username);
        html! {
            <>
                if has_own {
                    <ShelfHeading title={translate.t("LABEL.MUSIC_BROWSE_OWN_PLAYLISTS")} />
                    <div class="tp__music-tab__card-grid">
                        { for playlists.iter().filter(|playlist| playlist.owner == username).map(|playlist| html! {
                            <PlaylistCard playlist={playlist.clone()} on_open_playlist={props.on_open_playlist.clone()} />
                        }) }
                    </div>
                }
                if has_public {
                    <ShelfHeading title={translate.t("LABEL.MUSIC_BROWSE_PUBLIC_PLAYLISTS")} />
                    <div class="tp__music-tab__card-grid">
                        { for playlists.iter().filter(|playlist| playlist.owner != username).map(|playlist| html! {
                            <PlaylistCard playlist={playlist.clone()} on_open_playlist={props.on_open_playlist.clone()} />
                        }) }
                    </div>
                }
                if *failed {
                    <div class="tp__music-tab__load-more">
                        <TextButton
                            name="music-playlists-retry"
                            class="secondary"
                            title={translate.t("LABEL.RETRY")}
                            disabled={*loading}
                            onclick={on_retry_clicked}
                        />
                    </div>
                }
                <InfiniteScrollTrigger {on_reached} />
                if window.has_more() {
                    <div class="tp__music-tab__load-more">
                        <TextButton
                            name="music-playlists-more"
                            class="secondary"
                            title={translate.t("LABEL.MUSIC_BROWSE_LOAD_MORE")}
                            disabled={*loading}
                            onclick={load_more}
                        />
                    </div>
                }
            </>
        }
    };

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__toolbar-row">
                <ShelfHeading title={translate.t("LABEL.PLAYLISTS")} />
                <div class="tp__music-tab__toolbar-actions">
                    <TextButton
                        name="music-import-spotify"
                        icon="Download"
                        class="secondary"
                        title={translate.t("LABEL.MUSIC_IMPORT_SPOTIFY")}
                        onclick={open_import}
                    />
                    <TextButton
                        name="music-new-playlist"
                        icon="Add"
                        class="primary"
                        title={translate.t("LABEL.MUSIC_BROWSE_NEW_PLAYLIST")}
                        onclick={open_create}
                    />
                </div>
            </div>
            { body }
            { create_dialog }
            { import_dialog }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_intersecting_entry_loads_the_next_page() {
        assert!(!any_entry_intersecting(&[]), "no entries load nothing");
        assert!(!any_entry_intersecting(&[false]), "leaving the viewport loads nothing");
        assert!(!any_entry_intersecting(&[false, false]), "entries outside the viewport load nothing");
        assert!(any_entry_intersecting(&[true]), "an intersecting entry loads");
        assert!(any_entry_intersecting(&[false, true, false]), "one intersecting entry loads");
    }
}
