use super::{
    cards::CoverImage,
    menus::{reconcile_star_overrides, use_star_overrides, MusicStarButton, StarOverrideUpdate, TrackMenuButton},
    model::{format_duration_secs, use_music_read_only, StarOverrides, COVER_SIZE_SMALL},
    player::engine::MusicPlayerEngine,
    track_metadata::{use_music_edit, MusicEditController},
};
use crate::{
    app::components::{define_table_columns, Checkbox, PagedTable, Table, TableColumn, TableDefinition, TextButton},
    i18n::{use_translation, YewI18n},
    services::STAR_KIND_TRACK,
};
use shared::model::{MusicTrackDto, SortOrder};
use std::{cell::RefCell, rc::Rc};
use yew::prelude::*;

define_table_columns! {
    enum TrackColumn {
        Actions => ("music-actions", "LABEL.MUSIC_BROWSE_COL_ACTIONS") {
            can_hide: false,
            content: false,
        },
        Select => ("music-select", "LABEL.MUSIC_BROWSE_COL_SELECT") { can_hide: false },
        Number => ("music-number", "LABEL.MUSIC_BROWSE_COL_NUMBER") { can_hide: false },
        Title => ("music-title", "LABEL.MUSIC_BROWSE_COL_TITLE") { can_hide: false, sortable: true },
        Artist => ("music-artist", "LABEL.MUSIC_BROWSE_COL_ARTIST") { sortable: true },
        Album => ("music-album", "LABEL.MUSIC_BROWSE_COL_ALBUM"),
        Duration => ("music-duration", "LABEL.MUSIC_BROWSE_COL_DURATION"),
        Plays => ("music-plays", "LABEL.MUSIC_BROWSE_COL_PLAYS"),
        Star => ("music-star", "LABEL.MUSIC_BROWSE_COL_STAR") { can_hide: false },
    }
}

/// One table row: the track, its number cell, and its position in
/// the playable list of the table.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackRow {
    pub track: MusicTrackDto,
    pub number: usize,
    pub index: usize,
}

/// Builds the rows of a track list; `first_number` is the shown
/// number of the first row (one-based, page aware).
pub fn track_rows(tracks: &[MusicTrackDto], first_number: usize) -> Rc<Vec<Rc<TrackRow>>> {
    Rc::new(
        tracks
            .iter()
            .enumerate()
            .map(|(index, track)| {
                Rc::new(TrackRow { track: track.clone(), number: first_number.saturating_add(index), index })
            })
            .collect(),
    )
}

/// The column index of the artist column, for sort mapping.
pub const ARTIST_COLUMN_INDEX: usize = TrackColumn::Artist as usize;
/// The column index of the title column, for sort mapping.
pub const TITLE_COLUMN_INDEX: usize = TrackColumn::Title as usize;

struct TrackTableWiring {
    columns: Rc<Vec<TableColumn>>,
    rows: Rc<Vec<Rc<TrackRow>>>,
    play_tracks: Rc<RefCell<Vec<MusicTrackDto>>>,
    engine: Rc<MusicPlayerEngine>,
    on_add_to_playlist: Callback<MusicTrackDto>,
    on_open_album: Option<Callback<(String, String)>>,
    on_open_artist: Option<Callback<(String, String)>>,
    on_remove: Option<Callback<(MusicTrackDto, usize)>>,
    on_sort: Callback<Option<(usize, SortOrder)>, ()>,
    overrides: Rc<StarOverrides>,
    on_overrides: Callback<StarOverrideUpdate>,
    translate: YewI18n,
    edit: Option<Rc<MusicEditController>>,
}

fn build_track_definition(wiring: TrackTableWiring) -> Rc<TableDefinition<TrackRow>> {
    let TrackTableWiring {
        columns,
        rows,
        play_tracks,
        on_add_to_playlist,
        on_open_album,
        on_open_artist,
        on_remove,
        on_sort,
        overrides,
        on_overrides,
        translate,
        edit,
        ..
    } = wiring;

    let render_header_cell = {
        let translate = translate.clone();
        let edit_header = edit.clone();
        let rows_header = rows.clone();
        Callback::<usize, Html>::from(move |index| match TrackColumn::from_index(index) {
            Some(TrackColumn::Select) => match &edit_header {
                Some(controller) => {
                    let controller = (*controller).clone();
                    let page: Vec<MusicTrackDto> = rows_header.iter().map(|row| row.track.clone()).collect();
                    let all_selected = !page.is_empty() && page.iter().all(|track| controller.is_selected(&track.id));
                    let toggle_all = {
                        let controller = controller.clone();
                        Callback::from(move |_: Event| {
                            let target = !page.iter().all(|track| controller.is_selected(&track.id));
                            controller.set_selected(&page, target);
                        })
                    };
                    html! { <Checkbox checked={all_selected} aria_label={Some(translate.t("LABEL.MUSIC_SELECT_ALL_TRACKS"))} onchange={toggle_all} /> }
                }
                None => html! {},
            },
            Some(column) => html! { { translate.t(column.header_label()) } },
            None => html! {},
        })
    };

    let render_data_cell = {
        let edit = edit.clone();
        let play_tracks = play_tracks.clone();
        let on_add_to_playlist = on_add_to_playlist.clone();
        let on_open_album = on_open_album.clone();
        let on_open_artist = on_open_artist.clone();
        let on_remove = on_remove.clone();
        let overrides = overrides.clone();
        let on_overrides = on_overrides.clone();
        Callback::<(usize, usize, Rc<TrackRow>), Html>::from(move |(_, col, row): (usize, usize, Rc<TrackRow>)| {
            let track = &row.track;
            match TrackColumn::from_index(col) {
                Some(TrackColumn::Actions) => html! {
                    <TrackMenuButton
                        track={track.clone()}
                        play_tracks={play_tracks.clone()}
                        play_index={row.index}
                        on_add_to_playlist={on_add_to_playlist.clone()}
                        on_open_album={on_open_album.clone()}
                        on_open_artist={on_open_artist.clone()}
                        on_remove={on_remove.clone()}
                        overrides={overrides.clone()}
                        on_overrides={on_overrides.clone()}
                    />
                },
                Some(TrackColumn::Select) => match &edit {
                    Some(controller) => {
                        let controller = (*controller).clone();
                        let track = track.clone();
                        html! {
                            <Checkbox
                                checked={controller.is_selected(&track.id)}
                                onchange={Callback::from(move |_: Event| controller.toggle(&track))}
                            />
                        }
                    }
                    None => html! {},
                },
                Some(TrackColumn::Number) => html! { <span class="tp__music-tab__cell">{ row.number }</span> },
                Some(TrackColumn::Title) => html! {
                    <span class="tp__music-tab__track-title-cell">
                        <CoverImage cover_url={track.cover_url.clone()} size={COVER_SIZE_SMALL} class="tp__music-tab__track-cover" generated_id={track.id.clone()} generated_name={track.title.clone()} />
                        <span class="tp__music-tab__cell-ellipsis" title={track.title.clone()}>{ &track.title }</span>
                    </span>
                },
                Some(TrackColumn::Artist) => match (&track.artist_id, &on_open_artist) {
                    (Some(artist_id), Some(callback)) => {
                        let name = track.artist.clone().unwrap_or_default();
                        let target = (artist_id.clone(), name.clone());
                        let callback = callback.clone();
                        html! {
                            <TextButton
                                name={format!("artist-link-{}", track.id)}
                                class="tertiary tp__music-tab__cell-link"
                                title={name}
                                onclick={Callback::from(move |_: String| callback.emit(target.clone()))}
                            />
                        }
                    }
                    _ => {
                        html! { <span class="tp__music-tab__cell-ellipsis" title={track.artist.clone().unwrap_or_default()}>{ track.artist.clone().unwrap_or_default() }</span> }
                    }
                },
                Some(TrackColumn::Album) => match (&track.album_id, &on_open_album) {
                    (Some(album_id), Some(callback)) => {
                        let name = track.album.clone().unwrap_or_default();
                        let target = (album_id.clone(), name.clone());
                        let callback = callback.clone();
                        html! {
                            <TextButton
                                name={format!("album-link-{}", track.id)}
                                class="tertiary tp__music-tab__cell-link"
                                title={name}
                                onclick={Callback::from(move |_: String| callback.emit(target.clone()))}
                            />
                        }
                    }
                    _ => {
                        html! { <span class="tp__music-tab__cell-ellipsis" title={track.album.clone().unwrap_or_default()}>{ track.album.clone().unwrap_or_default() }</span> }
                    }
                },
                Some(TrackColumn::Duration) => {
                    html! { <span class="tp__music-tab__cell">{ format_duration_secs(track.duration_secs) }</span> }
                }
                Some(TrackColumn::Plays) => html! { <span class="tp__music-tab__cell">{ track.play_count }</span> },
                Some(TrackColumn::Star) => html! {
                    <MusicStarButton
                        kind={STAR_KIND_TRACK}
                        id={track.id.clone()}
                        starred={track.starred}
                        overrides={overrides.clone()}
                        on_overrides={on_overrides.clone()}
                    />
                },
                None => html! {},
            }
        })
    };

    Rc::new(TableDefinition::<TrackRow> {
        table_id: "music.tracks".into(),
        columns,
        row_key: Callback::from(|(_, row): (usize, Rc<TrackRow>)| {
            format!("music-{}-{}", row.index, row.track.id).into()
        }),
        items: if rows.is_empty() { None } else { Some(rows) },
        on_sort,
        render_header_cell,
        render_data_cell,
    })
}

/// Shared wiring of both track table variants, built from the
/// current render of a page component.
struct TrackTableContext {
    wiring: TrackTableWiring,
    engine: Rc<MusicPlayerEngine>,
    play_tracks: Rc<RefCell<Vec<MusicTrackDto>>>,
    first_number: usize,
    on_play_from_offset: Option<Callback<usize>>,
}

impl TrackTableContext {
    fn dblclick_callback(&self) -> Callback<Rc<TrackRow>> {
        if let Some(callback) = &self.on_play_from_offset {
            let callback = callback.clone();
            let first_number = self.first_number;
            return Callback::from(move |row: Rc<TrackRow>| {
                callback.emit(first_number.saturating_sub(1).saturating_add(row.index));
            });
        }
        let engine = self.engine.clone();
        let play_tracks = self.play_tracks.clone();
        Callback::from(move |row: Rc<TrackRow>| {
            engine.play_now(play_tracks.borrow().clone(), row.index);
        })
    }

    fn definition(&self) -> Rc<TableDefinition<TrackRow>> {
        let wiring = TrackTableWiring {
            columns: self.wiring.columns.clone(),
            rows: self.wiring.rows.clone(),
            play_tracks: self.wiring.play_tracks.clone(),
            engine: self.wiring.engine.clone(),
            on_add_to_playlist: self.wiring.on_add_to_playlist.clone(),
            on_open_album: self.wiring.on_open_album.clone(),
            on_open_artist: self.wiring.on_open_artist.clone(),
            on_remove: self.wiring.on_remove.clone(),
            on_sort: self.wiring.on_sort.clone(),
            overrides: self.wiring.overrides.clone(),
            on_overrides: self.wiring.on_overrides.clone(),
            translate: self.wiring.translate.clone(),
            edit: self.wiring.edit.clone(),
        };
        build_track_definition(wiring)
    }
}

#[hook]
fn use_track_table_context(props: &TrackTableProps) -> TrackTableContext {
    let translate = use_translation();
    let engine = super::player::provider::use_music_player();
    let read_only = use_music_read_only();
    let edit = use_music_edit();
    let edit_available = edit.is_some();
    let columns = use_memo((read_only, edit_available), |(read_only, edit_available)| {
        let mut columns = TrackColumn::columns();
        if *read_only {
            for column in &mut columns {
                if column.id.as_ref() == TrackColumn::Star.id() {
                    column.available = false;
                }
            }
        }
        if !*edit_available {
            for column in &mut columns {
                if column.id.as_ref() == TrackColumn::Select.id() {
                    column.available = false;
                }
            }
        }
        columns
    });
    // One star owner for the whole table: the star column and the
    // row Actions menu read and write the same map. A page may
    // pass its own owner; otherwise the table owns it.
    let (own_overrides, own_apply, _own_live) = use_star_overrides();
    let overrides = props.overrides.clone().unwrap_or_else(|| own_overrides.clone());
    let on_overrides = props.on_overrides.clone().unwrap_or_else(|| own_apply.clone());
    // A shared page owner reconciles at its fetch completions.
    // Only the table owner reconciles here, when the accepted
    // track list changes its star values. Rerenders with the
    // same DTO values keep the confirmed overlay untouched.
    {
        let on_overrides = on_overrides.clone();
        let shared = props.overrides.is_some();
        let fresh: Vec<(String, bool)> =
            props.tracks.borrow().iter().map(|track| (track.id.clone(), track.starred)).collect();
        use_effect_with((fresh, shared), move |(fresh, shared)| {
            if !*shared {
                reconcile_star_overrides(&on_overrides, fresh.clone());
            }
            || ()
        });
    }
    let rows = use_memo(
        (props.tracks.clone(), props.first_number, props.rows_version),
        |(tracks, first_number, _rows_version)| track_rows(&tracks.borrow(), *first_number),
    );
    TrackTableContext {
        wiring: TrackTableWiring {
            columns: columns.clone(),
            rows: (*rows).clone(),
            play_tracks: props.tracks.clone(),
            engine: engine.clone(),
            on_add_to_playlist: props.on_add_to_playlist.clone(),
            on_open_album: props.on_open_album.clone(),
            on_open_artist: props.on_open_artist.clone(),
            on_remove: props.on_remove.clone(),
            on_sort: props.on_sort.clone().unwrap_or_else(Callback::noop),
            overrides: overrides.clone(),
            on_overrides,
            translate,
            edit,
        },
        engine: engine.clone(),
        play_tracks: props.tracks.clone(),
        first_number: props.first_number,
        on_play_from_offset: props.on_play_from_offset.clone(),
    }
}

/// The shared track table of the music pages. Rows play on double
/// click with the whole list as the queue, the first column holds
/// the row context menu, and the star column toggles optimistically.
#[derive(Properties, PartialEq)]
pub struct TrackTableProps {
    pub tracks: Rc<RefCell<Vec<MusicTrackDto>>>,
    /// Version of the shared row list. Owners bump it when
    /// they mutate the list in place (append a page, remove a
    /// row), so the props and the row cache notice the change
    /// even though the cell pointer stays the same.
    #[prop_or_default]
    pub rows_version: u64,
    /// Shown number of the first row (one-based).
    #[prop_or(1)]
    pub first_number: usize,
    pub on_add_to_playlist: Callback<MusicTrackDto>,
    #[prop_or_default]
    pub on_open_album: Option<Callback<(String, String)>>,
    #[prop_or_default]
    pub on_open_artist: Option<Callback<(String, String)>>,
    /// Extra menu entry that removes the track from its playlist.
    #[prop_or_default]
    pub on_remove: Option<Callback<(MusicTrackDto, usize)>>,
    #[prop_or_default]
    pub on_sort: Option<Callback<Option<(usize, SortOrder)>, ()>>,
    /// Plays from one global song offset across pages instead of
    /// the visible page.
    #[prop_or_default]
    pub on_play_from_offset: Option<Callback<usize>>,
    /// Controlled sort state (see `Table`).
    #[prop_or_default]
    pub controlled_sort: Option<Option<(usize, SortOrder)>>,
    /// Shared star owner of the enclosing page. Without one the
    /// table owns the star state of its star column and menus.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn TrackTable(props: &TrackTableProps) -> Html {
    let context = use_track_table_context(props);
    let definition = context.definition();
    let on_row_dblclick = context.dblclick_callback();
    let controlled_sort = props.controlled_sort;
    html! { <Table<TrackRow> {definition} {on_row_dblclick} {controlled_sort} /> }
}

/// The paged variant of the track table for the songs page. The
/// shown list is one server page; double-click plays this page.
#[derive(Properties, PartialEq)]
pub struct TrackPagedTableProps {
    pub tracks: Rc<RefCell<Vec<MusicTrackDto>>>,
    /// See `TrackTableProps::rows_version`.
    #[prop_or_default]
    pub rows_version: u64,
    #[prop_or(1)]
    pub first_number: usize,
    pub total_items: u64,
    pub page: u32,
    pub page_size: u16,
    pub on_page_change: Callback<u32>,
    pub on_page_size_change: Callback<u16>,
    pub on_add_to_playlist: Callback<MusicTrackDto>,
    #[prop_or_default]
    pub on_open_album: Option<Callback<(String, String)>>,
    #[prop_or_default]
    pub on_open_artist: Option<Callback<(String, String)>>,
    #[prop_or_default]
    pub on_sort: Option<Callback<Option<(usize, SortOrder)>, ()>>,
    /// Plays from one global song offset across pages instead of
    /// the visible page.
    #[prop_or_default]
    pub on_play_from_offset: Option<Callback<usize>>,
    /// Controlled sort state (see `Table`).
    #[prop_or_default]
    pub controlled_sort: Option<Option<(usize, SortOrder)>>,
    /// Shared star owner of the enclosing page. Without one the
    /// table owns the star state of its star column and menus.
    #[prop_or_default]
    pub overrides: Option<Rc<StarOverrides>>,
    #[prop_or_default]
    pub on_overrides: Option<Callback<StarOverrideUpdate>>,
}

#[component]
pub fn TrackPagedTable(props: &TrackPagedTableProps) -> Html {
    let table_props = TrackTableProps {
        tracks: props.tracks.clone(),
        rows_version: props.rows_version,
        first_number: props.first_number,
        on_add_to_playlist: props.on_add_to_playlist.clone(),
        on_open_album: props.on_open_album.clone(),
        on_open_artist: props.on_open_artist.clone(),
        on_remove: None,
        on_sort: props.on_sort.clone(),
        on_play_from_offset: props.on_play_from_offset.clone(),
        controlled_sort: props.controlled_sort,
        overrides: props.overrides.clone(),
        on_overrides: props.on_overrides.clone(),
    };
    let context = use_track_table_context(&table_props);
    let definition = context.definition();
    let on_row_dblclick = context.dblclick_callback();
    let total_pages = if props.page_size == 0 {
        0
    } else {
        u32::try_from(props.total_items.div_ceil(u64::from(props.page_size))).unwrap_or(u32::MAX)
    };
    html! {
        <PagedTable<TrackRow>
            {definition}
            page={props.page}
            page_size={props.page_size}
            total_items={props.total_items}
            total_pages={total_pages.max(1)}
            has_prev={props.page > 1}
            has_next={props.page < total_pages}
            on_page_change={props.on_page_change.clone()}
            on_page_size_change={props.on_page_size_change.clone()}
            controlled_sort={props.controlled_sort}
            {on_row_dblclick}
        />
    }
}
