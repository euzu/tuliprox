use super::player::provider::use_music_player;
use crate::{
    app::components::{AppIcon, IconButton},
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    services::cover_url_with_size,
};
use shared::model::{MusicAlbumDto, MusicHomeDto, MusicTrackDto};
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

/// Placeholder body of the music tab until the browse pages land:
/// the home shelves as plain rows. Track rows play, queue the next
/// track, or add to the queue; album rows load the album and play
/// its first track.
#[component]
pub fn MusicTabPlaceholder() -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let engine = use_music_player();
    let home = use_state(|| None::<Rc<MusicHomeDto>>);
    let failed = use_state(|| false);

    {
        let home = home.clone();
        let failed = failed.clone();
        let music = Rc::clone(&services.music);
        use_effect_with((), move |()| {
            spawn_local(async move {
                match music.get_home().await {
                    Ok(Some(dto)) => home.set(Some(dto)),
                    _ => failed.set(true),
                }
            });
        });
    }

    let Some(home) = (*home).clone() else {
        let label = if *failed { translate.t("LABEL.MUSIC_LOAD_FAILED") } else { translate.t("LABEL.MUSIC_LOADING") };
        return html! { <div class="tp__music-tab"><p>{ label }</p></div> };
    };

    html! {
        <div class="tp__music-tab">
            { track_shelf(&translate.t("LABEL.MUSIC_QUICK_PICKS"), &home.quick_picks, &engine, &translate) }
            { album_shelf(&translate.t("LABEL.MUSIC_LISTEN_AGAIN"), &home.listen_again, &services.music, &engine, &translate) }
            { track_shelf(&translate.t("LABEL.MUSIC_FORGOTTEN_FAVOURITES"), &home.forgotten_favourites, &engine, &translate) }
            { album_shelf(&translate.t("LABEL.MUSIC_RECENTLY_ADDED"), &home.recently_added, &services.music, &engine, &translate) }
            { genre_shelf(&translate.t("LABEL.MUSIC_GENRES"), &home.genres.iter().map(|genre| genre.name.clone()).collect::<Vec<String>>()) }
        </div>
    }
}

fn track_shelf(
    title: &str,
    tracks: &[MusicTrackDto],
    engine: &Rc<super::player::engine::MusicPlayerEngine>,
    translate: &YewI18n,
) -> Html {
    if tracks.is_empty() {
        return html! {};
    }
    let shelf: Vec<MusicTrackDto> = tracks.to_vec();
    html! {
        <section class="tp__music-tab__shelf">
            <h2>{ title.to_string() }</h2>
            { for shelf.iter().enumerate().map(|(index, track)| {
                let engine_play = engine.clone();
                let shelf_play = shelf.clone();
                let engine_next = engine.clone();
                let engine_add = engine.clone();
                let track_next = track.clone();
                let track_add = track.clone();
                let subtitle = track_subtitle(track);
                html! {
                    <div class="tp__music-tab__row" key={format!("{}-{index}", track.id)}>
                        { row_cover(track) }
                        <span class="tp__music-tab__row-text">
                            <span class="tp__music-tab__row-title">{ &track.title }</span>
                            <span class="tp__music-tab__row-artist">{ subtitle }</span>
                        </span>
                        <IconButton
                            name={format!("play-{index}")}
                            icon="Play"
                            hint={translate.t("LABEL.MUSIC_PLAY")}
                            aria_label={translate.t("LABEL.MUSIC_PLAY")}
                            onclick={Callback::from(move |_: (String, MouseEvent)| engine_play.play_now(shelf_play.clone(), index))}
                        />
                        <IconButton
                            name={format!("next-{index}")}
                            icon="SkipNext"
                            hint={translate.t("LABEL.MUSIC_PLAY_NEXT")}
                            aria_label={translate.t("LABEL.MUSIC_PLAY_NEXT")}
                            onclick={Callback::from(move |_: (String, MouseEvent)| engine_next.play_next(track_next.clone()))}
                        />
                        <IconButton
                            name={format!("add-{index}")}
                            icon="PlaylistAdd"
                            hint={translate.t("LABEL.MUSIC_ADD_TO_QUEUE")}
                            aria_label={translate.t("LABEL.MUSIC_ADD_TO_QUEUE")}
                            onclick={Callback::from(move |_: (String, MouseEvent)| engine_add.add_to_queue(track_add.clone()))}
                        />
                    </div>
                }
            }) }
        </section>
    }
}

fn album_shelf(
    title: &str,
    albums: &[MusicAlbumDto],
    service: &Rc<crate::services::MusicService>,
    engine: &Rc<super::player::engine::MusicPlayerEngine>,
    translate: &YewI18n,
) -> Html {
    if albums.is_empty() {
        return html! {};
    }
    html! {
        <section class="tp__music-tab__shelf">
            <h2>{ title.to_string() }</h2>
            { for albums.iter().map(|album| {
                let service = service.clone();
                let engine = engine.clone();
                let album_id = album.id.clone();
                let label = album_subtitle(album);
                html! {
                    <div class="tp__music-tab__row" key={album.id.clone()}>
                        { album_cover(album) }
                        <span class="tp__music-tab__row-text">
                            <span class="tp__music-tab__row-title">{ &album.name }</span>
                            <span class="tp__music-tab__row-artist">{ label }</span>
                        </span>
                        <IconButton
                            name={format!("album-{}", album.id)}
                            icon="Play"
                            hint={translate.t("LABEL.MUSIC_PLAY")}
                            aria_label={translate.t("LABEL.MUSIC_PLAY")}
                            onclick={Callback::from(move |_: (String, MouseEvent)| {
                                let service = service.clone();
                                let engine = engine.clone();
                                let album_id = album_id.clone();
                                spawn_local(async move {
                                    if let Ok(Some(detail)) = service.get_album(&album_id).await {
                                        if !detail.tracks.is_empty() {
                                            engine.play_now(detail.tracks.clone(), 0);
                                        }
                                    }
                                });
                            })}
                        />
                    </div>
                }
            }) }
        </section>
    }
}

fn genre_shelf(title: &str, genres: &[String]) -> Html {
    if genres.is_empty() {
        return html! {};
    }
    html! {
        <section class="tp__music-tab__shelf">
            <h2>{ title.to_string() }</h2>
            <div class="tp__music-tab__genres">
                { for genres.iter().map(|genre| html! { <span class="tp__music-tab__genre" key={genre.clone()}>{ genre.clone() }</span> }) }
            </div>
        </section>
    }
}

fn row_cover(track: &MusicTrackDto) -> Html {
    match track.cover_url.as_deref() {
        Some(cover_url) => {
            html! { <img class="tp__music-tab__cover" src={cover_url_with_size(cover_url, 128)} alt="" /> }
        }
        None => {
            html! { <span class="tp__music-tab__cover tp__music-tab__cover--empty" aria-hidden="true"><AppIcon name="Music" /></span> }
        }
    }
}

fn album_cover(album: &MusicAlbumDto) -> Html {
    match album.cover_url.as_deref() {
        Some(cover_url) => {
            html! { <img class="tp__music-tab__cover" src={cover_url_with_size(cover_url, 128)} alt="" /> }
        }
        None => {
            html! { <span class="tp__music-tab__cover tp__music-tab__cover--empty" aria-hidden="true"><AppIcon name="Music" /></span> }
        }
    }
}

fn track_subtitle(track: &MusicTrackDto) -> String {
    let artist = track.artist.as_deref().unwrap_or_default();
    let album = track.album.as_deref().unwrap_or_default();
    if artist.is_empty() {
        album.to_string()
    } else if album.is_empty() {
        artist.to_string()
    } else {
        format!("{artist} - {album}")
    }
}

fn album_subtitle(album: &MusicAlbumDto) -> String { album.artist.clone().unwrap_or_default() }
