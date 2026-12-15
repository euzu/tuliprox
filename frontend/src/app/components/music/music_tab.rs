use super::{
    detail::{AlbumPage, ArtistPage, GenrePage, PlaylistPage},
    home::HomePage,
    library::{AlbumsPage, ArtistsPage, GenresPage, PlaylistsPage, SongsPage},
    menus::AddToPlaylistDialog,
    model::{MusicRoute, MusicSection, RouteEntry, RouteStack},
    search::SearchPage,
};
use crate::{
    app::components::{menu_item::MenuItem, Breadcrumbs, IconButton},
    i18n::use_translation,
};
use shared::model::{MusicPlaylistDto, MusicTrackDto};
use std::rc::Rc;
use yew::prelude::*;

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
    let stack = use_state(RouteStack::default);
    let add_track = use_state(|| None::<MusicTrackDto>);

    let go_section = {
        let stack = stack.clone();
        Callback::from(move |section: MusicSection| {
            let mut next = (*stack).clone();
            next.go_section(section);
            stack.set(next);
        })
    };

    let open_album = {
        let stack = stack.clone();
        Callback::from(move |(album_id, album_name): (String, String)| {
            let mut next = (*stack).clone();
            next.open(RouteEntry::detail(MusicRoute::Album(album_id), album_name));
            stack.set(next);
        })
    };

    let open_artist = {
        let stack = stack.clone();
        Callback::from(move |(artist_id, artist_name): (String, String)| {
            let mut next = (*stack).clone();
            next.open(RouteEntry::detail(MusicRoute::Artist(artist_id), artist_name));
            stack.set(next);
        })
    };

    let open_genre = {
        let stack = stack.clone();
        Callback::from(move |name: String| {
            let mut next = (*stack).clone();
            next.open(RouteEntry::detail(MusicRoute::Genre(name.clone()), name));
            stack.set(next);
        })
    };

    let open_playlist = {
        let stack = stack.clone();
        Callback::from(move |playlist: MusicPlaylistDto| {
            let mut next = (*stack).clone();
            next.open(RouteEntry::detail(MusicRoute::Playlist(playlist.id.clone()), playlist.name.clone()));
            stack.set(next);
        })
    };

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

    let current = stack.current().clone();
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
        let stack = stack.clone();
        Callback::from(move |_: (String, MouseEvent)| {
            let mut next = (*stack).clone();
            if next.back() {
                stack.set(next);
            }
        })
    };

    let on_crumb_click = {
        let stack = stack.clone();
        Callback::from(move |(_name, index): (String, usize)| {
            let mut next = (*stack).clone();
            next.jump_to(index);
            stack.set(next);
        })
    };

    let crumb_items: Rc<Vec<String>> = Rc::new(
        stack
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

    let detail_header = if stack.depth() > 1 {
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
        MusicRoute::Album(album_id) => {
            html! { <AlbumPage album_id={album_id.clone()} page_props={page_props.clone()} /> }
        }
        MusicRoute::Artist(artist_id) => {
            html! { <ArtistPage artist_id={artist_id.clone()} page_props={page_props.clone()} /> }
        }
        MusicRoute::Genre(name) => html! { <GenrePage genre_name={name.clone()} page_props={page_props.clone()} /> },
        MusicRoute::Playlist(playlist_id) => {
            let on_deleted = {
                let stack = stack.clone();
                Callback::from(move |()| {
                    let mut next = (*stack).clone();
                    if !next.back() {
                        next.go_section(MusicSection::Playlists);
                    }
                    stack.set(next);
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
                    track={track.clone()}
                    on_close={Callback::from(move |()| add_track.set(None))}
                />
            }
        }
        None => html! {},
    };

    html! {
        <div class="tp__music-tab">
            <nav class="tp__music-tab__nav" aria-label={translate.t("LABEL.MUSIC")}>
                { for MusicSection::ALL.iter().map(|section| html! {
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
        MusicSection::Albums => "Record",
        MusicSection::Artists => "User",
        MusicSection::Songs => "Headphones",
        MusicSection::Genres => "Music",
        MusicSection::Playlists => "Playlist",
    }
}
