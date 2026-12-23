use super::{
    detail::{AlbumPage, ArtistPage, GenrePage, PlaylistPage},
    home::HomePage,
    library::{AlbumsPage, ArtistsPage, GenresPage, PlaylistsPage, SongsPage},
    menus::{AddToPlaylistDialog, AddToPlaylistTarget},
    model::{
        playlist_deletion_navigates, use_music_read_only, BackAction, HistoryBookkeeper, MusicRoute, MusicSection,
        RouteEntry, RouteStack,
    },
    player::provider::{use_music_player_context, MusicNavCallbacks},
    radio::RadioPage,
    search::SearchPage,
};
use crate::{
    app::components::{menu_item::MenuItem, Breadcrumbs, IconButton},
    i18n::use_translation,
};
use shared::model::{MusicPlaylistDto, MusicTrackDto};
use std::rc::Rc;
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use web_sys::window;
use yew::prelude::*;

/// The history state key that carries the music stack id of
/// one entry, so a popstate arrival restores its destination
/// entry on Back and Forward alike.
const HISTORY_STATE_KEY: &str = "tuliproxMusicHistoryId";

/// The history state key that carries the mount token. Browser
/// history outlives a reload or a sign-out, and a new mount
/// counts its ids from the start again, so an entry from an
/// earlier mount must never match.
const HISTORY_MOUNT_KEY: &str = "tuliproxMusicMount";

fn music_history_state(mount: u64, history_id: u64) -> JsValue {
    let state = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&state, &JsValue::from(HISTORY_STATE_KEY), &JsValue::from(history_id as f64));
    let _ = js_sys::Reflect::set(&state, &JsValue::from(HISTORY_MOUNT_KEY), &JsValue::from(mount as f64));
    state.into()
}

/// Pushes one history entry for a detail page, stamped with
/// the id of the stack at push time. The URL stays untouched
/// (no hash change).
fn push_music_history_entry(mount: u64, history_id: u64) {
    if let Some(win) = window() {
        if let Ok(history) = win.history() {
            let _ = history.push_state_with_url(&music_history_state(mount, history_id), "", None);
        }
    }
}

/// Restamps the current browser entry with a root id: after a
/// reset allocated a new root there, and before the first detail
/// push above a root, so one Back from that detail lands on an
/// entry carrying the active root.
fn replace_music_history_entry(mount: u64, history_id: u64) {
    if let Some(win) = window() {
        if let Ok(history) = win.history() {
            let _ = history.replace_state_with_url(&music_history_state(mount, history_id), "", None);
        }
    }
}

/// Publishes one detail opening: restamps the entry below with
/// the active parent id, then pushes the detail entry.
fn publish_detail_opening(mount: u64, opened: Option<DetailOpening>) {
    let Some(opened) = opened else { return };
    replace_music_history_entry(mount, opened.parent_id);
    push_music_history_entry(mount, opened.history_id);
}

/// A fresh token per music tab mount, kept within the integer
/// range a JS number holds exactly.
fn new_mount_token() -> u64 { (js_sys::Math::random() * 9_007_199_254_740_991.0) as u64 }

/// Reads the music stack id a popstate arrival carries, or
/// none when the destination entry is no music entry of this
/// mount.
fn history_destination(event: &web_sys::Event, mount: u64) -> Option<u64> {
    let object: &JsValue = event.as_ref();
    let state = js_sys::Reflect::get(object, &JsValue::from("state")).ok()?;
    if state.is_null() || state.is_undefined() {
        return None;
    }
    let entry_mount = js_sys::Reflect::get(&state, &JsValue::from(HISTORY_MOUNT_KEY)).ok()?.as_f64()?;
    if entry_mount != mount as f64 {
        return None;
    }
    let value = js_sys::Reflect::get(&state, &JsValue::from(HISTORY_STATE_KEY)).ok()?;
    let number = value.as_f64()?;
    if number.is_finite() && number >= 0.0 {
        Some(number as u64)
    } else {
        None
    }
}

/// The route stack and its history bookkeeping behind one
/// shared cell. Long-lived handlers (the popstate listener and
/// the registered now-playing callbacks) capture this cell, so
/// they always read and write the live navigation state; the
/// version counter drives re-renders through the tick handle.
struct NavState {
    stack: RouteStack,
    history: HistoryBookkeeper,
    version: u64,
    mount: u64,
}

impl Default for NavState {
    fn default() -> Self {
        Self { stack: RouteStack::default(), history: HistoryBookkeeper::new(), version: 0, mount: new_mount_token() }
    }
}

/// The history writes one detail opening needs.
struct DetailOpening {
    parent_id: u64,
    history_id: u64,
}

/// Opens one detail entry on both live stacks in place and
/// reports the history writes for it when one must be pushed.
/// The entry below the new detail is restamped with the active
/// parent id, so one Back from the detail always lands on a known
/// entry, even after a Back onto a retired or foreign entry.
/// No stack or bookkeeper clone crosses the update.
fn open_in_place(state: &mut NavState, entry: RouteEntry) -> Option<DetailOpening> {
    let parent_id = state.history.current_id();
    let before = state.stack.depth();
    state.stack.open(entry);
    let after = state.stack.depth();
    let history_id = state.history.on_detail_opened(before, after, state.stack.entries())?;
    Some(DetailOpening { parent_id, history_id })
}

/// Runs one navigation update in the shared cell, bumps its
/// version, and publishes the version to the render tick after
/// releasing the borrow.
fn with_nav<R>(
    cell: &std::rc::Rc<std::cell::RefCell<NavState>>,
    tick: &UseStateHandle<u64>,
    update: impl FnOnce(&mut NavState) -> R,
) -> R {
    let (result, version) = {
        let mut guard = cell.borrow_mut();
        let result = update(&mut guard);
        guard.version = guard.version.wrapping_add(1);
        (result, guard.version)
    };
    tick.set(version);
    result
}

/// Navigation callbacks every browse page receives from the tab shell.
#[derive(Properties, Clone, PartialEq)]
pub struct MusicPageProps {
    pub on_open_album: Callback<(String, String)>,
    pub on_open_artist: Callback<(String, String)>,
    pub on_open_genre: Callback<String>,
    pub on_open_playlist: Callback<MusicPlaylistDto>,
    pub on_add_to_playlist: Callback<MusicTrackDto>,
}

/// The music tab: a sub-navigation over the browse sections (a left
/// column on wide screens, a scrollable chip row on narrow ones)
/// and the open page inside it. Detail pages stack over their
/// section with a back button and breadcrumbs; the stack lives in
/// component state.
#[component]
pub fn MusicTab() -> Html {
    let translate = use_translation();
    let nav_state = use_mut_ref(NavState::default);
    let nav_tick = use_state(|| 0u64);
    let _nav_version = *nav_tick;
    let add_track = use_state(|| None::<MusicTrackDto>);
    let player_context = use_music_player_context();
    let read_only = use_music_read_only();

    let go_section = {
        let nav_state = nav_state.clone();
        let nav_tick = nav_tick.clone();
        Callback::from(move |section: MusicSection| {
            let root_id = with_nav(&nav_state, &nav_tick, move |state| {
                state.stack.go_section(section);
                let entries = state.stack.entries().to_vec();
                state.history.reset(&entries)
            });
            replace_music_history_entry(nav_state.borrow().mount, root_id);
        })
    };

    let make_open = |route: fn(String) -> MusicRoute| {
        let nav_state = nav_state.clone();
        let nav_tick = nav_tick.clone();
        Callback::from(move |(id, name): (String, String)| {
            let entry = RouteEntry::detail(route(id), name);
            let (mount, opened) =
                with_nav(&nav_state, &nav_tick, move |state| (state.mount, open_in_place(state, entry)));
            publish_detail_opening(mount, opened);
        })
    };
    let open_album = make_open(MusicRoute::Album);
    let open_artist = make_open(MusicRoute::Artist);

    let open_genre = {
        let nav_state = nav_state.clone();
        let nav_tick = nav_tick.clone();
        Callback::from(move |name: String| {
            let entry = RouteEntry::detail(MusicRoute::Genre(name.clone()), name);
            let (mount, opened) =
                with_nav(&nav_state, &nav_tick, move |state| (state.mount, open_in_place(state, entry)));
            publish_detail_opening(mount, opened);
        })
    };

    let open_playlist = {
        let nav_state = nav_state.clone();
        let nav_tick = nav_tick.clone();
        Callback::from(move |playlist: MusicPlaylistDto| {
            let entry = RouteEntry::detail(MusicRoute::Playlist(playlist.id.clone()), playlist.name.clone());
            let (mount, opened) =
                with_nav(&nav_state, &nav_tick, move |state| (state.mount, open_in_place(state, entry)));
            publish_detail_opening(mount, opened);
        })
    };

    {
        let player_context = player_context.clone();
        let nav = MusicNavCallbacks { open_album: open_album.clone(), open_artist: open_artist.clone() };
        use_effect_with((), move |()| {
            player_context.register_nav(nav);
            let cleanup_context = player_context.clone();
            move || cleanup_context.clear_nav()
        });
    }

    {
        let nav_state = nav_state.clone();
        let nav_tick = nav_tick.clone();
        use_effect_with((), move |()| {
            let nav_state = nav_state.clone();
            let nav_tick = nav_tick.clone();
            let closure = Closure::<dyn FnMut(web_sys::Event)>::wrap(Box::new(move |event: web_sys::Event| {
                let mount = nav_state.borrow().mount;
                let destination = history_destination(&event, mount);
                with_nav(&nav_state, &nav_tick, move |state| {
                    if let Some(entries) = state.history.on_popstate(destination, state.stack.entries()) {
                        state.stack.restore(entries);
                    }
                });
            }));
            if let Some(win) = window() {
                let _ = win.add_event_listener_with_callback("popstate", closure.as_ref().unchecked_ref());
            }
            move || {
                if let Some(win) = window() {
                    let _ = win.remove_event_listener_with_callback("popstate", closure.as_ref().unchecked_ref());
                }
            }
        });
    }

    let add_to_playlist = {
        let add_track = add_track.clone();
        Callback::from(move |track: MusicTrackDto| add_track.set(Some(track)))
    };

    let page_props = MusicPageProps {
        on_open_album: open_album.clone(),
        on_open_artist: open_artist.clone(),
        on_open_genre: open_genre.clone(),
        on_open_playlist: open_playlist.clone(),
        on_add_to_playlist: add_to_playlist.clone(),
    };

    let (stack_snapshot, back_action) = {
        let guard = nav_state.borrow();
        (guard.stack.clone(), guard.history.internal_back())
    };
    let current = stack_snapshot.current().clone();
    let current_section = current.section();

    let on_nav_click = {
        let go_section = go_section.clone();
        Callback::from(move |(name, _event): (String, MouseEvent)| {
            if let Some(section) = MusicSection::ALL.iter().find(|section| section.id() == name) {
                go_section.emit(*section);
            }
        })
    };

    let on_back = {
        let nav_state = nav_state.clone();
        let nav_tick = nav_tick.clone();
        Callback::from(move |_: (String, MouseEvent)| {
            if back_action == BackAction::BrowserHistory {
                if let Some(win) = window() {
                    if let Ok(browser_history) = win.history() {
                        let _ = browser_history.back();
                        return;
                    }
                }
            }
            // A stack only Back rebases the history root on the
            // shortened stack, so a later detail opening and its
            // browser Back and Forward start from the live prefix.
            let root_id = with_nav(&nav_state, &nav_tick, move |state| {
                if state.stack.back() {
                    let entries = state.stack.entries().to_vec();
                    Some(state.history.rebase(&entries))
                } else {
                    None
                }
            });
            if let Some(root_id) = root_id {
                replace_music_history_entry(nav_state.borrow().mount, root_id);
            }
        })
    };

    let on_crumb_click = {
        let nav_state = nav_state.clone();
        let nav_tick = nav_tick.clone();
        Callback::from(move |(_name, index): (String, usize)| {
            let root_id = with_nav(&nav_state, &nav_tick, move |state| {
                state.stack.jump_to(index);
                let entries = state.stack.entries().to_vec();
                state.history.reset(&entries)
            });
            replace_music_history_entry(nav_state.borrow().mount, root_id);
        })
    };

    let crumb_items: Rc<Vec<String>> = Rc::new(
        stack_snapshot
            .entries()
            .iter()
            .map(|entry| match &entry.route {
                MusicRoute::Section(section) => translate.t(section.label_key()),
                MusicRoute::Album(_) => entry_title_or(&entry.title, translate.t("LABEL.MUSIC_BROWSE_ALBUMS")),
                MusicRoute::Artist(_) => entry_title_or(&entry.title, translate.t("LABEL.MUSIC_BROWSE_ARTISTS")),
                MusicRoute::Genre(_) => entry_title_or(&entry.title, translate.t("LABEL.MUSIC_GENRES")),
                MusicRoute::Playlist(_) => entry_title_or(&entry.title, translate.t("LABEL.PLAYLISTS")),
            })
            .collect(),
    );

    let detail_header = if stack_snapshot.depth() > 1 {
        html! {
            <div class="tp__music-tab__detail-header">
                <IconButton
                    name="music-back"
                    icon="ChevronLeft"
                    hint={translate.t("LABEL.BACK")}
                    aria_label={translate.t("LABEL.BACK")}
                    onclick={on_back}
                />
                <Breadcrumbs items={crumb_items} onclick={on_crumb_click} />
            </div>
        }
    } else {
        html! {}
    };

    let page = match &current {
        MusicRoute::Section(MusicSection::Home) => html! { <HomePage page_props={page_props.clone()} /> },
        MusicRoute::Section(MusicSection::Search) => html! { <SearchPage page_props={page_props.clone()} /> },
        MusicRoute::Section(MusicSection::Albums) => html! { <AlbumsPage page_props={page_props.clone()} /> },
        MusicRoute::Section(MusicSection::Artists) => html! { <ArtistsPage page_props={page_props.clone()} /> },
        MusicRoute::Section(MusicSection::Songs) => html! { <SongsPage page_props={page_props.clone()} /> },
        MusicRoute::Section(MusicSection::Genres) => html! { <GenresPage page_props={page_props.clone()} /> },
        MusicRoute::Section(MusicSection::Playlists) => html! { <PlaylistsPage page_props={page_props.clone()} /> },
        MusicRoute::Section(MusicSection::Radio) => html! { <RadioPage page_props={page_props.clone()} /> },
        MusicRoute::Album(album_id) => {
            html! { <AlbumPage album_id={album_id.clone()} page_props={page_props.clone()} /> }
        }
        MusicRoute::Artist(artist_id) => {
            html! { <ArtistPage artist_id={artist_id.clone()} page_props={page_props.clone()} /> }
        }
        MusicRoute::Genre(name) => html! { <GenrePage genre_name={name.clone()} page_props={page_props.clone()} /> },
        MusicRoute::Playlist(playlist_id) => {
            let on_deleted = {
                let nav_state = nav_state.clone();
                let nav_tick = nav_tick.clone();
                let deleted_id = playlist_id.clone();
                Callback::from(move |()| {
                    let deleted_id = deleted_id.clone();
                    let reset_root = with_nav(&nav_state, &nav_tick, move |state| {
                        // The delete may finish after the user
                        // picked another route: only a still
                        // current deleted playlist leaves.
                        if playlist_deletion_navigates(state.stack.current(), &deleted_id) {
                            if !state.stack.back() {
                                state.stack.go_section(MusicSection::Playlists);
                            }
                            let entries = state.stack.entries().to_vec();
                            Some(state.history.reset(&entries))
                        } else {
                            None
                        }
                    });
                    if let Some(root_id) = reset_root {
                        replace_music_history_entry(nav_state.borrow().mount, root_id);
                    }
                })
            };
            html! { <PlaylistPage playlist_id={playlist_id.clone()} {on_deleted} page_props={page_props.clone()} /> }
        }
    };

    let add_dialog = match &*add_track {
        Some(track) => {
            let add_track = add_track.clone();
            html! {
                <AddToPlaylistDialog
                    target={AddToPlaylistTarget::Track(Box::new(track.clone()))}
                    on_close={Callback::from(move |()| add_track.set(None))}
                />
            }
        }
        None => html! {},
    };

    html! {
        <div class="tp__music-tab">
            <nav class="tp__music-tab__nav" aria-label={translate.t("LABEL.MUSIC")}>
                { for MusicSection::ALL.iter().filter(|section| !read_only || !matches!(section, MusicSection::Playlists | MusicSection::Radio)).map(|section| html! {
                    <MenuItem
                        key={section.id()}
                        name={section.id().to_string()}
                        label={translate.t(section.label_key())}
                        icon={section_icon(*section).to_string()}
                        class={if *section == current_section { "active" } else { "" }}
                        onclick={on_nav_click.clone()}
                    />
                }) }
            </nav>
            <main class="tp__music-tab__main">
                { detail_header }
                { page }
            </main>
            { add_dialog }
        </div>
    }
}

fn entry_title_or(title: &str, fallback: String) -> String {
    if title.is_empty() {
        fallback
    } else {
        title.to_string()
    }
}

const fn section_icon(section: MusicSection) -> &'static str {
    match section {
        MusicSection::Home => "Clock",
        MusicSection::Search => "Search",
        MusicSection::Albums => "Gallery",
        MusicSection::Artists => "User",
        MusicSection::Songs => "Playlist",
        MusicSection::Genres => "Music",
        MusicSection::Playlists => "PlaylistAdd",
        MusicSection::Radio => "PlayCircle",
    }
}
