use super::{
    cards::{AlbumCard, CoverImage, SkeletonCards, SkeletonRows},
    menus::{play_list, reconcile_star_overrides_at, use_star_overrides, MusicStarButton, TextInputDialog},
    model::{
        format_duration_secs, group_tracks_by_disc, mosaic_cover_urls, spans_multiple_discs, total_duration_secs,
        SearchGuard, COVER_SIZE_CARD, COVER_SIZE_LARGE, COVER_SIZE_SMALL,
    },
    music_tab::MusicPageProps,
    spotify_import::SpotifyImportDialog,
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
    MusicAlbumDetailDto, MusicArtistDetailDto, MusicGenreDetailDto, MusicPlaylistDetailDto,
    MusicPlaylistUpdateRequestDto, MusicTrackDto,
};
use std::rc::Rc;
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
    let detail = use_state(|| None::<(String, Rc<MusicAlbumDetailDto>)>);
    let failed = use_state(|| None::<String>);
    let retry = use_state(|| 0u32);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the hero button and the track tables.
    // Each accepted detail reconciles its own items at completion.
    let (star_overrides, on_star_overrides) = use_star_overrides();

    {
        let detail = detail.clone();
        let failed = failed.clone();
        let generation = generation.clone();
        let music = Rc::clone(&services.music);
        let star_overrides = star_overrides.clone();
        let on_star_overrides = on_star_overrides.clone();
        let album_id = props.album_id.clone();
        use_effect_with((album_id.clone(), *retry), move |(album_id, _)| {
            detail.set(None);
            failed.set(None);
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_overrides.write_revision();
            let music = music.clone();
            let detail = detail.clone();
            let failed = failed.clone();
            let generation = generation.clone();
            let on_star_overrides = on_star_overrides.clone();
            let album_id = album_id.clone();
            spawn_local(async move {
                let result = music.get_album(&album_id).await;
                if !generation.borrow().is_current(gen) {
                    return;
                }
                match result {
                    Ok(Some(dto)) => {
                        let fresh: Vec<(String, bool)> = std::iter::once((dto.album.id.clone(), dto.album.starred))
                            .chain(dto.tracks.iter().map(|track| (track.id.clone(), track.starred)))
                            .collect();
                        reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                        detail.set(Some((album_id, dto)));
                    }
                    _ => failed.set(Some(album_id)),
                }
            });
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };
    let hero_ref = use_hero_accent((*detail).as_ref().and_then(|loaded| loaded.1.album.cover_url.clone()));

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
    let tracks = Rc::new(detail.tracks.clone());
    let play = {
        let engine = engine.clone();
        let tracks = tracks.clone();
        Callback::from(move |_: String| play_list(&engine, (*tracks).clone(), false))
    };
    let shuffle = {
        let engine = engine.clone();
        let tracks = tracks.clone();
        Callback::from(move |_: String| play_list(&engine, (*tracks).clone(), true))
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

    let tables = if spans_multiple_discs(&detail.tracks) {
        html! {
            <>
                { for group_tracks_by_disc(&detail.tracks).into_iter().map(|group| {
                    let disc_label = match group.disc_no {
                        Some(disc) => translate.t("LABEL.MUSIC_BROWSE_DISC").replace("{disc}", &disc.to_string()),
                        None => translate.t("LABEL.MUSIC_BROWSE_DISC_UNKNOWN"),
                    };
                    html! {
                        <div class="tp__music-tab__disc-group" key={format!("disc-{:?}", group.disc_no)}>
                            <h3 class="tp__music-tab__disc-title">{ disc_label }</h3>
                            <TrackTable
                                tracks={Rc::new(group.tracks)}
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
                <CoverImage cover_url={album.cover_url.clone()} size={COVER_SIZE_LARGE} class="tp__music-tab__hero-cover" />
                <div class="tp__music-tab__hero-text">
                    <h1 class="tp__music-tab__hero-title" title={album.name.clone()}>{ &album.name }</h1>
                    { artist_link }
                    <p class="tp__music-tab__hero-meta">{ meta }</p>
                    <div class="tp__music-tab__hero-actions">
                        <TextButton name="album-play" icon="Play" class="primary" title={translate.t("LABEL.MUSIC_PLAY")} onclick={play} />
                        <TextButton name="album-shuffle" icon="Shuffle" class="secondary" title={translate.t("LABEL.MUSIC_SHUFFLE")} onclick={shuffle} />
                        <MusicStarButton kind={STAR_KIND_ALBUM} id={album.id.clone()} starred={album.starred} overrides={star_overrides.clone()} on_overrides={on_star_overrides.clone()} />
                    </div>
                </div>
            </div>
            { tables }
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
    let detail = use_state(|| None::<(String, Rc<MusicArtistDetailDto>)>);
    let failed = use_state(|| None::<String>);
    let retry = use_state(|| 0u32);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the hero button, the track table and
    // the album cards. Each accepted detail reconciles at completion.
    let (star_overrides, on_star_overrides) = use_star_overrides();

    {
        let detail = detail.clone();
        let failed = failed.clone();
        let generation = generation.clone();
        let music = Rc::clone(&services.music);
        let star_overrides = star_overrides.clone();
        let on_star_overrides = on_star_overrides.clone();
        let artist_id = props.artist_id.clone();
        use_effect_with((artist_id.clone(), *retry), move |(artist_id, _)| {
            detail.set(None);
            failed.set(None);
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_overrides.write_revision();
            let music = music.clone();
            let detail = detail.clone();
            let failed = failed.clone();
            let generation = generation.clone();
            let on_star_overrides = on_star_overrides.clone();
            let artist_id = artist_id.clone();
            spawn_local(async move {
                let result = music.get_artist(&artist_id, 0, 100).await;
                if !generation.borrow().is_current(gen) {
                    return;
                }
                match result {
                    Ok(Some(dto)) => {
                        let fresh: Vec<(String, bool)> = std::iter::once((dto.artist.id.clone(), dto.artist.starred))
                            .chain(dto.top_tracks.iter().map(|track| (track.id.clone(), track.starred)))
                            .chain(dto.albums.iter().map(|album| (album.id.clone(), album.starred)))
                            .collect();
                        reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                        detail.set(Some((artist_id, dto)));
                    }
                    _ => failed.set(Some(artist_id)),
                }
            });
            || ()
        });
    }

    let on_retry = {
        let retry = retry.clone();
        Callback::from(move |()| retry.set(*retry + 1))
    };

    let hero_ref = use_hero_accent((*detail).as_ref().and_then(|loaded| loaded.1.artist.cover_url.clone()));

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
    let top_tracks = Rc::new(detail.top_tracks.clone());
    let play = {
        let engine = engine.clone();
        let top_tracks = top_tracks.clone();
        Callback::from(move |_: String| play_list(&engine, (*top_tracks).clone(), false))
    };
    let shuffle = {
        let engine = engine.clone();
        let top_tracks = top_tracks.clone();
        Callback::from(move |_: String| play_list(&engine, (*top_tracks).clone(), true))
    };

    let meta = translate.t("LABEL.MUSIC_BROWSE_ALBUM_COUNT").replace("{count}", &artist.album_count.to_string());

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__hero tp__music-tab__hero--accent" ref={hero_ref}>
                <CoverImage cover_url={artist.cover_url.clone()} size={COVER_SIZE_LARGE} round=true class="tp__music-tab__hero-cover" />
                <div class="tp__music-tab__hero-text">
                    <h1 class="tp__music-tab__hero-title" title={artist.name.clone()}>{ &artist.name }</h1>
                    <p class="tp__music-tab__hero-meta">{ meta }</p>
                    <div class="tp__music-tab__hero-actions">
                        <TextButton name="artist-play" icon="Play" class="primary" title={translate.t("LABEL.MUSIC_PLAY")} onclick={play} />
                        <TextButton name="artist-shuffle" icon="Shuffle" class="secondary" title={translate.t("LABEL.MUSIC_SHUFFLE")} onclick={shuffle} />
                        <MusicStarButton kind={STAR_KIND_ARTIST} id={artist.id.clone()} starred={artist.starred} overrides={star_overrides.clone()} on_overrides={on_star_overrides.clone()} />
                    </div>
                </div>
            </div>
            if !detail.top_tracks.is_empty() {
                <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_TOP_TRACKS") }</h2>
                <TrackTable
                    tracks={top_tracks.clone()}
                    on_add_to_playlist={nav.on_add_to_playlist.clone()}
                    on_open_album={Some(nav.on_open_album.clone())}
                    on_open_artist={Some(nav.on_open_artist.clone())}
                    overrides={star_overrides.clone()}
                    on_overrides={on_star_overrides.clone()}
                />
            }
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
    let translate = use_translation();
    let detail = use_state(|| None::<(String, Rc<MusicGenreDetailDto>)>);
    let failed = use_state(|| None::<String>);
    let retry = use_state(|| 0u32);
    let generation = use_mut_ref(SearchGuard::new);
    // One star owner for the album cards and the songs table.
    // Each accepted detail reconciles its own items at completion.
    let (star_overrides, on_star_overrides) = use_star_overrides();

    {
        let detail = detail.clone();
        let failed = failed.clone();
        let generation = generation.clone();
        let music = Rc::clone(&services.music);
        let star_overrides = star_overrides.clone();
        let on_star_overrides = on_star_overrides.clone();
        let genre_name = props.genre_name.clone();
        use_effect_with((genre_name.clone(), *retry), move |(genre_name, _)| {
            detail.set(None);
            failed.set(None);
            let gen = generation.borrow_mut().begin();
            let fetch_revision = star_overrides.write_revision();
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
                        let fresh: Vec<(String, bool)> = dto
                            .songs
                            .iter()
                            .map(|track| (track.id.clone(), track.starred))
                            .chain(dto.albums.iter().map(|album| (album.id.clone(), album.starred)))
                            .collect();
                        reconcile_star_overrides_at(&on_star_overrides, fresh, fetch_revision);
                        detail.set(Some((genre_name, dto)));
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
    let songs = Rc::new(detail.songs.clone());
    let truncated = detail.songs.len() < detail.songs_total;

    html! {
        <div class="tp__music-tab__page">
            <div class="tp__music-tab__hero tp__music-tab__hero--compact">
                <div class="tp__music-tab__hero-text">
                    <h1 class="tp__music-tab__hero-title" title={genre.name.clone()}>{ &genre.name }</h1>
                    <p class="tp__music-tab__hero-meta">{ meta }</p>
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
            if !detail.songs.is_empty() {
                <h2 class="tp__music-tab__shelf-title">{ translate.t("LABEL.MUSIC_BROWSE_SONGS") }</h2>
                if truncated {
                    <p class="tp__music-tab__count-hint">
                        { translate.t("LABEL.MUSIC_BROWSE_FIRST_SONGS").replace("{shown}", &detail.songs.len().to_string()).replace("{total}", &detail.songs_total.to_string()) }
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
            if detail.albums.is_empty() && detail.songs.is_empty() {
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
/// table in playlist order.
#[component]
pub fn PlaylistPage(props: &PlaylistPageProps) -> Html {
    let nav = &props.page_props;
    let services = use_service_context();
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let dialog = use_context::<crate::services::DialogService>();
    let detail = use_state(|| None::<(String, Rc<MusicPlaylistDetailDto>)>);
    let failed = use_state(|| None::<String>);
    let retry = use_state(|| 0u32);
    let renaming = use_state(|| false);
    let reimporting = use_state(|| false);
    let busy = use_state(|| false);
    let generation = use_mut_ref(SearchGuard::new);
    let username = services.auth.get_username();

    {
        let detail = detail.clone();
        let failed = failed.clone();
        let generation = generation.clone();
        let music = Rc::clone(&services.music);
        let playlist_id = props.playlist_id.clone();
        use_effect_with((playlist_id.clone(), *retry), move |(playlist_id, _)| {
            detail.set(None);
            failed.set(None);
            let gen = generation.borrow_mut().begin();
            let music = music.clone();
            let detail = detail.clone();
            let failed = failed.clone();
            let generation = generation.clone();
            let playlist_id = playlist_id.clone();
            spawn_local(async move {
                let result = music.get_playlist(&playlist_id).await;
                if !generation.borrow().is_current(gen) {
                    return;
                }
                match result {
                    Ok(Some(dto)) => detail.set(Some((playlist_id, dto))),
                    _ => failed.set(Some(playlist_id)),
                }
            });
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
    let tracks = Rc::new(loaded.tracks.clone());
    let play = {
        let engine = engine.clone();
        let tracks = tracks.clone();
        Callback::from(move |_: String| play_list(&engine, (*tracks).clone(), false))
    };
    let shuffle = {
        let engine = engine.clone();
        let tracks = tracks.clone();
        Callback::from(move |_: String| play_list(&engine, (*tracks).clone(), true))
    };

    let rename_submit = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let detail = detail.clone();
        let renaming = renaming.clone();
        let playlist_id = playlist.id.clone();
        Callback::from(move |name: String| {
            renaming.set(false);
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let detail = detail.clone();
            let playlist_id = playlist_id.clone();
            spawn_local(async move {
                let body = MusicPlaylistUpdateRequestDto { name: Some(name), public: None, track_ids: None };
                match service.update_playlist(&playlist_id, &body).await {
                    Ok(Some(updated)) => {
                        toastr.success(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_RENAMED"));
                        detail.set(Some((playlist_id.clone(), updated)));
                    }
                    _ => toastr.error(translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_FAILED")),
                }
            });
        })
    };

    let toggle_public = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let detail = detail.clone();
        let busy = busy.clone();
        let playlist_id = playlist.id.clone();
        let next_public = !playlist.public;
        Callback::from(move |_: String| {
            if *busy {
                return;
            }
            busy.set(true);
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let detail = detail.clone();
            let busy = busy.clone();
            let playlist_id = playlist_id.clone();
            spawn_local(async move {
                let body = MusicPlaylistUpdateRequestDto { name: None, public: Some(next_public), track_ids: None };
                match service.update_playlist(&playlist_id, &body).await {
                    Ok(Some(updated)) => {
                        toastr.success(translate.t(if next_public {
                            "LABEL.MUSIC_BROWSE_PLAYLIST_PUBLIC"
                        } else {
                            "LABEL.MUSIC_BROWSE_PLAYLIST_PRIVATE"
                        }));
                        detail.set(Some((playlist_id.clone(), updated)));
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
        let detail = detail.clone();
        let busy = busy.clone();
        let playlist_id = playlist.id.clone();
        let current_tracks = loaded.tracks.clone();
        Some(Callback::from(move |track: MusicTrackDto| {
            if *busy {
                return;
            }
            busy.set(true);
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let detail = detail.clone();
            let busy = busy.clone();
            let playlist_id = playlist_id.clone();
            let current_tracks = current_tracks.clone();
            let removed_id = track.id.clone();
            spawn_local(async move {
                let remaining: Vec<String> = current_tracks
                    .iter()
                    .filter(|current| current.id != removed_id)
                    .map(|current| current.id.clone())
                    .collect();
                let body = MusicPlaylistUpdateRequestDto { name: None, public: None, track_ids: Some(remaining) };
                match service.update_playlist(&playlist_id, &body).await {
                    Ok(Some(updated)) => {
                        toastr.success(translate.t("LABEL.MUSIC_BROWSE_REMOVED_FROM_PLAYLIST"));
                        detail.set(Some((playlist_id.clone(), updated)));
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
        Callback::from(move |_: String| renaming.set(true))
    };
    let close_rename = {
        let renaming = renaming.clone();
        Callback::from(move |()| renaming.set(false))
    };

    let open_reimport = {
        let reimporting = reimporting.clone();
        Callback::from(move |_: String| reimporting.set(true))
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
        format_duration_secs(Some(total_duration_secs(&loaded.tracks))),
        translate.t(if playlist.public { "LABEL.MUSIC_BROWSE_PUBLIC" } else { "LABEL.MUSIC_BROWSE_PRIVATE" }),
    ]);

    let mosaic_covers = mosaic_cover_urls(&loaded.tracks, 4);
    let mosaic = if mosaic_covers.is_empty() {
        html! { <CoverImage cover_url={None} size={COVER_SIZE_CARD} class="tp__music-tab__hero-cover" /> }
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
                                <TextButton name="playlist-reimport" icon="Refresh" class="secondary" title={translate.t("LABEL.MUSIC_IMPORT_REIMPORT")} onclick={open_reimport} />
                            }
                            <TextButton name="playlist-rename" icon="Edit" class="secondary" title={translate.t("LABEL.MUSIC_BROWSE_RENAME_PLAYLIST")} onclick={open_rename} />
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
            if loaded.tracks.is_empty() {
                <NoContent icon="Playlist" text={translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_EMPTY")} hint={translate.t("LABEL.MUSIC_BROWSE_PLAYLIST_EMPTY_HINT")} />
            } else {
                <TrackTable
                    tracks={tracks}
                    on_add_to_playlist={nav.on_add_to_playlist.clone()}
                    on_open_album={Some(nav.on_open_album.clone())}
                    on_open_artist={Some(nav.on_open_artist.clone())}
                    on_remove={on_remove}
                />
            }
            { rename_dialog }
            { reimport_dialog }
        </div>
    }
}
