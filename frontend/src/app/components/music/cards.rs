use super::{
    menus::{
        play_album, reconcile_star_overrides, use_star_overrides, AlbumMenuButton, ArtistMenuButton,
        StarOverrideUpdate, TrackMenuButton,
    },
    model::{track_subtitle, StarOverrides, COVER_SIZE_CARD, COVER_SIZE_SMALL},
    player::provider::use_music_player,
};
use crate::{
    app::components::{AppIcon, IconButton, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
    services::cover_url_with_size,
};
use shared::model::{MusicAlbumDto, MusicArtistDto, MusicGenreDto, MusicTrackDto};
use std::rc::Rc;
use yew::prelude::*;

/// A cover in a fixed square box: the box keeps its aspect ratio
/// before the image loads, so grids do not shift while loading.
#[derive(Properties, PartialEq)]
pub struct CoverImageProps {
    pub cover_url: Option<String>,
    pub size: u32,
    #[prop_or_default]
    pub round: bool,
    #[prop_or_default]
    pub class: Classes,
}

#[component]
pub fn CoverImage(props: &CoverImageProps) -> Html {
    let class = classes!(
        "tp__music-tab__cover-box",
        props.round.then_some("tp__music-tab__cover-box--round"),
        props.class.clone()
    );
    match props.cover_url.as_deref().filter(|url| !url.is_empty()) {
        Some(url) => html! {
            <span {class}>
                <img src={cover_url_with_size(url, props.size)} alt="" loading="lazy" decoding="async" />
            </span>
        },
        None => html! {
            <span {class} aria-hidden="true">
                <span class="tp__music-tab__cover-box__empty"><AppIcon name="Music" /></span>
            </span>
        },
    }
}

/// One song tile of a home or search grid: cover with a hover play
/// button, the title as the play button, the subtitle, and the
/// track context menu.
#[derive(Properties, PartialEq)]
pub struct TrackTileProps {
    pub track: MusicTrackDto,
    pub play_tracks: Rc<Vec<MusicTrackDto>>,
    pub play_index: usize,
    pub on_add_to_playlist: Callback<MusicTrackDto>,
    #[prop_or_default]
    pub on_open_album: Option<Callback<(String, String)>>,
    #[prop_or_default]
    pub on_open_artist: Option<Callback<(String, String)>>,
    /// Shared star owner of the enclosing grid or page. Without
    /// one the tile menu keeps its own star state.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn TrackTile(props: &TrackTileProps) -> Html {
    let translate = use_translation();
    let engine = use_music_player();
    let track = &props.track;

    let play = {
        let engine = engine.clone();
        let play_tracks = props.play_tracks.clone();
        let play_index = props.play_index;
        Callback::from(move |_: String| {
            engine.play_now((*play_tracks).clone(), play_index);
        })
    };
    let play_cover = {
        let play = play.clone();
        Callback::from(move |_: (String, MouseEvent)| play.emit(String::new()))
    };

    html! {
        <div class="tp__music-tab__tile" key={track.id.clone()}>
            <div class="tp__music-tab__tile-cover">
                <CoverImage cover_url={track.cover_url.clone()} size={COVER_SIZE_SMALL} />
                <span class="tp__music-tab__tile-play">
                    <IconButton
                        name={format!("tile-play-{}", track.id)}
                        icon="Play"
                        hint={translate.t("LABEL.MUSIC_PLAY")}
                        aria_label={translate.t("LABEL.MUSIC_PLAY")}
                        onclick={play_cover}
                    />
                </span>
                <span class="tp__music-tab__tile-menu">
                    <TrackMenuButton
                        track={track.clone()}
                        play_tracks={props.play_tracks.clone()}
                        play_index={props.play_index}
                        on_add_to_playlist={props.on_add_to_playlist.clone()}
                        on_open_album={props.on_open_album.clone()}
                        on_open_artist={props.on_open_artist.clone()}
                        overrides={props.overrides.clone()}
                        on_overrides={props.on_overrides.clone()}
                    />
                </span>
            </div>
            <TextButton
                name={format!("tile-title-{}", track.id)}
                class="tertiary tp__music-tab__tile-title"
                title={track.title.clone()}
                hint={Some(track.title.clone())}
                aria_label={Some(track.title.clone())}
                onclick={play}
            />
            <span class="tp__music-tab__tile-subtitle" title={track_subtitle(track)}>{ track_subtitle(track) }</span>
        </div>
    }
}

/// A horizontally scrolling grid of song tiles, `rows` tiles deep,
/// with page buttons that scroll one visible page at a time.
#[derive(Properties, PartialEq)]
pub struct TrackGridProps {
    pub tracks: Rc<Vec<MusicTrackDto>>,
    pub rows: usize,
    pub on_add_to_playlist: Callback<MusicTrackDto>,
    #[prop_or_default]
    pub on_open_album: Option<Callback<(String, String)>>,
    #[prop_or_default]
    pub on_open_artist: Option<Callback<(String, String)>>,
    /// Shared star owner of the enclosing page. Without one the
    /// grid owns the star state of its tiles.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn TrackGrid(props: &TrackGridProps) -> Html {
    let translate = use_translation();
    let scroller_ref = use_node_ref();
    // One star owner for every tile of the grid (or the page
    // owner when given): the same track shows and blocks
    // consistently in each tile menu.
    let (own_overrides, own_apply) = use_star_overrides();
    let overrides = props.overrides.clone().unwrap_or_else(|| own_overrides.clone());
    let on_overrides = props.on_overrides.clone().unwrap_or_else(|| own_apply.clone());
    // A shared page owner reconciles at its fetch completions.
    // Only the grid owner reconciles here, when the accepted
    // track list arrives as props.
    {
        let on_overrides = on_overrides.clone();
        let shared = props.overrides.is_some();
        let fresh: Vec<(String, bool)> = props.tracks.iter().map(|track| (track.id.clone(), track.starred)).collect();
        use_effect_with((fresh, shared), move |(fresh, shared)| {
            if !*shared {
                reconcile_star_overrides(&on_overrides, fresh.clone());
            }
            || ()
        });
    }

    let scroll_by_page = |direction: f64| {
        let scroller_ref = scroller_ref.clone();
        Callback::from(move |_: (String, MouseEvent)| {
            if let Some(element) = scroller_ref.cast::<web_sys::HtmlElement>() {
                let width = element.client_width() as f64;
                let next = f64::from(element.scroll_left()) + direction * width;
                element.set_scroll_left(next.max(0.0) as i32);
            }
        })
    };

    let rows = props.rows.max(1);
    html! {
        <div class="tp__music-tab__grid-wrap">
            <div class="tp__music-tab__grid-buttons">
                <IconButton
                    name="grid-prev"
                    icon="ChevronLeft"
                    hint={translate.t("LABEL.PREVIOUS_PAGE")}
                    aria_label={translate.t("LABEL.PREVIOUS_PAGE")}
                    onclick={scroll_by_page(-1.0)}
                />
                <IconButton
                    name="grid-next"
                    icon="ChevronRight"
                    hint={translate.t("LABEL.NEXT_PAGE")}
                    aria_label={translate.t("LABEL.NEXT_PAGE")}
                    onclick={scroll_by_page(1.0)}
                />
            </div>
            <div
                class="tp__music-tab__track-grid"
                style={format!("--music-grid-rows: {rows}")}
                ref={scroller_ref}
            >
                { for props.tracks.iter().enumerate().map(|(index, track)| html! {
                    <TrackTile
                        key={track.id.clone()}
                        track={track.clone()}
                        play_tracks={props.tracks.clone()}
                        play_index={index}
                        on_add_to_playlist={props.on_add_to_playlist.clone()}
                        on_open_album={props.on_open_album.clone()}
                        on_open_artist={props.on_open_artist.clone()}
                        overrides={overrides.clone()}
                        on_overrides={on_overrides.clone()}
                    />
                }) }
            </div>
        </div>
    }
}

/// One large square album card: cover 300 with a hover play button,
/// the title opening the album page, the artist, and the album menu.
#[derive(Properties, PartialEq)]
pub struct AlbumCardProps {
    pub album: MusicAlbumDto,
    pub on_open_album: Callback<(String, String)>,
    #[prop_or_default]
    pub on_open_artist: Option<Callback<(String, String)>>,
    /// Shared star owner of the enclosing page. Without one the
    /// card menu keeps its own star state.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn AlbumCard(props: &AlbumCardProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let engine = use_music_player();
    let album = &props.album;

    let open = {
        let target = (album.id.clone(), album.name.clone());
        let on_open_album = props.on_open_album.clone();
        Callback::from(move |_: String| on_open_album.emit(target.clone()))
    };
    let play = {
        let service = Rc::clone(&services.music);
        let engine = engine.clone();
        let album_id = album.id.clone();
        Callback::from(move |_: (String, MouseEvent)| {
            play_album(service.clone(), engine.clone(), album_id.clone(), false);
        })
    };
    let artist_label = album.artist.clone().unwrap_or_default();

    html! {
        <div class="tp__music-tab__album-card" key={album.id.clone()}>
            <div class="tp__music-tab__album-cover">
                <CoverImage cover_url={album.cover_url.clone()} size={COVER_SIZE_CARD} />
                <span class="tp__music-tab__tile-play tp__music-tab__album-play">
                    <IconButton
                        name={format!("album-play-{}", album.id)}
                        icon="Play"
                        hint={translate.t("LABEL.MUSIC_PLAY")}
                        aria_label={translate.t("LABEL.MUSIC_PLAY")}
                        onclick={play}
                    />
                </span>
                <span class="tp__music-tab__tile-menu">
                    <AlbumMenuButton
                        album={album.clone()}
                        on_open_artist={props.on_open_artist.clone()}
                        overrides={props.overrides.clone()}
                        on_overrides={props.on_overrides.clone()}
                    />
                </span>
            </div>
            <TextButton
                name={format!("album-title-{}", album.id)}
                class="tertiary tp__music-tab__tile-title"
                title={album.name.clone()}
                hint={Some(album.name.clone())}
                aria_label={Some(album.name.clone())}
                onclick={open}
            />
            <span class="tp__music-tab__tile-subtitle" title={artist_label.clone()}>{ artist_label }</span>
        </div>
    }
}

/// One round artist card: the cover of the first album, the name
/// opening the artist page, and the artist menu.
#[derive(Properties, PartialEq)]
pub struct ArtistCardProps {
    pub artist: MusicArtistDto,
    pub on_open_artist: Callback<(String, String)>,
    /// Shared star owner of the enclosing page. Without one the
    /// card menu keeps its own star state.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn ArtistCard(props: &ArtistCardProps) -> Html {
    let artist = &props.artist;

    let open = {
        let artist_id = artist.id.clone();
        let artist_name = artist.name.clone();
        let on_open_artist = props.on_open_artist.clone();
        Callback::from(move |_: String| on_open_artist.emit((artist_id.clone(), artist_name.clone())))
    };

    html! {
        <div class="tp__music-tab__artist-card" key={artist.id.clone()}>
            <CoverImage cover_url={artist.cover_url.clone()} size={COVER_SIZE_CARD} round=true />
            <TextButton
                name={format!("artist-title-{}", artist.id)}
                class="tertiary tp__music-tab__tile-title"
                title={artist.name.clone()}
                hint={Some(artist.name.clone())}
                aria_label={Some(artist.name.clone())}
                onclick={open}
            />
            <span class="tp__music-tab__artist-menu">
                <ArtistMenuButton
                    artist={artist.clone()}
                    on_open_artist={props.on_open_artist.clone()}
                    overrides={props.overrides.clone()}
                    on_overrides={props.on_overrides.clone()}
                />
            </span>
        </div>
    }
}

/// One genre card with its song and album counts.
#[derive(Properties, PartialEq)]
pub struct GenreCardProps {
    pub genre: MusicGenreDto,
    pub on_open_genre: Callback<String>,
}

#[component]
pub fn GenreCard(props: &GenreCardProps) -> Html {
    let translate = use_translation();
    let genre = &props.genre;
    let open = {
        let name = genre.name.clone();
        let on_open_genre = props.on_open_genre.clone();
        Callback::from(move |_: String| on_open_genre.emit(name.clone()))
    };
    let counts = translate
        .t("LABEL.MUSIC_BROWSE_GENRE_COUNTS")
        .replace("{songs}", &genre.song_count.to_string())
        .replace("{albums}", &genre.album_count.to_string());

    html! {
        <div class="tp__music-tab__genre-card" key={genre.name.clone()}>
            <TextButton
                name={format!("genre-{}", genre.name)}
                icon="Music"
                class="tertiary tp__music-tab__genre-open"
                title={genre.name.clone()}
                aria_label={Some(genre.name.clone())}
                onclick={open}
            />
            <span class="tp__music-tab__tile-subtitle">{ counts }</span>
        </div>
    }
}

/// Shimmer placeholders while a page loads, in the shape of the
/// content that replaces them.
#[derive(Properties, PartialEq)]
pub struct SkeletonProps {
    #[prop_or(6)]
    pub count: usize,
    #[prop_or_default]
    pub round: bool,
}

#[component]
pub fn SkeletonCards(props: &SkeletonProps) -> Html {
    html! {
        <div class="tp__music-tab__skeleton-grid" aria-hidden="true">
            { for (0..props.count).map(|index| html! {
                <div class="tp__music-tab__skeleton-card" key={index}>
                    <div class={classes!("tp__music-tab__skeleton-box", props.round.then_some("tp__music-tab__skeleton-box--round"))}></div>
                    <div class="tp__music-tab__skeleton-line tp__music-tab__skeleton-line--wide"></div>
                    <div class="tp__music-tab__skeleton-line"></div>
                </div>
            }) }
        </div>
    }
}

#[component]
pub fn SkeletonRows(props: &SkeletonProps) -> Html {
    html! {
        <div class="tp__music-tab__skeleton-rows" aria-hidden="true">
            { for (0..props.count).map(|index| html! {
                <div class="tp__music-tab__skeleton-row" key={index}>
                    <div class="tp__music-tab__skeleton-box tp__music-tab__skeleton-box--small"></div>
                    <div class="tp__music-tab__skeleton-lines">
                        <div class="tp__music-tab__skeleton-line tp__music-tab__skeleton-line--wide"></div>
                        <div class="tp__music-tab__skeleton-line"></div>
                    </div>
                </div>
            }) }
        </div>
    }
}

/// One shelf heading of the home page.
#[derive(Properties, PartialEq)]
pub struct ShelfHeadingProps {
    pub title: String,
}

#[component]
pub fn ShelfHeading(props: &ShelfHeadingProps) -> Html {
    html! { <h2 class="tp__music-tab__shelf-title">{ props.title.clone() }</h2> }
}
