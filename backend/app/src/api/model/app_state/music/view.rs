//! Per-target music view for the Subsonic API.
//!
//! One view pairs the shared music index with the track ids of one
//! target. All browse, search and list answers read through the view,
//! so a user only ever sees the music of the user's own target. The
//! derived data (visible tracks, per-album and per-artist aggregates,
//! genre counts, folder and directory visibility, index letters) is
//! built once per (index snapshot, target set) pair and cached per
//! target in [`MusicViewCache`]; a changed input replaces the entry.

use super::{import::MatchIndex, TargetMusicSet};
use crate::api::model::app_state::AppState;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tuliprox_core::utils::KeyedLocks;
use tuliprox_library::library::music_index::{
    view_album_search_texts, view_track_search_texts, AlbumListQuery, FolderLetterGroup, FolderTopLevel, LetterGroup,
    MusicAlbum, MusicArtist, MusicDir, MusicFolder, MusicGenre, MusicIndex, MusicTrack, PositionSet, SearchQuery,
    SearchResults, VisibleSets,
};

/// One entity as a view shows it.
enum ViewEntry<T> {
    Hidden,
    /// Same as in the index, which most entries of an unrestricted
    /// target are.
    Shared,
    Own(Box<T>),
}

/// The entities of a view, parallel to the entities of its index.
struct ViewEntries<T>(Box<[ViewEntry<T>]>);

impl<T: PartialEq> ViewEntries<T> {
    fn compact(entries: Vec<Option<T>>, index: &[T]) -> Self {
        Self(
            entries
                .into_iter()
                .zip(index)
                .map(|(entry, global)| match entry {
                    None => ViewEntry::Hidden,
                    Some(entry) if entry == *global => ViewEntry::Shared,
                    Some(entry) => ViewEntry::Own(Box::new(entry)),
                })
                .collect(),
        )
    }
}

impl<T> ViewEntries<T> {
    fn get<'a>(&'a self, index: &'a [T], position: usize) -> Option<&'a T> {
        match self.0.get(position)? {
            ViewEntry::Hidden => None,
            ViewEntry::Shared => index.get(position),
            ViewEntry::Own(entry) => Some(entry),
        }
    }
}

/// The music of one target seen through the shared index. Entity
/// vectors parallel the index vectors: a `None` entry is invisible,
/// a `Some` entry is the index entity rebuilt from visible tracks
/// only (track lists, counts, durations, covers, genres).
pub struct MusicView {
    index: Arc<MusicIndex>,
    visible: Arc<TargetMusicSet>,
    visible_tracks: Vec<usize>,
    visible_track_set: PositionSet,
    visible_albums: Vec<usize>,
    visible_album_set: PositionSet,
    visible_artist_set: PositionSet,
    albums: ViewEntries<MusicAlbum>,
    artists: ViewEntries<MusicArtist>,
    dirs: ViewEntries<MusicDir>,
    genres: Vec<MusicGenre>,
    folder_positions: Vec<usize>,
    visible_folder_ids: HashSet<u32>,
    index_groups: Vec<LetterGroup>,
    index_groups_by_folder: HashMap<u32, Vec<LetterGroup>>,
    top_levels: HashMap<u32, FolderTopLevel>,
    album_search: Vec<Arc<str>>,
    track_search: Vec<Arc<str>>,
    album_names: Vec<Arc<str>>,
    revision_ms: i64,
    songs_by_title: OnceLock<Vec<usize>>,
    songs_by_artist: OnceLock<Vec<usize>>,
    albums_by_recent: OnceLock<Vec<usize>>,
    albums_by_name: OnceLock<Vec<usize>>,
    albums_by_artist: OnceLock<Vec<usize>>,
    albums_by_year: OnceLock<Vec<usize>>,
    genres_by_name: OnceLock<Vec<usize>>,
    genres_by_count: OnceLock<Vec<usize>>,
    match_index: OnceLock<Arc<MatchIndex>>,
}

impl MusicView {
    /// Builds the view over one index snapshot and target set. The
    /// work is one pass over the visible tracks plus one pass over
    /// the album, artist and directory lists they touch.
    #[must_use]
    pub fn build(index: Arc<MusicIndex>, visible: Arc<TargetMusicSet>) -> Arc<Self> {
        let revision_ms = index.built_at_ms().max(visible.stamp_ms());
        Self::build_with_revision(index, visible, revision_ms)
    }

    /// Builds the view with the revision the cache assigned to this
    /// (index, catalog) pair. The revision identifies the exact
    /// pair, so a change of either side moves it.
    #[must_use]
    pub fn build_with_revision(index: Arc<MusicIndex>, visible: Arc<TargetMusicSet>, revision_ms: i64) -> Arc<Self> {
        let visible_tracks: Vec<usize> = index
            .tracks()
            .iter()
            .enumerate()
            .filter(|(_, track)| visible.contains(track.id.as_ref()))
            .map(|(track_index, _)| track_index)
            .collect();
        let visible_track_set: PositionSet = visible_tracks.iter().copied().collect();

        let (albums, visible_album_set) = build_albums(&index, &visible_track_set);
        let visible_albums: Vec<usize> = (0..albums.len()).filter(|idx| albums[*idx].is_some()).collect();
        let (artists, visible_artist_set) = build_artists(&index, &albums, &visible_track_set);
        let dirs = build_dirs(&index, &visible_track_set);
        let genres = build_genres(&index, &albums, &visible_track_set);
        let visible_folder_ids: HashSet<u32> =
            visible_tracks.iter().filter_map(|idx| index.tracks()[*idx].music_folder_id).collect();
        let folder_positions: Vec<usize> = index
            .folders()
            .iter()
            .enumerate()
            .filter(|(_, folder)| visible_folder_ids.contains(&folder.id))
            .map(|(position, _)| position)
            .collect();

        let index_groups = artist_groups(&index, &albums, &artists, None);
        let mut index_groups_by_folder = HashMap::new();
        for folder in index.folders() {
            index_groups_by_folder.insert(folder.id, artist_groups(&index, &albums, &artists, Some(folder.id)));
        }
        let top_levels = build_top_levels(&index, &dirs);
        let album_search = view_album_search_texts(&index, &albums);
        let track_search = view_track_search_texts(&index, &albums, &visible_track_set);
        let album_names: Vec<Arc<str>> = albums
            .iter()
            .map(|album| album.as_ref().map_or_else(|| Arc::from(""), |album| Arc::clone(&album.name)))
            .collect();

        let albums = ViewEntries::compact(albums, index.albums());
        let artists = ViewEntries::compact(artists, index.artists());
        let dirs = ViewEntries::compact(dirs, index.dirs());

        Arc::new(Self {
            index,
            visible,
            visible_tracks,
            visible_track_set,
            visible_albums,
            visible_album_set,
            visible_artist_set,
            albums,
            artists,
            dirs,
            genres,
            folder_positions,
            visible_folder_ids,
            index_groups,
            index_groups_by_folder,
            top_levels,
            album_search,
            track_search,
            album_names,
            revision_ms,
            songs_by_title: OnceLock::new(),
            songs_by_artist: OnceLock::new(),
            albums_by_recent: OnceLock::new(),
            albums_by_name: OnceLock::new(),
            albums_by_artist: OnceLock::new(),
            albums_by_year: OnceLock::new(),
            genres_by_name: OnceLock::new(),
            genres_by_count: OnceLock::new(),
            match_index: OnceLock::new(),
        })
    }

    /// Stands in for a view that failed to build. Revision 0, so a client asks again and does not keep it.
    fn empty_after_failure(index: Arc<MusicIndex>, visible: Arc<TargetMusicSet>) -> Arc<Self> {
        Arc::new(Self {
            index,
            visible,
            visible_tracks: Vec::new(),
            visible_track_set: PositionSet::default(),
            visible_albums: Vec::new(),
            visible_album_set: PositionSet::default(),
            visible_artist_set: PositionSet::default(),
            albums: ViewEntries(Box::new([])),
            artists: ViewEntries(Box::new([])),
            dirs: ViewEntries(Box::new([])),
            genres: Vec::new(),
            folder_positions: Vec::new(),
            visible_folder_ids: HashSet::new(),
            index_groups: Vec::new(),
            index_groups_by_folder: HashMap::new(),
            top_levels: HashMap::new(),
            album_search: Vec::new(),
            track_search: Vec::new(),
            album_names: Vec::new(),
            revision_ms: 0,
            songs_by_title: OnceLock::new(),
            songs_by_artist: OnceLock::new(),
            albums_by_recent: OnceLock::new(),
            albums_by_name: OnceLock::new(),
            albums_by_artist: OnceLock::new(),
            albums_by_year: OnceLock::new(),
            genres_by_name: OnceLock::new(),
            genres_by_count: OnceLock::new(),
            match_index: OnceLock::new(),
        })
    }

    /// The shared index snapshot this view reads entity data from.
    #[must_use]
    pub fn index(&self) -> &MusicIndex { &self.index }

    /// The index snapshot of this view as a shared handle, so a
    /// caller can keep request index and view on one snapshot.
    #[must_use]
    pub fn index_arc(&self) -> Arc<MusicIndex> { Arc::clone(&self.index) }

    /// Load stamp of the target catalog this view was built from.
    #[must_use]
    pub fn set_stamp_ms(&self) -> i64 { self.visible.stamp_ms() }

    /// Whether the view holds no visible track.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.visible_tracks.is_empty() }

    /// Number of visible tracks in the index.
    #[must_use]
    pub fn visible_track_count(&self) -> usize { self.visible_tracks.len() }

    /// Whether one track id belongs to the target and the index.
    #[must_use]
    pub fn track_visible(&self, id: &str) -> bool { self.visible.contains(id) && self.index.track(id).is_some() }

    /// The visible track of one id. `None` when the track is
    /// invisible to the target or unknown to the index.
    #[must_use]
    pub fn track_by_id(&self, id: &str) -> Option<&MusicTrack> {
        if self.visible.contains(id) {
            self.index.track(id)
        } else {
            None
        }
    }

    /// Whether one album id holds at least one visible track.
    #[must_use]
    pub fn album_visible(&self, id: &str) -> bool { self.album_by_id(id).is_some() }

    /// Whether one artist id is credited on a visible track or owns
    /// at least one visible album.
    #[must_use]
    pub fn artist_visible(&self, id: &str) -> bool { self.artist_by_id(id).is_some() }

    /// Whether one directory id holds or leads to a visible track.
    #[must_use]
    pub fn dir_visible(&self, id: &str) -> bool { self.dir_by_id(id).is_some() }

    /// Index positions of the visible tracks, in index order.
    #[must_use]
    pub fn visible_track_indices(&self) -> &[usize] { &self.visible_tracks }

    /// Index positions of the visible albums, in index order.
    #[must_use]
    pub fn visible_album_indices(&self) -> &[usize] { &self.visible_albums }

    /// The visible sets for the filtered index list and search calls.
    #[must_use]
    pub fn visible_sets(&self) -> VisibleSets<'_> {
        VisibleSets {
            tracks: &self.visible_track_set,
            albums: &self.visible_album_set,
            artists: &self.visible_artist_set,
            album_search: Some(&self.album_search),
            track_search: Some(&self.track_search),
            album_names: Some(&self.album_names),
        }
    }

    /// The visible album at one index position, rebuilt from its
    /// visible tracks. `None` when the album is invisible.
    #[must_use]
    pub fn album_by_index(&self, idx: usize) -> Option<&MusicAlbum> { self.albums.get(self.index.albums(), idx) }

    /// The visible album of one id.
    #[must_use]
    pub fn album_by_id(&self, id: &str) -> Option<&MusicAlbum> {
        self.index.album_position(id).and_then(|idx| self.album_by_index(idx))
    }

    /// Cover art id of one album position: the album id when a
    /// visible track of the album carries a cover.
    #[must_use]
    pub fn album_cover_id(&self, album_idx: usize) -> Option<String> {
        self.album_by_index(album_idx).and_then(|album| album.cover.as_ref().map(|_| album.id.to_string()))
    }

    /// The visible artist at one index position. `None` when the
    /// artist is invisible.
    #[must_use]
    pub fn artist_by_index(&self, idx: usize) -> Option<&MusicArtist> { self.artists.get(self.index.artists(), idx) }

    /// The visible artist of one id.
    #[must_use]
    pub fn artist_by_id(&self, id: &str) -> Option<&MusicArtist> {
        self.index.artist_position(id).and_then(|idx| self.artist_by_index(idx))
    }

    /// The visible directory at one index position, with visible
    /// children and tracks only. `None` when invisible.
    #[must_use]
    pub fn dir_by_index(&self, idx: usize) -> Option<&MusicDir> { self.dirs.get(self.index.dirs(), idx) }

    /// The visible directory of one id.
    #[must_use]
    pub fn dir_by_id(&self, id: &str) -> Option<&MusicDir> {
        self.index.dir_position(id).and_then(|idx| self.dir_by_index(idx))
    }

    /// Genres with at least one visible song, counts from visible
    /// tracks and albums only, in index order.
    #[must_use]
    pub fn genres(&self) -> &[MusicGenre] { &self.genres }

    /// Music folders with at least one visible track, in index order.
    #[must_use]
    pub fn folders(&self) -> Vec<&MusicFolder> {
        self.folder_positions.iter().map(|position| &self.index.folders()[*position]).collect()
    }

    /// Whether one folder id has at least one visible track.
    #[must_use]
    pub fn folder_visible(&self, folder_id: u32) -> bool { self.visible_folder_ids.contains(&folder_id) }

    /// Top-level album artists grouped by index letter. With a folder
    /// id only artists with a visible album in that folder appear.
    #[must_use]
    pub fn top_level_artists(&self, music_folder_id: Option<u32>) -> Vec<LetterGroup> {
        match music_folder_id {
            None => self.index_groups.clone(),
            Some(folder_id) => self.index_groups_by_folder.get(&folder_id).cloned().unwrap_or_default(),
        }
    }

    /// Direct visible subdirectories of one folder root grouped by
    /// first letter, plus the visible tracks in the root itself.
    #[must_use]
    pub fn top_level_index(&self, music_folder_id: u32) -> FolderTopLevel {
        self.top_levels
            .get(&music_folder_id)
            .cloned()
            .unwrap_or(FolderTopLevel { groups: Vec::new(), track_ids: Vec::new() })
    }

    /// One page of an album list over the visible albums. The
    /// index reads the view albums, so year, genre, folder and
    /// created values come from the visible tracks only. The
    /// unfiltered name, artist, newest and ascending-year orders
    /// come from the per-view caches, so a page never re-sorts
    /// the catalog; filtered lists keep the index path.
    #[must_use]
    pub fn album_list(&self, query: AlbumListQuery<'_>) -> Vec<usize> {
        use tuliprox_library::library::music_index::AlbumListType;
        if query.music_folder_id.is_none()
            && query.genre.is_none()
            && query.from_year.is_none()
            && query.to_year.is_none()
        {
            let ordered = match query.list_type {
                AlbumListType::AlphabeticalByName => Some(self.albums_by_name()),
                AlbumListType::AlphabeticalByArtist => Some(self.albums_by_artist()),
                AlbumListType::Newest => Some(self.albums_by_recent()),
                AlbumListType::ByYear => Some(self.albums_by_year()),
                AlbumListType::Random | AlbumListType::ByGenre => None,
            };
            if let Some(ordered) = ordered {
                return ordered.iter().skip(query.offset).take(query.size).copied().collect();
            }
        }
        self.index.album_list_view(
            query,
            self.visible_albums.iter().filter_map(|position| Some((*position, self.album_by_index(*position)?))),
        )
    }

    /// Stamp for client change checks. The cache assigns it when
    /// the (index, catalog) pair changes, so a change of either
    /// side moves it and the same pair keeps its stamp.
    #[must_use]
    pub fn last_modified_ms(&self) -> i64 { self.revision_ms }

    /// Index position of one artist id in the shared index.
    #[must_use]
    pub fn artist_position(&self, id: &str) -> Option<usize> { self.index.artist_position(id) }

    /// Index position of one album id in the shared index.
    #[must_use]
    pub fn album_position(&self, id: &str) -> Option<usize> { self.index.album_position(id) }

    /// Visible tracks by title, then id, built once per view so a
    /// songs page never re-sorts the catalog.
    #[must_use]
    pub fn tracks_by_title(&self) -> &[usize] {
        self.songs_by_title.get_or_init(|| {
            let mut ordered = self.visible_tracks.clone();
            ordered.sort_by_cached_key(|position| {
                let track = &self.index.tracks()[*position];
                (track.title.to_lowercase(), track.id.clone())
            });
            ordered
        })
    }

    /// Visible tracks by credited artist, then title and id,
    /// built once per view.
    #[must_use]
    pub fn tracks_by_artist(&self) -> &[usize] {
        self.songs_by_artist.get_or_init(|| {
            let mut ordered = self.visible_tracks.clone();
            ordered.sort_by_cached_key(|position| {
                let track = &self.index.tracks()[*position];
                let artist = track
                    .artist_ids
                    .first()
                    .and_then(|artist_position| self.index.artists().get(*artist_position))
                    .map_or_else(String::new, |artist| artist.name.to_lowercase());
                (artist, track.title.to_lowercase(), track.id.clone())
            });
            ordered
        })
    }

    /// Visible albums by add time, newest first, then name and
    /// id, built once per view.
    #[must_use]
    pub fn albums_by_recent(&self) -> &[usize] {
        self.albums_by_recent.get_or_init(|| {
            let mut ordered = self.visible_albums.clone();
            ordered.sort_by_cached_key(|position| {
                let album = self.album_by_index(*position);
                match album {
                    Some(album) => (std::cmp::Reverse(album.created), album.name.to_lowercase(), album.id.clone()),
                    None => (std::cmp::Reverse(i64::MIN), String::new(), Arc::from("")),
                }
            });
            ordered.retain(|position| self.album_by_index(*position).is_some());
            ordered
        })
    }

    /// Visible albums by name order, built once per view. The key
    /// mirrors the index album list: sort name, name, then id.
    #[must_use]
    pub fn albums_by_name(&self) -> &[usize] {
        self.albums_by_name.get_or_init(|| {
            let mut ordered = self.visible_albums.clone();
            ordered.sort_by_cached_key(|position| {
                let album = self.album_by_index(*position);
                match album {
                    Some(album) => (album.sort_name.to_lowercase(), album.name.to_lowercase(), album.id.clone()),
                    None => (String::new(), String::new(), Arc::from("")),
                }
            });
            ordered.retain(|position| self.album_by_index(*position).is_some());
            ordered
        })
    }

    /// Visible albums by album artist order, built once per view.
    #[must_use]
    pub fn albums_by_artist(&self) -> &[usize] {
        self.albums_by_artist.get_or_init(|| {
            let mut ordered = self.visible_albums.clone();
            ordered.sort_by_cached_key(|position| {
                let album = self.album_by_index(*position);
                match album {
                    Some(album) => {
                        let artist = self.index.artists()[album.album_artist_id].sort_name.to_lowercase();
                        (artist, album.sort_name.to_lowercase(), album.id.clone())
                    }
                    None => (String::new(), String::new(), Arc::from("")),
                }
            });
            ordered.retain(|position| self.album_by_index(*position).is_some());
            ordered
        })
    }

    /// Visible albums by year, ascending, built once per view.
    #[must_use]
    pub fn albums_by_year(&self) -> &[usize] {
        self.albums_by_year.get_or_init(|| {
            let mut ordered = self.visible_albums.clone();
            ordered.sort_by_cached_key(|position| {
                let album = self.album_by_index(*position);
                match album {
                    Some(album) => (album.year.unwrap_or(0), album.name.to_lowercase(), album.id.clone()),
                    None => (0, String::new(), Arc::from("")),
                }
            });
            ordered.retain(|position| self.album_by_index(*position).is_some());
            ordered
        })
    }

    /// Genre positions by name, built once per view.
    #[must_use]
    pub fn genres_by_name(&self) -> &[usize] {
        self.genres_by_name.get_or_init(|| {
            let mut ordered: Vec<usize> = (0..self.genres.len()).collect();
            ordered.sort_by_cached_key(|position| {
                let genre = &self.genres[*position];
                (genre.name.to_lowercase(), genre.name.clone())
            });
            ordered
        })
    }

    /// Genre positions by song count, built once per view for the
    /// home shelves: most songs first, then name.
    #[must_use]
    pub fn genres_by_count(&self) -> &[usize] {
        self.genres_by_count.get_or_init(|| {
            let mut ordered: Vec<usize> = (0..self.genres.len()).collect();
            ordered.sort_by_cached_key(|position| {
                let genre = &self.genres[*position];
                (std::cmp::Reverse(genre.song_count), genre.name.to_lowercase(), genre.name.clone())
            });
            ordered
        })
    }

    /// The Spotify match index of this view, built once and
    /// shared by every import against the same catalog revision.
    /// Callers that must not block build it through the cached
    /// handle first, then read it here.
    #[must_use]
    pub fn match_index(&self) -> Arc<MatchIndex> {
        self.match_index
            .get_or_init(|| {
                let catalog: Vec<super::import::CatalogTrack> = self
                    .visible_tracks
                    .iter()
                    .filter_map(|position| {
                        let track = self.index.tracks().get(*position)?;
                        let artist_names = |ids: &[usize]| -> Vec<String> {
                            ids.iter()
                                .filter_map(|artist_id| self.index.artists().get(*artist_id))
                                .map(|artist| artist.name.to_string())
                                .collect()
                        };
                        let album_artist = track
                            .album_artist_ids
                            .first()
                            .and_then(|artist_id| self.index.artists().get(*artist_id))
                            .map_or_else(String::new, |artist| artist.name.to_string());
                        Some(super::import::CatalogTrack {
                            id: track.id.to_string(),
                            title: track.title.to_string(),
                            artists: artist_names(&track.artist_ids),
                            album_artist,
                            duration_secs: track.duration_secs,
                        })
                    })
                    .collect();
                Arc::new(MatchIndex::build(&catalog))
            })
            .clone()
    }

    /// The match index when an earlier request already built it.
    #[must_use]
    pub fn cached_match_index(&self) -> Option<Arc<MatchIndex>> { self.match_index.get().cloned() }

    /// Random visible tracks. Size caps at 500 in the index.
    #[must_use]
    pub fn random_songs(
        &self,
        size: usize,
        genre: Option<&str>,
        from_year: Option<u32>,
        to_year: Option<u32>,
        music_folder_id: Option<u32>,
        seed: u64,
    ) -> Vec<usize> {
        self.index.random_songs_filtered(
            size,
            genre,
            from_year,
            to_year,
            music_folder_id,
            seed,
            Some(&self.visible_track_set),
        )
    }

    /// Visible tracks of one genre sorted by title, one page.
    #[must_use]
    pub fn songs_by_genre(&self, genre: &str, count: usize, offset: usize, music_folder_id: Option<u32>) -> Vec<usize> {
        self.index.songs_by_genre_filtered(genre, count, offset, music_folder_id, Some(&self.visible_track_set))
    }

    /// Search over the visible entries only. With a folder filter
    /// the visible sets narrow to that folder first, so the index
    /// matches albums and artists by their view folders instead of
    /// the folders a hidden track adds to the index album.
    #[must_use]
    pub fn search3(&self, query: &SearchQuery<'_>) -> SearchResults {
        let Some(folder_id) = query.music_folder_id else {
            return self.index.search3_filtered(query, Some(&self.visible_sets()));
        };
        let albums_in_folder: PositionSet = self
            .visible_album_set
            .iter()
            .filter(|idx| self.album_by_index(*idx).is_some_and(|album| album.in_music_folder(folder_id)))
            .collect();
        let tracks_in_folder: PositionSet = self
            .visible_track_set
            .iter()
            .filter(|idx| self.index.tracks()[*idx].music_folder_id == Some(folder_id))
            .collect();
        let mut artists_in_folder: PositionSet = tracks_in_folder
            .iter()
            .flat_map(|idx| {
                let track = &self.index.tracks()[idx];
                track.artist_ids.iter().copied().chain(track.album_artist_ids.iter().copied())
            })
            .collect();
        for idx in 0..self.index.artists().len() {
            if self
                .artist_by_index(idx)
                .is_some_and(|artist| artist.album_ids.iter().any(|aid| albums_in_folder.contains(*aid)))
            {
                artists_in_folder.insert(idx);
            }
        }
        let artists_visible: PositionSet =
            self.visible_artist_set.iter().filter(|idx| artists_in_folder.contains(*idx)).collect();
        let narrowed = SearchQuery { music_folder_id: None, ..*query };
        self.index.search3_filtered(
            &narrowed,
            Some(&VisibleSets {
                tracks: &tracks_in_folder,
                albums: &albums_in_folder,
                artists: &artists_visible,
                album_search: Some(&self.album_search),
                track_search: Some(&self.track_search),
                album_names: Some(&self.album_names),
            }),
        )
    }
}

/// Rebuilds every album from its visible tracks, mirroring the index
/// aggregation over the visible subset. Invisible albums stay `None`.
fn build_albums(index: &MusicIndex, visible_track_set: &PositionSet) -> (Vec<Option<MusicAlbum>>, PositionSet) {
    let mut albums = Vec::with_capacity(index.albums().len());
    let mut visible_album_set = PositionSet::default();
    for (idx, album) in index.albums().iter().enumerate() {
        let track_ids: Vec<usize> =
            album.track_ids.iter().copied().filter(|tid| visible_track_set.contains(*tid)).collect();
        if track_ids.is_empty() {
            albums.push(None);
            continue;
        }
        visible_album_set.insert(idx);
        let mut genre_counts: HashMap<usize, usize> = HashMap::new();
        let mut artist_set: BTreeSet<usize> = BTreeSet::new();
        let mut album_artist_set: BTreeSet<usize> = BTreeSet::new();
        let mut year: Option<u32> = None;
        let mut duration_secs: u64 = 0;
        let mut created: Option<i64> = None;
        let mut compilation = false;
        let mut cover = None;
        let mut disc_subtitles: Vec<(u32, Arc<str>)> = Vec::new();
        for track_id in &track_ids {
            let track = &index.tracks()[*track_id];
            for genre_id in &track.genre_ids {
                *genre_counts.entry(*genre_id).or_insert(0) += 1;
            }
            artist_set.extend(track.artist_ids.iter().copied());
            album_artist_set.extend(track.album_artist_ids.iter().copied());
            if let Some(track_year) = track.year {
                year = Some(year.map_or(track_year, |current| current.max(track_year)));
            }
            duration_secs += u64::from(track.duration_secs.unwrap_or(0));
            created = Some(created.map_or(track.created, |current| current.min(track.created)));
            compilation |= track.compilation;
            if cover.is_none() {
                cover.clone_from(&track.cover);
            }
            if let Some(subtitle) = &track.disc_subtitle {
                let disc = track.disc.unwrap_or(1);
                if !disc_subtitles.iter().any(|(d, t)| *d == disc && t.as_ref() == subtitle.as_ref()) {
                    disc_subtitles.push((disc, subtitle.clone()));
                }
            }
        }
        let mut genre_ids: Vec<usize> = genre_counts.keys().copied().collect();
        genre_ids.sort_by_cached_key(|genre_id| {
            let name = &index.genres()[*genre_id].name;
            (std::cmp::Reverse(genre_counts[genre_id]), name.to_lowercase(), name.clone())
        });
        let folder_has_visible =
            |folder_id: u32| track_ids.iter().any(|tid| index.tracks()[*tid].music_folder_id == Some(folder_id));
        let music_folder_ids: Vec<u32> =
            album.music_folder_ids.iter().copied().filter(|fid| folder_has_visible(*fid)).collect();
        // The view album artist comes from the first visible track,
        // so a hidden track never credits its album artist here.
        let album_artist_id = track_ids
            .iter()
            .find_map(|tid| index.tracks()[*tid].album_artist_ids.first().copied())
            .unwrap_or(album.album_artist_id);
        let mut adjusted = album.clone();
        // A restricted album takes its label from the visible
        // tracks: the first visible track names it and the first
        // visible sort tag sorts it, so a hidden track never labels
        // the album. A fully visible album keeps the global label.
        if track_ids.len() != album.track_ids.len() {
            let first_visible = &index.tracks()[track_ids[0]];
            let album_name = Arc::clone(&first_visible.album_name);
            adjusted.sort_name = track_ids
                .iter()
                .find_map(|tid| index.tracks()[*tid].album_sort_name.clone())
                .unwrap_or_else(|| Arc::clone(&album_name));
            adjusted.name = album_name;
        }
        adjusted.album_artist_id = album_artist_id;
        adjusted.track_ids = track_ids;
        adjusted.song_count = adjusted.track_ids.len();
        adjusted.duration_secs = duration_secs;
        adjusted.cover = cover;
        adjusted.year = year;
        adjusted.created = created.unwrap_or(0);
        adjusted.compilation = compilation;
        adjusted.genre_ids = genre_ids;
        adjusted.artist_ids = artist_set.into_iter().collect();
        adjusted.album_artist_ids = album_artist_set.into_iter().collect();
        adjusted.disc_subtitles = disc_subtitles
            .into_iter()
            .map(|(disc, title)| tuliprox_library::library::music_index::MusicDiscSubtitle { disc, title })
            .collect();
        adjusted.music_folder_ids = music_folder_ids;
        adjusted.music_folder_id = adjusted.music_folder_ids.first().copied();
        albums.push(Some(adjusted));
    }
    (albums, visible_album_set)
}

/// Rebuilds every artist from the visible tracks only: the
/// credited set holds the track and album artists of visible
/// tracks, and each artist album list holds the view albums whose
/// visible tracks credit that artist as an album artist.
/// Invisible artists stay `None`.
fn build_artists(
    index: &MusicIndex,
    albums: &[Option<MusicAlbum>],
    visible_track_set: &PositionSet,
) -> (Vec<Option<MusicArtist>>, PositionSet) {
    let mut credited = PositionSet::default();
    for track_id in visible_track_set.iter() {
        let track = &index.tracks()[track_id];
        credited.extend(track.artist_ids.iter().copied());
        credited.extend(track.album_artist_ids.iter().copied());
    }
    let mut albums_by_artist: Vec<Vec<usize>> = vec![Vec::new(); index.artists().len()];
    for (album_idx, album) in albums.iter().enumerate() {
        let Some(album) = album else { continue };
        for artist_idx in &album.album_artist_ids {
            albums_by_artist[*artist_idx].push(album_idx);
        }
    }
    let mut artists = Vec::with_capacity(index.artists().len());
    for (idx, artist) in index.artists().iter().enumerate() {
        let album_ids = std::mem::take(&mut albums_by_artist[idx]);
        if !credited.contains(idx) && album_ids.is_empty() {
            artists.push(None);
            continue;
        }
        let cover = album_ids.iter().find_map(|aid| albums[*aid].as_ref().and_then(|album| album.cover.clone()));
        let mut adjusted = artist.clone();
        adjusted.album_ids = album_ids;
        adjusted.album_count = adjusted.album_ids.len();
        adjusted.cover = cover;
        artists.push(Some(adjusted));
    }
    (artists, credited)
}

/// Rebuilds every directory from its visible tracks. A directory is
/// visible when it holds a visible track or leads to one below it.
fn build_dirs(index: &MusicIndex, visible_track_set: &PositionSet) -> Vec<Option<MusicDir>> {
    let mut has_visible = vec![false; index.dirs().len()];
    let mut direct: Vec<Vec<usize>> = vec![Vec::new(); index.dirs().len()];
    for (idx, dir) in index.dirs().iter().enumerate() {
        direct[idx] = dir.track_ids.iter().copied().filter(|tid| visible_track_set.contains(*tid)).collect();
        if !direct[idx].is_empty() {
            let mut current: Option<usize> = Some(idx);
            while let Some(node) = current {
                if has_visible[node] {
                    break;
                }
                has_visible[node] = true;
                current = index.dirs()[node].parent_id;
            }
        }
    }
    index
        .dirs()
        .iter()
        .enumerate()
        .map(|(idx, dir)| {
            if !has_visible[idx] {
                return None;
            }
            let mut adjusted = dir.clone();
            adjusted.child_dir_ids = dir.child_dir_ids.iter().copied().filter(|cid| has_visible[*cid]).collect();
            adjusted.track_ids.clone_from(&direct[idx]);
            Some(adjusted)
        })
        .collect()
}

/// Genre counts from visible tracks and visible albums, mirroring
/// the index counts over the visible subset.
fn build_genres(index: &MusicIndex, albums: &[Option<MusicAlbum>], visible_track_set: &PositionSet) -> Vec<MusicGenre> {
    let mut genres: Vec<MusicGenre> = index.genres().to_vec();
    for genre in &mut genres {
        genre.song_count = 0;
        genre.album_count = 0;
    }
    for track_id in visible_track_set.iter() {
        for genre_id in &index.tracks()[track_id].genre_ids {
            genres[*genre_id].song_count += 1;
        }
    }
    for album in albums.iter().flatten() {
        for genre_id in &album.genre_ids {
            genres[*genre_id].album_count += 1;
        }
    }
    genres.retain(|genre| genre.song_count > 0);
    genres
}

/// Top-level album artists with a visible album, grouped by index
/// letter. With a folder id only visible albums in that folder count.
fn artist_groups(
    index: &MusicIndex,
    albums: &[Option<MusicAlbum>],
    artists: &[Option<MusicArtist>],
    folder_id: Option<u32>,
) -> Vec<LetterGroup> {
    let mut groups: BTreeMap<char, Vec<usize>> = BTreeMap::new();
    for (idx, adjusted) in artists.iter().enumerate() {
        let Some(artist) = adjusted else { continue };
        if !index.artists()[idx].is_album_artist {
            continue;
        }
        let in_folder = folder_id.is_none_or(|wanted| {
            artist.album_ids.iter().any(|aid| albums[*aid].as_ref().is_some_and(|album| album.in_music_folder(wanted)))
        });
        if in_folder && !artist.album_ids.is_empty() {
            groups.entry(index.artists()[idx].index_letter).or_default().push(idx);
        }
    }
    let mut result: Vec<LetterGroup> = groups
        .into_iter()
        .map(|(letter, mut artist_ids)| {
            artist_ids.sort_by_cached_key(|idx| index.artists()[*idx].sort_name.to_lowercase());
            LetterGroup { letter, artist_ids }
        })
        .collect();
    if let Some(position) = result.iter().position(|group| group.letter == '#') {
        let hash_group = result.remove(position);
        result.push(hash_group);
    }
    result
}

/// Visible top level of every folder root: visible child directories
/// by first letter plus the visible tracks in the root itself.
fn build_top_levels(index: &MusicIndex, dirs: &[Option<MusicDir>]) -> HashMap<u32, FolderTopLevel> {
    let mut top_levels = HashMap::new();
    for folder in index.folders() {
        let Some(root) = index.root_dir(folder.id) else { continue };
        let Some(root_idx) = index.dir_position(&root.id) else { continue };
        let Some(adjusted_root) = &dirs[root_idx] else { continue };
        let mut groups: BTreeMap<char, Vec<usize>> = BTreeMap::new();
        for child_id in &adjusted_root.child_dir_ids {
            groups.entry(first_letter(&index.dirs()[*child_id].name)).or_default().push(*child_id);
        }
        let mut grouped: Vec<FolderLetterGroup> =
            groups.into_iter().map(|(letter, dir_ids)| FolderLetterGroup { letter, dir_ids }).collect();
        if let Some(position) = grouped.iter().position(|group| group.letter == '#') {
            let hash_group = grouped.remove(position);
            grouped.push(hash_group);
        }
        top_levels.insert(folder.id, FolderTopLevel { groups: grouped, track_ids: adjusted_root.track_ids.clone() });
    }
    top_levels
}

fn first_letter(name: &str) -> char {
    name.chars().next().and_then(|c| if c.is_alphabetic() { c.to_uppercase().next() } else { None }).unwrap_or('#')
}

/// How long a view stays loaded without a request.
const VIEW_IDLE_UNLOAD_AFTER: Duration = Duration::from_mins(5);
const VIEW_IDLE_SWEEP_INTERVAL: Duration = Duration::from_mins(1);

/// The view of one target and the input pair it was built from. An
/// unloaded entry keeps the pair and its revision, so a rebuilt view
/// of the same pair does not look changed to clients. The weak index
/// handle lets a replaced index go while the entry stays.
struct CachedView {
    index: Weak<MusicIndex>,
    index_built_at_ms: i64,
    set: Arc<TargetMusicSet>,
    revision_ms: i64,
    view: Option<Arc<MusicView>>,
    last_used: Instant,
}

impl CachedView {
    fn is_for(&self, index: &Arc<MusicIndex>, set: &Arc<TargetMusicSet>) -> bool {
        std::ptr::eq(self.index.as_ptr(), Arc::as_ptr(index)) && Arc::ptr_eq(&self.set, set)
    }
}

/// One cached view per target. An entry is reused only while both
/// the index snapshot and the target set are the same `Arc`, so a
/// rebuilt index or a rewritten catalog file replaces it. Async
/// builds take one build lock per target, so a burst of concurrent
/// requests for the same input pair builds the view once; the
/// synchronous path builds inline and one result wins. A view
/// without requests is unloaded after a while.
#[derive(Default)]
pub struct MusicViewCache {
    entries: Mutex<HashMap<String, CachedView>>,
    build_locks: KeyedLocks<String>,
    empty_set: Arc<TargetMusicSet>,
    last_revision: std::sync::atomic::AtomicI64,
}

impl MusicViewCache {
    #[must_use]
    pub fn new() -> Self { Self::default() }

    /// Number of targets with a cached view.
    #[must_use]
    pub fn cached_views(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|cached| cached.view.is_some())
            .count()
    }

    /// Unloads the views nobody asked for lately. An unloaded entry
    /// goes as soon as its index was replaced.
    fn unload_idle(&self) {
        let mut idle = Vec::new();
        self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|_, cached| {
            if cached.last_used.elapsed() >= VIEW_IDLE_UNLOAD_AFTER {
                idle.extend(cached.view.take());
            }
            cached.view.is_some() || cached.index.strong_count() > 0
        });
        // Freeing a view can free its index, so it happens outside the lock.
        drop(idle);
    }

    /// Drops one target's cached view. Unknown targets are
    /// ignored. A running builder keeps its build lock through its
    /// own `Arc`, so removal cannot put a later builder on a second
    /// lock beside the holder.
    pub fn remove(&self, target: &str) {
        self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(target);
    }

    fn cached(&self, target: &str, index: &Arc<MusicIndex>, set: &Arc<TargetMusicSet>) -> Option<Arc<MusicView>> {
        let mut entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = entries.get_mut(target).filter(|cached| cached.is_for(index, set))?;
        cached.last_used = Instant::now();
        cached.view.clone()
    }

    /// Caches one built view unless the cached pair is newer in
    /// both dimensions. The two stamps advance independently, so a
    /// cached pair that leads on the index but trails on the
    /// catalog must not answer for a request that loaded the newer
    /// catalog: the built view installs instead and the caller
    /// serves the catalog it loaded. A late build whose pair is
    /// older in both dimensions keeps the newer cached view and
    /// its revision. Returns the view the caller serves.
    fn insert_view(&self, target: &str, view: Arc<MusicView>) -> Arc<MusicView> {
        let (index, set) = (&view.index, &view.visible);
        let mut entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = entries.get_mut(target) {
            if let Some(same) = existing.view.as_ref().filter(|_| existing.is_for(index, set)) {
                return Arc::clone(same);
            }
            let index_newer_or_equal = existing.index_built_at_ms >= index.built_at_ms();
            let set_newer_or_equal = existing.set.stamp_ms() >= set.stamp_ms();
            let pair_newer =
                existing.index_built_at_ms > index.built_at_ms() || existing.set.stamp_ms() > set.stamp_ms();
            if index_newer_or_equal && set_newer_or_equal && pair_newer {
                if let Some(newer) = &existing.view {
                    return Arc::clone(newer);
                }
                // This older view answers now with a later revision than
                // the unloaded newer pair has, so that one moves on.
                existing.revision_ms = self.next_revision(index, set);
                return view;
            }
        }
        let cached = CachedView {
            index: Arc::downgrade(index),
            index_built_at_ms: index.built_at_ms(),
            set: Arc::clone(set),
            revision_ms: view.last_modified_ms(),
            view: Some(Arc::clone(&view)),
            last_used: Instant::now(),
        };
        entries.insert(target.to_string(), cached);
        view
    }

    /// The revision of an (index, catalog) pair: the known one when
    /// only the view was unloaded, a fresh one otherwise.
    fn revision_for(&self, target: &str, index: &Arc<MusicIndex>, set: &Arc<TargetMusicSet>) -> i64 {
        let known = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(target)
            .filter(|cached| cached.is_for(index, set))
            .map(|cached| cached.revision_ms);
        known.unwrap_or_else(|| self.next_revision(index, set))
    }

    /// The next revision for a changed (index, catalog) pair:
    /// strictly above every revision assigned so far and covering
    /// both input stamps, so neither side can mask the other.
    fn next_revision(&self, index: &MusicIndex, set: &TargetMusicSet) -> i64 {
        use std::{sync::atomic::Ordering, time::SystemTime};
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX));
        let floor = now.max(index.built_at_ms()).max(set.stamp_ms());
        let mut current = self.last_revision.load(Ordering::SeqCst);
        loop {
            let next = floor.max(current.saturating_add(1));
            match self.last_revision.compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    /// The view for one target, built once per input pair.
    #[must_use]
    pub fn get_or_build(&self, target: &str, index: Arc<MusicIndex>, set: Arc<TargetMusicSet>) -> Arc<MusicView> {
        if let Some(view) = self.cached(target, &index, &set) {
            return view;
        }
        let revision = self.revision_for(target, &index, &set);
        self.insert_view(target, MusicView::build_with_revision(index, set, revision))
    }

    /// The view for one target without blocking an async worker:
    /// concurrent builds for one target serialize on its build
    /// lock and reuse the first result, and the build itself runs
    /// on a blocking thread. No std lock is held across an await.
    pub async fn get_or_build_async(
        &self,
        target: &str,
        index: Arc<MusicIndex>,
        set: Arc<TargetMusicSet>,
    ) -> Arc<MusicView> {
        self.get_or_build_async_with(target, index, set, MusicView::build_with_revision).await
    }

    async fn get_or_build_async_with<F>(
        &self,
        target: &str,
        index: Arc<MusicIndex>,
        set: Arc<TargetMusicSet>,
        builder: F,
    ) -> Arc<MusicView>
    where
        F: FnOnce(Arc<MusicIndex>, Arc<TargetMusicSet>, i64) -> Arc<MusicView> + Send + 'static,
    {
        if let Some(view) = self.cached(target, &index, &set) {
            return view;
        }
        let build_lock = self.build_locks.lock_for(target);
        let view = {
            let _guard = build_lock.lock().await;
            if let Some(view) = self.cached(target, &index, &set) {
                view
            } else {
                let stored_index = Arc::clone(&index);
                let revision = self.revision_for(target, &index, &set);
                let Ok(built) = tokio::task::spawn_blocking(move || builder(index, set, revision)).await else {
                    log::error!("Music view build for target '{target}' failed on blocking thread");
                    return MusicView::empty_after_failure(stored_index, Arc::clone(&self.empty_set));
                };
                self.insert_view(target, built)
            }
        };
        view
    }

    /// The view of a request without a user: every catalog list and
    /// lookup answers empty.
    #[must_use]
    pub fn empty_view(&self, index: Arc<MusicIndex>) -> Arc<MusicView> {
        self.get_or_build("", index, Arc::clone(&self.empty_set))
    }

    /// The empty view of a request without a user, built like
    /// [`Self::get_or_build_async`].
    pub async fn empty_view_async(&self, index: Arc<MusicIndex>) -> Arc<MusicView> {
        self.get_or_build_async("", index, Arc::clone(&self.empty_set)).await
    }
}

impl AppState {
    /// Unloads idle music views until the token cancels.
    pub(crate) fn spawn_music_view_sweep(&self, cancel_token: &CancellationToken) {
        let views = Arc::clone(&self.music_views);
        let cancel_token = cancel_token.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(VIEW_IDLE_SWEEP_INTERVAL);
            loop {
                tokio::select! {
                    () = cancel_token.cancelled() => break,
                    _ = interval.tick() => views.unload_idle(),
                }
            }
        });
    }

    /// The music view of one target over the given index snapshot:
    /// the target catalog loaded lazily, then the cached derived
    /// view built off the async workers. The returned view always
    /// reflects a catalog at least as new as the loaded one: when
    /// a concurrent build serves an older catalog stamp, the load
    /// retries with the current index and a fresh catalog instead
    /// of answering from the older restriction. A substituted
    /// newer view stays valid; its index travels with the view.
    pub async fn music_view(&self, target_name: &str, index: Arc<MusicIndex>) -> Arc<MusicView> {
        // One gate for every music surface: without a `subsonic` output
        // next to a music input the target has no visible music.
        if !self.app_config.target_has_music(target_name) {
            self.evict_music_target_caches(target_name);
            return self.music_views.empty_view_async(index).await;
        }
        let mut index = index;
        for _ in 0..3 {
            let set = self.target_music_set(target_name).await;
            let loaded_stamp = set.stamp_ms();
            let view = self.music_views.get_or_build_async(target_name, Arc::clone(&index), set).await;
            // A reload that removed the music gate while this build
            // ran must not leave its fresh entry pinned in the caches.
            if !self.app_config.target_has_music(target_name) {
                self.evict_music_target_caches(target_name);
                return self.music_views.empty_view_async(index).await;
            }
            if view.set_stamp_ms() >= loaded_stamp {
                return view;
            }
            index = self.music_index.load();
        }
        // Continuous publication outran three loads; serve the
        // last pair instead of looping on the request path.
        let set = self.target_music_set(target_name).await;
        let view = self.music_views.get_or_build_async(target_name, Arc::clone(&index), set).await;
        if !self.app_config.target_has_music(target_name) {
            self.evict_music_target_caches(target_name);
            return self.music_views.empty_view_async(index).await;
        }
        view
    }

    /// Drops the cached catalog and view of one target so a target
    /// without music pins no index or catalog in memory.
    fn evict_music_target_caches(&self, target_name: &str) {
        self.music_views.remove(target_name);
        self.music_target_catalogs.remove(target_name);
    }

    /// The empty music view of a request without a user.
    pub async fn empty_music_view(&self, index: Arc<MusicIndex>) -> Arc<MusicView> {
        self.music_views.empty_view_async(index).await
    }
}

#[cfg(test)]
mod tests {
    use super::{MusicView, MusicViewCache, TargetMusicSet};
    use std::sync::Arc;
    use tuliprox_library::library::{
        music_index::{AlbumListQuery, AlbumListType, MusicIndex, MusicIndexHolder, MusicScanDir, SearchQuery},
        MediaMetadata, MetadataCacheEntry, MusicMetadata,
    };

    fn entry(
        path: &str,
        title: &str,
        artist: &str,
        album: &str,
        genre: &str,
        duration: u32,
        track: u32,
    ) -> MetadataCacheEntry {
        MetadataCacheEntry::new(
            path.to_string(),
            100,
            1,
            MediaMetadata::Music(MusicMetadata {
                title: title.to_string(),
                artist: artist.to_string(),
                album: album.to_string(),
                album_artist: Some(artist.to_string()),
                genre: Some(genre.to_string()),
                duration_secs: Some(duration),
                track: Some(track),
                ..MusicMetadata::default()
            }),
        )
    }

    fn fixture_index() -> Arc<MusicIndex> {
        let entries = vec![
            entry("/one/Artist A/Album1/01 - One.mp3", "One", "Artist A", "Album1", "Rock", 100, 1),
            entry("/one/Artist A/Album1/02 - Two.mp3", "Two", "Artist A", "Album1", "Rock", 200, 2),
            entry("/one/Artist A/Album1/03 - Three.mp3", "Three", "Artist A", "Album1", "Jazz", 300, 3),
            entry("/two/Artist B/Album2/01 - Four.mp3", "Four", "Artist B", "Album2", "Pop", 50, 1),
        ];
        let dirs = vec![
            MusicScanDir {
                path: "/one".to_string(),
                name: "one".to_string(),
                content_type: shared::model::LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            },
            MusicScanDir {
                path: "/two".to_string(),
                name: "two".to_string(),
                content_type: shared::model::LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            },
        ];
        Arc::new(MusicIndex::build(&entries, &dirs, ""))
    }

    fn track_id(index: &MusicIndex, title: &str) -> String {
        index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
    }

    fn album_id(index: &MusicIndex, name: &str) -> String {
        index.albums().iter().find(|album| album.name.as_ref() == name).expect("fixture album").id.to_string()
    }

    fn artist_id(index: &MusicIndex, name: &str) -> String {
        index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("fixture artist").id.to_string()
    }

    fn view_for(index: &Arc<MusicIndex>, titles: &[&str]) -> Arc<MusicView> {
        let ids: Vec<String> = titles.iter().map(|title| track_id(index, title)).collect();
        MusicView::build(Arc::clone(index), Arc::new(TargetMusicSet::new(ids)))
    }

    #[test]
    fn unrestricted_view_copies_no_entity() {
        let index = fixture_index();
        let ids: Vec<String> = index.tracks().iter().map(|track| track.id.to_string()).collect();
        let view = MusicView::build(Arc::clone(&index), Arc::new(TargetMusicSet::new(ids)));
        assert!(view.albums.0.iter().all(|entry| matches!(entry, super::ViewEntry::Shared)));
        assert!(view.artists.0.iter().all(|entry| matches!(entry, super::ViewEntry::Shared)));
        assert!(view.dirs.0.iter().all(|entry| matches!(entry, super::ViewEntry::Shared)));
    }

    #[tokio::test(start_paused = true)]
    async fn late_older_view_never_moves_the_revision_back() {
        let index = fixture_index();
        let older = Arc::new(TargetMusicSet::new_stamped([track_id(&index, "One")], 1000));
        let newer = Arc::new(TargetMusicSet::new_stamped([track_id(&index, "Two")], 2000));
        let cache = MusicViewCache::new();
        let _ = cache.get_or_build("main", Arc::clone(&index), Arc::clone(&newer));
        tokio::time::advance(super::VIEW_IDLE_UNLOAD_AFTER).await;
        cache.unload_idle();

        let late = cache.get_or_build("main", Arc::clone(&index), older);
        assert!(late.track_visible(&track_id(&index, "One")));
        let current = cache.get_or_build("main", Arc::clone(&index), newer);
        assert!(current.track_visible(&track_id(&index, "Two")));
        assert!(current.last_modified_ms() > late.last_modified_ms());
    }

    #[tokio::test(start_paused = true)]
    async fn unloaded_view_of_a_replaced_index_leaves_the_cache() {
        let index = fixture_index();
        let set = Arc::new(TargetMusicSet::new([track_id(&index, "One")]));
        let cache = MusicViewCache::new();
        let _ = cache.get_or_build("main", index, set);
        tokio::time::advance(super::VIEW_IDLE_UNLOAD_AFTER).await;
        cache.unload_idle();
        cache.unload_idle();
        assert!(cache.entries.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn idle_view_unloads_and_comes_back_with_the_same_revision() {
        let index = fixture_index();
        let set = Arc::new(TargetMusicSet::new([track_id(&index, "One")]));
        let cache = MusicViewCache::new();
        let revision = cache.get_or_build("main", Arc::clone(&index), Arc::clone(&set)).last_modified_ms();

        tokio::time::advance(super::VIEW_IDLE_UNLOAD_AFTER / 2).await;
        let _ = cache.get_or_build("main", Arc::clone(&index), Arc::clone(&set));
        tokio::time::advance(super::VIEW_IDLE_UNLOAD_AFTER / 2).await;
        cache.unload_idle();
        assert_eq!(cache.cached_views(), 1, "a request restarts the idle time");

        tokio::time::advance(super::VIEW_IDLE_UNLOAD_AFTER).await;
        cache.unload_idle();
        assert_eq!(cache.cached_views(), 0);
        assert_eq!(Arc::strong_count(&index), 1, "an unloaded view releases its index");

        let view = cache.get_or_build("main", Arc::clone(&index), set);
        assert_eq!(view.last_modified_ms(), revision);
        assert_eq!(view.visible_track_count(), 1);
    }

    #[test]
    fn derived_aggregates_count_visible_tracks_only() {
        let index = fixture_index();
        let view = view_for(&index, &["One", "Two", "Four"]);

        assert_eq!(view.visible_track_count(), 3);
        assert!(!view.is_empty());
        assert!(view.track_visible(&track_id(&index, "One")));
        assert!(!view.track_visible(&track_id(&index, "Three")));
        assert!(!view.track_visible("tr-unknown"));
        assert!(view.album_visible(&album_id(&index, "Album1")));
        assert!(view.artist_visible(&artist_id(&index, "Artist A")));
        assert!(view.artist_visible(&artist_id(&index, "Artist B")));

        let album1 = view.album_by_id(&album_id(&index, "Album1")).expect("visible album");
        assert_eq!(album1.song_count, 2, "album with 2 of 3 tracks visible shows songCount 2");
        assert_eq!(album1.duration_secs, 300);
        let titles: Vec<String> = album1.track_ids.iter().map(|idx| index.tracks()[*idx].title.to_string()).collect();
        assert_eq!(titles, vec!["One".to_string(), "Two".to_string()]);

        let artist_a = view.artist_by_id(&artist_id(&index, "Artist A")).expect("visible artist");
        assert_eq!(artist_a.album_count, 1);
        assert_eq!(artist_a.album_ids.len(), 1);

        let genres: Vec<(String, usize, usize)> =
            view.genres().iter().map(|genre| (genre.name.to_string(), genre.song_count, genre.album_count)).collect();
        assert_eq!(
            genres,
            vec![("Pop".to_string(), 1, 1), ("Rock".to_string(), 2, 1),],
            "index order without the invisible-only Jazz genre"
        );

        let folder_ids: Vec<u32> = view.folders().iter().map(|folder| folder.id).collect();
        assert_eq!(folder_ids, vec![1, 2]);
        assert!(view.folder_visible(1));
        assert!(!view.folder_visible(99));

        let groups = view.top_level_artists(None);
        let grouped: Vec<String> = groups
            .iter()
            .flat_map(|group| group.artist_ids.iter())
            .map(|idx| index.artists()[*idx].name.to_string())
            .collect();
        assert_eq!(grouped, vec!["Artist A".to_string(), "Artist B".to_string()]);
        let folder_two = view.top_level_artists(Some(2));
        let grouped_two: Vec<String> = folder_two
            .iter()
            .flat_map(|group| group.artist_ids.iter())
            .map(|idx| index.artists()[*idx].name.to_string())
            .collect();
        assert_eq!(grouped_two, vec!["Artist B".to_string()]);

        let root_one = view.top_level_index(1);
        assert_eq!(root_one.track_ids.len(), 0, "no visible track sits in the first root");
        assert_eq!(root_one.groups.len(), 1);
        assert_eq!(root_one.groups[0].dir_ids.len(), 1, "only the Artist A directory leads to visible tracks");

        let dir_paths: Vec<String> = view_visible_dirs(&view, &index);
        assert_eq!(dir_paths.len(), index.dirs().len(), "every fixture dir leads to a visible track: {dir_paths:?}");
        let four_only = view_for(&index, &["Four"]);
        let four_dirs = view_visible_dirs(&four_only, &index);
        assert_eq!(four_dirs.len(), 3, "root, artist and album dir of the second folder: {four_dirs:?}");
        assert!(four_dirs.iter().all(|path| path.starts_with("/two")), "four_dirs: {four_dirs:?}");
    }

    fn view_visible_dirs(view: &MusicView, index: &MusicIndex) -> Vec<String> {
        index.dirs().iter().filter(|dir| view.dir_visible(dir.id.as_ref())).map(|dir| dir.path.to_string()).collect()
    }

    #[test]
    fn cached_album_and_genre_orders_page_like_the_full_lists() {
        let index = fixture_index();
        let view = view_for(&index, &["One", "Two", "Three", "Four"]);
        let page = |list_type: AlbumListType, offset: usize, size: usize| {
            view.album_list(AlbumListQuery {
                list_type,
                offset,
                size,
                music_folder_id: None,
                from_year: None,
                to_year: None,
                genre: None,
                seed: 1,
            })
        };
        for list_type in [
            AlbumListType::AlphabeticalByName,
            AlbumListType::AlphabeticalByArtist,
            AlbumListType::Newest,
            AlbumListType::ByYear,
        ] {
            let full = page(list_type, 0, usize::MAX);
            assert_eq!(page(list_type, 1, 1), full[1..2].to_vec(), "{list_type:?} second page");
            assert_eq!(page(list_type, full.len(), 10), Vec::<usize>::new(), "{list_type:?} past the end");
            assert_eq!(page(list_type, 0, 2), full[..2].to_vec(), "{list_type:?} first page");
        }
        let by_name = view.genres_by_name();
        let names: Vec<String> = by_name.iter().map(|position| view.genres()[*position].name.to_string()).collect();
        assert_eq!(names, vec!["Jazz".to_string(), "Pop".to_string(), "Rock".to_string()]);
        let by_count = view.genres_by_count();
        assert_eq!(by_count.len(), 3);
        assert_eq!(view.genres()[by_count[0]].name.as_ref(), "Rock");
    }

    #[test]
    fn filtered_lists_and_search_stay_inside_the_view() {
        let index = fixture_index();
        let view = view_for(&index, &["One", "Two", "Four"]);

        let albums = view.album_list(AlbumListQuery {
            list_type: AlbumListType::AlphabeticalByName,
            offset: 0,
            size: 10,
            music_folder_id: None,
            from_year: None,
            to_year: None,
            genre: None,
            seed: 1,
        });
        let names: Vec<String> = albums.iter().map(|idx| index.albums()[*idx].name.to_string()).collect();
        assert_eq!(names, vec!["Album1".to_string(), "Album2".to_string()]);

        let rock = view.songs_by_genre("Rock", 10, 0, None);
        let titles: Vec<String> = rock.iter().map(|idx| index.tracks()[*idx].title.to_string()).collect();
        assert_eq!(titles, vec!["One".to_string(), "Two".to_string()]);

        let random_ids: Vec<String> = {
            let mut ids: Vec<String> = view
                .random_songs(10, None, None, None, None, 42)
                .iter()
                .map(|idx| index.tracks()[*idx].id.to_string())
                .collect();
            ids.sort();
            ids
        };
        let mut expected = vec![track_id(&index, "One"), track_id(&index, "Two"), track_id(&index, "Four")];
        expected.sort();
        assert_eq!(random_ids, expected);

        let found = view.search3(&SearchQuery {
            query: "",
            artist_offset: 0,
            artist_count: 20,
            album_offset: 0,
            album_count: 20,
            song_offset: 0,
            song_count: 20,
            music_folder_id: None,
        });
        assert_eq!((found.artists.total, found.albums.total, found.songs.total), (2, 2, 3));
        let found_three = view.search3(&SearchQuery {
            query: "Three",
            artist_offset: 0,
            artist_count: 20,
            album_offset: 0,
            album_count: 20,
            song_offset: 0,
            song_count: 20,
            music_folder_id: None,
        });
        assert_eq!((found_three.artists.total, found_three.albums.total, found_three.songs.total), (0, 0, 0));
    }

    #[test]
    fn empty_set_builds_an_empty_view() {
        let index = fixture_index();
        let view = MusicView::build(Arc::clone(&index), Arc::new(TargetMusicSet::default()));
        assert!(view.is_empty());
        assert_eq!(view.visible_track_count(), 0);
        assert!(view.album_by_id(&album_id(&index, "Album1")).is_none());
        assert!(view.artist_by_id(&artist_id(&index, "Artist A")).is_none());
        assert_eq!(view.genres().len(), 0);
        assert_eq!(view.folders().len(), 0);
        assert_eq!(view.top_level_artists(None).len(), 0);
        assert!(!view.track_visible(&track_id(&index, "One")));
        assert!(!view.album_visible(&album_id(&index, "Album1")));
        assert!(!view.artist_visible(&artist_id(&index, "Artist A")));
        assert_eq!(view.visible_album_indices().len(), 0);
    }

    #[test]
    fn cache_reuses_one_entry_per_target_until_an_input_changes() {
        let index = fixture_index();
        let cache = MusicViewCache::new();
        let set_one = Arc::new(TargetMusicSet::new([track_id(&index, "One")]));
        let first = cache.get_or_build("target1", Arc::clone(&index), Arc::clone(&set_one));
        let second = cache.get_or_build("target1", Arc::clone(&index), Arc::clone(&set_one));
        assert!(Arc::ptr_eq(&first, &second), "same inputs serve the cached view");
        assert_eq!(cache.cached_views(), 1);

        let set_two = Arc::new(TargetMusicSet::new([track_id(&index, "One"), track_id(&index, "Two")]));
        let replaced = cache.get_or_build("target1", Arc::clone(&index), set_two);
        assert!(!Arc::ptr_eq(&first, &replaced), "a changed set replaces the entry");
        assert_eq!(replaced.visible_track_count(), 2);
        assert_eq!(cache.cached_views(), 1, "still one entry per target");

        let other = cache.get_or_build("target2", Arc::clone(&index), Arc::clone(&set_one));
        assert_eq!(other.visible_track_count(), 1);
        assert_eq!(cache.cached_views(), 2);

        let empty = cache.empty_view(Arc::clone(&index));
        assert!(empty.is_empty());
        assert_eq!(cache.cached_views(), 3);
    }

    #[test]
    fn cache_remove_drops_the_cached_view() {
        let index = fixture_index();
        let cache = MusicViewCache::new();
        let set_one = Arc::new(TargetMusicSet::new([track_id(&index, "One")]));
        let first = cache.get_or_build("target1", Arc::clone(&index), Arc::clone(&set_one));
        assert_eq!(cache.cached_views(), 1);

        cache.remove("target1");
        assert_eq!(cache.cached_views(), 0);
        cache.remove("target1");
        cache.remove("unknown-target");
        assert_eq!(cache.cached_views(), 0, "removing an unknown target is a no-op");

        let rebuilt = cache.get_or_build("target1", Arc::clone(&index), set_one);
        assert!(!Arc::ptr_eq(&first, &rebuilt), "after removal the view builds again");
        assert_eq!(rebuilt.visible_track_count(), 1);
        assert_eq!(cache.cached_views(), 1);
    }

    #[tokio::test]
    async fn build_lock_entries_do_not_outlive_their_target() {
        let index = fixture_index();
        let cache = MusicViewCache::new();
        let set_one = Arc::new(TargetMusicSet::new([track_id(&index, "One")]));
        let _view = cache.get_or_build_async("target1", Arc::clone(&index), Arc::clone(&set_one)).await;
        assert_eq!(cache.cached_views(), 1);

        // A finished build holds no build lock: the next caller gets
        // a fresh lock that only it holds.
        let held_lock = cache.build_locks.lock_for("target1");
        assert_eq!(Arc::strong_count(&held_lock), 1, "a finished build leaves no build lock entry");

        // A builder holding the build lock keeps it across removal:
        // a later builder for the same target gets the same lock, so
        // it cannot run on a second lock beside the holder.
        let held_guard = held_lock.clone().lock_owned().await;
        cache.remove("target1");
        assert_eq!(cache.cached_views(), 0, "remove drops the cached view");
        assert!(
            Arc::ptr_eq(&cache.build_locks.lock_for("target1"), &held_lock),
            "the build lock of a running builder survives removal"
        );
        drop(held_guard);
        drop(held_lock);

        cache.remove("target1");
        let replacement = cache.build_locks.lock_for("target1");
        assert_eq!(Arc::strong_count(&replacement), 1, "an idle build lock entry is gone");
    }

    #[tokio::test]
    async fn async_builds_for_one_target_coalesce_to_one_view() {
        let index = fixture_index();
        let cache = Arc::new(MusicViewCache::new());
        let set = Arc::new(TargetMusicSet::new([track_id(&index, "One"), track_id(&index, "Four")]));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let index = Arc::clone(&index);
            let set = Arc::clone(&set);
            handles.push(tokio::spawn(async move { cache.get_or_build_async("target1", index, set).await }));
        }
        let mut views = Vec::new();
        for handle in handles {
            views.push(handle.await.expect("coalesced build finishes"));
        }
        for view in &views[1..] {
            assert!(Arc::ptr_eq(&views[0], view), "a burst for one input pair builds one shared view");
        }
        assert_eq!(cache.cached_views(), 1);

        let set_two = Arc::new(TargetMusicSet::new([track_id(&index, "One")]));
        let replaced = cache.get_or_build_async("target1", Arc::clone(&index), set_two).await;
        assert!(!Arc::ptr_eq(&views[0], &replaced), "a changed set builds a new view");
        assert_eq!(replaced.visible_track_count(), 1);
    }

    fn shared_entry(path: &str, title: &str, artist: &str, album: &str, genre: &str, year: u32) -> MetadataCacheEntry {
        MetadataCacheEntry::new(
            path.to_string(),
            100,
            1,
            MediaMetadata::Music(MusicMetadata {
                title: title.to_string(),
                artist: artist.to_string(),
                artist_sort: Some(match artist {
                    "Artist A" => "Alphax".to_string(),
                    "Artist B" => "Betax".to_string(),
                    other => other.to_string(),
                }),
                album: album.to_string(),
                album_artist: Some(artist.to_string()),
                genre: Some(genre.to_string()),
                duration_secs: Some(100),
                track: Some(1),
                year: Some(year),
                mb_album_id: Some("mb-shared".to_string()),
                ..MusicMetadata::default()
            }),
        )
    }

    fn shared_album_index() -> Arc<MusicIndex> {
        let mut other = shared_entry("/one/Artist C/Other/01 - Other.mp3", "Other", "Artist C", "Other", "Pop", 2021);
        if let MediaMetadata::Music(metadata) = &mut other.metadata {
            metadata.mb_album_id = None;
        }
        let entries = vec![
            shared_entry("/one/Artist A/Shared/01 - Hidden.mp3", "Hidden", "Artist A", "Shared", "Jazz", 2024),
            shared_entry("/two/Artist B/Shared/01 - Visible.mp3", "Visible", "Artist B", "Shared", "Rock", 2020),
            other,
        ];
        let dirs = vec![
            MusicScanDir {
                path: "/one".to_string(),
                name: "one".to_string(),
                content_type: shared::model::LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            },
            MusicScanDir {
                path: "/two".to_string(),
                name: "two".to_string(),
                content_type: shared::model::LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            },
        ];
        Arc::new(MusicIndex::build(&entries, &dirs, ""))
    }

    fn index_of_artist(index: &MusicIndex, name: &str) -> usize {
        index.artists().iter().position(|artist| artist.name.as_ref() == name).expect("fixture artist")
    }

    #[test]
    fn artist_and_album_aggregates_come_from_visible_tracks() {
        let index = shared_album_index();
        let shared_idx = index.albums().iter().position(|album| album.name.as_ref() == "Shared").expect("shared album");
        assert_eq!(
            index.artists()[index.albums()[shared_idx].album_artist_id].name.as_ref(),
            "Artist A",
            "precondition: the index album artist is the hidden track artist"
        );
        let view = view_for(&index, &["Visible", "Other"]);

        let album = view.album_by_id(&album_id(&index, "Shared")).expect("visible shared album");
        assert_eq!(
            album.album_artist_id,
            index_of_artist(&index, "Artist B"),
            "the first visible track credits Artist B"
        );
        assert_eq!(album.year, Some(2020));
        assert_eq!(album.song_count, 1);
        let genre_names: Vec<String> =
            album.genre_ids.iter().map(|gid| index.genres()[*gid].name.to_string()).collect();
        assert_eq!(genre_names, vec!["Rock".to_string()]);
        assert_eq!(album.music_folder_ids, vec![2]);

        let a_id = artist_id(&index, "Artist A");
        assert!(!view.artist_visible(&a_id));
        assert!(view.artist_by_id(&a_id).is_none(), "Artist A has no visible track or album credit");
        let b_id = artist_id(&index, "Artist B");
        let artist_b = view.artist_by_id(&b_id).expect("visible artist B");
        assert_eq!(artist_b.album_ids, vec![shared_idx]);
        assert_eq!(artist_b.album_count, 1);

        let search = |query: &str, folder: Option<u32>| {
            view.search3(&SearchQuery {
                query,
                artist_offset: 0,
                artist_count: 20,
                album_offset: 0,
                album_count: 20,
                song_offset: 0,
                song_count: 20,
                music_folder_id: folder,
            })
        };
        let by_a = search("Alphax", None);
        assert_eq!(
            (by_a.artists.total, by_a.albums.total),
            (0, 0),
            "search agrees: only the hidden Artist A sort name matches nothing"
        );
        let by_b = search("Betax", None);
        assert_eq!(by_b.artists.total, 1);
        assert_eq!(index.artists()[by_b.artists.items[0]].name.as_ref(), "Artist B");

        let by_year = |from: u32, to: u32| {
            view.album_list(AlbumListQuery {
                list_type: AlbumListType::ByYear,
                offset: 0,
                size: 10,
                music_folder_id: None,
                from_year: Some(from),
                to_year: Some(to),
                genre: None,
                seed: 1,
            })
        };
        assert_eq!(by_year(2020, 2020), vec![shared_idx], "the view year is the visible track year");
        assert!(by_year(2024, 2024).is_empty(), "the hidden 2024 track does not list the album");

        let by_genre = |genre: &str| {
            view.album_list(AlbumListQuery {
                list_type: AlbumListType::ByGenre,
                offset: 0,
                size: 10,
                music_folder_id: None,
                from_year: None,
                to_year: None,
                genre: Some(genre),
                seed: 1,
            })
        };
        assert_eq!(by_genre("Rock"), vec![shared_idx]);
        assert!(by_genre("Jazz").is_empty(), "the hidden Jazz track does not list the album");

        let by_folder = |folder: u32| {
            view.album_list(AlbumListQuery {
                list_type: AlbumListType::AlphabeticalByName,
                offset: 0,
                size: 10,
                music_folder_id: Some(folder),
                from_year: None,
                to_year: None,
                genre: None,
                seed: 1,
            })
        };
        let other_idx = index.albums().iter().position(|album| album.name.as_ref() == "Other").expect("other album");
        assert_eq!(by_folder(2), vec![shared_idx], "folder 2 lists the shared album");
        assert_eq!(by_folder(1), vec![other_idx], "folder 1 lists only the other album");
    }

    #[test]
    fn search_folder_filter_reads_view_folders() {
        let index = shared_album_index();
        let view = view_for(&index, &["Visible", "Other"]);
        let search = |folder: u32| {
            view.search3(&SearchQuery {
                query: "Shared",
                artist_offset: 0,
                artist_count: 20,
                album_offset: 0,
                album_count: 20,
                song_offset: 0,
                song_count: 20,
                music_folder_id: Some(folder),
            })
        };
        let in_one = search(1);
        assert_eq!(
            (in_one.artists.total, in_one.albums.total, in_one.songs.total),
            (0, 0, 0),
            "folder 1 holds the hidden track only, so nothing matches there"
        );
        let in_two = search(2);
        assert_eq!((in_two.artists.total, in_two.albums.total, in_two.songs.total), (0, 1, 1));
    }

    #[test]
    fn cache_stamp_moves_when_only_the_index_snapshot_changes() {
        let cache = MusicViewCache::new();
        let first_index = fixture_index();
        let second_index = fixture_index();
        let set = Arc::new(TargetMusicSet::new_stamped([track_id(&second_index, "One")], 12_345));
        let first = cache.get_or_build("t", Arc::clone(&first_index), Arc::clone(&set));
        let first_stamp = first.last_modified_ms();
        assert!(first_stamp >= 12_345, "the stamp covers the catalog stamp: {first_stamp}");

        let second = cache.get_or_build("t", Arc::clone(&second_index), Arc::clone(&set));
        assert!(
            second.last_modified_ms() > first_stamp,
            "an index-only change moves the stamp even though the catalog stamp stands: {} -> {}",
            first_stamp,
            second.last_modified_ms()
        );
        let again = cache.get_or_build("t", Arc::clone(&second_index), Arc::clone(&set));
        assert_eq!(again.last_modified_ms(), second.last_modified_ms(), "the same pair keeps its stamp");
    }

    #[tokio::test]
    async fn async_cache_keeps_the_newer_view_when_an_older_pair_arrives_late() {
        let index_old = fixture_index();
        let index_new = fixture_index();
        let set_old = Arc::new(TargetMusicSet::new_stamped([track_id(&index_old, "One")], 1000));
        let set_new =
            Arc::new(TargetMusicSet::new_stamped([track_id(&index_new, "One"), track_id(&index_new, "Four")], 2000));
        let cache = MusicViewCache::new();
        let view_new = cache.get_or_build_async("t", Arc::clone(&index_new), Arc::clone(&set_new)).await;
        assert_eq!(view_new.visible_track_count(), 2);
        let late = cache.get_or_build_async("t", index_old, set_old).await;
        assert!(Arc::ptr_eq(&late, &view_new), "an older pair must not replace the newer cached view");
        assert_eq!(late.visible_track_count(), 2, "the late caller sees the newer catalog");
        let again = cache.get_or_build_async("t", Arc::clone(&index_new), Arc::clone(&set_new)).await;
        assert!(Arc::ptr_eq(&again, &view_new), "the newer view stays cached");
        assert_eq!(again.last_modified_ms(), view_new.last_modified_ms(), "the newer revision stands");

        let sync_cache = MusicViewCache::new();
        let sync_new = sync_cache.get_or_build("t", Arc::clone(&index_new), Arc::clone(&set_new));
        let sync_late = sync_cache.get_or_build(
            "t",
            fixture_index(),
            Arc::new(TargetMusicSet::new_stamped([track_id(&index_new, "One")], 1000)),
        );
        assert!(Arc::ptr_eq(&sync_late, &sync_new), "the synchronous cache keeps the newer view too");
    }

    fn stamped_pair() -> (Arc<MusicIndex>, Arc<MusicIndex>) {
        let holder = MusicIndexHolder::new();
        let generation = holder.begin_rebuild();
        assert!(holder.publish(generation, (*fixture_index()).clone()), "first publish goes live");
        let older = holder.load();
        let generation = holder.begin_rebuild();
        assert!(holder.publish(generation, (*fixture_index()).clone()), "second publish goes live");
        let newer = holder.load();
        assert!(newer.built_at_ms() > older.built_at_ms(), "publish stamps increase strictly");
        (older, newer)
    }

    #[test]
    fn cache_never_serves_a_catalog_older_than_the_loaded_one() {
        let (index_old, index_new) = stamped_pair();
        let four = track_id(&index_new, "Four");
        let one = track_id(&index_new, "One");
        let wide = Arc::new(TargetMusicSet::new_stamped([one.clone(), four.clone()], 1000));
        let narrow = Arc::new(TargetMusicSet::new_stamped([one.clone()], 2000));
        let cache = MusicViewCache::new();
        let cached = cache.get_or_build("t", Arc::clone(&index_new), Arc::clone(&wide));
        assert!(cached.track_visible(&four), "the wide catalog shows Four");
        // The loaded pair mixes the older index with the newer
        // catalog. The cached pair is newer only on the index side,
        // so it must not answer for the loaded catalog.
        let served = cache.get_or_build("t", Arc::clone(&index_old), Arc::clone(&narrow));
        assert!(served.track_visible(&one), "One stays visible");
        assert!(!served.track_visible(&four), "the newer catalog removed Four and must win");
    }

    #[test]
    fn late_fully_older_pair_returns_the_newer_coherent_view() {
        let (index_old, index_new) = stamped_pair();
        let one = track_id(&index_new, "One");
        let four = track_id(&index_new, "Four");
        let set_old = Arc::new(TargetMusicSet::new_stamped([one.clone()], 1000));
        let set_new = Arc::new(TargetMusicSet::new_stamped([one, four], 2000));
        let cache = MusicViewCache::new();
        let view_new = cache.get_or_build("t", Arc::clone(&index_new), Arc::clone(&set_new));
        let late = cache.get_or_build("t", Arc::clone(&index_old), Arc::clone(&set_old));
        assert!(Arc::ptr_eq(&late, &view_new), "a fully older pair keeps the newer cached view");
        let late_index = late.index_arc();
        assert!(
            Arc::ptr_eq(&late_index, &index_new),
            "the returned view carries the index it was built from, not the late snapshot"
        );
        assert!(!Arc::ptr_eq(&late_index, &index_old));
        assert_eq!(late.visible_track_count(), 2, "the late caller sees the newer catalog");
    }

    #[test]
    fn view_stamp_is_the_max_of_index_and_catalog_stamps() {
        let index = fixture_index();
        assert_eq!(index.built_at_ms(), 0, "a directly built index carries no publish stamp");
        let stamped = Arc::new(TargetMusicSet::new_stamped([track_id(&index, "One")], 12_345));
        let view = MusicView::build(Arc::clone(&index), stamped);
        assert_eq!(view.last_modified_ms(), 12_345);
        let plain = view_for(&index, &["One"]);
        assert_eq!(plain.last_modified_ms(), 0);
    }

    #[tokio::test]
    async fn blocking_build_failure_does_not_repeat_on_async_thread() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let index = fixture_index();
        let set = Arc::new(TargetMusicSet::new([track_id(&index, "One")]));
        let cache = MusicViewCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);

        let view = cache
            .get_or_build_async_with("target1", Arc::clone(&index), set, move |_, _, _| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                panic!("simulated blocking build failure");
            })
            .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1, "failed blocking build must not repeat on async thread");
        assert_eq!(view.visible_track_count(), 0);
        assert_eq!(view.last_modified_ms(), 0);
        assert_eq!(cache.cached_views(), 0);
    }
}
