use super::{
    cards::{AlbumCard, CoverImage, SkeletonCards, SkeletonRows},
    library::InfiniteScrollTrigger,
    menus::{play_source, reconcile_star_overrides_at, use_star_overrides, MusicStarButton, TextInputDialog},
    model::{
        append_page_shared, artist_next_page, artist_page_reconciles_top_tracks, bump_rows_version,
        format_duration_secs, group_tracks_by_disc, mosaic_cover_urls, playlist_edit_still_current,
        playlist_edit_still_current_in_view, playlist_header_applies, playlist_header_keeps_rows, playlist_page_action,
        playlist_page_reconciles_stars, playlist_paging_blocked, playlist_retry_action, spans_multiple_discs,
        top_tracks_page_needs_restart, PlaylistPageAction, PlaylistRetry, SearchGuard, COVER_SIZE_CARD,
        COVER_SIZE_LARGE, COVER_SIZE_SMALL, LIBRARY_PAGE_LIMIT,
    },
    music_tab::MusicPageProps,
    spotify_import::SpotifyImportDialog,
    track_metadata::use_music_edit,
    track_table::TrackTable,
};
use crate::{
    app::components::{NoContent, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
    model::DialogResult,
    services::{cover_url_with_size, STAR_KIND_ALBUM, STAR_KIND_ARTIST},
};
use shared::model::{
    MusicAlbumDto, MusicArtistDto, MusicGenreDto, MusicPlaylistDetailDto, MusicPlaylistDto, MusicPlaylistOp,
    MusicPlaylistOpsRequestDto, MusicTrackDto,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use web_sys::HtmlElement;
use yew::{platform::spawn_local, prelude::*};

/// Sets the artwork accent variable on the hero panel from the
/// cover average. Without a cover or on failure the theme accent
/// shows through the CSS fallback.
#[hook]
fn use_hero_accent(cover_url: Option<String>) -> NodeRef {
    let node_ref = use_node_ref();
    {
        let node_ref = node_ref.clone();
        use_effect_with(cover_url, move |cover_url| {
            match cover_url.as_deref().filter(|url| !url.is_empty()) {
                Some(url) => {
                    let sampled = cover_url_with_size(url, 128);
                    let node_ref = node_ref.clone();
                    super::player::accent::load_accent_color(
                        &sampled,
                        super::player::accent::page_is_dark(),
                        Rc::new(move |rgb| {
                            if let Some(element) = node_ref.cast::<HtmlElement>() {
                                super::player::accent::apply_accent(&element, rgb);
                            }
                        }),
                    );
                }
                None => {
                    if let Some(element) = node_ref.cast::<HtmlElement>() {
                        super::player::accent::apply_accent(&element, None);
                    }
                }
            }
            || ()
        });
    }
    node_ref
}

fn meta_line(parts: Vec<String>) -> String {
    parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" - ")
}

/// One loaded album page set: the header plus every track page
/// loaded so far behind one shared rows cell, so appending a
/// page never clones the loaded tracks again.
struct AlbumDetail {
    album: MusicAlbumDto,
    tracks: Rc<RefCell<Vec<MusicTrackDto>>>,
    tracks_total: usize,
}

/// One loaded artist page set: header, albums and top tracks,
/// each behind its own shared rows cell.
struct ArtistDetail {
    artist: MusicArtistDto,
    albums: Rc<RefCell<Vec<MusicAlbumDto>>>,
    albums_total: usize,
    top_tracks: Rc<RefCell<Vec<MusicTrackDto>>>,
    top_tracks_total: usize,
    top_tracks_revision: u64,
}

/// One loaded genre detail: header and albums, plus the songs
/// page behind a shared rows buffer.
struct GenreDetail {
    genre: MusicGenreDto,
    albums: Vec<MusicAlbumDto>,
    songs: Rc<RefCell<Vec<MusicTrackDto>>>,
    songs_total: usize,
}

/// One loaded playlist prefix: header, total, and every track
/// page loaded so far behind one shared rows cell.
struct PlaylistDetail {
    playlist: MusicPlaylistDto,
    total: usize,
    items: Rc<RefCell<Vec<MusicTrackDto>>>,
}

/// Moves a freshly fetched detail dto out of its shared
/// wrapper when this caller solely owns it, as a fresh fetch
/// answer is; the clone fallback only fires when shared.
fn owned<T: Clone>(rc: Rc<T>) -> T {
    match Rc::try_unwrap(rc) {
        Ok(value) => value,
        Err(rc) => (*rc).clone(),
    }
}

fn playlist_detail_of(dto: Rc<MusicPlaylistDetailDto>) -> Rc<PlaylistDetail> {
    let dto = owned(dto);
    Rc::new(PlaylistDetail { playlist: dto.playlist, total: dto.total, items: Rc::new(RefCell::new(dto.items)) })
}

#[derive(Properties, PartialEq)]
pub struct AlbumPageProps {
    pub album_id: String,
    pub page_props: MusicPageProps,
}

/// The album page: hero with the large cover, metadata, play and
/// shuffle, and the track table grouped by disc on multi-disc albums.
#[component]
pub fn AlbumPage(props: &AlbumPageProps) -> Html {
    let nav = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let detail = use_state(|| None::<(String, Rc<AlbumDetail>)>);
    let failed = use_state(|| None::<String>);
    let loading_more = use_state(|| false);
    // One live counter cell for every rows mutation on this page.
    let rows_version = use_state(|| Rc::new(Cell::new(0u64)));
    let retry = use_state(|| 0u32);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the hero button and the track tables.
    // Each accepted page reconciles only its own items.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    // Loads one track page. Offset zero replaces the loaded
    // detail; later offsets append into the held rows buffer.
    let load_page: Rc<dyn Fn(usize)> = {
        let music = Rc::clone(&services.music);
        let detail = detail.clone();
        let failed = failed.clone();
        let loading_more = loading_more.clone();
        let generation = generation.clone();
        let star_live = star_live.clone();
        let rows_version = rows_version.clone();
        let on_star_overrides = on_star_overrides.clone();
        let album_id = props.album_id.clone();
        Rc::new(move |offset: usize| {
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_live.write_revision();
            loading_more.set(true);
            let music = music.clone();
            let detail = detail.clone();
            let failed = failed.clone();
            let loading_more = loading_more.clone();
            let generation = generation.clone();
            let rows_version = rows_version.clone();
            let on_star_overrides = on_star_overrides.clone();
            let album_id = album_id.clone();
            spawn_local(async move {
                let result = music.get_album(&album_id, offset, LIBRARY_PAGE_LIMIT).await;
                if !generation.borrow().is_current(gen) {
                    return;
                }
                loading_more.set(false);
                match result {
                    Ok(Some(dto)) => {
                        let dto = owned(dto);
                        if offset == 0 {
                            let fresh: Vec<(String, bool)> = std::iter::once((dto.album.id.clone(), dto.album.starred))
                                .chain(dto.tracks.iter().map(|track| (track.id.clone(), track.starred)))
                                .collect();
                            reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                            let loaded = AlbumDetail {
                                album: dto.album,
                                tracks: Rc::new(RefCell::new(dto.tracks)),
                                tracks_total: dto.tracks_total,
                            };
                            detail.set(Some((album_id, Rc::new(loaded))));
                        } else {
                            let held_now = (*detail).clone().filter(|(id, _)| id == &album_id);
                            let Some((_, current)) = held_now else { return };
                            let fresh: Vec<(String, bool)> =
                                dto.tracks.iter().map(|track| (track.id.clone(), track.starred)).collect();
                            let held_tracks = current.tracks.clone();
                            drop(current);
                            append_page_shared(&held_tracks, dto.tracks, offset);
                            reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                            bump_rows_version(&rows_version);
                            let loaded =
                                AlbumDetail { album: dto.album, tracks: held_tracks, tracks_total: dto.tracks_total };
                            detail.set(Some((album_id, Rc::new(loaded))));
                        }
                    }
                    _ => {
                        if offset == 0 {
                            failed.set(Some(album_id));
                        }
                    }
                }
            });
        })
    };

    {
        let detail = detail.clone();
        let failed = failed.clone();
        let load_page = load_page.clone();
        let album_id = props.album_id.clone();
        use_effect_with((album_id.clone(), *retry), move |(_, _)| {
            detail.set(None);
            failed.set(None);
            load_page(0);
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };
    let edit = use_music_edit();
    let hero_ref = use_hero_accent((*detail).as_ref().and_then(|loaded| loaded.1.album.cover_url.clone()));
    let detail_handle = detail.clone();

    let loaded = (*detail).clone().filter(|(id, _)| id == &props.album_id);
    let Some((_, detail)) = loaded else {
        if (*failed).as_deref() == Some(props.album_id.as_str()) {
            return html! {
                <div class="tp__music-tab__page">
                    <NoContent icon="Record" text={translate.t("LABEL.MUSIC_LOAD_FAILED")} hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")} action_label={translate.t("LABEL.RETRY")} action_icon="Refresh" onaction={on_retry} />
                </div>
            };
        }
        return html! { <div class="tp__music-tab__page"><SkeletonRows count={8} /></div> };
    };

    let album = &detail.album;
    let tracks = detail.tracks.clone();
    let select_all_tracks = match &edit {
        Some(controller) => {
            let controller = (*controller).clone();
            let all_tracks: Vec<MusicTrackDto> = detail.tracks.borrow().clone();
            html! {
                <TextButton
                    name="album-select-all"
                    icon="Check"
                    class="secondary"
                    title={translate.t("LABEL.MUSIC_SELECT_ALL_TRACKS")}
                    onclick={Callback::from(move |_: String| controller.select_all(&all_tracks))}
                />
            }
        }
        None => html! {},
    };
    let has_more = tracks.borrow().len() < detail.tracks_total;
    let load_next: Rc<dyn Fn()> = {
        let load_page = load_page.clone();
        let detail_handle = detail_handle.clone();
        let loading_more = loading_more.clone();
        let album_id = props.album_id.clone();
        Rc::new(move || {
            if *loading_more {
                return;
            }
            let loaded_now = (*detail_handle).clone().filter(|(id, _)| id == &album_id);
            if let Some((_, current)) = loaded_now {
                if current.tracks.borrow().len() < current.tracks_total {
                    load_page(current.tracks.borrow().len());
                }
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
    let play = {
        let engine = engine.clone();
        let album_id = album.id.clone();
        Callback::from(move |_: String| play_source(&engine, "album", &album_id, false))
    };
    let shuffle = {
        let engine = engine.clone();
        let album_id = album.id.clone();
        Callback::from(move |_: String| play_source(&engine, "album", &album_id, true))
    };

    let artist_link = match &album.artist_id {
        Some(artist_id) => {
            let artist_name = album.artist.clone().unwrap_or_default();
            let target = (artist_id.clone(), artist_name.clone());
            let callback = nav.on_open_artist.clone();
            html! {
                <TextButton
                    name="album-artist-link"
                    class="tertiary tp__music-tab__hero-link"
                    title={artist_name}
                    onclick={Callback::from(move |_: String| callback.emit(target.clone()))}
                />
            }
        }
        None => html! {},
    };

    let meta = meta_line(vec![
        album.year.map(|year| year.to_string()).unwrap_or_default(),
        album.genre.clone().unwrap_or_default(),
        translate.t("LABEL.MUSIC_BROWSE_TRACK_COUNT").replace("{count}", &album.song_count.to_string()),
        format_duration_secs(Some(album.duration_secs)),
    ]);

    let tables = if spans_multiple_discs(&detail.tracks.borrow()) {
        html! {
            <>
                { for group_tracks_by_disc(&detail.tracks.borrow()).into_iter().map(|group| {
                    let disc_label = match group.disc_no {
                        Some(disc) => translate.t("LABEL.MUSIC_BROWSE_DISC").replace("{disc}", &disc.to_string()),
                        None => translate.t("LABEL.MUSIC_BROWSE_DISC_UNKNOWN"),
                    };
                    html! {
                        <div class="tp__music-tab__disc-group" key={format!("disc-{:?}", group.disc_no)}>
                            <h3 class="tp__music-tab__disc-title">{ disc_label }</h3>
                            <TrackTable
                                tracks={Rc::new(RefCell::new(group.tracks))}
                                rows_version={rows_version.get()}
                                on_add_to_playlist={nav.on_add_to_playlist.clone()}
                                on_open_album={Some(nav.on_open_album.clone())}
                                on_open_artist={Some(nav.on_open_artist.clone())}
                                overrides={star_overrides.clone()}
                                on_overrides={on_star_overrides.clone()}
                            />
                        </div>
                    }
                }) }
            </>
        }
    } else {
        html! {
            <TrackTable
                tracks={tracks.clone()}
                rows_version={rows_version.get()}
                on_add_to_playlist={nav.on_add_to_playlist.clone()}
                on_open_album={Some(nav.on_open_album.clone())}
                on_open_artist={Some(nav.on_open_artist.clone())}
                overrides={star_overrides.clone()}
                on_overrides={on_star_overrides.clone()}
            />
        }
    };

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__hero tp__music-tab__hero--accent" ref={hero_ref}>
                <CoverImage cover_url={album.cover_url.clone()} size={COVER_SIZE_LARGE} class="tp__music-tab__hero-cover" generated_id={album.id.clone()} generated_name={album.name.clone()} />
                <div class="tp__music-tab__hero-text">
                    <h1 class="tp__music-tab__hero-title" title={album.name.clone()}>{ &album.name }</h1>
                    { artist_link }
                    <p class="tp__music-tab__hero-meta">{ meta }</p>
                    <div class="tp__music-tab__hero-actions">
                        <TextButton name="album-play" icon="Play" class="primary" title={translate.t("LABEL.MUSIC_PLAY")} onclick={play} />
                        <TextButton name="album-shuffle" icon="Shuffle" class="secondary" title={translate.t("LABEL.MUSIC_SHUFFLE")} onclick={shuffle} />
                        <MusicStarButton kind={STAR_KIND_ALBUM} id={album.id.clone()} starred={album.starred} overrides={star_overrides.clone()} on_overrides={on_star_overrides.clone()} />
                        { select_all_tracks }
                    </div>
                </div>
            </div>
            { tables }
            if has_more {
                <InfiniteScrollTrigger {on_reached} />
                <div class="tp__music-tab__load-more">
                    <TextButton
                        name="album-tracks-more"
                        class="secondary"
                        title={translate.t("LABEL.MUSIC_BROWSE_LOAD_MORE")}
                        disabled={*loading_more}
                        onclick={load_more}
                    />
                </div>
            }
        </div>
    }
}

#[derive(Properties, PartialEq)]
pub struct ArtistPageProps {
    pub artist_id: String,
    pub page_props: MusicPageProps,
}

/// The artist page: round hero, play and shuffle over the top
/// tracks, the top tracks table, and the albums grid.
#[component]
pub fn ArtistPage(props: &ArtistPageProps) -> Html {
    let nav = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let detail = use_state(|| None::<(String, Rc<ArtistDetail>)>);
    let failed = use_state(|| None::<String>);
    // The offset-zero top-track restart failed: the loaded page
    // stays mounted with its old tracks and only the retry loads.
    let top_restart_failed = use_state(|| false);
    let loading_more = use_state(|| false);
    // One live counter cell for every rows mutation on this page.
    let rows_version = use_state(|| Rc::new(Cell::new(0u64)));
    let retry = use_state(|| 0u32);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the hero button, the track table and
    // the album cards. Each accepted page reconciles its items.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    // Loads one page of top tracks and one of albums. Zero
    // offsets replace the loaded lists; later offsets append
    // into the held rows buffers. While a top-track restart is
    // pending the caller passes advance_top false: the album
    // page of the answer still appends, the top page stays out
    // of the stale top list until the restart retry succeeds.
    let load_page: Rc<dyn Fn(usize, usize, bool)> = {
        let music = Rc::clone(&services.music);
        let detail = detail.clone();
        let failed = failed.clone();
        let loading_more = loading_more.clone();
        let generation = generation.clone();
        let star_live = star_live.clone();
        let rows_version = rows_version.clone();
        let top_restart_failed = top_restart_failed.clone();
        let on_star_overrides = on_star_overrides.clone();
        let artist_id = props.artist_id.clone();
        Rc::new(move |top_offset: usize, albums_offset: usize, advance_top: bool| {
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_live.write_revision();
            loading_more.set(true);
            let music = music.clone();
            let detail = detail.clone();
            let failed = failed.clone();
            let top_restart_failed = top_restart_failed.clone();
            let loading_more = loading_more.clone();
            let generation = generation.clone();
            let star_live = star_live.clone();
            let rows_version = rows_version.clone();
            let on_star_overrides = on_star_overrides.clone();
            let artist_id = artist_id.clone();
            spawn_local(async move {
                let result = music
                    .get_artist(&artist_id, top_offset, LIBRARY_PAGE_LIMIT, albums_offset, LIBRARY_PAGE_LIMIT)
                    .await;
                if !generation.borrow().is_current(gen) {
                    return;
                }
                loading_more.set(false);
                match result {
                    Ok(Some(dto)) => {
                        let dto = owned(dto);
                        let held_now = (*detail).clone().filter(|(id, _)| id == &artist_id);
                        let top_restart = advance_top
                            && top_offset > 0
                            && held_now.as_ref().is_some_and(|(_, current)| {
                                top_tracks_page_needs_restart(
                                    current.top_tracks_revision,
                                    dto.top_tracks_revision,
                                    &current.top_tracks.borrow(),
                                    current.top_tracks_total,
                                    &dto.top_tracks,
                                    dto.top_tracks_total,
                                )
                            });
                        let mut fresh: Vec<(String, bool)> = vec![(dto.artist.id.clone(), dto.artist.starred)];
                        if artist_page_reconciles_top_tracks(advance_top, top_offset, albums_offset, top_restart) {
                            fresh.extend(dto.top_tracks.iter().map(|track| (track.id.clone(), track.starred)));
                        }
                        fresh.extend(dto.albums.iter().map(|album| (album.id.clone(), album.starred)));
                        reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                        if top_offset == 0 && albums_offset == 0 {
                            let loaded = ArtistDetail {
                                artist: dto.artist,
                                albums: Rc::new(RefCell::new(dto.albums)),
                                albums_total: dto.albums_total,
                                top_tracks: Rc::new(RefCell::new(dto.top_tracks)),
                                top_tracks_total: dto.top_tracks_total,
                                top_tracks_revision: dto.top_tracks_revision,
                            };
                            top_restart_failed.set(false);
                            detail.set(Some((artist_id, Rc::new(loaded))));
                        } else {
                            let Some((_, current)) = held_now else { return };
                            let held_tracks = current.top_tracks.clone();
                            let held_albums = current.albums.clone();
                            let held_top_total = current.top_tracks_total;
                            let held_top_revision = current.top_tracks_revision;
                            // A page from a moved ranking restarts
                            // the top list from zero; the album
                            // page of the same answer appends as
                            // usual, independent of the ranking.
                            // The shared cells append in place, so
                            // the loaded page stays mounted while a
                            // restart reloads from offset zero.
                            drop(current);
                            append_page_shared(&held_albums, dto.albums, albums_offset);
                            let albums = held_albums;
                            let (top_tracks, top_tracks_total, top_tracks_revision) = if top_restart {
                                top_restart_failed.set(false);
                                let mounted = ArtistDetail {
                                    artist: dto.artist.clone(),
                                    albums: albums.clone(),
                                    albums_total: dto.albums_total,
                                    top_tracks: held_tracks.clone(),
                                    top_tracks_total: held_top_total,
                                    top_tracks_revision: held_top_revision,
                                };
                                detail.set(Some((artist_id.clone(), Rc::new(mounted))));
                                loading_more.set(true);
                                let restart_revision = star_live.write_revision();
                                let first = music.get_artist(&artist_id, 0, LIBRARY_PAGE_LIMIT, 0, 1).await;
                                if !generation.borrow().is_current(gen) {
                                    return;
                                }
                                loading_more.set(false);
                                if let Ok(Some(first)) = first {
                                    let first = owned(first);
                                    let fresh: Vec<(String, bool)> = first
                                        .top_tracks
                                        .iter()
                                        .map(|track| (track.id.clone(), track.starred))
                                        .collect();
                                    reconcile_star_overrides_at(&on_star_overrides, fresh, restart_revision);
                                    bump_rows_version(&rows_version);
                                    (
                                        Rc::new(RefCell::new(first.top_tracks)),
                                        first.top_tracks_total,
                                        first.top_tracks_revision,
                                    )
                                } else {
                                    top_restart_failed.set(true);
                                    (held_tracks, held_top_total, held_top_revision)
                                }
                            } else if advance_top {
                                append_page_shared(&held_tracks, dto.top_tracks, top_offset);
                                bump_rows_version(&rows_version);
                                (held_tracks, dto.top_tracks_total, dto.top_tracks_revision)
                            } else {
                                (held_tracks, held_top_total, held_top_revision)
                            };
                            let loaded = ArtistDetail {
                                artist: dto.artist,
                                albums,
                                albums_total: dto.albums_total,
                                top_tracks,
                                top_tracks_total,
                                top_tracks_revision,
                            };
                            detail.set(Some((artist_id, Rc::new(loaded))));
                        }
                    }
                    _ => {
                        if top_offset == 0 && albums_offset == 0 {
                            failed.set(Some(artist_id));
                        }
                    }
                }
            });
        })
    };

    // Retries a failed top-track restart from offset zero
    // without discarding the loaded album page.
    let restart_top_tracks: Rc<dyn Fn()> = {
        let music = Rc::clone(&services.music);
        let detail = detail.clone();
        let top_restart_failed = top_restart_failed.clone();
        let loading_more = loading_more.clone();
        let generation = generation.clone();
        let star_live = star_live.clone();
        let on_star_overrides = on_star_overrides.clone();
        let artist_id = props.artist_id.clone();
        Rc::new(move || {
            let gen = generation.borrow_mut().begin();
            let restart_revision = star_live.write_revision();
            loading_more.set(true);
            top_restart_failed.set(false);
            let music = music.clone();
            let detail = detail.clone();
            let top_restart_failed = top_restart_failed.clone();
            let loading_more = loading_more.clone();
            let generation = generation.clone();
            let on_star_overrides = on_star_overrides.clone();
            let artist_id = artist_id.clone();
            spawn_local(async move {
                let first = music.get_artist(&artist_id, 0, LIBRARY_PAGE_LIMIT, 0, 1).await;
                if !generation.borrow().is_current(gen) {
                    return;
                }
                loading_more.set(false);
                match first {
                    Ok(Some(first)) => {
                        let first = owned(first);
                        let fresh: Vec<(String, bool)> =
                            first.top_tracks.iter().map(|track| (track.id.clone(), track.starred)).collect();
                        reconcile_star_overrides_at(&on_star_overrides, fresh, restart_revision);
                        let held_now = (*detail).clone().filter(|(id, _)| id == &artist_id);
                        if let Some((_, current)) = held_now {
                            let loaded = ArtistDetail {
                                artist: current.artist.clone(),
                                albums: current.albums.clone(),
                                albums_total: current.albums_total,
                                top_tracks: Rc::new(RefCell::new(first.top_tracks)),
                                top_tracks_total: first.top_tracks_total,
                                top_tracks_revision: first.top_tracks_revision,
                            };
                            detail.set(Some((artist_id, Rc::new(loaded))));
                        }
                    }
                    _ => top_restart_failed.set(true),
                }
            });
        })
    };

    {
        let detail = detail.clone();
        let failed = failed.clone();
        let top_restart_failed = top_restart_failed.clone();
        let load_page = load_page.clone();
        let artist_id = props.artist_id.clone();
        use_effect_with((artist_id.clone(), *retry), move |(_, _)| {
            detail.set(None);
            failed.set(None);
            top_restart_failed.set(false);
            load_page(0, 0, true);
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };

    let edit = use_music_edit();
    let hero_ref = use_hero_accent((*detail).as_ref().and_then(|loaded| loaded.1.artist.cover_url.clone()));
    let detail_handle = detail.clone();

    let loaded = (*detail).clone().filter(|(id, _)| id == &props.artist_id);
    let Some((_, detail)) = loaded else {
        if (*failed).as_deref() == Some(props.artist_id.as_str()) {
            return html! {
                <div class="tp__music-tab__page">
                    <NoContent icon="User" text={translate.t("LABEL.MUSIC_LOAD_FAILED")} hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")} action_label={translate.t("LABEL.RETRY")} action_icon="Refresh" onaction={on_retry} />
                </div>
            };
        }
        return html! { <div class="tp__music-tab__page"><SkeletonCards count={6} round=true /></div> };
    };

    let artist = &detail.artist;
    let top_tracks = detail.top_tracks.clone();
    let select_all_tracks = match &edit {
        Some(controller) => {
            let controller = (*controller).clone();
            let all_tracks: Vec<MusicTrackDto> = detail.top_tracks.borrow().clone();
            html! {
                <TextButton
                    name="artist-select-all"
                    icon="Check"
                    class="secondary"
                    title={translate.t("LABEL.MUSIC_SELECT_ALL_TRACKS")}
                    onclick={Callback::from(move |_: String| controller.select_all(&all_tracks))}
                />
            }
        }
        None => html! {},
    };
    let has_more_tracks = top_tracks.borrow().len() < detail.top_tracks_total;
    let has_more_albums = detail.albums.borrow().len() < detail.albums_total;
    let has_more = has_more_tracks || has_more_albums;
    let load_next: Rc<dyn Fn()> = {
        let load_page = load_page.clone();
        let detail_handle = detail_handle.clone();
        let loading_more = loading_more.clone();
        let top_restart_failed = top_restart_failed.clone();
        let artist_id = props.artist_id.clone();
        Rc::new(move || {
            if *loading_more {
                return;
            }
            let loaded_now = (*detail_handle).clone().filter(|(id, _)| id == &artist_id);
            if let Some((_, current)) = loaded_now {
                if let Some((top_offset, albums_offset, advance_top)) = artist_next_page(
                    current.top_tracks.borrow().len(),
                    current.top_tracks_total,
                    current.albums.borrow().len(),
                    current.albums_total,
                    *top_restart_failed,
                ) {
                    load_page(top_offset, albums_offset, advance_top);
                }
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
    let on_top_retry = {
        let restart_top_tracks = restart_top_tracks.clone();
        Callback::from(move |_: String| restart_top_tracks())
    };
    let play = {
        let engine = engine.clone();
        let artist_id = artist.id.clone();
        Callback::from(move |_: String| play_source(&engine, "artist", &artist_id, false))
    };
    let shuffle = {
        let engine = engine.clone();
        let artist_id = artist.id.clone();
        Callback::from(move |_: String| play_source(&engine, "artist", &artist_id, true))
    };

    let meta = translate.t("LABEL.MUSIC_BROWSE_ALBUM_COUNT").replace("{count}", &artist.album_count.to_string());

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__hero tp__music-tab__hero--accent" ref={hero_ref}>
                <CoverImage cover_url={artist.cover_url.clone()} size={COVER_SIZE_LARGE} round=true class="tp__music-tab__hero-cover" generated_id={artist.id.clone()} generated_name={artist.name.clone()} />
                <div class="tp__music-tab__hero-text">
                    <h1 class="tp__music-tab__hero-title" title={artist.name.clone()}>{ &artist.name }</h1>
                    <p class="tp__music-tab__hero-meta">{ meta }</p>
                    <div class="tp__music-tab__hero-actions">
                        <TextButton name="artist-play" icon="Play" class="primary" title={translate.t("LABEL.MUSIC_PLAY")} onclick={play} />
                        <TextButton name="artist-shuffle" icon="Shuffle" class="secondary" title={translate.t("LABEL.MUSIC_SHUFFLE")} onclick={shuffle} />
                        <MusicStarButton kind={STAR_KIND_ARTIST} id={artist.id.clone()} starred={artist.starred} overrides={star_overrides.clone()} on_overrides={on_star_overrides.clone()} />
                        { select_all_tracks }
                    </div>
                </div>
            </div>
            if !detail.top_tracks.borrow().is_empty() {
                <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_TOP_TRACKS") }</h2>
                <TrackTable
                    tracks={top_tracks.clone()}
                    rows_version={rows_version.get()}
                    on_add_to_playlist={nav.on_add_to_playlist.clone()}
                    on_open_album={Some(nav.on_open_album.clone())}
                    on_open_artist={Some(nav.on_open_artist.clone())}
                    overrides={star_overrides.clone()}
                    on_overrides={on_star_overrides.clone()}
                />
            }
            if *top_restart_failed {
                <div class="tp__music-tab__load-more">
                    <TextButton
                        name="artist-top-retry"
                        class="secondary"
                        title={translate.t("LABEL.RETRY")}
                        disabled={*loading_more}
                        onclick={on_top_retry}
                    />
                </div>
            }
            if !detail.albums.borrow().is_empty() {
                <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_ALBUMS") }</h2>
                <div class="tp__music-tab__card-grid">
                    { for detail.albums.borrow().iter().map(|album| html! {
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
            if has_more {
                <InfiniteScrollTrigger {on_reached} />
                <div class="tp__music-tab__load-more">
                    <TextButton
                        name="artist-more"
                        class="secondary"
                        title={translate.t("LABEL.MUSIC_BROWSE_LOAD_MORE")}
                        disabled={*loading_more || (*top_restart_failed && !has_more_albums)}
                        onclick={load_more}
                    />
                </div>
            }
        </div>
    }
}

#[derive(Properties, PartialEq)]
pub struct GenrePageProps {
    pub genre_name: String,
    pub page_props: MusicPageProps,
}

/// The genre page: the genre albums grid and its songs table.
#[component]
pub fn GenrePage(props: &GenrePageProps) -> Html {
    let nav = &props.page_props;
    let services = use_service_context();
    let engine = super::player::provider::use_music_player();
    let translate = use_translation();
    let detail = use_state(|| None::<(String, Rc<GenreDetail>)>);
    let failed = use_state(|| None::<String>);
    let retry = use_state(|| 0u32);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the album cards and the songs table.
    // Each accepted detail reconciles its own items at completion.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    {
        let detail = detail.clone();
        let failed = failed.clone();
        let generation = generation.clone();
        let music = Rc::clone(&services.music);
        let star_live = star_live.clone();
        let on_star_overrides = on_star_overrides.clone();
        let genre_name = props.genre_name.clone();
        use_effect_with((genre_name.clone(), *retry), move |(genre_name, _)| {
            detail.set(None);
            failed.set(None);
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_live.write_revision();
            let music = music.clone();
            let detail = detail.clone();
            let failed = failed.clone();
            let generation = generation.clone();
            let on_star_overrides = on_star_overrides.clone();
            let genre_name = genre_name.clone();
            spawn_local(async move {
                let result = music.get_genre(&genre_name, 0, 100).await;
                if !generation.borrow().is_current(gen) {
                    return;
                }
                match result {
                    Ok(Some(dto)) => {
                        let dto = owned(dto);
                        let fresh: Vec<(String, bool)> = dto
                            .songs
                            .iter()
                            .map(|track| (track.id.clone(), track.starred))
                            .chain(dto.albums.iter().map(|album| (album.id.clone(), album.starred)))
                            .collect();
                        reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                        let loaded = GenreDetail {
                            genre: dto.genre,
                            albums: dto.albums,
                            songs: Rc::new(RefCell::new(dto.songs)),
                            songs_total: dto.songs_total,
                        };
                        detail.set(Some((genre_name, Rc::new(loaded))));
                    }
                    _ => failed.set(Some(genre_name)),
                }
            });
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };

    let loaded = (*detail).clone().filter(|(id, _)| id == &props.genre_name);
    let Some((_, detail)) = loaded else {
        if (*failed).as_deref() == Some(props.genre_name.as_str()) {
            return html! {
                <div class="tp__music-tab__page">
                    <NoContent icon="Music" text={translate.t("LABEL.MUSIC_LOAD_FAILED")} hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")} action_label={translate.t("LABEL.RETRY")} action_icon="Refresh" onaction={on_retry} />
                </div>
            };
        }
        return html! { <div class="tp__music-tab__page"><SkeletonRows count={8} /></div> };
    };

    let genre = &detail.genre;
    let meta = translate
        .t("LABEL.MUSIC_BROWSE_GENRE_COUNTS")
        .replace("{songs}", &genre.song_count.to_string())
        .replace("{albums}", &genre.album_count.to_string());
    let songs = detail.songs.clone();
    let truncated = detail.songs.borrow().len() < detail.songs_total;
    let play = {
        let engine = engine.clone();
        let genre_name = genre.name.clone();
        Callback::from(move |_: String| play_source(&engine, "genre", &genre_name, false))
    };
    let shuffle = {
        let engine = engine.clone();
        let genre_name = genre.name.clone();
        Callback::from(move |_: String| play_source(&engine, "genre", &genre_name, true))
    };

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__hero tp__music-tab__hero--compact">
                <div class="tp__music-tab__hero-text">
                    <h1 class="tp__music-tab__hero-title" title={genre.name.clone()}>{ &genre.name }</h1>
                    <p class="tp__music-tab__hero-meta">{ meta }</p>
                    <div class="tp__music-tab__hero-actions">
                        <TextButton name="genre-play" icon="Play" class="primary" title={translate.t("LABEL.MUSIC_PLAY")} onclick={play} />
                        <TextButton name="genre-shuffle" icon="Shuffle" class="secondary" title={translate.t("LABEL.MUSIC_SHUFFLE")} onclick={shuffle} />
                    </div>
                </div>
            </div>
            if !detail.albums.is_empty() {
                <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_ALBUMS") }</h2>
                <div class="tp__music-tab__card-grid">
                    { for detail.albums.iter().map(|album| html! {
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
            if !detail.songs.borrow().is_empty() {
                <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_SONGS") }</h2>
                if truncated {
                    <p class="tp__music-tab__count-hint">
                        { translate.t("LABEL.MUSIC_BROWSE_FIRST_SONGS").replace("{shown}", &detail.songs.borrow().len().to_string()).replace("{total}", &detail.songs_total.to_string()) }
                    </p>
                }
                <TrackTable
                    tracks={songs}
                    on_add_to_playlist={nav.on_add_to_playlist.clone()}
                    on_open_album={Some(nav.on_open_album.clone())}
                    on_open_artist={Some(nav.on_open_artist.clone())}
                    overrides={star_overrides.clone()}
                    on_overrides={on_star_overrides.clone()}
                />
            }
            if detail.albums.is_empty() && detail.songs.borrow().is_empty() {
                <NoContent icon="Music" text={translate.t("LABEL.MUSIC_BROWSE_GENRE_EMPTY")} />
            }
        </div>
    }
}

#[derive(Properties, PartialEq)]
pub struct PlaylistPageProps {
    pub playlist_id: String,
    pub page_props: MusicPageProps,
    #[prop_or_default]
    pub on_deleted: Option<Callback<()>>,
}

/// The playlist page: cover mosaic, owner actions for the owner
/// (rename, public toggle, delete, remove tracks), and the track
/// table in playlist order. Tracks load in pages on scroll;
/// play, shuffle and edits go to the server as sources and
/// small operations, so no full list travels.
#[component]
pub fn PlaylistPage(props: &PlaylistPageProps) -> Html {
    let nav = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let dialog = use_context::<crate::services::DialogService>();
    let detail = use_state(|| None::<(String, Rc<PlaylistDetail>)>);
    let failed = use_state(|| None::<String>);
    let page_failed = use_state(|| false);
    let prefix_target = use_state(|| None::<usize>);
    let retry = use_state(|| 0u32);
    let renaming = use_state(|| false);
    let reimporting = use_state(|| false);
    let busy = use_state(|| false);
    let loading_more = use_state(|| false);
    // One live counter cell for every rows mutation on this page:
    // appends, removals and restarts all bump the same cell.
    let rows_version = use_state(|| Rc::new(Cell::new(0u64)));
    let generation = use_mut_ref(SearchGuard::new);
    let username = services.auth.get_username();
    // Live mirror of the detail state for async completions: a
    // handle moved into a spawned task can read stale, the
    // mirror always holds the detail of the latest render.
    let detail_live = use_mut_ref(|| None::<(String, Rc<PlaylistDetail>)>);
    *detail_live.borrow_mut() = (*detail).clone();
    // One star owner for the track table, reconciled per page.
    let (star_overrides, on_star_overrides, star_live) = use_star_overrides();

    // Loads one track page. Offset zero replaces the loaded
    // detail; later offsets append through the shared paging
    // helper, so a sort-style restart never mixes two lists.
    let load_page: Rc<dyn Fn(usize)> = {
        let music = Rc::clone(&services.music);
        let detail = detail.clone();
        let detail_live = detail_live.clone();
        let failed = failed.clone();
        let page_failed = page_failed.clone();
        let prefix_target = prefix_target.clone();
        let loading_more = loading_more.clone();
        let generation = generation.clone();
        let star_live = star_live.clone();
        let rows_version = rows_version.clone();
        let on_star_overrides = on_star_overrides.clone();
        let playlist_id = props.playlist_id.clone();
        Rc::new(move |offset: usize| {
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_live.write_revision();
            loading_more.set(true);
            let music = music.clone();
            let detail = detail.clone();
            let detail_live = detail_live.clone();
            let failed = failed.clone();
            let page_failed = page_failed.clone();
            let prefix_target = prefix_target.clone();
            let loading_more = loading_more.clone();
            let generation = generation.clone();
            let star_live = star_live.clone();
            let rows_version = rows_version.clone();
            let on_star_overrides = on_star_overrides.clone();
            let playlist_id = playlist_id.clone();
            spawn_local(async move {
                let result = music.get_playlist(&playlist_id, offset, LIBRARY_PAGE_LIMIT).await;
                if !generation.borrow().is_current(gen) {
                    return;
                }
                loading_more.set(false);
                match result {
                    Ok(Some(dto)) => {
                        page_failed.set(false);
                        if offset == 0 {
                            let fresh: Vec<(String, bool)> =
                                dto.items.iter().map(|track| (track.id.clone(), track.starred)).collect();
                            reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                            prefix_target.set(None);
                            detail.set(Some((playlist_id, playlist_detail_of(dto))));
                        } else {
                            let loaded_now = detail_live.borrow().clone().filter(|(id, _)| id == &playlist_id);
                            let held_revisions = loaded_now
                                .as_ref()
                                .map(|(_, current)| (current.playlist.revision, current.playlist.view_revision));
                            let action = playlist_page_action(
                                held_revisions,
                                dto.playlist.revision,
                                dto.playlist.view_revision,
                                offset,
                            );
                            // Only a page the loader installs
                            // reconciles its stars. A restarting
                            // page is discarded, so it must not
                            // clear a confirmed star override of
                            // a held row before the restart lands.
                            if playlist_page_reconciles_stars(action) {
                                let fresh: Vec<(String, bool)> =
                                    dto.items.iter().map(|track| (track.id.clone(), track.starred)).collect();
                                reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                            }
                            match action {
                                PlaylistPageAction::Append => {
                                    let dto = owned(dto);
                                    let Some((_, current)) = loaded_now else { return };
                                    let held_items = current.items.clone();
                                    drop(current);
                                    append_page_shared(&held_items, dto.items, offset);
                                    bump_rows_version(&rows_version);
                                    let loaded =
                                        PlaylistDetail { playlist: dto.playlist, total: dto.total, items: held_items };
                                    detail.set(Some((playlist_id, Rc::new(loaded))));
                                }
                                PlaylistPageAction::Restart => {
                                    // The page carries newer revisions than
                                    // the held rows: discard the held rows
                                    // and restart from offset zero before
                                    // any positional edit can bind to them.
                                    loading_more.set(true);
                                    let restart_revision = star_live.write_revision();
                                    let restarted = music.get_playlist(&playlist_id, 0, LIBRARY_PAGE_LIMIT).await;
                                    if !generation.borrow().is_current(gen) {
                                        return;
                                    }
                                    loading_more.set(false);
                                    match restarted {
                                        Ok(Some(first)) => {
                                            let fresh: Vec<(String, bool)> = first
                                                .items
                                                .iter()
                                                .map(|track| (track.id.clone(), track.starred))
                                                .collect();
                                            reconcile_star_overrides_at(&on_star_overrides, fresh, restart_revision);
                                            bump_rows_version(&rows_version);
                                            detail.set(Some((playlist_id, playlist_detail_of(first))));
                                        }
                                        _ => page_failed.set(true),
                                    }
                                }
                                PlaylistPageAction::Replace => {
                                    bump_rows_version(&rows_version);
                                    detail.set(Some((playlist_id, playlist_detail_of(dto))));
                                }
                            }
                        }
                    }
                    _ => {
                        if offset == 0 {
                            failed.set(Some(playlist_id));
                        } else {
                            // Keep the loaded tracks visible and offer
                            // a retry for the page that did not land.
                            page_failed.set(true);
                        }
                    }
                }
            });
        })
    };

    // Reloads the already loaded prefix page by page after an edit
    // shifted the offsets. Pending page reads retire first, so a
    // late answer from before the edit never lands on top.
    let reload_prefix: Rc<dyn Fn(usize)> = {
        let music = Rc::clone(&services.music);
        let detail = detail.clone();
        let page_failed = page_failed.clone();
        let prefix_target = prefix_target.clone();
        let loading_more = loading_more.clone();
        let generation = generation.clone();
        let star_live = star_live.clone();
        let on_star_overrides = on_star_overrides.clone();
        let playlist_id = props.playlist_id.clone();
        Rc::new(move |count: usize| {
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_live.write_revision();
            loading_more.set(true);
            page_failed.set(false);
            prefix_target.set(Some(count));
            let music = music.clone();
            let detail = detail.clone();
            let page_failed = page_failed.clone();
            let prefix_target = prefix_target.clone();
            let loading_more = loading_more.clone();
            let generation = generation.clone();
            let on_star_overrides = on_star_overrides.clone();
            let playlist_id = playlist_id.clone();
            spawn_local(async move {
                let mut items: Vec<MusicTrackDto> = Vec::new();
                let mut header: Option<MusicPlaylistDto>;
                let mut total: usize;
                let mut revisions: Option<(u64, i64)> = None;
                let mut offset = 0usize;
                loop {
                    if !generation.borrow().is_current(gen) {
                        return;
                    }
                    let result = music.get_playlist(&playlist_id, offset, LIBRARY_PAGE_LIMIT).await;
                    if !generation.borrow().is_current(gen) {
                        return;
                    }
                    if let Ok(Some(dto)) = result {
                        if playlist_page_action(revisions, dto.playlist.revision, dto.playlist.view_revision, offset)
                            == PlaylistPageAction::Restart
                        {
                            // Every accumulated page shares one
                            // revision pair: a page of another pair
                            // restarts the reload from offset zero.
                            items.clear();
                            revisions = Some((dto.playlist.revision, dto.playlist.view_revision));
                            offset = 0;
                            continue;
                        }
                        revisions = Some((dto.playlist.revision, dto.playlist.view_revision));
                        total = dto.total;
                        header = Some(dto.playlist.clone());
                        let page_len = dto.items.len();
                        items.extend(dto.items.iter().cloned());
                        offset += page_len;
                        if offset >= count || page_len == 0 || offset >= total {
                            break;
                        }
                    } else {
                        loading_more.set(false);
                        page_failed.set(true);
                        return;
                    }
                }
                if !generation.borrow().is_current(gen) {
                    return;
                }
                loading_more.set(false);
                if let Some(playlist) = header {
                    prefix_target.set(None);
                    let fresh: Vec<(String, bool)> =
                        items.iter().map(|track| (track.id.clone(), track.starred)).collect();
                    reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                    let loaded = PlaylistDetail { playlist, total, items: Rc::new(RefCell::new(items)) };
                    detail.set(Some((playlist_id, Rc::new(loaded))));
                }
            });
        })
    };

    {
        let detail = detail.clone();
        let failed = failed.clone();
        let load_page = load_page.clone();
        let playlist_id = props.playlist_id.clone();
        let prefix_target = prefix_target.clone();
        use_effect_with((playlist_id.clone(), *retry), move |(_, _)| {
            detail.set(None);
            failed.set(None);
            prefix_target.set(None);
            load_page(0);
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };

    let loaded = (*detail).clone().filter(|(id, _)| id == &props.playlist_id);
    let Some((_, loaded)) = loaded else {
        if (*failed).as_deref() == Some(props.playlist_id.as_str()) {
            return html! {
                <div class="tp__music-tab__page">
                    <NoContent icon="Playlist" text={translate.t("LABEL.MUSIC_LOAD_FAILED")} hint={translate.t("LABEL.MUSIC_BROWSE_LOAD_FAILED_HINT")} action_label={translate.t("LABEL.RETRY")} action_icon="Refresh" onaction={on_retry} />
                </div>
            };
        }
        return html! { <div class="tp__music-tab__page"><SkeletonRows count={8} /></div> };
    };

    let playlist = &loaded.playlist;
    let is_owner = playlist.owner == username;
    let tracks = loaded.items.clone();
    let has_more = tracks.borrow().len() < loaded.total;
    let load_next: Rc<dyn Fn()> = {
        let load_page = load_page.clone();
        let detail = detail.clone();
        let loading_more = loading_more.clone();
        let busy = busy.clone();
        let page_failed = page_failed.clone();
        let prefix_target = prefix_target.clone();
        let playlist_id = playlist.id.clone();
        Rc::new(move || {
            if *loading_more || *busy || playlist_paging_blocked(*page_failed, *prefix_target) {
                return;
            }
            let loaded_now = (*detail).clone().filter(|(id, _)| id == &playlist_id);
            if let Some((_, current)) = loaded_now {
                if current.items.borrow().len() < current.total {
                    load_page(current.items.borrow().len());
                }
            }
        })
    };
    let on_reached = {
        let load_next = load_next.clone();
        Callback::from(move |()| load_next())
    };
    let play = {
        let engine = engine.clone();
        let playlist_id = playlist.id.clone();
        Callback::from(move |_: String| play_source(&engine, "playlist", &playlist_id, false))
    };
    let shuffle = {
        let engine = engine.clone();
        let playlist_id = playlist.id.clone();
        Callback::from(move |_: String| play_source(&engine, "playlist", &playlist_id, true))
    };

    // Applies one header-only ops answer to the loaded detail:
    // the header takes the answer fields, the loaded track page
    // stays, minus the removed row when one went.
    let apply_header: Rc<dyn Fn(MusicPlaylistDto, Option<usize>)> = {
        let detail = detail.clone();
        let detail_live = detail_live.clone();
        let rows_version = rows_version.clone();
        let playlist_id = playlist.id.clone();
        Rc::new(move |header: MusicPlaylistDto, remove_position: Option<usize>| {
            if let Some((id, current)) = detail_live.borrow().clone().filter(|(id, _)| id == &playlist_id) {
                if !playlist_header_applies(current.playlist.revision, header.revision) {
                    // A delayed answer older than the held
                    // header leaves the newer header alone.
                    return;
                }
                let held_items = current.items.clone();
                drop(current);
                if let Some(position) = remove_position {
                    if position < held_items.borrow().len() {
                        held_items.borrow_mut().remove(position);
                        bump_rows_version(&rows_version);
                    }
                }
                let items = held_items;
                let total = usize::try_from(header.song_count).unwrap_or(items.borrow().len());
                let loaded = PlaylistDetail { playlist: header, total, items };
                detail.set(Some((id, Rc::new(loaded))));
            }
        })
    };

    // Retires every pending page read and clears its loading
    // state, so an edit never races a late page answer.
    let retire_page_reads: Rc<dyn Fn()> = {
        let generation = generation.clone();
        let loading_more = loading_more.clone();
        Rc::new(move || {
            generation.borrow_mut().begin();
            loading_more.set(false);
        })
    };

    let rename_submit = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let apply_header = apply_header.clone();
        let retire_page_reads = retire_page_reads.clone();
        let reload_prefix = reload_prefix.clone();
        let renaming = renaming.clone();
        let busy = busy.clone();
        let detail_live = detail_live.clone();
        let playlist_id = playlist.id.clone();
        let revision = playlist.revision;
        let view_revision = playlist.view_revision;
        let loaded_count = loaded.items.borrow().len();
        Callback::from(move |name: String| {
            if *busy {
                return;
            }
            busy.set(true);
            renaming.set(false);
            retire_page_reads();
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let apply_header = apply_header.clone();
            let reload_prefix = reload_prefix.clone();
            let busy = busy.clone();
            let detail_live = detail_live.clone();
            let playlist_id = playlist_id.clone();
            spawn_local(async move {
                let body = MusicPlaylistOpsRequestDto {
                    revision: Some(revision),
                    view_revision: Some(view_revision),
                    ops: vec![MusicPlaylistOp::Rename { name }],
                };
                match service.post_playlist_ops(&playlist_id, &body).await {
                    Ok(Some(header)) => {
                        // Compare against the live detail, not at
                        // submit time: a page read that landed
                        // meanwhile moved the revision, and this
                        // delayed answer reloads instead of
                        // replacing the newer held rows.
                        let held_now = detail_live.borrow().clone().filter(|(id, _)| id == &playlist_id);
                        let live_revision = held_now.as_ref().map(|(_, held)| held.playlist.revision);
                        let accepted = playlist_edit_still_current(live_revision, revision)
                            && held_now.as_ref().is_none_or(|(_, held)| {
                                playlist_header_applies(held.playlist.revision, header.revision)
                            });
                        if accepted {
                            toastr.success(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_RENAMED"));
                            // The rows stay only when they match
                            // the view of the held detail; a newer
                            // view in the answer means the catalog
                            // moved under them, so reload before
                            // any positional edit binds to them.
                            let keeps_rows = held_now.as_ref().is_none_or(|(_, held)| {
                                playlist_header_keeps_rows(held.playlist.view_revision, header.view_revision)
                            });
                            if keeps_rows {
                                apply_header(header, None);
                            } else {
                                reload_prefix(loaded_count);
                            }
                        } else {
                            // The rename landed on the server but
                            // the held detail moved: reload so the
                            // new name and rows come from one read.
                            toastr.success(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_RENAMED"));
                            reload_prefix(loaded_count);
                        }
                    }
                    Err(crate::error::Error::Conflict(_)) => {
                        toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED"));
                        reload_prefix(loaded_count);
                    }
                    _ => toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED")),
                }
                busy.set(false);
            });
        })
    };

    let toggle_public = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let apply_header = apply_header.clone();
        let retire_page_reads = retire_page_reads.clone();
        let reload_prefix = reload_prefix.clone();
        let busy = busy.clone();
        let detail_live = detail_live.clone();
        let playlist_id = playlist.id.clone();
        let next_public = !playlist.public;
        let revision = playlist.revision;
        let view_revision = playlist.view_revision;
        let loaded_count = loaded.items.borrow().len();
        Callback::from(move |_: String| {
            if *busy {
                return;
            }
            busy.set(true);
            retire_page_reads();
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let apply_header = apply_header.clone();
            let reload_prefix = reload_prefix.clone();
            let busy = busy.clone();
            let detail_live = detail_live.clone();
            let playlist_id = playlist_id.clone();
            spawn_local(async move {
                let body = MusicPlaylistOpsRequestDto {
                    revision: Some(revision),
                    view_revision: Some(view_revision),
                    ops: vec![MusicPlaylistOp::SetPublic { public: next_public }],
                };
                match service.post_playlist_ops(&playlist_id, &body).await {
                    Ok(Some(header)) => {
                        let held_now = detail_live.borrow().clone().filter(|(id, _)| id == &playlist_id);
                        let live_revision = held_now.as_ref().map(|(_, held)| held.playlist.revision);
                        let accepted = playlist_edit_still_current(live_revision, revision)
                            && held_now.as_ref().is_none_or(|(_, held)| {
                                playlist_header_applies(held.playlist.revision, header.revision)
                            });
                        if accepted {
                            toastr.success(translate.t(if next_public {
                                "LABEL.MUSIC_BROWSE_PLAYLIST_PUBLIC"
                            } else {
                                "LABEL.MUSIC_BROWSE_PLAYLIST_PRIVATE"
                            }));
                            let keeps_rows = held_now.as_ref().is_none_or(|(_, held)| {
                                playlist_header_keeps_rows(held.playlist.view_revision, header.view_revision)
                            });
                            if keeps_rows {
                                apply_header(header, None);
                            } else {
                                reload_prefix(loaded_count);
                            }
                        } else {
                            // The change landed on the server but
                            // the held detail moved: reload so the
                            // header and rows come from one read.
                            toastr.success(translate.t(if next_public {
                                "LABEL.MUSIC_BROWSE_PLAYLIST_PUBLIC"
                            } else {
                                "LABEL.MUSIC_BROWSE_PLAYLIST_PRIVATE"
                            }));
                            reload_prefix(loaded_count);
                        }
                    }
                    Err(crate::error::Error::Conflict(_)) => {
                        toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED"));
                        reload_prefix(loaded_count);
                    }
                    _ => toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED")),
                }
                busy.set(false);
            });
        })
    };

    let delete_playlist = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let dialog = dialog.clone();
        let busy = busy.clone();
        let playlist_id = playlist.id.clone();
        let playlist_name = playlist.name.clone();
        let on_deleted = props.on_deleted.clone();
        Callback::from(move |_: String| {
            if *busy {
                return;
            }
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let busy = busy.clone();
            let playlist_id = playlist_id.clone();
            let playlist_name = playlist_name.clone();
            let on_deleted = on_deleted.clone();
            let question = translate.t("LABEL.MUSIC_BROWSE_CONFIRM_DELETE_PLAYLIST").replace("{name}", &playlist_name);
            let dialog = dialog.clone();
            spawn_local(async move {
                let Some(dialog) = dialog else { return };
                if dialog.confirm(&question).await != DialogResult::Ok {
                    return;
                }
                busy.set(true);
                match service.delete_playlist(&playlist_id).await {
                    Ok(()) => {
                        toastr.success(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_DELETED"));
                        if let Some(callback) = &on_deleted {
                            callback.emit(());
                        }
                    }
                    Err(_) => toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED")),
                }
                busy.set(false);
            });
        })
    };

    let on_remove = if is_owner {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let apply_header = apply_header.clone();
        let retire_page_reads = retire_page_reads.clone();
        let reload_prefix = reload_prefix.clone();
        let busy = busy.clone();
        let detail_live = detail_live.clone();
        let playlist_id = playlist.id.clone();
        let revision = playlist.revision;
        let view_revision = playlist.view_revision;
        let loaded_count = loaded.items.borrow().len();
        Some(Callback::from(move |(_track, position): (MusicTrackDto, usize)| {
            if *busy {
                return;
            }
            busy.set(true);
            retire_page_reads();
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let apply_header = apply_header.clone();
            let reload_prefix = reload_prefix.clone();
            let busy = busy.clone();
            let detail_live = detail_live.clone();
            let playlist_id = playlist_id.clone();
            spawn_local(async move {
                // The row index is the visible position in the
                // loaded prefix of the playlist; the server maps
                // it to the stored entry and keeps hidden ones.
                // The revision binds the position to the playlist
                // version the row came from.
                let body = MusicPlaylistOpsRequestDto {
                    revision: Some(revision),
                    view_revision: Some(view_revision),
                    ops: vec![MusicPlaylistOp::RemoveAt { positions: vec![position] }],
                };
                match service.post_playlist_ops(&playlist_id, &body).await {
                    Ok(Some(header)) => {
                        // The local rows already match the answer
                        // while the live detail is still the
                        // submitted revision: the removed row
                        // leaves and the header carries the new
                        // revisions, so the next page loads at the
                        // shortened length with no prefix reload.
                        // A moved live revision reloads instead.
                        let live = detail_live
                            .borrow()
                            .clone()
                            .filter(|(id, _)| id == &playlist_id)
                            .map(|(_, held)| (held.playlist.revision, held.playlist.view_revision));
                        toastr.success(translate.t("LABEL.MUSIC_BROWSE_REMOVED_FROM_PLAYLIST"));
                        if playlist_edit_still_current_in_view(live, revision, view_revision) {
                            apply_header(header, Some(position));
                        } else {
                            reload_prefix(loaded_count);
                        }
                    }
                    Err(crate::error::Error::Conflict(_)) => {
                        toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED"));
                        reload_prefix(loaded_count);
                    }
                    _ => toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED")),
                }
                busy.set(false);
            });
        }))
    } else {
        None
    };

    let open_rename = {
        let renaming = renaming.clone();
        let busy = busy.clone();
        Callback::from(move |_: String| {
            if !*busy {
                renaming.set(true);
            }
        })
    };
    let close_rename = {
        let renaming = renaming.clone();
        Callback::from(move |()| renaming.set(false))
    };

    let open_reimport = {
        let reimporting = reimporting.clone();
        let busy = busy.clone();
        Callback::from(move |_: String| {
            if !*busy {
                reimporting.set(true);
            }
        })
    };
    let close_reimport = {
        let reimporting = reimporting.clone();
        Callback::from(move |()| reimporting.set(false))
    };
    let on_reimport_saved = {
        let reimporting = reimporting.clone();
        let retry = retry.clone();
        Callback::from(move |_playlist_id: String| {
            reimporting.set(false);
            retry.set(*retry + 1);
        })
    };

    let reimport_dialog = if *reimporting && is_owner {
        match &playlist.source_url {
            Some(source_url) if !source_url.is_empty() => html! {
                <SpotifyImportDialog
                    initial_link={Some(source_url.clone())}
                    hide_name={true}
                    destination_playlist_id={Some(playlist.id.clone())}
                    destination_revision={Some(playlist.revision)}
                    on_close={close_reimport.clone()}
                    on_saved={on_reimport_saved.clone()}
                />
            },
            _ => html! {},
        }
    } else {
        html! {}
    };

    let rename_dialog = if *renaming && is_owner {
        html! {
            <TextInputDialog
                title={translate.t("LABEL.MUSIC_BROWSE_RENAME_PLAYLIST")}
                initial_value={playlist.name.clone()}
                submit_label={translate.t("LABEL.SAVE")}
                field_label={translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_NAME")}
                on_submit={rename_submit}
                on_close={close_rename}
            />
        }
    } else {
        html! {}
    };

    let meta = meta_line(vec![
        translate.t("LABEL.MUSIC_BROWSE_OWNER").replace("{owner}", &playlist.owner),
        translate.t("LABEL.MUSIC_BROWSE_TRACK_COUNT").replace("{count}", &playlist.song_count.to_string()),
        format_duration_secs(Some(playlist.duration_secs)),
        translate.t(if playlist.public { "LABEL.MUSIC_BROWSE_PUBLIC" } else { "LABEL.MUSIC_BROWSE_PRIVATE" }),
    ]);

    let on_retry_page = {
        let load_page = load_page.clone();
        let reload_prefix = reload_prefix.clone();
        let detail = detail.clone();
        let prefix_target = prefix_target.clone();
        let playlist_id = playlist.id.clone();
        Callback::from(move |_: String| match playlist_retry_action(*prefix_target) {
            PlaylistRetry::ReloadPrefix(count) => reload_prefix(count),
            PlaylistRetry::LoadNextPage => {
                let loaded_now = (*detail).clone().filter(|(id, _)| id == &playlist_id);
                if let Some((_, current)) = loaded_now {
                    load_page(current.items.borrow().len());
                }
            }
        })
    };

    let mosaic_covers = mosaic_cover_urls(&loaded.items.borrow(), 4);
    let mosaic = if mosaic_covers.is_empty() {
        html! { <CoverImage cover_url={None} size={COVER_SIZE_CARD} class="tp__music-tab__hero-cover" generated_id={loaded.playlist.id.clone()} generated_name={loaded.playlist.name.clone()} /> }
    } else {
        html! {
            <div class={classes!("tp__music-tab__mosaic", format!("tp__music-tab__mosaic--{}", mosaic_covers.len()))} aria-hidden="true">
                { for mosaic_covers.iter().map(|url| html! {
                    <CoverImage cover_url={Some(url.clone())} size={COVER_SIZE_SMALL} />
                }) }
            </div>
        }
    };

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__hero">
                { mosaic }
                <div class="tp__music-tab__hero-text">
                    <h1 class="tp__music-tab__hero-title" title={playlist.name.clone()}>{ &playlist.name }</h1>
                    <p class="tp__music-tab__hero-meta">{ meta }</p>
                    <div class="tp__music-tab__hero-actions">
                        <TextButton name="playlist-play" icon="Play" class="primary" title={translate.t("LABEL.MUSIC_PLAY")} onclick={play} />
                        <TextButton name="playlist-shuffle" icon="Shuffle" class="secondary" title={translate.t("LABEL.MUSIC_SHUFFLE")} onclick={shuffle} />
                        if is_owner {
                            if playlist.source_url.as_ref().is_some_and(|url| !url.is_empty()) {
                                <TextButton name="playlist-reimport" icon="Refresh" class="secondary" title={translate.t("LABEL.MUSIC_IMPORT_REIMPORT")} disabled={*busy} onclick={open_reimport} />
                            }
                            <TextButton name="playlist-rename" icon="Edit" class="secondary" title={translate.t("LABEL.MUSIC_BROWSE_RENAME_PLAYLIST")} disabled={*busy} onclick={open_rename} />
                            <TextButton
                                name="playlist-public"
                                icon={if playlist.public { "Lock" } else { "Globe" }}
                                class="secondary"
                                title={translate.t(if playlist.public { "LABEL.MUSIC_BROWSE_MAKE_PRIVATE" } else { "LABEL.MUSIC_BROWSE_MAKE_PUBLIC" })}
                                disabled={*busy}
                                onclick={toggle_public}
                            />
                            <TextButton name="playlist-delete" icon="Delete" class="secondary tp__music-tab__danger" title={translate.t("LABEL.MUSIC_BROWSE_DELETE_PLAYLIST")} disabled={*busy} onclick={delete_playlist} />
                        }
                    </div>
                </div>
            </div>
            if loaded.items.borrow().is_empty() {
                <NoContent icon="Playlist" text={translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_EMPTY")} hint={translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_EMPTY_HINT")} />
            } else {
                <TrackTable
                    tracks={tracks}
                    rows_version={rows_version.get()}
                    on_add_to_playlist={nav.on_add_to_playlist.clone()}
                    on_open_album={Some(nav.on_open_album.clone())}
                    on_open_artist={Some(nav.on_open_artist.clone())}
                    on_remove={on_remove}
                    overrides={star_overrides.clone()}
                    on_overrides={on_star_overrides.clone()}
                />
                if has_more {
                    <InfiniteScrollTrigger on_reached={on_reached.clone()} />
                }
            }
            if *page_failed {
                <div class="tp__music-tab__dialog-hint">
                    <p>{ translate.t("LABEL.MUSIC_LOAD_FAILED") }</p>
                    <TextButton name="playlist-page-retry" icon="Refresh" class="secondary" title={translate.t("LABEL.RETRY")} onclick={on_retry_page} />
                </div>
            }
            { rename_dialog }
            { reimport_dialog }
        </div>
    }
}
