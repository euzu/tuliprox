use super::{
    model::{
        page_restarts_exhausted, playlist_list_page_action, playlist_revision_in, playlist_source, queue_source,
        shuffle_seed_for, use_music_read_only, PlaylistListPageAction, StarOverrides, StarOwnerCell,
    },
    track_metadata::use_music_edit,
};
use crate::{
    app::components::{
        input::Input, selection_first, CustomDialog, DropDownIconButton, DropDownOption, DropDownSelection, IconButton,
        TextButton,
    },
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    services::{STAR_KIND_ALBUM, STAR_KIND_ARTIST, STAR_KIND_TRACK},
};
use shared::model::{
    MusicAlbumDto, MusicArtistDto, MusicPlaylistDto, MusicPlaylistOp, MusicPlaylistOpsRequestDto,
    MusicPlaylistSourceDto, MusicTrackDto,
};

/// Every own playlist for a picker, page by page: the server
/// page cap can hide own playlists behind the first page.
/// Returns none when any page fails, so callers keep the list
/// stale instead of binding an edit to a partial revision set.
/// A total that moves between pages shifts the offsets, so the
/// load restarts from zero within a bounded budget; past it the
/// list stays stale instead of reporting a shifted prefix as
/// the whole list.
async fn fetch_own_playlists(service: &crate::services::MusicService, username: &str) -> Option<Vec<MusicPlaylistDto>> {
    const PAGE: usize = 500;
    let mut own = Vec::new();
    let mut offset = 0usize;
    let mut first_total: Option<usize> = None;
    let mut restarts_used = 0u32;
    loop {
        let page = match service.get_own_playlists(offset, PAGE).await {
            Ok(Some(page)) => page,
            _ => return None,
        };
        let received = page.items.len();
        let total = page.total;
        if playlist_list_page_action(first_total, total, received, offset) == PlaylistListPageAction::Restart {
            if page_restarts_exhausted(restarts_used) {
                return None;
            }
            restarts_used += 1;
            own.clear();
            offset = 0;
            first_total = None;
            continue;
        }
        if offset == 0 {
            first_total = Some(total);
        }
        own.extend(page.items.into_iter().filter(|playlist| playlist.owner == username));
        offset += received;
        if offset >= total {
            return Some(own);
        }
    }
}
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use yew::{platform::spawn_local, prelude::*};

/// One optimistic star write: the item, its server state, and the
/// services the write needs.
pub struct StarToggleRequest {
    pub service: Rc<crate::services::MusicService>,
    pub toastr: Rc<crate::services::ToastrService>,
    pub translate: YewI18n,
    pub kind: &'static str,
    pub id: String,
    pub server_starred: bool,
}

/// One star-overrides update against the current overrides:
/// mutates the live map and reports whether the entry applied.
pub type StarOverrideUpdate = Rc<dyn Fn(&mut StarOverrides) -> bool>;

/// The shared star-overrides owner of one table or page: a
/// render snapshot of the live map, the callback that applies
/// an update to the live cell, and the cell itself for live
/// revision reads at fetch dispatch. Every star surface of the
/// owner (star column, row menu, hero button, cards) writes
/// through the callback, so a write started on one surface
/// blocks the others and a confirmed value shows on all of
/// them. Updates mutate the cell synchronously; the version
/// bump only publishes the next render snapshot.
#[hook]
pub fn use_star_overrides() -> (Rc<StarOverrides>, Callback<StarOverrideUpdate>, Rc<StarOwnerCell>) {
    let live = use_state(|| Rc::new(StarOwnerCell::new()));
    let live_cell = (*live).clone();
    let version = use_state(|| 0u64);
    let apply = {
        let live_cell = live_cell.clone();
        let version = version.clone();
        Callback::from(move |update: StarOverrideUpdate| {
            if live_cell.apply(update.as_ref()) {
                version.set(*version + 1);
            }
        })
    };
    let _ = *version;
    let snapshot = Rc::new(live_cell.snapshot());
    (snapshot, apply, live_cell)
}

/// Reconciles the shared overrides with one freshly accepted DTO
/// list (id and server-starred pairs). Owners emit this from the
/// fetch completion path, never during render, so a confirmed
/// value stays visible over a stale DTO until fresh data lands.
pub fn reconcile_star_overrides(apply: &Callback<StarOverrideUpdate>, fresh: Vec<(String, bool)>) {
    apply.emit(Rc::new(move |current: &mut StarOverrides| {
        current.reconcile_fresh(&fresh);
        true
    }));
}

/// Reconciles the shared overrides with the items of one accepted
/// fetch that recorded `fetch_revision` at its start. Fetch
/// completion paths call this directly, so every accepted
/// response reconciles even when its values equal the previous
/// response, and a rerender with the old DTO never does.
pub fn reconcile_star_overrides_at(
    apply: &Callback<StarOverrideUpdate>,
    fresh: Vec<(String, bool)>,
    fetch_revision: u64,
) {
    apply.emit(Rc::new(move |current: &mut StarOverrides| {
        current.reconcile_fresh_at(&fresh, fetch_revision);
        true
    }));
}

/// Applies one optimistic star toggle: flips the shown state at
/// once and writes to the server. Success confirms the new value
/// in the overrides, so it stays visible until the DTO reflects
/// it; failure restores the last confirmed value with a toast.
/// One write per item runs at a time: a click while a write of
/// the same item is in flight does nothing. Both updates run
/// against the current overrides under this toggle's per-item
/// generation, so a slow older answer cannot overwrite a newer
/// toggle or drop an unrelated entry.
pub fn apply_star_toggle(request: StarToggleRequest, apply: impl Fn(StarOverrideUpdate) + 'static) {
    // The snapshot in the request never gates the toggle: it can
    // still show a settled write as pending. The live update
    // below decides, and its generation comes back synchronously.
    let StarToggleRequest { service, toastr, translate, kind, id, server_starred } = request;
    let accepted_generation = Rc::new(Cell::new(0));
    let accepted_value = Rc::new(Cell::new(false));
    {
        let id = id.clone();
        let accepted_generation = accepted_generation.clone();
        let accepted_value = accepted_value.clone();
        apply(Rc::new(move |current: &mut StarOverrides| {
            // The live overrides decide: the snapshot captured at
            // click time can miss a write started just before.
            let optimistic = !current.effective(&id, server_starred);
            match current.begin_toggle(&id, optimistic) {
                Some(generation) => {
                    accepted_generation.set(generation);
                    accepted_value.set(optimistic);
                    true
                }
                None => false,
            }
        }));
    }
    let generation = accepted_generation.get();
    if generation == 0 {
        return;
    }
    let optimistic = accepted_value.get();
    spawn_local(async move {
        let result = if optimistic { service.star(kind, &id).await } else { service.unstar(kind, &id).await };
        let ok = result.is_ok();
        apply(Rc::new(move |current: &mut StarOverrides| {
            let applied = if ok {
                current.confirm_if_current(&id, generation, optimistic)
            } else {
                current.restore_if_current(&id, generation)
            };
            if !ok && applied {
                toastr.error(translate.t("LABEL.MUSIC_BROWSE_STAR_FAILED"));
            }
            applied
        }));
    });
}

/// The star button of a hero or card header. The shown state lives
/// in the caller's overrides when given; without one the button
/// keeps its own optimistic state.
#[derive(Properties, PartialEq)]
pub struct MusicStarButtonProps {
    pub kind: &'static str,
    pub id: String,
    pub starred: bool,
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn MusicStarButton(props: &MusicStarButtonProps) -> Html {
    // Hooks run before the branch: Yew requires the same hook
    // order on every render, so read-only flipping must not
    // change which hooks fire.
    let read_only = use_music_read_only();
    let services = use_service_context();
    let translate = use_translation();
    let (own_overrides, own_apply, _own_live) = use_star_overrides();
    // Without a shared owner the button reconciles its own map
    // whenever the DTO star value changes to a fresh server value.
    // A shared owner reconciles centrally on its fetch results.
    let shared = props.overrides.is_some();
    {
        let own_apply = own_apply.clone();
        use_effect_with(
            (props.id.clone(), props.starred, shared, read_only),
            move |(id, starred, shared, read_only)| {
                if !*read_only && !*shared {
                    reconcile_star_overrides(&own_apply, vec![(id.clone(), *starred)]);
                }
                || ()
            },
        );
    }
    if read_only {
        return html! {};
    }
    let overrides = props.overrides.clone().unwrap_or_else(|| own_overrides.clone());
    let effective = overrides.effective(&props.id, props.starred);
    let label = translate.t(if effective { "LABEL.MUSIC_UNSTAR" } else { "LABEL.MUSIC_STAR" });

    let onclick = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let on_overrides = props.on_overrides.clone();
        let own_apply = own_apply.clone();
        let kind = props.kind;
        let id = props.id.clone();
        let starred = props.starred;
        let translate = translate.clone();
        Callback::from(move |_: (String, MouseEvent)| {
            let apply_overrides = on_overrides.clone();
            let apply_own = own_apply.clone();
            apply_star_toggle(
                StarToggleRequest {
                    service: service.clone(),
                    toastr: toastr.clone(),
                    translate: translate.clone(),
                    kind,
                    id: id.clone(),
                    server_starred: starred,
                },
                move |update| {
                    if let Some(callback) = &apply_overrides {
                        callback.emit(update);
                    } else {
                        apply_own.emit(update);
                    }
                },
            );
        })
    };

    html! {
        <IconButton
            name={format!("star-{}-{}", props.kind, props.id)}
            icon={if effective { "Star" } else { "StarOutline" }}
            class={if effective { "tp__music-tab__star--active" } else { "" }}
            hint={label.clone()}
            aria_label={label}
            onclick={onclick}
        />
    }
}

/// Builds the drop-down of a track row or tile: play, play next,
/// queue, playlist, star, and the jumps to album and artist.
#[derive(Properties, PartialEq)]
pub struct TrackMenuButtonProps {
    pub track: MusicTrackDto,
    pub play_tracks: Rc<RefCell<Vec<MusicTrackDto>>>,
    pub play_index: usize,
    pub on_add_to_playlist: Callback<MusicTrackDto>,
    #[prop_or_default]
    pub on_open_album: Option<Callback<(String, String)>>,
    #[prop_or_default]
    pub on_open_artist: Option<Callback<(String, String)>>,
    #[prop_or_default]
    pub on_remove: Option<Callback<(MusicTrackDto, usize)>>,
    /// Shared star owner of the enclosing table or page. Without
    /// one the menu keeps its own star state.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn TrackMenuButton(props: &TrackMenuButtonProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let read_only = use_music_read_only();
    let (own_overrides, own_apply, _own_live) = use_star_overrides();
    let shared = props.overrides.is_some();
    {
        let own_apply = own_apply.clone();
        let track_id = props.track.id.clone();
        let starred = props.track.starred;
        use_effect_with((track_id, starred, shared), move |(id, starred, shared)| {
            if !*shared {
                reconcile_star_overrides(&own_apply, vec![(id.clone(), *starred)]);
            }
            || ()
        });
    }
    let overrides = props.overrides.clone().unwrap_or_else(|| own_overrides.clone());
    let track = &props.track;
    let effective_starred = overrides.effective(&track.id, track.starred);

    let mut options: Vec<DropDownOption> = vec![
        DropDownOption::new("play", html! { translate.t("LABEL.MUSIC_PLAY") }, false),
        DropDownOption::new("play_next", html! { translate.t("LABEL.MUSIC_PLAY_NEXT") }, false),
        DropDownOption::new("add_queue", html! { translate.t("LABEL.MUSIC_ADD_TO_QUEUE") }, false),
    ];
    if !read_only {
        options.push(DropDownOption::new(
            "add_playlist",
            html! { translate.t("LABEL.MUSIC_BROWSE_ADD_TO_PLAYLIST") },
            false,
        ));
        options.push(DropDownOption::new(
            "star",
            html! { translate.t(if effective_starred { "LABEL.MUSIC_UNSTAR" } else { "LABEL.MUSIC_STAR" }) },
            false,
        ));
    }
    if track.album_id.is_some() {
        options.push(DropDownOption::new("go_album", html! { translate.t("LABEL.MUSIC_BROWSE_GO_TO_ALBUM") }, false));
    }
    if track.artist_id.is_some() {
        options.push(DropDownOption::new("go_artist", html! { translate.t("LABEL.MUSIC_BROWSE_GO_TO_ARTIST") }, false));
    }
    if props.on_remove.is_some() {
        options.push(DropDownOption::new("remove", html! { translate.t("LABEL.MUSIC_BROWSE_REMOVE_TRACK") }, false));
    }
    let edit = use_music_edit();
    if edit.is_some() {
        options.push(DropDownOption::new("edit_metadata", html! { translate.t("LABEL.MUSIC_EDIT_METADATA") }, false));
    }
    let options = Rc::new(options);

    let on_select = {
        let engine = engine.clone();
        let play_tracks = props.play_tracks.clone();
        let play_index = props.play_index;
        let track = track.clone();
        let on_add_to_playlist = props.on_add_to_playlist.clone();
        let on_open_album = props.on_open_album.clone();
        let on_open_artist = props.on_open_artist.clone();
        let on_remove = props.on_remove.clone();
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let own_apply = own_apply.clone();
        let on_overrides = props.on_overrides.clone();
        let translate = translate.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            let track = track.clone();
            match selection_first(&selection) {
                Some("play") => {
                    engine.play_now(play_tracks.borrow().clone(), play_index);
                }
                Some("play_next") => {
                    engine.play_next(track);
                }
                Some("add_queue") => {
                    engine.add_to_queue(track);
                }
                Some("add_playlist") => on_add_to_playlist.emit(track),
                Some("star") => {
                    let apply_shared = on_overrides.clone();
                    let apply_own = own_apply.clone();
                    apply_star_toggle(
                        StarToggleRequest {
                            service: service.clone(),
                            toastr: toastr.clone(),
                            translate: translate.clone(),
                            kind: STAR_KIND_TRACK,
                            id: track.id.clone(),
                            server_starred: track.starred,
                        },
                        move |update| {
                            if let Some(callback) = &apply_shared {
                                callback.emit(update);
                            } else {
                                apply_own.emit(update);
                            }
                        },
                    );
                }
                Some("go_album") => {
                    if let (Some(album_id), Some(callback)) = (&track.album_id, &on_open_album) {
                        callback.emit((album_id.clone(), track.album.clone().unwrap_or_default()));
                    }
                }
                Some("go_artist") => {
                    if let (Some(artist_id), Some(callback)) = (&track.artist_id, &on_open_artist) {
                        callback.emit((artist_id.clone(), track.artist.clone().unwrap_or_default()));
                    }
                }
                Some("remove") => {
                    if let Some(callback) = &on_remove {
                        callback.emit((track, play_index));
                    }
                }
                Some("edit_metadata") => {
                    if let Some(controller) = &edit {
                        controller.open_editor(track);
                    }
                }
                _ => {}
            }
        })
    };

    html! {
        <DropDownIconButton
            name={format!("track-menu-{}", track.id)}
            icon="Popup"
            aria_label={Some(translate.t("LABEL.MUSIC_BROWSE_ACTIONS"))}
            options={options}
            on_select={on_select}
        />
    }
}

/// Plays one server-side source (a playlist, album, artist or
/// genre), optionally shuffled with a fresh seed. The server
/// expands the visible tracks capped at the queue limit, so
/// the browser sends no track list for the play.
pub fn play_source(engine: &Rc<super::player::engine::MusicPlayerEngine>, kind: &str, id: &str, shuffle: bool) {
    let seed = shuffle_seed_for(shuffle, js_sys::Date::now() as u64);
    engine.play_source(queue_source(kind, id, None, seed));
}

/// Appends one server-side source at the queue end.
pub fn append_source(engine: &Rc<super::player::engine::MusicPlayerEngine>, kind: &str, id: &str) {
    engine.append_source(queue_source(kind, id, None, None));
}

/// Plays an album right away, optionally shuffled.
pub fn play_album(engine: Rc<super::player::engine::MusicPlayerEngine>, album_id: String, shuffle: bool) {
    play_source(&engine, "album", &album_id, shuffle);
}

/// Plays an artist top tracks right away, optionally shuffled.
pub fn play_artist(engine: Rc<super::player::engine::MusicPlayerEngine>, artist_id: String, shuffle: bool) {
    play_source(&engine, "artist", &artist_id, shuffle);
}

/// The drop-down of an album card: play, shuffle, star, and the
/// jump to the artist page.
#[derive(Properties, PartialEq)]
pub struct AlbumMenuButtonProps {
    pub album: MusicAlbumDto,
    #[prop_or_default]
    pub on_open_artist: Option<Callback<(String, String)>>,
    /// Shared star owner of the enclosing page. Without one the
    /// menu keeps its own star state.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn AlbumMenuButton(props: &AlbumMenuButtonProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let read_only = use_music_read_only();
    let (own_overrides, own_apply, _own_live) = use_star_overrides();
    let shared = props.overrides.is_some();
    {
        let own_apply = own_apply.clone();
        let album_id = props.album.id.clone();
        let starred = props.album.starred;
        use_effect_with((album_id, starred, shared), move |(id, starred, shared)| {
            if !*shared {
                reconcile_star_overrides(&own_apply, vec![(id.clone(), *starred)]);
            }
            || ()
        });
    }
    let overrides = props.overrides.clone().unwrap_or_else(|| own_overrides.clone());
    let album = &props.album;
    let effective_starred = overrides.effective(&album.id, album.starred);
    let show_add = use_state(|| false);

    let mut options: Vec<DropDownOption> = vec![
        DropDownOption::new("play", html! { translate.t("LABEL.MUSIC_PLAY") }, false),
        DropDownOption::new("shuffle", html! { translate.t("LABEL.MUSIC_SHUFFLE") }, false),
        DropDownOption::new("add_queue", html! { translate.t("LABEL.MUSIC_ADD_TO_QUEUE") }, false),
    ];
    if !read_only {
        options.push(DropDownOption::new(
            "add_playlist",
            html! { translate.t("LABEL.MUSIC_BROWSE_ADD_TO_PLAYLIST") },
            false,
        ));
        options.push(DropDownOption::new(
            "star",
            html! { translate.t(if effective_starred { "LABEL.MUSIC_UNSTAR" } else { "LABEL.MUSIC_STAR" }) },
            false,
        ));
    }
    if album.artist_id.is_some() {
        options.push(DropDownOption::new("go_artist", html! { translate.t("LABEL.MUSIC_BROWSE_GO_TO_ARTIST") }, false));
    }
    let options = Rc::new(options);

    let on_select = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let engine = engine.clone();
        let album_id = album.id.clone();
        let artist_id = album.artist_id.clone();
        let album_artist_name = album.artist.clone().unwrap_or_default();
        let starred = album.starred;
        let on_open_artist = props.on_open_artist.clone();
        let own_apply = own_apply.clone();
        let on_overrides = props.on_overrides.clone();
        let translate = translate.clone();
        let show_add = show_add.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| match selection_first(&selection) {
            Some("play") => play_album(engine.clone(), album_id.clone(), false),
            Some("shuffle") => play_album(engine.clone(), album_id.clone(), true),
            Some("add_queue") => append_source(&engine, "album", &album_id),
            Some("add_playlist") => show_add.set(true),
            Some("star") => {
                let apply_shared = on_overrides.clone();
                let apply_own = own_apply.clone();
                apply_star_toggle(
                    StarToggleRequest {
                        service: service.clone(),
                        toastr: toastr.clone(),
                        translate: translate.clone(),
                        kind: STAR_KIND_ALBUM,
                        id: album_id.clone(),
                        server_starred: starred,
                    },
                    move |update| {
                        if let Some(callback) = &apply_shared {
                            callback.emit(update);
                        } else {
                            apply_own.emit(update);
                        }
                    },
                );
            }
            Some("go_artist") => {
                if let (Some(artist_id), Some(callback)) = (&artist_id, &on_open_artist) {
                    callback.emit((artist_id.clone(), album_artist_name.clone()));
                }
            }
            _ => {}
        })
    };

    let close_add = {
        let show_add = show_add.clone();
        Callback::from(move |()| show_add.set(false))
    };
    let add_dialog = if *show_add {
        html! {
            <AddToPlaylistDialog
                target={AddToPlaylistTarget::Source(playlist_source("album", &album.id), album.name.clone())}
                on_close={close_add}
            />
        }
    } else {
        html! {}
    };
    html! {
        <>
            <DropDownIconButton
                name={format!("album-menu-{}", album.id)}
                icon="Popup"
                aria_label={Some(translate.t("LABEL.MUSIC_BROWSE_ACTIONS"))}
                options={options}
                on_select={on_select}
            />
            { add_dialog }
        </>
    }
}

/// The drop-down of an artist card: play the top tracks, star, and
/// open the artist page.
#[derive(Properties, PartialEq)]
pub struct ArtistMenuButtonProps {
    pub artist: MusicArtistDto,
    pub on_open_artist: Callback<(String, String)>,
    /// Shared star owner of the enclosing page. Without one the
    /// menu keeps its own star state.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn ArtistMenuButton(props: &ArtistMenuButtonProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let read_only = use_music_read_only();
    let (own_overrides, own_apply, _own_live) = use_star_overrides();
    let shared = props.overrides.is_some();
    {
        let own_apply = own_apply.clone();
        let artist_id = props.artist.id.clone();
        let starred = props.artist.starred;
        use_effect_with((artist_id, starred, shared), move |(id, starred, shared)| {
            if !*shared {
                reconcile_star_overrides(&own_apply, vec![(id.clone(), *starred)]);
            }
            || ()
        });
    }
    let overrides = props.overrides.clone().unwrap_or_else(|| own_overrides.clone());
    let artist = &props.artist;
    let effective_starred = overrides.effective(&artist.id, artist.starred);
    let show_add = use_state(|| false);

    let mut options: Vec<DropDownOption> = vec![
        DropDownOption::new("play", html! { translate.t("LABEL.MUSIC_PLAY") }, false),
        DropDownOption::new("add_queue", html! { translate.t("LABEL.MUSIC_ADD_TO_QUEUE") }, false),
    ];
    if !read_only {
        options.push(DropDownOption::new(
            "add_playlist",
            html! { translate.t("LABEL.MUSIC_BROWSE_ADD_TO_PLAYLIST") },
            false,
        ));
        options.push(DropDownOption::new(
            "star",
            html! { translate.t(if effective_starred { "LABEL.MUSIC_UNSTAR" } else { "LABEL.MUSIC_STAR" }) },
            false,
        ));
    }
    options.push(DropDownOption::new("open", html! { translate.t("LABEL.MUSIC_BROWSE_GO_TO_ARTIST") }, false));
    let options = Rc::new(options);

    let on_select = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let engine = engine.clone();
        let artist_id = artist.id.clone();
        let artist_name = artist.name.clone();
        let starred = artist.starred;
        let on_open_artist = props.on_open_artist.clone();
        let own_apply = own_apply.clone();
        let on_overrides = props.on_overrides.clone();
        let translate = translate.clone();
        let show_add = show_add.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| match selection_first(&selection) {
            Some("play") => play_artist(engine.clone(), artist_id.clone(), false),
            Some("add_queue") => append_source(&engine, "artist", &artist_id),
            Some("add_playlist") => show_add.set(true),
            Some("star") => {
                let apply_shared = on_overrides.clone();
                let apply_own = own_apply.clone();
                apply_star_toggle(
                    StarToggleRequest {
                        service: service.clone(),
                        toastr: toastr.clone(),
                        translate: translate.clone(),
                        kind: STAR_KIND_ARTIST,
                        id: artist_id.clone(),
                        server_starred: starred,
                    },
                    move |update| {
                        if let Some(callback) = &apply_shared {
                            callback.emit(update);
                        } else {
                            apply_own.emit(update);
                        }
                    },
                );
            }
            Some("open") => on_open_artist.emit((artist_id.clone(), artist_name.clone())),
            _ => {}
        })
    };

    let close_add = {
        let show_add = show_add.clone();
        Callback::from(move |()| show_add.set(false))
    };
    let add_dialog = if *show_add {
        html! {
            <AddToPlaylistDialog
                target={AddToPlaylistTarget::Source(playlist_source("artist", &artist.id), artist.name.clone())}
                on_close={close_add}
            />
        }
    } else {
        html! {}
    };
    html! {
        <>
            <DropDownIconButton
                name={format!("artist-menu-{}", artist.id)}
                icon="Popup"
                aria_label={Some(translate.t("LABEL.MUSIC_BROWSE_ACTIONS"))}
                options={options}
                on_select={on_select}
            />
            { add_dialog }
        </>
    }
}

/// What one add-to-playlist dialog appends: one track the user
/// picked, or every visible track of one source (an album or
/// artist) with its display label for the dialog hint.
#[derive(Debug, Clone, PartialEq)]
pub enum AddToPlaylistTarget {
    Track(Box<MusicTrackDto>),
    Source(MusicPlaylistSourceDto, String),
}

/// Dialog that adds one track or one whole source to an own
/// playlist or to a new one. Own playlists come from the paged
/// playlist list filtered by the signed-in user. A source target
/// travels as a source descriptor, so the server expands it.
#[derive(Properties, PartialEq)]
pub struct AddToPlaylistDialogProps {
    pub target: AddToPlaylistTarget,
    pub on_close: Callback<()>,
}

/// Whether an add stays disabled: while a write runs, and
/// while the playlist list is stale after a conflict whose
/// refresh failed. Only a refresh that delivered a current
/// revision clears the stale flag.
fn add_to_playlist_disabled(busy: bool, stale: bool) -> bool { busy || stale }

/// The hint line of the add-to-playlist dialog: the track line
/// for a track target, the source label for a source target.
fn dialog_hint(target: &AddToPlaylistTarget) -> String {
    match target {
        AddToPlaylistTarget::Track(track) => {
            format!("{} - {}", track.title, track.artist.as_deref().unwrap_or_default())
        }
        AddToPlaylistTarget::Source(_, label) => label.clone(),
    }
}

#[component]
pub fn AddToPlaylistDialog(props: &AddToPlaylistDialogProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let is_open = use_state(|| true);
    let playlists = use_state(|| None::<Rc<Vec<shared::model::MusicPlaylistDto>>>);
    let new_name = use_state(String::new);
    let busy = use_state(|| false);
    let stale = use_state(|| false);
    let username = services.auth.get_username();
    let target = props.target.clone();

    {
        let playlists = playlists.clone();
        let stale = stale.clone();
        let service = Rc::clone(&services.music);
        let username = username.clone();
        use_effect_with((), move |()| {
            spawn_local(async move {
                match fetch_own_playlists(&service, &username).await {
                    Some(own) => {
                        playlists.set(Some(Rc::new(own)));
                        stale.set(false);
                    }
                    None => stale.set(true),
                }
            });
        });
    }

    let close = {
        let is_open = is_open.clone();
        let on_close = props.on_close.clone();
        Callback::from(move |()| {
            is_open.set(false);
            on_close.emit(());
        })
    };

    let refresh_username = username.clone();
    let add_to = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let busy = busy.clone();
        let stale = stale.clone();
        let close = close.clone();
        let playlists = playlists.clone();
        let target = target.clone();
        Callback::from(move |playlist_id: String| {
            if *busy {
                return;
            }
            busy.set(true);
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let busy = busy.clone();
            let stale = stale.clone();
            let close = close.clone();
            let playlists = playlists.clone();
            let username = username.clone();
            let target = target.clone();
            spawn_local(async move {
                let op = match &target {
                    AddToPlaylistTarget::Track(track) => MusicPlaylistOp::Append { track_ids: vec![track.id.clone()] },
                    AddToPlaylistTarget::Source(source, _) => MusicPlaylistOp::AppendSource { source: source.clone() },
                };
                let revision = (*playlists).as_deref().and_then(|own| playlist_revision_in(own, &playlist_id));
                let body = MusicPlaylistOpsRequestDto { revision, view_revision: None, ops: vec![op] };
                match service.post_playlist_ops(&playlist_id, &body).await {
                    Ok(_) => {
                        toastr.success(translate.t("LABEL.MUSIC_BROWSE_ADDED_TO_PLAYLIST"));
                        busy.set(false);
                        close.emit(());
                    }
                    Err(crate::error::Error::Conflict(_)) => {
                        // Another edit superseded the revision this
                        // dialog bound to: refresh the list so the
                        // retry adds under the current revision.
                        // A failed refresh leaves the list stale:
                        // Add stays disabled until a retry lands a
                        // current revision.
                        match fetch_own_playlists(&service, &username).await {
                            Some(own) => {
                                playlists.set(Some(Rc::new(own)));
                                stale.set(false);
                            }
                            None => stale.set(true),
                        }
                        toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED"));
                        busy.set(false);
                    }
                    Err(_) => {
                        toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED"));
                        busy.set(false);
                    }
                }
            });
        })
    };

    let refresh_retry = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let busy = busy.clone();
        let stale = stale.clone();
        let playlists = playlists.clone();
        let username = refresh_username.clone();
        Callback::from(move |_: String| {
            if *busy {
                return;
            }
            busy.set(true);
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let busy = busy.clone();
            let stale = stale.clone();
            let playlists = playlists.clone();
            let username = username.clone();
            spawn_local(async move {
                if let Some(own) = fetch_own_playlists(&service, &username).await {
                    playlists.set(Some(Rc::new(own)));
                    stale.set(false);
                } else {
                    stale.set(true);
                    toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED"));
                }
                busy.set(false);
            });
        })
    };

    let create_new = {
        let new_name = new_name.clone();
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let busy = busy.clone();
        let close = close.clone();
        let target = target.clone();
        Callback::from(move |_: String| {
            let name = (*new_name).trim().to_string();
            if name.is_empty() || *busy {
                return;
            }
            busy.set(true);
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let busy = busy.clone();
            let close = close.clone();
            let target = target.clone();
            spawn_local(async move {
                // One create carries the source, so a failed
                // expansion leaves no empty playlist behind and a
                // retry never creates a second one.
                let (track_ids, source) = match &target {
                    AddToPlaylistTarget::Track(track) => (vec![track.id.clone()], None),
                    AddToPlaylistTarget::Source(source, _) => (Vec::new(), Some(source.clone())),
                };
                let body = shared::model::MusicPlaylistCreateRequestDto { name, track_ids, source };
                let created = matches!(service.create_playlist(&body).await, Ok(Some(_)));
                if created {
                    toastr.success(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_CREATED"));
                    busy.set(false);
                    close.emit(());
                } else {
                    toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED"));
                    busy.set(false);
                }
            });
        })
    };

    let on_name_change = {
        let new_name = new_name.clone();
        Callback::from(move |value: String| new_name.set(value))
    };

    let on_cancel = {
        let close = close.clone();
        Callback::from(move |_: String| close.emit(()))
    };

    let on_dialog_close = {
        let close = close.clone();
        Callback::from(move |()| close.emit(()))
    };

    let list = match &*playlists {
        None => html! { <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_LOADING") }</p> },
        Some(own) if own.is_empty() => {
            html! { <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_BROWSE_NO_OWN_PLAYLISTS") }</p> }
        }
        Some(own) => html! {
            <div class="tp__music-tab__dialog-list">
                { for own.iter().map(|playlist| {
                    let add_to = add_to.clone();
                    let playlist_id = playlist.id.clone();
                    let label = playlist.name.clone();
                    html! {
                        <TextButton
                            key={playlist.id.clone()}
                            name={format!("add-to-{}", playlist.id)}
                            icon="PlaylistAdd"
                            class="tertiary tp__music-tab__dialog-playlist"
                            title={label}
                            aria_label={Some(playlist.name.clone())}
                            disabled={add_to_playlist_disabled(*busy, *stale)}
                            onclick={Callback::from(move |_: String| add_to.emit(playlist_id.clone()))}
                        />
                    }
                }) }
            </div>
        },
    };

    let new_name_value = (*new_name).clone();
    if !*is_open {
        return html! {};
    }
    html! {
        <CustomDialog
            open={*is_open}
            class="tp__music-tab__dialog"
            modal=true
            aria_label={Some(translate.t("LABEL.MUSIC_BROWSE_ADD_TO_PLAYLIST"))}
            on_close={Some(on_dialog_close)}
        >
            <h2>{ translate.t("LABEL.MUSIC_BROWSE_ADD_TO_PLAYLIST") }</h2>
            <div class="tp__music-tab__dialog-body">
                <p class="tp__music-tab__dialog-hint">{ dialog_hint(&target) }</p>
                { list }
                if *stale {
                    <div class="tp__music-tab__dialog-hint">
                        <p>{ translate.t("LABEL.MUSIC_LOAD_FAILED") }</p>
                        <TextButton name="music-add-refresh" icon="Refresh" class="secondary" title={translate.t("LABEL.RETRY")} disabled={*busy} onclick={refresh_retry} />
                    </div>
                }
                <div class="tp__music-tab__dialog-new">
                    <Input
                        name="music-new-playlist-name"
                        label={Some(translate.t("LABEL.MUSIC_BROWSE_NEW_PLAYLIST"))}
                        value={new_name_value.clone()}
                        placeholder={Some(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_NAME"))}
                        on_change={Some(on_name_change)}
                    />
                    <TextButton
                        name="music-create-playlist"
                        icon="Add"
                        class="primary"
                        title={translate.t("LABEL.MUSIC_BROWSE_CREATE_PLAYLIST")}
                        disabled={*busy || new_name_value.trim().is_empty()}
                        onclick={create_new}
                    />
                </div>
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="music-add-cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={on_cancel} />
            </div>
        </CustomDialog>
    }
}

/// One-line text dialog (rename, new playlist) in the shared dialog
/// layout: heading, body, toolbar with cancel left and the primary
/// action right. Submitting emits the trimmed text.
#[derive(Properties, PartialEq)]
pub struct TextInputDialogProps {
    pub title: String,
    pub initial_value: String,
    pub submit_label: String,
    pub field_label: String,
    pub on_submit: Callback<String>,
    pub on_close: Callback<()>,
}

#[component]
pub fn TextInputDialog(props: &TextInputDialogProps) -> Html {
    let translate = use_translation();
    let is_open = use_state(|| true);
    let value = use_state(|| props.initial_value.clone());

    let close = {
        let is_open = is_open.clone();
        let on_close = props.on_close.clone();
        Callback::from(move |()| {
            is_open.set(false);
            on_close.emit(());
        })
    };

    let submit = {
        let value = value.clone();
        let on_submit = props.on_submit.clone();
        let close = close.clone();
        Callback::from(move |_: String| {
            let text = (*value).trim().to_string();
            if !text.is_empty() {
                on_submit.emit(text);
                close.emit(());
            }
        })
    };

    let on_change = {
        let value = value.clone();
        Callback::from(move |text: String| value.set(text))
    };

    let on_cancel = {
        let close = close.clone();
        Callback::from(move |_: String| close.emit(()))
    };

    let on_dialog_close = {
        let close = close.clone();
        Callback::from(move |()| close.emit(()))
    };

    if !*is_open {
        return html! {};
    }
    html! {
        <CustomDialog
            open={*is_open}
            class="tp__music-tab__dialog"
            modal=true
            aria_label={Some(props.title.clone())}
            on_close={Some(on_dialog_close)}
        >
            <h2>{ props.title.clone() }</h2>
            <div class="tp__music-tab__dialog-body">
                <Input
                    name="music-text-dialog-input"
                    label={Some(props.field_label.clone())}
                    value={(*value).clone()}
                    on_change={Some(on_change)}
                />
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="music-text-dialog-cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={on_cancel} />
                <TextButton
                    class="primary"
                    name="music-text-dialog-submit"
                    icon="Ok"
                    title={props.submit_label.clone()}
                    disabled={(*value).trim().is_empty()}
                    onclick={submit}
                />
            </div>
        </CustomDialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_stays_disabled_while_busy_or_stale() {
        assert!(!add_to_playlist_disabled(false, false), "an idle fresh dialog can add");
        assert!(add_to_playlist_disabled(true, false), "a running add stays disabled");
        assert!(add_to_playlist_disabled(false, true), "a stale list stays disabled until a refresh lands");
        assert!(add_to_playlist_disabled(true, true));
    }
}
