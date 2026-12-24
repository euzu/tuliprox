//! Read-only in-memory music index over the library catalog.
//!
//! The builder turns catalog entries into tracks, albums, artists,
//! folders and genres once; lookups and lists then read the finished
//! index without touching the file system.

mod build;
mod position_set;
mod track_tags;

pub use build::{track_id, view_album_search_texts, view_track_search_texts};
pub use position_set::PositionSet;

#[cfg(test)]
mod tests;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use shared::{model::LibraryContentType, utils::deunicode_string};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        atomic::{AtomicI64, AtomicU64, Ordering},
        Arc,
    },
};
use track_tags::TrackTagStore;

/// One configured scan directory the builder treats as a folder root.
/// Only enabled directories reach the builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicScanDir {
    pub path: String,
    /// The directory name; the folder of this root carries it. Empty
    /// falls back to the last path component.
    pub name: String,
    pub content_type: LibraryContentType,
    pub recursive: bool,
    /// The scan directory `name_pattern`, empty when unset.
    /// Folder resolution never overrides pattern-derived names.
    pub name_pattern: String,
}

impl MusicScanDir {
    /// True when the scan directory sets a `name_pattern`.
    pub fn has_name_pattern(&self) -> bool { !self.name_pattern.trim().is_empty() }
}

/// Cover art source for a track, album or artist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MusicCover {
    /// A cover image file path from the album folder.
    Path(Arc<str>),
    /// A thumbnail hash in the metadata storage.
    Thumbnail(Arc<str>),
    /// A Deezer artwork file name in the metadata storage
    /// Deezer directory. Embedded and folder art always win;
    /// this variant only fills albums and artists without art.
    Deezer(Arc<str>),
    /// A Cover Art Archive file name in the `MusicBrainz` directory
    /// of the metadata storage. It fills what Deezer left open.
    MusicBrainz(Arc<str>),
    /// A custom cover file name uploaded by an admin, stored in
    /// the metadata storage override covers directory. It wins
    /// over every other artwork source.
    Custom(Arc<str>),
    /// An artist image file name in the artist images directory
    /// of the metadata storage, from `TheAudioDB` or fanart.tv.
    /// It fills what Deezer left open.
    ArtistImage(Arc<str>),
}

/// Results of the online lookups that extend an index build.
#[derive(Clone, Copy)]
pub struct MusicLookups<'a> {
    pub deezer: &'a crate::library::DeezerArtwork,
    pub facts: &'a crate::library::MusicBrainzFacts,
    pub artist_images: &'a crate::library::ArtistImages,
}

/// Replay gain values of one track. Gains are decibels, peaks linear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct MusicReplayGain {
    pub track_gain: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_gain: Option<f32>,
    pub album_peak: Option<f32>,
}

/// One music track. List fields hold indices into the index vectors.
#[derive(Debug, Clone, PartialEq)]
pub struct MusicTrack {
    pub id: Arc<str>,
    pub title: Arc<str>,
    pub artist_ids: Vec<usize>,
    pub album_artist_ids: Vec<usize>,
    pub album_id: usize,
    /// Album tag of this track file. The album label is derived
    /// from the first track, so a per-target view reads the first
    /// visible track's tag instead.
    pub album_name: Arc<str>,
    pub disc: Option<u32>,
    pub track_number: Option<u32>,
    pub year: Option<u32>,
    pub genre_ids: Vec<usize>,
    pub duration_secs: Option<u32>,
    pub path: Arc<str>,
    pub cover: Option<MusicCover>,
    pub created: i64,
    pub compilation: bool,
    pub music_folder_id: Option<u32>,
    pub size_bytes: u64,
    pub suffix: Arc<str>,
    pub content_type: Arc<str>,
    pub bit_rate_kbps: Option<u32>,
    /// Album sort tag of this track file, when it carries one.
    pub album_sort_name: Option<Arc<str>>,
    pub disc_subtitle: Option<Arc<str>>,
}

/// The tags of a track that no list is sorted or grouped by. They
/// stay on disk; read them through [`MusicIndex::track_tags`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MusicTrackTags {
    pub title_sort: Option<Arc<str>>,
    pub mb_track_id: Option<Arc<str>>,
    pub mb_recording_id: Option<Arc<str>>,
    pub replay_gain: Option<MusicReplayGain>,
    pub bpm: Option<u32>,
    pub isrc: Vec<Arc<str>>,
    pub comment: Option<Arc<str>>,
    /// Catalog entry that holds the embedded lyrics, when the file has
    /// some. The text stays on disk and is read per request.
    pub lyrics_entry: Option<Arc<str>>,
    pub lyrics_path: Option<Arc<str>>,
}

/// One disc subtitle of an album, with the disc number it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicDiscSubtitle {
    pub disc: u32,
    pub title: Arc<str>,
}

/// One album, grouped by `MusicBrainz` album id or by lowercase
/// album artist plus album name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicAlbum {
    pub id: Arc<str>,
    pub name: Arc<str>,
    pub sort_name: Arc<str>,
    pub album_artist_id: usize,
    pub artist_ids: Vec<usize>,
    pub album_artist_ids: Vec<usize>,
    pub year: Option<u32>,
    pub genre_ids: Vec<usize>,
    pub song_count: usize,
    pub duration_secs: u64,
    pub created: i64,
    pub compilation: bool,
    pub cover: Option<MusicCover>,
    pub disc_subtitles: Vec<MusicDiscSubtitle>,
    pub music_folder_id: Option<u32>,
    pub music_folder_ids: Vec<u32>,
    pub mb_album_id: Option<Arc<str>>,
    pub mb_release_group_id: Option<Arc<str>>,
    pub track_ids: Vec<usize>,
}

/// One artist. Album artists carry their albums; track-only artists
/// exist so track credits resolve without appearing in ID3 browsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicArtist {
    pub id: Arc<str>,
    pub name: Arc<str>,
    pub sort_name: Arc<str>,
    pub index_letter: char,
    pub is_album_artist: bool,
    pub album_ids: Vec<usize>,
    pub album_count: usize,
    pub cover: Option<MusicCover>,
    pub mb_artist_id: Option<Arc<str>>,
}

/// One directory in the folder tree below a music folder root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicDir {
    pub id: Arc<str>,
    pub name: Arc<str>,
    pub path: Arc<str>,
    pub parent_id: Option<usize>,
    pub music_folder_id: u32,
    pub child_dir_ids: Vec<usize>,
    pub track_ids: Vec<usize>,
}

/// One genre with its song and album counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicGenre {
    pub name: Arc<str>,
    pub song_count: usize,
    pub album_count: usize,
}

impl MusicAlbum {
    /// Albums belong to every folder of their tracks, so an album
    /// spanning scan roots matches each of those folders.
    #[must_use]
    pub fn in_music_folder(&self, folder_id: u32) -> bool {
        self.music_folder_ids.contains(&folder_id) || self.music_folder_id == Some(folder_id)
    }
}

/// One music folder root. The id is the 1-based position of the root
/// among the enabled music roots in scan directory order. Empty roots
/// keep their position, so ids stay stable when they gain tracks, but
/// they are omitted from the folder list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicFolder {
    pub id: u32,
    pub name: Arc<str>,
    pub path: Arc<str>,
}

/// Album list kinds that need no per-user state. Starred, frequent,
/// recent and highest lists stay with the per-user store that the
/// HTTP layer combines with this index later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumListType {
    Random,
    Newest,
    AlphabeticalByName,
    AlphabeticalByArtist,
    ByYear,
    ByGenre,
}

/// Parameters for one album list page.
#[derive(Debug, Clone, Copy)]
pub struct AlbumListQuery<'a> {
    pub list_type: AlbumListType,
    pub offset: usize,
    pub size: usize,
    pub music_folder_id: Option<u32>,
    pub from_year: Option<u32>,
    pub to_year: Option<u32>,
    pub genre: Option<&'a str>,
    pub seed: u64,
}

/// Index positions one viewer may see, one set per kind. List and
/// search methods filter through it before sorting and paging, so a
/// page never shrinks below the requested size for hidden entries.
#[derive(Debug, Clone, Copy)]
pub struct VisibleSets<'a> {
    pub tracks: &'a PositionSet,
    pub albums: &'a PositionSet,
    pub artists: &'a PositionSet,
    /// Per-view album search texts parallel to the index albums.
    /// `None` reads the global album search texts.
    pub album_search: Option<&'a [Arc<str>]>,
    /// Per-view track search texts parallel to the index tracks.
    /// `None` reads the global track search texts.
    pub track_search: Option<&'a [Arc<str>]>,
    /// Per-view album names parallel to the index albums. `None`
    /// reads the global album names.
    pub album_names: Option<&'a [Arc<str>]>,
}

/// One page of search hits plus the total before paging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPage {
    pub items: Vec<usize>,
    pub total: usize,
}

/// Search parameters. Counts cap at 500 each. The folder filter
/// narrows every kind before paging, so a page never shrinks.
#[derive(Debug, Clone, Copy)]
pub struct SearchQuery<'a> {
    pub query: &'a str,
    pub artist_offset: usize,
    pub artist_count: usize,
    pub album_offset: usize,
    pub album_count: usize,
    pub song_offset: usize,
    pub song_count: usize,
    pub music_folder_id: Option<u32>,
}

/// Search hits as index positions, one page per kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResults {
    pub artists: SearchPage,
    pub albums: SearchPage,
    pub songs: SearchPage,
}

/// One index letter group of top-level artists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LetterGroup {
    pub letter: char,
    pub artist_ids: Vec<usize>,
}

/// One index letter group of top-level directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderLetterGroup {
    pub letter: char,
    pub dir_ids: Vec<usize>,
}

/// The direct children of one music folder root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderTopLevel {
    pub groups: Vec<FolderLetterGroup>,
    pub track_ids: Vec<usize>,
}

/// The finished music index. Vectors stay in build order (the order
/// in which sorted file paths introduce each entry), and every list
/// on the entries holds indices into these vectors.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MusicIndex {
    tracks: Vec<MusicTrack>,
    albums: Vec<MusicAlbum>,
    artists: Vec<MusicArtist>,
    dirs: Vec<MusicDir>,
    genres: Vec<MusicGenre>,
    folders: Vec<MusicFolder>,
    folder_root_dirs: Vec<usize>,
    track_tags: Arc<TrackTagStore>,
    track_by_id: HashMap<Arc<str>, usize>,
    album_by_id: HashMap<Arc<str>, usize>,
    artist_by_id: HashMap<Arc<str>, usize>,
    dir_by_id: HashMap<Arc<str>, usize>,
    genre_by_name: HashMap<Arc<str>, usize>,
    track_search: Vec<Arc<str>>,
    album_search: Vec<Arc<str>>,
    artist_search: Vec<Arc<str>>,
    built_at_ms: i64,
    ignored_articles: String,
    /// Entries of the catalog could not be read, so tracks may be missing.
    partial: bool,
}

impl MusicIndex {
    /// Builds an index from catalog entries, scan directories and
    /// the space-separated ignored articles list. Pure: no I/O.
    pub fn build(
        entries: &[crate::library::MetadataCacheEntry],
        scan_dirs: &[MusicScanDir],
        ignored_articles: &str,
    ) -> Self {
        Self::build_with_deezer(entries, scan_dirs, ignored_articles, &crate::library::DeezerArtwork::default())
    }

    /// Builds an index with Deezer artwork filling albums,
    /// tracks and artists that carry no embedded or folder art.
    pub fn build_with_deezer(
        entries: &[crate::library::MetadataCacheEntry],
        scan_dirs: &[MusicScanDir],
        ignored_articles: &str,
        deezer: &crate::library::DeezerArtwork,
    ) -> Self {
        let overrides = std::collections::BTreeMap::new();
        Self::build_with_deezer_and_overrides(entries, scan_dirs, ignored_articles, deezer, &overrides)
    }

    /// Builds an index with Deezer artwork and admin metadata
    /// overrides keyed by file path. Overrides win over the stored
    /// tag values, and a custom cover wins over embedded, folder
    /// and Deezer art.
    pub fn build_with_deezer_and_overrides(
        entries: &[crate::library::MetadataCacheEntry],
        scan_dirs: &[MusicScanDir],
        ignored_articles: &str,
        deezer: &crate::library::DeezerArtwork,
        overrides: &std::collections::BTreeMap<String, crate::library::TrackMetadataOverride>,
    ) -> Self {
        let empty_images = crate::library::ArtistImages::default();
        let lookups =
            MusicLookups { deezer, facts: &crate::library::MusicBrainzFacts::default(), artist_images: &empty_images };
        Self::build_with_lookups(entries, scan_dirs, ignored_articles, lookups, overrides)
    }

    /// [`Self::build_with_deezer_and_overrides`] with album facts
    /// that fill the years, genres and covers still missing.
    pub fn build_with_lookups(
        entries: &[crate::library::MetadataCacheEntry],
        scan_dirs: &[MusicScanDir],
        ignored_articles: &str,
        lookups: MusicLookups<'_>,
        overrides: &std::collections::BTreeMap<String, crate::library::TrackMetadataOverride>,
    ) -> Self {
        build::build_index(entries, scan_dirs, ignored_articles, lookups, overrides)
    }

    #[must_use]
    pub fn empty() -> Self { Self::default() }

    #[must_use]
    pub fn is_empty(&self) -> bool { self.tracks.is_empty() }

    /// Publish time of this snapshot in milliseconds since the epoch,
    /// or 0 when no index was published yet.
    #[must_use]
    pub fn built_at_ms(&self) -> i64 { self.built_at_ms }

    /// The ignored articles list this snapshot was built with, so
    /// answers and letter grouping always read one snapshot.
    #[must_use]
    pub fn ignored_articles(&self) -> &str { &self.ignored_articles }

    #[must_use]
    pub fn tracks(&self) -> &[MusicTrack] { &self.tracks }

    /// The rarely needed tags of one track of this index.
    #[must_use]
    pub fn track_tags(&self, track: &MusicTrack) -> MusicTrackTags {
        self.track_by_id
            .get(&track.id)
            .and_then(|position| u32::try_from(*position).ok())
            .map_or_else(MusicTrackTags::default, |position| self.track_tags.get(position))
    }

    /// Marks an index whose catalog had unreadable entries.
    pub fn set_partial(&mut self, partial: bool) { self.partial = partial; }

    /// What is missing in a partial index may still be in the library.
    #[must_use]
    pub fn is_partial(&self) -> bool { self.partial }

    /// Moves the track tags from memory into a file in `dir`. After
    /// an error they stay in memory and the index works as before.
    pub fn page_out_track_tags(&mut self, dir: &Path) -> std::io::Result<()> {
        if let Some(store) = self.track_tags.page_out(dir)? {
            self.track_tags = Arc::new(store);
        }
        Ok(())
    }

    #[must_use]
    pub fn albums(&self) -> &[MusicAlbum] { &self.albums }

    #[must_use]
    pub fn artists(&self) -> &[MusicArtist] { &self.artists }

    #[must_use]
    pub fn dirs(&self) -> &[MusicDir] { &self.dirs }

    #[must_use]
    pub fn genres(&self) -> &[MusicGenre] { &self.genres }

    #[must_use]
    pub fn folders(&self) -> &[MusicFolder] { &self.folders }

    #[must_use]
    pub fn track_count(&self) -> usize { self.tracks.len() }

    /// Custom cover file names this snapshot references. Cover
    /// retirement after a publication reads this set so a file
    /// leaves storage only once no live snapshot points at it.
    #[must_use]
    pub fn custom_cover_files(&self) -> HashSet<String> {
        fn collect(cover: Option<&MusicCover>, into: &mut HashSet<String>) {
            if let Some(MusicCover::Custom(file_name)) = cover {
                into.insert(file_name.to_string());
            }
        }
        let mut files = HashSet::new();
        for track in &self.tracks {
            collect(track.cover.as_ref(), &mut files);
        }
        for album in &self.albums {
            collect(album.cover.as_ref(), &mut files);
        }
        for artist in &self.artists {
            collect(artist.cover.as_ref(), &mut files);
        }
        files
    }

    #[must_use]
    pub fn track(&self, id: &str) -> Option<&MusicTrack> { self.track_by_id.get(id).map(|index| &self.tracks[*index]) }

    #[must_use]
    pub fn track_position(&self, id: &str) -> Option<usize> { self.track_by_id.get(id).copied() }

    #[must_use]
    pub fn album_position(&self, id: &str) -> Option<usize> { self.album_by_id.get(id).copied() }

    #[must_use]
    pub fn artist_position(&self, id: &str) -> Option<usize> { self.artist_by_id.get(id).copied() }

    #[must_use]
    pub fn dir_position(&self, id: &str) -> Option<usize> { self.dir_by_id.get(id).copied() }

    #[must_use]
    pub fn album(&self, id: &str) -> Option<&MusicAlbum> { self.album_by_id.get(id).map(|index| &self.albums[*index]) }

    #[must_use]
    pub fn artist(&self, id: &str) -> Option<&MusicArtist> {
        self.artist_by_id.get(id).map(|index| &self.artists[*index])
    }

    #[must_use]
    pub fn dir(&self, id: &str) -> Option<&MusicDir> { self.dir_by_id.get(id).map(|index| &self.dirs[*index]) }

    #[must_use]
    pub fn genre_by_name(&self, name: &str) -> Option<&MusicGenre> {
        let key = name.trim().to_lowercase();
        self.genre_by_name.get(key.as_str()).map(|index| &self.genres[*index])
    }

    /// Album indices of one artist, sorted by year then name.
    #[must_use]
    pub fn albums_of_artist(&self, artist_id: &str) -> &[usize] {
        self.artist(artist_id).map_or(&[], |artist| artist.album_ids.as_slice())
    }

    /// Track indices of one album, sorted by disc, track then title.
    #[must_use]
    pub fn tracks_of_album(&self, album_id: &str) -> &[usize] {
        self.album(album_id).map_or(&[], |album| album.track_ids.as_slice())
    }

    /// The root directory index of one music folder. Folder ids are
    /// scan root positions, so the lookup goes through the folder
    /// list instead of assuming dense ids.
    #[must_use]
    pub fn root_dir(&self, music_folder_id: u32) -> Option<&MusicDir> {
        let position = self.folders.iter().position(|folder| folder.id == music_folder_id)?;
        self.folder_root_dirs.get(position).map(|index| &self.dirs[*index])
    }
}

impl MusicIndex {
    /// Top-level album artists grouped by index letter, A-Z then the
    /// `#` group. With a folder id only artists with an album in that
    /// folder appear.
    #[must_use]
    pub fn top_level_artists(&self, music_folder_id: Option<u32>) -> Vec<LetterGroup> {
        let mut groups: std::collections::BTreeMap<char, Vec<usize>> = std::collections::BTreeMap::new();
        for (index, artist) in self.artists.iter().enumerate() {
            if !artist.is_album_artist {
                continue;
            }
            if let Some(folder_id) = music_folder_id {
                let in_folder = artist.album_ids.iter().any(|album| self.albums[*album].in_music_folder(folder_id));
                if !in_folder {
                    continue;
                }
            }
            groups.entry(artist.index_letter).or_default().push(index);
        }
        let mut result: Vec<LetterGroup> = groups
            .into_iter()
            .map(|(letter, mut artist_ids)| {
                artist_ids.sort_by_cached_key(|index| self.artists[*index].sort_name.to_lowercase());
                LetterGroup { letter, artist_ids }
            })
            .collect();
        if let Some(position) = result.iter().position(|group| group.letter == '#') {
            let hash_group = result.remove(position);
            result.push(hash_group);
        }
        result
    }

    /// Direct subdirectories of one music folder root grouped by
    /// first letter, plus the tracks sitting in the root itself.
    #[must_use]
    pub fn top_level_index(&self, music_folder_id: u32) -> FolderTopLevel {
        let Some(root) = self.root_dir(music_folder_id) else {
            return FolderTopLevel { groups: Vec::new(), track_ids: Vec::new() };
        };
        let mut groups: std::collections::BTreeMap<char, Vec<usize>> = std::collections::BTreeMap::new();
        for dir_id in &root.child_dir_ids {
            groups.entry(first_letter(&self.dirs[*dir_id].name)).or_default().push(*dir_id);
        }
        let mut result: Vec<FolderLetterGroup> =
            groups.into_iter().map(|(letter, dir_ids)| FolderLetterGroup { letter, dir_ids }).collect();
        if let Some(position) = result.iter().position(|group| group.letter == '#') {
            let hash_group = result.remove(position);
            result.push(hash_group);
        }
        FolderTopLevel { groups: result, track_ids: root.track_ids.clone() }
    }

    fn genre_index(&self, name: &str) -> Option<usize> {
        let key = name.trim().to_lowercase();
        self.genre_by_name.get(key.as_str()).copied()
    }

    fn folder_matches(album_folder: Option<u32>, filter: Option<u32>) -> bool {
        filter.is_none_or(|folder_id| album_folder == Some(folder_id))
    }

    fn folder_matches_album(album: &MusicAlbum, filter: Option<u32>) -> bool {
        filter.is_none_or(|folder_id| album.in_music_folder(folder_id))
    }

    /// Track credits in the folder: artists of visible tracks in
    /// the folder, or of every track there without a visible set.
    fn folder_artists(&self, visible: Option<&VisibleSets<'_>>, folder: Option<u32>) -> HashSet<usize> {
        folder.map_or_else(HashSet::new, |folder_id| {
            let in_folder = |track: &MusicTrack| track.music_folder_id == Some(folder_id);
            match visible {
                Some(visible) => visible
                    .tracks
                    .iter()
                    .filter_map(|index| self.tracks.get(index))
                    .filter(|track| in_folder(track))
                    .flat_map(|track| track.artist_ids.iter().copied().chain(track.album_artist_ids.iter().copied()))
                    .collect(),
                None => self
                    .tracks
                    .iter()
                    .filter(|track| in_folder(track))
                    .flat_map(|track| track.artist_ids.iter().copied().chain(track.album_artist_ids.iter().copied()))
                    .collect(),
            }
        })
    }

    /// Albums holding a visible track in the folder. Empty without
    /// both a visible set and a folder filter, where callers read
    /// the global album folders instead.
    fn folder_albums_visible(&self, visible: Option<&VisibleSets<'_>>, folder: Option<u32>) -> HashSet<usize> {
        match (visible, folder) {
            (Some(visible), Some(folder_id)) => visible
                .tracks
                .iter()
                .filter_map(|index| self.tracks.get(index))
                .filter(|track| track.music_folder_id == Some(folder_id))
                .map(|track| track.album_id)
                .collect(),
            _ => HashSet::new(),
        }
    }

    /// One page of an album list. Random order depends only on the
    /// seed, so equal seeds return equal pages.
    #[must_use]
    pub fn album_list(&self, query: AlbumListQuery<'_>) -> Vec<usize> { self.album_list_filtered(query, None) }

    /// One page of an album list over the albums holding at least
    /// one visible track. The folder filter reads the visible
    /// tracks, never the folders hidden tracks add globally.
    #[must_use]
    pub fn album_list_filtered(&self, query: AlbumListQuery<'_>, visible_tracks: Option<&PositionSet>) -> Vec<usize> {
        let Some(visible_tracks) = visible_tracks else {
            let items: Vec<(usize, &MusicAlbum)> =
                (0..self.albums.len()).map(|index| (index, &self.albums[index])).collect();
            return self.album_list_items(query, items);
        };
        let folder_albums: HashSet<usize> = visible_tracks
            .iter()
            .filter_map(|index| self.tracks.get(index))
            .filter(|track| query.music_folder_id.is_none_or(|folder_id| track.music_folder_id == Some(folder_id)))
            .map(|track| track.album_id)
            .collect();
        let mut album_indexes: Vec<usize> = folder_albums.into_iter().collect();
        album_indexes.sort_unstable();
        let items: Vec<(usize, &MusicAlbum)> =
            album_indexes.into_iter().map(|index| (index, &self.albums[index])).collect();
        self.album_list_items(AlbumListQuery { music_folder_id: None, ..query }, items)
    }

    /// One page of an album list over view albums rebuilt from a
    /// restricted track set. Filtering and sorting read the view
    /// values (year, genres, folders, created, album artist), so a
    /// hidden track never shapes the answer.
    #[must_use]
    pub fn album_list_view<'a>(
        &self,
        query: AlbumListQuery<'_>,
        view_albums: impl Iterator<Item = (usize, &'a MusicAlbum)>,
    ) -> Vec<usize> {
        self.album_list_items(query, view_albums.collect())
    }

    fn album_list_items(&self, query: AlbumListQuery<'_>, mut items: Vec<(usize, &MusicAlbum)>) -> Vec<usize> {
        items.retain(|(_, album)| Self::folder_matches_album(album, query.music_folder_id));
        match query.list_type {
            AlbumListType::Random => shuffle_seeded(&mut items, query.seed),
            AlbumListType::Newest => {
                items.sort_by_cached_key(|(_, album)| {
                    (std::cmp::Reverse(album.created), album.name.to_lowercase(), album.id.clone())
                });
            }
            AlbumListType::AlphabeticalByName => {
                items.sort_by_cached_key(|(_, album)| {
                    (album.sort_name.to_lowercase(), album.name.to_lowercase(), album.id.clone())
                });
            }
            AlbumListType::AlphabeticalByArtist => {
                items.sort_by_cached_key(|(_, album)| {
                    (
                        self.artists[album.album_artist_id].sort_name.to_lowercase(),
                        album.sort_name.to_lowercase(),
                        album.id.clone(),
                    )
                });
            }
            AlbumListType::ByYear => {
                let from = query.from_year;
                let to = query.to_year;
                let descending = from.is_some_and(|f| to.is_some_and(|t| f > t));
                items.retain(|(_, album)| year_matches(album.year, from, to));
                if descending {
                    items.sort_by_cached_key(|(_, album)| {
                        (std::cmp::Reverse(album.year.unwrap_or(0)), album.name.to_lowercase(), album.id.clone())
                    });
                } else {
                    items.sort_by_cached_key(|(_, album)| {
                        (album.year.unwrap_or(0), album.name.to_lowercase(), album.id.clone())
                    });
                }
            }
            AlbumListType::ByGenre => {
                if let Some(genre_id) = query.genre.and_then(|name| self.genre_index(name)) {
                    items.retain(|(_, album)| album.genre_ids.contains(&genre_id));
                } else {
                    items.clear();
                }
                items.sort_by_cached_key(|(_, album)| {
                    (
                        album.name.to_lowercase(),
                        self.artists[album.album_artist_id].name.to_lowercase(),
                        album.id.clone(),
                    )
                });
            }
        }
        let indices: Vec<usize> = items.into_iter().map(|(index, _)| index).collect();
        page(&indices, query.offset, query.size)
    }

    /// Random tracks. Size caps at 500.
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
        self.random_songs_filtered(size, genre, from_year, to_year, music_folder_id, seed, None)
    }

    /// Random tracks over the visible tracks only.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn random_songs_filtered(
        &self,
        size: usize,
        genre: Option<&str>,
        from_year: Option<u32>,
        to_year: Option<u32>,
        music_folder_id: Option<u32>,
        seed: u64,
        visible_tracks: Option<&PositionSet>,
    ) -> Vec<usize> {
        let genre_id = genre.and_then(|name| self.genre_index(name));
        if genre.is_some() && genre_id.is_none() {
            return Vec::new();
        }

        let mut items: Vec<usize> = (0..self.tracks.len())
            .filter(|index| {
                visible_tracks.is_none_or(|visible| visible.contains(*index)) && {
                    let track = &self.tracks[*index];
                    Self::folder_matches(track.music_folder_id, music_folder_id)
                        && year_matches(track.year, from_year, to_year)
                        && genre_id.is_none_or(|genre| track.genre_ids.contains(&genre))
                }
            })
            .collect();
        shuffle_seeded(&mut items, seed);
        items.truncate(size.min(COUNT_CAP));
        items
    }

    /// Tracks of one genre sorted by title, one page. Count caps at 500.
    #[must_use]
    pub fn songs_by_genre(&self, genre: &str, count: usize, offset: usize, music_folder_id: Option<u32>) -> Vec<usize> {
        self.songs_by_genre_filtered(genre, count, offset, music_folder_id, None)
    }

    /// Tracks of one genre over the visible tracks only.
    #[must_use]
    pub fn songs_by_genre_filtered(
        &self,
        genre: &str,
        count: usize,
        offset: usize,
        music_folder_id: Option<u32>,
        visible_tracks: Option<&PositionSet>,
    ) -> Vec<usize> {
        let Some(genre_id) = self.genre_index(genre) else {
            return Vec::new();
        };
        let mut items: Vec<usize> = (0..self.tracks.len())
            .filter(|index| {
                visible_tracks.is_none_or(|visible| visible.contains(*index)) && {
                    let track = &self.tracks[*index];
                    Self::folder_matches(track.music_folder_id, music_folder_id) && track.genre_ids.contains(&genre_id)
                }
            })
            .collect();
        items.sort_by_cached_key(|index| {
            let track = &self.tracks[*index];
            (track.title.to_lowercase(), track.path.clone())
        });
        page(&items, offset, count.min(COUNT_CAP))
    }

    /// Matches artists, albums and songs against one query. Matching
    /// ignores case and accents; an empty word list matches everything.
    #[must_use]
    pub fn search3(&self, query: &SearchQuery<'_>) -> SearchResults { self.search3_filtered(query, None) }

    /// Search over the visible entries only.
    #[must_use]
    pub fn search3_filtered(&self, query: &SearchQuery<'_>, visible: Option<&VisibleSets<'_>>) -> SearchResults {
        let words = query_words(query.query);
        let folder = query.music_folder_id;
        // Track credits count for the folder filter too, so an artist
        // with tracks in the folder matches even without albums there.
        let folder_artists = self.folder_artists(visible, folder);
        // With a visible set, folder membership reads the visible
        // tracks only, never the folders hidden tracks add globally.
        let folder_albums = self.folder_albums_visible(visible, folder);
        let mut artist_ids: Vec<usize> = self
            .artist_search
            .iter()
            .enumerate()
            .filter(|(_, haystack)| search_matches(haystack, &words))
            .filter(|(index, _)| visible.is_none_or(|visible| visible.artists.contains(*index)))
            .filter(|(index, _)| {
                folder.is_none_or(|folder_id| {
                    folder_artists.contains(index)
                        || (visible.is_none()
                            && self.artists[*index]
                                .album_ids
                                .iter()
                                .any(|album| self.albums[*album].in_music_folder(folder_id)))
                })
            })
            .map(|(index, _)| index)
            .collect();
        artist_ids.sort_by_cached_key(|index| {
            let artist = &self.artists[*index];
            (artist.sort_name.to_lowercase(), artist.id.clone())
        });
        let mut album_ids: Vec<usize> = self
            .album_search
            .iter()
            .enumerate()
            .filter(|(index, haystack)| {
                search_matches(
                    visible.and_then(|visible| visible.album_search).map_or(haystack, |texts| &texts[*index]),
                    &words,
                )
            })
            .filter(|(index, _)| visible.is_none_or(|visible| visible.albums.contains(*index)))
            .filter(|(index, _)| {
                if visible.is_some() && folder.is_some() {
                    folder_albums.contains(index)
                } else {
                    Self::folder_matches_album(&self.albums[*index], folder)
                }
            })
            .map(|(index, _)| index)
            .collect();
        album_ids.sort_by_cached_key(|index| {
            let album = &self.albums[*index];
            let name = visible
                .and_then(|visible| visible.album_names)
                .map_or_else(|| Arc::clone(&album.name), |names| Arc::clone(&names[*index]));
            (name.to_lowercase(), album.id.clone())
        });
        let mut song_ids: Vec<usize> = self
            .track_search
            .iter()
            .enumerate()
            .filter(|(index, haystack)| {
                search_matches(
                    visible.and_then(|visible| visible.track_search).map_or(haystack, |texts| &texts[*index]),
                    &words,
                )
            })
            .filter(|(index, _)| visible.is_none_or(|visible| visible.tracks.contains(*index)))
            .filter(|(index, _)| Self::folder_matches(self.tracks[*index].music_folder_id, folder))
            .map(|(index, _)| index)
            .collect();
        song_ids.sort_by_cached_key(|index| {
            let track = &self.tracks[*index];
            (track.title.to_lowercase(), track.path.clone())
        });
        SearchResults {
            artists: SearchPage {
                total: artist_ids.len(),
                items: page(&artist_ids, query.artist_offset, query.artist_count.min(COUNT_CAP)),
            },
            albums: SearchPage {
                total: album_ids.len(),
                items: page(&album_ids, query.album_offset, query.album_count.min(COUNT_CAP)),
            },
            songs: SearchPage {
                total: song_ids.len(),
                items: page(&song_ids, query.song_offset, query.song_count.min(COUNT_CAP)),
            },
        }
    }
}

/// Page size ceiling for song and search counts.
const COUNT_CAP: usize = 500;

/// The index letter for a sort name. One leading ignored article
/// plus a space is stripped first; digits and other non-letters
/// land in the `#` group.
#[must_use]
pub fn index_letter(sort_name: &str, ignored_articles: &str) -> char {
    let articles: Vec<String> = ignored_articles.split_whitespace().map(str::to_lowercase).collect();
    letter_of(sort_name, &articles)
}

fn letter_of(sort_name: &str, articles_lower: &[String]) -> char {
    first_letter(strip_article(sort_name, articles_lower))
}

fn strip_article<'a>(sort_name: &'a str, articles_lower: &[String]) -> &'a str {
    let trimmed = sort_name.trim_start();
    if let Some((first, rest)) = trimmed.split_once(' ') {
        if !rest.trim().is_empty() && articles_lower.iter().any(|article| article == &first.to_lowercase()) {
            return rest.trim_start();
        }
    }
    trimmed
}

fn first_letter(name: &str) -> char {
    name.chars().next().and_then(|c| if c.is_alphabetic() { c.to_uppercase().next() } else { None }).unwrap_or('#')
}

fn year_matches(year: Option<u32>, from_year: Option<u32>, to_year: Option<u32>) -> bool {
    if from_year.is_none() && to_year.is_none() {
        return true;
    }
    let (low, high) = year_range(from_year, to_year);
    year.is_some_and(|value| value >= low && value <= high)
}

fn year_range(from_year: Option<u32>, to_year: Option<u32>) -> (u32, u32) {
    let low = from_year.unwrap_or(0).min(to_year.unwrap_or(u32::MAX));
    let high = from_year.unwrap_or(0).max(to_year.unwrap_or(u32::MAX));
    (low, high)
}

fn page(items: &[usize], offset: usize, size: usize) -> Vec<usize> {
    items.iter().skip(offset).take(size).copied().collect()
}

/// Fisher-Yates shuffle driven by splitmix64, so a seed always
/// yields the same order.
fn shuffle_seeded<T>(items: &mut [T], seed: u64) {
    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    for i in (1..items.len()).rev() {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let bound = u64::try_from(i + 1).unwrap_or(u64::MAX);
        let j = usize::try_from(z % bound).unwrap_or(0);
        items.swap(i, j);
    }
}

/// Normalized search words of one text: accents removed, lowercase.
fn normalize_words(text: &str) -> Vec<String> {
    deunicode_string(text).to_lowercase().split_whitespace().map(ToString::to_string).collect()
}

fn query_words(query: &str) -> Vec<String> {
    normalize_words(query)
        .iter()
        .map(|word| word.trim_matches('"').trim_end_matches('*').to_string())
        .filter(|word| !word.is_empty())
        .collect()
}

fn search_matches(haystack: &str, words: &[String]) -> bool {
    !words.iter().any(|word| !haystack.split_whitespace().any(|candidate| candidate.contains(word.as_str())))
}

/// The published music index plus rebuild bookkeeping.
///
/// Invariant: a rebuild takes its generation when the rebuild is
/// requested, before the catalog load. Publish accepts a generation
/// only when it is newer than the last published one, so a slower
/// older rebuild never overwrites a newer index and a newer failed
/// load does not block an older successful one. The publish lock
/// makes the check, the timestamp and the store one step; the
/// timestamp travels inside the published snapshot.
pub struct MusicIndexHolder {
    index: ArcSwap<MusicIndex>,
    generation: AtomicU64,
    published_generation: AtomicU64,
    built_at_ms: AtomicI64,
    publish_lock: std::sync::Mutex<()>,
    active_scans: AtomicU64,
    listener_active_scans: AtomicU64,
    listener_scan_keys: std::sync::Mutex<HashSet<String>>,
    rebuild_state: std::sync::Mutex<RebuildFlightState>,
    deezer_state: Arc<std::sync::Mutex<DeezerFlightState>>,
}

/// Flight slot of the single-flight rebuild: whether a worker runs,
/// whether a trigger arrived during that run, and the generation
/// the current worker publishes under.
#[derive(Debug, Default)]
struct RebuildFlightState {
    active: bool,
    dirty: bool,
    generation: u64,
    completed_generation: u64,
    retry_pending: bool,
    retry_id: u64,
}

/// Flight slot of the single Deezer artwork job: whether a job runs,
/// whether a trigger arrived during that run, and the generation
/// the current job owns the slot under.
#[derive(Debug, Default)]
struct DeezerFlightState {
    active: bool,
    dirty: bool,
    generation: u64,
}

impl Default for MusicIndexHolder {
    fn default() -> Self { Self::new() }
}

impl MusicIndexHolder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            index: ArcSwap::from_pointee(MusicIndex::empty()),
            generation: AtomicU64::new(0),
            published_generation: AtomicU64::new(0),
            built_at_ms: AtomicI64::new(0),
            publish_lock: std::sync::Mutex::new(()),
            active_scans: AtomicU64::new(0),
            listener_active_scans: AtomicU64::new(0),
            listener_scan_keys: std::sync::Mutex::new(HashSet::new()),
            rebuild_state: std::sync::Mutex::new(RebuildFlightState::default()),
            deezer_state: Arc::new(std::sync::Mutex::new(DeezerFlightState::default())),
        }
    }

    /// The current index snapshot.
    #[must_use]
    pub fn load(&self) -> Arc<MusicIndex> { self.index.load_full() }

    /// Starts a rebuild and returns its generation.
    pub fn begin_rebuild(&self) -> u64 { self.generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1) }

    /// Claims the single rebuild flight slot. A trigger while a
    /// rebuild runs marks the flight dirty instead of starting a
    /// second load; [`RebuildGuard::finish`] then hands out one more
    /// generation for the follow-up run. Claim and dirty marking
    /// happen under one lock, so a trigger never leaves dirty work
    /// without a worker. The returned guard releases the slot when
    /// it is dropped without finishing, so a cancelled or panicked
    /// worker never wedges later rebuilds.
    pub fn try_begin_rebuild(&self) -> Option<RebuildGuard<'_>> {
        let generation = {
            let mut state = self.rebuild_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.active {
                state.dirty = true;
                return None;
            }
            state.active = true;
            state.dirty = false;
            let generation = self.begin_rebuild();
            state.generation = generation;
            generation
        };
        Some(RebuildGuard { holder: self, generation, finished: false })
    }

    /// Claims the single Deezer artwork job slot of this holder.
    /// A trigger while a job runs marks the slot dirty instead of
    /// starting a second job; [`DeezerJobGuard::finish`] then hands
    /// out one more guard for the follow-up run. Claim and dirty
    /// marking happen under one lock, so a trigger never leaves
    /// dirty work without a job. Dropping the guard without
    /// finishing releases the slot, so a cancelled or panicked job
    /// never wedges later jobs. Each holder owns its slot.
    pub fn try_begin_deezer_job(&self) -> Option<DeezerJobGuard> {
        let mut state = self.deezer_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active {
            state.dirty = true;
            return None;
        }
        state.active = true;
        state.dirty = false;
        state.generation = state.generation.wrapping_add(1);
        Some(DeezerJobGuard { state: Arc::clone(&self.deezer_state), generation: state.generation, finished: false })
    }

    /// Whether a trigger waits for the running Deezer job to end.
    #[must_use]
    pub fn deezer_job_requested(&self) -> bool {
        self.deezer_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).dirty
    }

    /// Whether a Deezer artwork job currently holds this holder slot.
    #[must_use]
    pub fn deezer_job_running(&self) -> bool {
        self.deezer_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active
    }

    /// Claims the single pending rebuild retry of this holder.
    /// Returns the claim id, or none when a retry timer is already
    /// pending, so repeated failures coalesce into one timer
    /// instead of growing with the number of failed triggers.
    pub fn claim_rebuild_retry(&self) -> Option<u64> {
        let mut state = self.rebuild_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.retry_pending {
            return None;
        }
        state.retry_pending = true;
        state.retry_id = state.retry_id.wrapping_add(1);
        Some(state.retry_id)
    }

    /// Releases the retry claim of the timer that owns it. Returns
    /// false for a stale claim: a timer whose claim a successful
    /// rebuild invalidated, or that a newer claim replaced.
    pub fn release_rebuild_retry(&self, retry_id: u64) -> bool {
        let mut state = self.rebuild_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.retry_pending || state.retry_id != retry_id {
            return false;
        }
        state.retry_pending = false;
        true
    }

    /// Invalidates the pending retry timer, if any, but only for
    /// the rebuild generation that just completed. A successful
    /// rebuild makes the timer unnecessary; bumping the claim id
    /// keeps the sleeping timer from firing a second rebuild when
    /// it wakes, and frees the claim for the next failure. A
    /// newer rebuild that already completed (or is still running
    /// past this generation) owns the retry decision, so a late
    /// invalidation from an older success leaves its claim intact.
    pub fn invalidate_rebuild_retry_for_generation(&self, generation: u64) {
        let mut state = self.rebuild_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.completed_generation != generation {
            return;
        }
        if state.active && state.generation > generation {
            return;
        }
        state.retry_pending = false;
        state.retry_id = state.retry_id.wrapping_add(1);
    }

    /// Releases the flight slot after one rebuild run, but only for
    /// the guard generation that owns it. Returns the generation of
    /// one follow-up run when a trigger arrived while the rebuild
    /// ran, and keeps the slot claimed for that run.
    fn finish_rebuild(&self, generation: u64) -> Option<u64> {
        let mut state = self.rebuild_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.active || state.generation != generation {
            return None;
        }
        state.completed_generation = generation;
        if state.dirty {
            state.dirty = false;
            state.active = true;
            let generation = self.begin_rebuild();
            state.generation = generation;
            Some(generation)
        } else {
            state.active = false;
            state.generation = 0;
            None
        }
    }

    /// Releases the flight slot of a guard dropped without a finish,
    /// but only while that guard generation still owns the slot.
    fn abandon_rebuild(&self, generation: u64) {
        let mut state = self.rebuild_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active && state.generation == generation {
            state.active = false;
            state.dirty = false;
            state.generation = 0;
        }
    }

    /// Publishes a built index when its generation is newer than
    /// the last published one. Returns true when the index went live.
    pub fn publish(&self, generation: u64, mut index: MusicIndex) -> bool {
        let Ok(_guard) = self.publish_lock.lock() else {
            return false;
        };
        if generation <= self.published_generation.load(Ordering::SeqCst) {
            return false;
        }
        let previous = self.built_at_ms.load(Ordering::SeqCst);
        let built_at_ms = now_ms().max(previous.saturating_add(1));
        index.built_at_ms = built_at_ms;
        self.index.store(Arc::new(index));
        self.built_at_ms.store(built_at_ms, Ordering::SeqCst);
        self.published_generation.store(generation, Ordering::SeqCst);
        true
    }

    /// Publish time of the current index in milliseconds since the
    /// epoch, or 0 when no index was published yet.
    #[must_use]
    pub fn built_at_ms(&self) -> i64 { self.built_at_ms.load(Ordering::SeqCst) }

    /// Counts one started scan. Overlapping scans each count once.
    pub fn scan_started(&self) { self.active_scans.fetch_add(1, Ordering::SeqCst); }

    /// Counts one started scan and returns its guard. The guard
    /// counts the scan finished on drop, also on panic or cancel.
    pub fn scan_started_guard(&self) -> ScanGuard<'_> {
        self.scan_started();
        ScanGuard(self)
    }

    /// Counts one finished scan. The count never drops below zero.
    pub fn scan_finished(&self) { decrement_counter(&self.active_scans); }

    /// Counts one started scan from the event listener.
    pub fn listener_scan_started(&self) { self.listener_active_scans.fetch_add(1, Ordering::SeqCst); }

    /// Counts one finished listener scan. The count never drops below zero.
    pub fn listener_scan_finished(&self) { decrement_counter(&self.listener_active_scans); }

    /// Counts one started listener scan under its run key. Returns
    /// true when the key is new, so a repeated start counts once.
    pub fn listener_scan_started_key(&self, key: &str) -> bool {
        match self.listener_scan_keys.lock() {
            Ok(mut keys) => keys.insert(key.to_string()),
            Err(_) => false,
        }
    }

    /// Counts one finished listener scan under its run key. Returns
    /// true when the key was counted, so a second terminal event for
    /// the same run cannot decrement another run's count.
    pub fn listener_scan_finished_key(&self, key: &str) -> bool {
        match self.listener_scan_keys.lock() {
            Ok(mut keys) => keys.remove(key),
            Err(_) => false,
        }
    }

    /// Drops every listener scan count. A lagged event stream may have
    /// lost the finish events, so the listener share restarts from zero
    /// while system job scans keep their own count.
    pub fn reset_listener_scans(&self) {
        self.listener_active_scans.store(0, Ordering::SeqCst);
        if let Ok(mut keys) = self.listener_scan_keys.lock() {
            keys.clear();
        }
    }

    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.active_scans.load(Ordering::SeqCst) > 0
            || self.listener_active_scans.load(Ordering::SeqCst) > 0
            || self.listener_scan_keys.lock().is_ok_and(|keys| !keys.is_empty())
    }

    #[must_use]
    pub fn track_count(&self) -> usize { self.load().track_count() }

    /// The scanning flag and the track count of the snapshot loaded
    /// for this call, so one answer pairs both values from the
    /// holder instead of a request snapshot plus a live counter.
    #[must_use]
    pub fn scan_status(&self) -> (bool, usize) {
        let index = self.load();
        (self.is_scanning(), index.track_count())
    }
}

/// Decrements one scan counter with saturation. The retry loop
/// keeps the decrement correct under contention on toolchains where
/// the update call makes a single attempt per call.
fn decrement_counter(counter: &AtomicU64) {
    while counter.try_update(Ordering::SeqCst, Ordering::SeqCst, |count| Some(count.saturating_sub(1))).is_err() {}
}

/// Claim of the single rebuild flight slot. Finishing through
/// [`Self::finish`] hands the slot to a dirty follow-up run or
/// releases it; dropping the guard without finishing also releases
/// it, so a cancelled or panicked worker never wedges rebuilds.
pub struct RebuildGuard<'a> {
    holder: &'a MusicIndexHolder,
    generation: u64,
    finished: bool,
}

impl RebuildGuard<'_> {
    /// The generation this flight publishes under.
    #[must_use]
    pub fn generation(&self) -> u64 { self.generation }

    /// Ends this flight. Returns the guard of one follow-up run
    /// when a trigger arrived while this run executed, and keeps
    /// the slot claimed for that run.
    pub fn finish(mut self) -> Option<Self> {
        self.finished = true;
        self.holder.finish_rebuild(self.generation).map(|generation| Self {
            holder: self.holder,
            generation,
            finished: false,
        })
    }
}

impl Drop for RebuildGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.holder.abandon_rebuild(self.generation);
        }
    }
}

/// Claim of the single Deezer artwork job slot. Finishing through
/// [`Self::finish`] hands the slot to a dirty follow-up run or
/// releases it; dropping the guard without finishing also releases
/// it, so a cancelled or panicked job never wedges later jobs.
pub struct DeezerJobGuard {
    state: Arc<std::sync::Mutex<DeezerFlightState>>,
    generation: u64,
    finished: bool,
}

impl DeezerJobGuard {
    /// Ends this job claim. Returns the guard of one follow-up run
    /// when a trigger arrived while this job ran, and keeps the
    /// slot claimed for that run. Only the guard generation that
    /// owns the slot can finish it.
    pub fn finish(mut self) -> Option<Self> {
        self.finished = true;
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.active || state.generation != self.generation {
            return None;
        }
        if state.dirty {
            state.dirty = false;
            state.generation = state.generation.wrapping_add(1);
            Some(Self { state: Arc::clone(&self.state), generation: state.generation, finished: false })
        } else {
            state.active = false;
            None
        }
    }
}

impl Drop for DeezerJobGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active && state.generation == self.generation {
            state.active = false;
            state.dirty = false;
        }
    }
}

/// Drop guard of one counted scan. Dropping it counts the scan finished.
pub struct ScanGuard<'a>(&'a MusicIndexHolder);

impl Drop for ScanGuard<'_> {
    fn drop(&mut self) { self.0.scan_finished(); }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}
