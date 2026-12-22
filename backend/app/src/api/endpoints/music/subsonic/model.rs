//! Wire models for the Subsonic API.
//!
//! One conversion per index type. Every conversion takes an optional
//! per-user annotation set with starred, ratings and play counts.

use crate::api::model::MusicView;
use serde::Serialize;
use std::path::Path;
use tuliprox_library::library::music_index::{
    MusicAlbum, MusicArtist, MusicCover, MusicDir, MusicIndex, MusicTrack, MusicTrackTags,
};

fn is_empty_vec<T>(values: &[T]) -> bool { values.is_empty() }

/// Per-user annotations for one entry. Dates are ISO-8601 UTC strings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Annotations {
    pub starred: Option<String>,
    pub played: Option<String>,
    pub user_rating: Option<i64>,
    pub average_rating: Option<f64>,
    pub play_count: Option<i64>,
}

impl Annotations {
    pub(crate) fn apply_child(&self, child: &mut Child) {
        child.starred.clone_from(&self.starred);
        child.played.clone_from(&self.played);
        child.user_rating = self.user_rating;
        child.average_rating = self.average_rating;
        child.play_count = self.play_count;
    }

    pub(crate) fn apply_album(&self, album: &mut AlbumId3) {
        album.starred.clone_from(&self.starred);
        album.played.clone_from(&self.played);
        album.user_rating = self.user_rating;
        album.play_count = self.play_count;
    }

    pub(crate) fn apply_artist(&self, artist: &mut ArtistId3) {
        artist.starred.clone_from(&self.starred);
        artist.user_rating = self.user_rating;
    }

    pub(crate) fn apply_artist_ref(&self, artist: &mut Artist) {
        artist.starred.clone_from(&self.starred);
        artist.user_rating = self.user_rating;
        artist.average_rating = self.average_rating;
    }

    pub(crate) fn apply_directory(&self, directory: &mut Directory) {
        directory.starred.clone_from(&self.starred);
        directory.user_rating = self.user_rating;
        directory.average_rating = self.average_rating;
        directory.play_count = self.play_count;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayGain {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_gain: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_gain: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_peak: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_peak: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ItemGenre {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ArtistRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscTitle {
    pub disc: u32,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_art: Option<String>,
}

/// One song, album or directory entry in a listing.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Child {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub is_dir: bool,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_art: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub is_video: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub song_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_brainz_id: Option<String>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub isrc: Vec<String>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub genres: Vec<ItemGenre>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub artists: Vec<ArtistRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_artist: Option<String>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub album_artists: Vec<ArtistRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_album_artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_gain: Option<ReplayGain>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bpm: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_compilation: Option<bool>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub disc_titles: Vec<DiscTitle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starred: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub played: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_rating: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_rating: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bookmark_position: Option<i64>,
}

impl Child {
    fn base(id: String, is_dir: bool, title: String) -> Self {
        Self {
            id,
            parent: None,
            is_dir,
            title,
            album: None,
            artist: None,
            track: None,
            year: None,
            genre: None,
            cover_art: None,
            size: None,
            content_type: None,
            suffix: None,
            duration: None,
            bit_rate: None,
            path: None,
            kind: None,
            is_video: false,
            disc_number: None,
            created: None,
            album_id: None,
            artist_id: None,
            media_type: None,
            song_count: None,
            sort_name: None,
            music_brainz_id: None,
            isrc: Vec::new(),
            genres: Vec::new(),
            artists: Vec::new(),
            display_artist: None,
            album_artists: Vec::new(),
            display_album_artist: None,
            replay_gain: None,
            bpm: None,
            comment: None,
            is_compilation: None,
            disc_titles: Vec::new(),
            starred: None,
            played: None,
            user_rating: None,
            average_rating: None,
            play_count: None,
            bookmark_position: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumId3 {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_art: Option<String>,
    pub song_count: u64,
    pub duration: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_brainz_id: Option<String>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub genres: Vec<ItemGenre>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub artists: Vec<ArtistRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_name: Option<String>,
    pub is_compilation: bool,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub disc_titles: Vec<DiscTitle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starred: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub played: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_rating: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_count: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumId3WithSongs {
    #[serde(flatten)]
    pub album: AlbumId3,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub song: Vec<Child>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistId3 {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_art: Option<String>,
    pub album_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_brainz_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starred: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_rating: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistWithAlbumsId3 {
    #[serde(flatten)]
    pub artist: ArtistId3,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub album: Vec<AlbumId3>,
}

/// Folder-style artist entry used by getIndexes and search2.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artist {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_art: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starred: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_rating: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_rating: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Index {
    pub name: String,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub artist: Vec<Artist>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IndexId3 {
    pub name: String,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub artist: Vec<ArtistId3>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Indexes {
    pub last_modified: i64,
    pub ignored_articles: String,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub index: Vec<Index>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub child: Vec<Child>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistsId3 {
    pub last_modified: i64,
    pub ignored_articles: String,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub index: Vec<IndexId3>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starred: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_rating: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_rating: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_count: Option<i64>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub child: Vec<Child>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Genre {
    pub value: String,
    pub song_count: u64,
    pub album_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MusicFolder {
    pub id: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)]
pub struct User {
    pub username: String,
    pub scrobbling_enabled: bool,
    pub admin_role: bool,
    pub settings_role: bool,
    pub download_role: bool,
    pub upload_role: bool,
    pub playlist_role: bool,
    pub cover_art_role: bool,
    pub comment_role: bool,
    pub podcast_role: bool,
    pub stream_role: bool,
    pub jukebox_role: bool,
    pub share_role: bool,
    pub video_conversion_role: bool,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub folder: Vec<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub biography: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_brainz_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fm_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small_image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub medium_image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub large_image_url: Option<String>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub similar_artist: Vec<Artist>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistInfo2 {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub biography: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_brainz_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fm_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small_image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub medium_image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub large_image_url: Option<String>,
    #[serde(skip_serializing_if = "is_empty_vec")]
    pub similar_artist: Vec<ArtistId3>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_brainz_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fm_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small_image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub medium_image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub large_image_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScanStatus {
    pub scanning: bool,
    pub count: u64,
}

pub(crate) fn iso_utc(epoch_secs: i64) -> Option<String> {
    let time = chrono::DateTime::from_timestamp(epoch_secs, 0)?;
    Some(time.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// Path of one file relative to its music folder root. Tracks outside
/// every folder keep only the file name, never an absolute path.
fn relative_path(index: &MusicIndex, folder_id: Option<u32>, path: &str) -> String {
    if let Some(folder_id) = folder_id {
        if let Some(folder) = index.folders().iter().find(|folder| folder.id == folder_id) {
            if let Ok(rest) = Path::new(path).strip_prefix(Path::new(folder.path.as_ref())) {
                return rest.to_string_lossy().into_owned();
            }
        }
    }
    Path::new(path).file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

fn genre_names(index: &MusicIndex, genre_ids: &[usize]) -> Vec<ItemGenre> {
    genre_ids
        .iter()
        .filter_map(|id| index.genres().get(*id))
        .map(|genre| ItemGenre { name: genre.name.to_string() })
        .collect()
}

fn first_genre(index: &MusicIndex, genre_ids: &[usize]) -> Option<String> {
    genre_ids.first().and_then(|id| index.genres().get(*id)).map(|genre| genre.name.to_string())
}

fn artist_refs(index: &MusicIndex, artist_ids: &[usize]) -> Vec<ArtistRef> {
    artist_ids
        .iter()
        .filter_map(|id| index.artists().get(*id))
        .map(|artist| ArtistRef { id: artist.id.to_string(), name: artist.name.to_string() })
        .collect()
}

fn artist_name(index: &MusicIndex, artist_ids: &[usize]) -> Option<String> {
    artist_ids.first().and_then(|id| index.artists().get(*id)).map(|artist| artist.name.to_string())
}

fn album_cover(album: &MusicAlbum) -> Option<String> { album.cover.as_ref().map(|_| album.id.to_string()) }

/// Cover id a track advertises: its own id when it carries a
/// custom cover, so clients fetch that cover instead of the
/// album cover another track won, else the album cover id.
fn track_cover_id(track: &MusicTrack, album_cover_id: Option<String>) -> Option<String> {
    if matches!(track.cover, Some(MusicCover::Custom(_))) {
        Some(track.id.to_string())
    } else {
        album_cover_id
    }
}

fn disc_titles(album: &MusicAlbum) -> Vec<DiscTitle> {
    album
        .disc_subtitles
        .iter()
        .map(|subtitle| DiscTitle { disc: subtitle.disc, title: subtitle.title.to_string(), cover_art: None })
        .collect()
}

/// Song entry for one track. `coverArt` is the album id when the album
/// has a cover, or the track id itself when the track carries a
/// custom cover, and `path` stays relative to the music folder root.
/// The tags [`add_track_tags`] reads are missing.
fn track_child_untagged(index: &MusicIndex, track: &MusicTrack, ann: Option<&Annotations>) -> Child {
    let album = &index.albums()[track.album_id];
    let mut child = Child::base(track.id.to_string(), false, track.title.to_string());
    child.parent = Some(album.id.to_string());
    child.album = Some(album.name.to_string());
    child.artist = artist_name(index, &track.artist_ids);
    child.track = track.track_number;
    child.year = track.year;
    child.genre = first_genre(index, &track.genre_ids);
    child.cover_art = track_cover_id(track, album_cover(album));
    child.size = Some(track.size_bytes);
    if !track.content_type.is_empty() {
        child.content_type = Some(track.content_type.to_string());
    }
    if !track.suffix.is_empty() {
        child.suffix = Some(track.suffix.to_string());
    }
    child.duration = track.duration_secs.map(u64::from);
    child.bit_rate = track.bit_rate_kbps;
    child.path = Some(relative_path(index, track.music_folder_id, &track.path));
    child.kind = Some("music".to_string());
    child.disc_number = track.disc;
    child.created = iso_utc(track.created);
    child.album_id = Some(album.id.to_string());
    child.artist_id = track.artist_ids.first().and_then(|id| index.artists().get(*id)).map(|a| a.id.to_string());
    child.media_type = Some("song".to_string());
    child.genres = genre_names(index, &track.genre_ids);
    child.artists = artist_refs(index, &track.artist_ids);
    child.display_artist = child.artist.clone();
    child.album_artists = artist_refs(index, &track.album_artist_ids);
    child.display_album_artist = artist_name(index, &track.album_artist_ids);
    if let Some(annotations) = ann {
        annotations.apply_child(&mut child);
    }
    child
}

/// Song entry for one visible track. The cover art id follows the
/// view album, so a track never claims a cover that only invisible
/// album tracks carry, except a visible track custom cover, which
/// the track id itself names. The tags [`add_track_tags`] reads are
/// missing, so this is safe under the user state lock.
pub fn track_child_view_untagged(view: &MusicView, track: &MusicTrack, ann: Option<&Annotations>) -> Child {
    let mut child = track_child_untagged(view.index(), track, ann);
    child.cover_art = track_cover_id(track, view.album_cover_id(track.album_id));
    // The album label follows the view album, so a hidden track
    // never names the album of a visible one.
    if let Some(album) = view.album_by_index(track.album_id) {
        child.album = Some(album.name.to_string());
    }
    child
}

/// Song entry for one visible track with all tags.
pub fn track_child_view(view: &MusicView, track: &MusicTrack, ann: Option<&Annotations>) -> Child {
    let mut child = track_child_view_untagged(view, track, ann);
    apply_track_tags(&mut child, view.index().track_tags(track));
    child
}

fn apply_track_tags(child: &mut Child, tags: MusicTrackTags) {
    child.sort_name = tags.title_sort.map(|value| value.to_string());
    child.music_brainz_id = tags.mb_recording_id.or(tags.mb_track_id).map(|value| value.to_string());
    child.isrc = tags.isrc.iter().map(ToString::to_string).collect();
    child.replay_gain = tags.replay_gain.map(|gain| ReplayGain {
        track_gain: gain.track_gain,
        album_gain: gain.album_gain,
        track_peak: gain.track_peak,
        album_peak: gain.album_peak,
    });
    child.bpm = tags.bpm;
    child.comment = tags.comment.map(|value| value.to_string());
}

/// Entries tagged between two yields. A read takes some ten microseconds, so
/// a batch holds the worker for about a millisecond.
const TAG_READ_BATCH: usize = 32;

/// Adds the tags to the songs of an answer that was built under the
/// user state lock. Entries that are no songs stay as they are.
pub async fn add_track_tags(index: &MusicIndex, children: impl IntoIterator<Item = &mut Child>) {
    for (position, child) in children.into_iter().enumerate() {
        if position > 0 && position % TAG_READ_BATCH == 0 {
            tokio::task::yield_now().await;
        }
        if let Some(track) = index.track(&child.id) {
            apply_track_tags(child, index.track_tags(track));
        }
    }
}

/// Directory entry for one album, with the album artist as parent.
pub fn album_child(index: &MusicIndex, album: &MusicAlbum, ann: Option<&Annotations>) -> Child {
    let mut child = Child::base(album.id.to_string(), true, album.name.to_string());
    let album_artist = index.artists().get(album.album_artist_id);
    child.parent = album_artist.map(|artist| artist.id.to_string());
    child.album = Some(album.name.to_string());
    child.artist = album_artist.map(|artist| artist.name.to_string());
    child.year = album.year;
    child.genre = first_genre(index, &album.genre_ids);
    child.cover_art = album_cover(album);
    child.duration = Some(album.duration_secs);
    child.kind = Some("music".to_string());
    child.created = iso_utc(album.created);
    child.artist_id = child.parent.clone();
    child.media_type = Some("album".to_string());
    child.song_count = Some(u64::try_from(album.song_count).unwrap_or(u64::MAX));
    child.sort_name = Some(album.sort_name.to_string());
    child.music_brainz_id = album.mb_album_id.as_ref().map(ToString::to_string);
    child.genres = genre_names(index, &album.genre_ids);
    child.artists = artist_refs(index, &album.album_artist_ids);
    child.display_artist = child.artist.clone();
    child.album_artists = artist_refs(index, &album.album_artist_ids);
    child.display_album_artist = child.artist.clone();
    child.is_compilation = Some(album.compilation);
    child.disc_titles = disc_titles(album);
    if let Some(annotations) = ann {
        annotations.apply_child(&mut child);
    }
    child
}

/// Directory entry for one folder-tree directory.
pub fn dir_child(index: &MusicIndex, dir: &MusicDir, ann: Option<&Annotations>) -> Child {
    let mut child = Child::base(dir.id.to_string(), true, dir.name.to_string());
    child.parent = dir.parent_id.and_then(|parent| index.dirs().get(parent)).map(|parent| parent.id.to_string());
    child.path = Some(relative_path(index, Some(dir.music_folder_id), &dir.path));
    if let Some(annotations) = ann {
        annotations.apply_child(&mut child);
    }
    child
}

/// ID3 album entry without songs.
pub fn album_id3(index: &MusicIndex, album: &MusicAlbum, ann: Option<&Annotations>) -> AlbumId3 {
    let album_artist = index.artists().get(album.album_artist_id);
    let mut result = AlbumId3 {
        id: album.id.to_string(),
        name: album.name.to_string(),
        artist: album_artist.map(|artist| artist.name.to_string()),
        artist_id: album_artist.map(|artist| artist.id.to_string()),
        cover_art: album_cover(album),
        song_count: u64::try_from(album.song_count).unwrap_or(u64::MAX),
        duration: album.duration_secs,
        created: iso_utc(album.created),
        year: album.year,
        genre: first_genre(index, &album.genre_ids),
        music_brainz_id: album.mb_album_id.as_ref().map(ToString::to_string),
        genres: genre_names(index, &album.genre_ids),
        artists: artist_refs(index, &album.album_artist_ids),
        display_artist: album_artist.map(|artist| artist.name.to_string()),
        sort_name: Some(album.sort_name.to_string()),
        is_compilation: album.compilation,
        disc_titles: disc_titles(album),
        starred: None,
        played: None,
        user_rating: None,
        play_count: None,
    };
    if let Some(annotations) = ann {
        annotations.apply_album(&mut result);
    }
    result
}

/// ID3 artist entry. `coverArt` is the artist id when one of its albums
/// has a cover.
pub fn artist_id3(artist: &MusicArtist, ann: Option<&Annotations>) -> ArtistId3 {
    let mut result = ArtistId3 {
        id: artist.id.to_string(),
        name: artist.name.to_string(),
        cover_art: artist.cover.as_ref().map(|_| artist.id.to_string()),
        album_count: u64::try_from(artist.album_count).unwrap_or(u64::MAX),
        music_brainz_id: artist.mb_artist_id.as_ref().map(ToString::to_string),
        sort_name: Some(artist.sort_name.to_string()),
        starred: None,
        user_rating: None,
    };
    if let Some(annotations) = ann {
        annotations.apply_artist(&mut result);
    }
    result
}

/// Folder-style artist entry for indexes and search2 results.
pub fn artist_entry(artist: &MusicArtist, ann: Option<&Annotations>) -> Artist {
    let mut result = Artist {
        id: artist.id.to_string(),
        name: artist.name.to_string(),
        cover_art: artist.cover.as_ref().map(|_| artist.id.to_string()),
        starred: None,
        user_rating: None,
        average_rating: None,
    };
    if let Some(annotations) = ann {
        annotations.apply_artist_ref(&mut result);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::relative_path;
    use std::path::PathBuf;
    use tuliprox_library::library::{
        music_index::{MusicIndex, MusicScanDir},
        MediaMetadata, MetadataCacheEntry, MusicMetadata,
    };

    fn index_with_lib_folder() -> MusicIndex {
        let entry = MetadataCacheEntry::new(
            "/lib/Artist/Album/01 - Song.mp3".to_string(),
            1,
            1,
            MediaMetadata::Music(MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                album_artist: Some("Artist".to_string()),
                ..MusicMetadata::default()
            }),
        );
        MusicIndex::build(
            &[entry],
            &[MusicScanDir {
                path: "/lib".to_string(),
                name: String::new(),
                content_type: shared::model::LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            }],
            "",
        )
    }

    #[test]
    fn relative_path_uses_native_paths_and_file_name_fallback() {
        let index = index_with_lib_folder();
        let inside = PathBuf::from("/lib").join("Artist").join("Album").join("01 - Song.mp3");
        let expected = PathBuf::from("Artist").join("Album").join("01 - Song.mp3").to_string_lossy().into_owned();
        assert_eq!(relative_path(&index, Some(1), &inside.to_string_lossy()), expected);
        let prefix_only = PathBuf::from("/lib-other").join("01 - Song.mp3");
        assert_eq!(relative_path(&index, Some(1), &prefix_only.to_string_lossy()), "01 - Song.mp3");
        assert_eq!(relative_path(&index, None, &inside.to_string_lossy()), "01 - Song.mp3");
        assert_eq!(relative_path(&index, Some(99), &inside.to_string_lossy()), "01 - Song.mp3");
    }

    #[test]
    fn relative_path_fallback_never_returns_an_absolute_path() {
        let index = index_with_lib_folder();
        assert_eq!(relative_path(&index, None, "/"), "");
        assert_eq!(relative_path(&index, None, ".."), "");
    }
}
