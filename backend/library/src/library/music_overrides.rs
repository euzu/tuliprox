//! Admin-edited track metadata overrides, stored inside the
//! metadata storage next to the catalog. Files on disk are never
//! changed: an override wins over the stored tag values and the
//! derived file names when the music index and the playlist items
//! are built. A rescan rewrites the catalog entries but leaves
//! this file untouched, so overrides survive it. An override whose
//! file disappears is kept for 30 days and then pruned on scan.

use crate::library::{
    metadata::{MediaMetadata, MetadataCacheEntry, MetadataSource, MusicMetadata},
    music::{DerivedMusicNames, UNKNOWN_ARTIST},
};
use log::warn;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;
use tuliprox_core::utils::atomic_json_store::{
    create_unique_temp_path, write_file_atomic, write_file_atomic_owner_only, AtomicWriteOps, OwnerOnlyAtomicWriteOps,
};

/// Override store file below the metadata storage directory.
pub const OVERRIDES_FILE: &str = "music_overrides.json";
/// Marker written beside the override store on its first save. A
/// missing store file with the marker present means a populated
/// store was lost, not that overrides were never used.
pub const OVERRIDES_MARKER_FILE: &str = "music_overrides.present";
/// Stamp resets still owed after a failed clear save, persisted beside
/// the override store so a restart cannot prune from the old stamp.
pub const PENDING_STAMP_RESETS_FILE: &str = "music_overrides_stamp_resets.json";
/// Custom cover directory below the metadata storage directory,
/// next to the Deezer artwork cache.
pub const OVERRIDE_COVERS_PATH: &str = "music_covers";
/// How long an override of a removed file is kept before a scan
/// prunes it, in milliseconds (30 days).
pub const ORPHAN_PRUNE_AGE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Largest accepted custom cover upload, in bytes (5 MiB).
pub const MAX_COVER_BYTES: usize = 5 * 1024 * 1024;
/// Largest accepted override text length, in characters.
pub const MAX_TEXT_CHARS: usize = 500;
/// Largest accepted genre name length, in characters.
pub const MAX_GENRE_CHARS: usize = 100;
/// Largest accepted number of genres of one track.
pub const MAX_GENRES: usize = 20;

/// One track override. Every field is optional; `None` means the
/// field is not overridden and the stored value shows through.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackMetadataOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genres: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_file: Option<String>,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_since_ms: Option<i64>,
}

impl TrackMetadataOverride {
    /// True when no field carries an override any more.
    #[must_use]
    pub fn has_no_fields(&self) -> bool {
        self.title.is_none()
            && self.artist.is_none()
            && self.album_artist.is_none()
            && self.album.is_none()
            && self.genres.is_none()
            && self.year.is_none()
            && self.track.is_none()
            && self.disc.is_none()
            && self.cover_file.is_none()
    }
}

/// One editable override field, named by the bulk `clear` list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideField {
    Title,
    Artist,
    AlbumArtist,
    Album,
    Genres,
    Year,
    Track,
    Disc,
    Cover,
}

/// Maps a bulk `clear` name to its field. `genre` and `genres` name
/// the same field.
#[must_use]
pub fn override_field_from_name(name: &str) -> Option<OverrideField> {
    Some(match name.trim() {
        "title" => OverrideField::Title,
        "artist" => OverrideField::Artist,
        "album_artist" => OverrideField::AlbumArtist,
        "album" => OverrideField::Album,
        "genre" | "genres" => OverrideField::Genres,
        "year" => OverrideField::Year,
        "track" => OverrideField::Track,
        "disc" => OverrideField::Disc,
        "cover" => OverrideField::Cover,
        _ => return None,
    })
}

/// Edits of one override: an outer `None` leaves the field untouched,
/// `Some(None)` clears it, `Some(Some(value))` sets it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackMetadataPatch {
    pub title: Option<Option<String>>,
    pub artist: Option<Option<String>>,
    pub album_artist: Option<Option<String>>,
    pub album: Option<Option<String>>,
    pub genres: Option<Option<Vec<String>>>,
    pub year: Option<Option<u32>>,
    pub track: Option<Option<u32>>,
    pub disc: Option<Option<u32>>,
    pub cover_file: Option<Option<String>>,
}

impl TrackMetadataPatch {
    /// A patch that sets every present bulk value and clears every
    /// named field. Values must pass validation before this runs.
    #[must_use]
    pub fn from_bulk_set_and_clear(set: &TrackMetadataPatch, clear: &[OverrideField]) -> Self {
        let mut patch = set.clone();
        for field in clear {
            match field {
                OverrideField::Title => patch.title = Some(None),
                OverrideField::Artist => patch.artist = Some(None),
                OverrideField::AlbumArtist => patch.album_artist = Some(None),
                OverrideField::Album => patch.album = Some(None),
                OverrideField::Genres => patch.genres = Some(None),
                OverrideField::Year => patch.year = Some(None),
                OverrideField::Track => patch.track = Some(None),
                OverrideField::Disc => patch.disc = Some(None),
                OverrideField::Cover => patch.cover_file = Some(None),
            }
        }
        patch
    }

    fn apply_to(&self, target: &mut TrackMetadataOverride) {
        if let Some(value) = &self.title {
            target.title.clone_from(value);
        }
        if let Some(value) = &self.artist {
            target.artist.clone_from(value);
        }
        if let Some(value) = &self.album_artist {
            target.album_artist.clone_from(value);
        }
        if let Some(value) = &self.album {
            target.album.clone_from(value);
        }
        if let Some(value) = &self.genres {
            target.genres.clone_from(value);
        }
        if let Some(value) = &self.year {
            target.year = *value;
        }
        if let Some(value) = &self.track {
            target.track = *value;
        }
        if let Some(value) = &self.disc {
            target.disc = *value;
        }
        if let Some(value) = &self.cover_file {
            target.cover_file.clone_from(value);
        }
    }
}

/// Trims one text value and checks its length. The error is the
/// stable API error code for the failure.
pub fn sanitize_text(value: &str, max_chars: usize) -> Result<String, &'static str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("invalid_value");
    }
    if trimmed.chars().count() > max_chars {
        return Err("field_too_long");
    }
    Ok(trimmed.to_string())
}

/// Trims and dedupes genre names (case-insensitive, first wins) and
/// checks their count and length.
pub fn sanitize_genres(values: &[String]) -> Result<Vec<String>, &'static str> {
    if values.len() > MAX_GENRES {
        return Err("too_many_genres");
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err("invalid_genre");
        }
        if trimmed.chars().count() > MAX_GENRE_CHARS {
            return Err("field_too_long");
        }
        if seen.insert(trimmed.to_lowercase()) {
            result.push(trimmed.to_string());
        }
    }
    Ok(result)
}

/// A year override must be a four-digit year.
pub fn validate_year(year: u32) -> Result<(), &'static str> {
    if (1000..=9999).contains(&year) {
        Ok(())
    } else {
        Err("invalid_year")
    }
}

/// A track or disc override must be positive and fit four digits.
/// `kind` is `track` or `disc` and names the error code.
pub fn validate_track_or_disc(kind: &str, value: u32) -> Result<(), &'static str> {
    if (1..=9999).contains(&value) {
        Ok(())
    } else if kind == "disc" {
        Err("invalid_disc")
    } else {
        Err("invalid_track")
    }
}

/// The image extension for cover bytes by magic number, or `None`
/// when the bytes are neither JPEG nor PNG.
#[must_use]
pub fn cover_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("png")
    } else {
        None
    }
}

/// True when the bytes form a structurally complete image of the
/// given extension: a JPEG with SOI and EOI markers, or a PNG with
/// signature, IHDR and the IEND trailer. Truncated uploads fail here
/// instead of replacing a valid cover with unrenderable bytes.
#[must_use]
pub fn image_bytes_valid(bytes: &[u8], extension: &str) -> bool {
    match extension {
        "jpg" => bytes.len() >= 4 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) && bytes.ends_with(&[0xFF, 0xD9]),
        "png" => {
            bytes.len() >= 16
                && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
                && bytes.get(12..16) == Some(b"IHDR")
                && bytes.ends_with(&[0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82])
        }
        _ => false,
    }
}

/// Checks one cover upload: at most 5 MiB and structurally complete
/// JPEG or PNG bytes. The error is the stable API error code.
pub fn validate_cover_bytes(bytes: &[u8]) -> Result<&'static str, &'static str> {
    if bytes.len() > MAX_COVER_BYTES {
        return Err("cover_too_large");
    }
    let extension = cover_image_extension(bytes).ok_or("invalid_cover_type")?;
    if !image_bytes_valid(bytes, extension) {
        return Err("invalid_cover_type");
    }
    Ok(extension)
}

fn is_inferred_album_artist(metadata: &MusicMetadata, derived: Option<&DerivedMusicNames>) -> bool {
    if metadata.mb_album_artist_id.as_deref().is_some_and(|id| !id.trim().is_empty()) {
        return false;
    }
    let artist = metadata.artist.trim();
    let has_album_artist = metadata.album_artist.as_deref().is_some_and(|value| !value.trim().is_empty())
        || metadata.album_artists.iter().any(|value| !value.trim().is_empty());
    if !has_album_artist {
        return true;
    }
    // Explicit album-artist provenance wins over a text match with
    // the path-derived names: a tagged credit that happens to equal
    // the folder artist is still a tag, not an inference.
    if metadata.album_artist_tagged {
        return false;
    }
    let primary_matches = metadata
        .album_artist
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_none_or(|value| value.eq_ignore_ascii_case(artist));
    let list_matches = metadata
        .album_artists
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .all(|value| value.eq_ignore_ascii_case(artist));
    if !(primary_matches && list_matches) {
        return false;
    }
    if metadata.source == MetadataSource::FilenameParsed || artist.eq_ignore_ascii_case(UNKNOWN_ARTIST) {
        return true;
    }
    // A folder resolution replaced an untagged artist on a
    // rule-(c) path, where the path itself derives no artist:
    // the stored artist then comes from the folder decision,
    // and the untagged album artist copied from it is inferred
    // even when another tag marks the file embedded-sourced.
    if !metadata.artist_tagged
        && derived.is_some_and(|derived| derived.artist.trim().eq_ignore_ascii_case(UNKNOWN_ARTIST))
    {
        return true;
    }
    // A file with any tag stores EmbeddedTags even when the artist
    // names came from the path. The derived names tell those apart
    // from explicit tags: the stored artist and album artist both
    // count as inferred only when they equal the derived ones.
    derived.is_some_and(|derived| {
        let derived_artist = derived.artist.trim();
        let derived_album_artist =
            derived.album_artist.as_deref().map(str::trim).filter(|value| !value.is_empty()).unwrap_or(derived_artist);
        let stored_album_artist =
            metadata.album_artist.as_deref().map(str::trim).filter(|value| !value.is_empty()).unwrap_or(artist);
        artist.eq_ignore_ascii_case(derived_artist) && stored_album_artist.eq_ignore_ascii_case(derived_album_artist)
    })
}

fn single_value_changed(primary: &str, list: &[String], replacement: &str) -> bool {
    let next = replacement.trim();
    if primary.trim() != next {
        return true;
    }
    list.iter().map(|value| value.trim()).filter(|value| !value.is_empty()).any(|value| value != next)
}

/// Applies one override on top of stored metadata. Fields without
/// an override keep the stored (tag or derived) value. An
/// overridden title, artist, album artist or album drops the stored
/// sort tag and `MusicBrainz` ids of that field when the value
/// actually changes, so grouping and ordering follow the override
/// instead of the tag the admin replaced.
pub fn apply_override_to_metadata(metadata: &mut MusicMetadata, override_: &TrackMetadataOverride) {
    apply_override_to_metadata_with_derived(metadata, override_, None);
}

/// Like [`apply_override_to_metadata`], with the path-derived names
/// of the file when the caller can compute them. The derived names
/// decide whether the album artist was inferred from the path even
/// when another tag marks the file as embedded-tags sourced.
pub fn apply_override_to_metadata_with_derived(
    metadata: &mut MusicMetadata,
    override_: &TrackMetadataOverride,
    derived: Option<&DerivedMusicNames>,
) {
    if let Some(title) = &override_.title {
        if metadata.title.trim() != title.trim() {
            metadata.title_sort = None;
        }
        metadata.title.clone_from(title);
    }
    let inferred_album_artist = is_inferred_album_artist(metadata, derived);
    if let Some(artist) = &override_.artist {
        let artist_changed = single_value_changed(&metadata.artist, &metadata.artists, artist);
        metadata.artist.clone_from(artist);
        metadata.artists = vec![artist.clone()];
        if artist_changed {
            metadata.mb_artist_id = None;
            metadata.artist_sort = None;
            // When album artist was inferred from a derived track
            // artist, keep them aligned and clear stale album ids
            // and sort tags.
            if override_.album_artist.is_none() && inferred_album_artist {
                metadata.album_artist = Some(artist.clone());
                metadata.album_artists = vec![artist.clone()];
                metadata.album_artist_sort = None;
                metadata.mb_album_id = None;
                metadata.mb_release_group_id = None;
            }
        }
    }
    if let Some(album_artist) = &override_.album_artist {
        let album_artist_changed =
            single_value_changed(metadata.album_artist.as_deref().unwrap_or(""), &metadata.album_artists, album_artist);
        metadata.album_artist = Some(album_artist.clone());
        metadata.album_artists = vec![album_artist.clone()];
        if album_artist_changed {
            metadata.mb_album_artist_id = None;
            metadata.album_artist_sort = None;
            metadata.mb_album_id = None;
            metadata.mb_release_group_id = None;
        }
    }
    if let Some(album) = &override_.album {
        if metadata.album.trim() != album.trim() {
            metadata.mb_album_id = None;
            metadata.mb_release_group_id = None;
            metadata.album_sort = None;
        }
        metadata.album.clone_from(album);
    }
    if let Some(genres) = &override_.genres {
        metadata.genres.clone_from(genres);
        metadata.genre = genres.first().cloned();
    }
    if let Some(year) = override_.year {
        metadata.year = Some(year);
    }
    if let Some(track) = override_.track {
        metadata.track = Some(track);
    }
    if let Some(disc) = override_.disc {
        metadata.disc = Some(disc);
    }
}

/// One catalog entry with its override applied, borrowing the
/// entry unchanged when it is not music or carries no override.
#[must_use]
pub fn apply_override_to_entry<'a>(
    entry: &'a MetadataCacheEntry,
    override_: Option<&TrackMetadataOverride>,
) -> std::borrow::Cow<'a, MetadataCacheEntry> {
    apply_override_to_entry_with_derived(entry, override_, None)
}

/// Like [`apply_override_to_entry`], with the path-derived names of
/// the file when the caller can compute them.
#[must_use]
pub fn apply_override_to_entry_with_derived<'a>(
    entry: &'a MetadataCacheEntry,
    override_: Option<&TrackMetadataOverride>,
    derived: Option<&DerivedMusicNames>,
) -> std::borrow::Cow<'a, MetadataCacheEntry> {
    let Some(override_) = override_ else {
        return std::borrow::Cow::Borrowed(entry);
    };
    if !matches!(entry.metadata, MediaMetadata::Music(_)) {
        return std::borrow::Cow::Borrowed(entry);
    }
    let mut resolved = entry.clone();
    if let MediaMetadata::Music(metadata) = &mut resolved.metadata {
        apply_override_to_metadata_with_derived(metadata, override_, derived);
    }
    std::borrow::Cow::Owned(resolved)
}

/// Effective values of one track with the layer each field came
/// from: `override`, `tag` or `derived`. The stored value is the
/// tag-or-derived merge of the scan; a stored value that differs
/// from the derived name must have come from a tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveTrackMetadata {
    pub title: Option<String>,
    pub title_source: &'static str,
    pub artist: Option<String>,
    pub artist_source: &'static str,
    pub album_artist: Option<String>,
    pub album_artist_source: &'static str,
    pub album: Option<String>,
    pub album_source: &'static str,
    pub genres: Vec<String>,
    pub genre_source: &'static str,
    pub year: Option<u32>,
    pub year_source: &'static str,
    pub track: Option<u32>,
    pub track_source: &'static str,
    pub disc: Option<u32>,
    pub disc_source: &'static str,
}

fn text_layer(tagged: bool, overridden: bool) -> &'static str {
    if overridden {
        "override"
    } else if tagged {
        "tag"
    } else {
        "derived"
    }
}

fn number_layer(tagged: bool, overridden: bool) -> &'static str {
    if overridden {
        "override"
    } else if tagged {
        "tag"
    } else {
        "derived"
    }
}

/// Computes the effective metadata of one stored track. Field
/// layers come from the provenance the scanner recorded on the
/// stored entry, not from value equality with the derived names;
/// `derived` only informs the inferred album artist check. A stored
/// genre counts as a tag because derivation produces none.
#[must_use]
pub fn effective_metadata(
    stored: &MusicMetadata,
    derived: &DerivedMusicNames,
    override_: Option<&TrackMetadataOverride>,
) -> EffectiveTrackMetadata {
    let stored_genres: Vec<String> = if stored.genres.is_empty() {
        stored.genre.as_deref().map_or_else(Vec::new, |genre| vec![genre.to_string()])
    } else {
        stored.genres.clone()
    };
    let stored_album_artist = crate::library::primary_album_artist(stored);
    let inferred_album_artist = is_inferred_album_artist(stored, Some(derived));
    let effective_album_artist = override_
        .and_then(|o| o.album_artist.clone())
        .or_else(|| if inferred_album_artist { override_.and_then(|o| o.artist.clone()) } else { None })
        .unwrap_or_else(|| stored_album_artist.to_string());
    let album_artist_overridden =
        override_.is_some_and(|o| o.album_artist.is_some() || (inferred_album_artist && o.artist.is_some()));
    EffectiveTrackMetadata {
        title: override_.and_then(|o| o.title.clone()).or_else(|| Some(stored.title.clone())),
        title_source: text_layer(stored.title_tagged, override_.is_some_and(|o| o.title.is_some())),
        artist: override_.and_then(|o| o.artist.clone()).or_else(|| Some(stored.artist.clone())),
        artist_source: text_layer(stored.artist_tagged, override_.is_some_and(|o| o.artist.is_some())),
        album_artist: Some(effective_album_artist),
        album_artist_source: text_layer(stored.album_artist_tagged, album_artist_overridden),
        album: override_.and_then(|o| o.album.clone()).or_else(|| Some(stored.album.clone())),
        album_source: text_layer(stored.album_tagged, override_.is_some_and(|o| o.album.is_some())),
        genres: override_.and_then(|o| o.genres.clone()).unwrap_or(stored_genres.clone()),
        genre_source: if override_.is_some_and(|o| o.genres.is_some()) {
            "override"
        } else if stored_genres.is_empty() {
            "derived"
        } else {
            "tag"
        },
        year: override_.and_then(|o| o.year).or(stored.year),
        year_source: number_layer(stored.year_tagged, override_.is_some_and(|o| o.year.is_some())),
        track: override_.and_then(|o| o.track).or(stored.track),
        track_source: number_layer(stored.track_tagged, override_.is_some_and(|o| o.track.is_some())),
        disc: override_.and_then(|o| o.disc).or(stored.disc),
        disc_source: number_layer(stored.disc_tagged, override_.is_some_and(|o| o.disc.is_some())),
    }
}

/// Orders file paths by file name (then full path) and numbers them
/// from 1: the assignment of a renumber-by-filename bulk edit.
#[must_use]
pub fn renumber_by_filename(paths: &[String]) -> Vec<(String, u32)> {
    let mut sorted: Vec<&String> = paths.iter().collect();
    sorted.sort_by(|left, right| {
        let name = |path: &String| {
            Path::new(path).file_name().map_or(path.as_str(), |name| name.to_str().unwrap_or_default()).to_lowercase()
        };
        name(left).cmp(&name(right)).then_with(|| left.cmp(right))
    });
    sorted
        .into_iter()
        .enumerate()
        .map(|(index, path)| (path.clone(), u32::try_from(index + 1).unwrap_or(u32::MAX)))
        .collect()
}

/// Path of one custom cover file below a metadata storage
/// directory. Only the file name counts.
#[must_use]
pub fn music_override_cover_path(storage_dir: &Path, file_name: &str) -> PathBuf {
    let name = PathBuf::from(file_name).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    storage_dir.join(OVERRIDE_COVERS_PATH).join(name)
}

/// Path of the populated-store marker beside one override store file.
fn overrides_marker_path(path: &Path) -> Option<PathBuf> { path.parent().map(|dir| dir.join(OVERRIDES_MARKER_FILE)) }

async fn load_overrides_file(path: &Path) -> std::io::Result<BTreeMap<String, TrackMetadataOverride>> {
    match tokio::fs::read_to_string(path).await {
        Ok(content) => {
            serde_json::from_str(&content).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // A missing store file reads as empty only before the
            // first save. With the marker present the store was
            // populated and lost, so strict readers must fail
            // instead of publishing without the edits.
            let marker_present = match overrides_marker_path(path) {
                Some(marker) => tokio::fs::try_exists(&marker).await.unwrap_or(false),
                None => false,
            };
            if marker_present {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "music overrides file is missing although the store was populated",
                ));
            }
            Ok(BTreeMap::new())
        }
        Err(err) => Err(err),
    }
}

/// Strict load of the overrides below a metadata storage
/// directory for consumers whose result depends on the edits
/// (target filters, the index build): a torn or unreadable store
/// is an error, never an empty override set. A missing store
/// reads as empty only before its first save; with the marker
/// present it was populated and lost, so the load fails instead.
/// Needs no mutation lock.
pub async fn load_music_overrides(storage_dir: &Path) -> std::io::Result<BTreeMap<String, TrackMetadataOverride>> {
    load_overrides_file(&storage_dir.join(OVERRIDES_FILE)).await
}

/// Best-effort load of the overrides below a metadata storage
/// directory for derived consumers (the index build): a torn or
/// unreadable store reads as no overrides. Needs no mutation lock.
pub async fn load_music_overrides_best_effort(storage_dir: &Path) -> BTreeMap<String, TrackMetadataOverride> {
    let path = storage_dir.join(OVERRIDES_FILE);
    match load_overrides_file(&path).await {
        Ok(map) => map,
        Err(err) => {
            warn!("Failed to load music overrides {}: {err}; continuing without them", path.display());
            BTreeMap::new()
        }
    }
}

/// The override store below one metadata storage directory. One
/// JSON file written atomically (owner-only) under the mutation
/// lock the caller supplies, so concurrent edits never lose an
/// update. One lock serves every store of one storage directory.
#[derive(Clone)]
pub struct MusicOverrideStore {
    storage_dir: PathBuf,
    mutation_lock: Arc<Mutex<()>>,
}

impl MusicOverrideStore {
    #[must_use]
    pub fn new(storage_dir: PathBuf, mutation_lock: Arc<Mutex<()>>) -> Self { Self { storage_dir, mutation_lock } }

    #[must_use]
    pub fn storage_dir(&self) -> &Path { &self.storage_dir }

    #[must_use]
    pub fn overrides_file(&self) -> PathBuf { self.storage_dir.join(OVERRIDES_FILE) }

    /// Directory of the custom cover images, next to the Deezer
    /// artwork cache below the storage directory.
    #[must_use]
    pub fn covers_dir(&self) -> PathBuf { self.storage_dir.join(OVERRIDE_COVERS_PATH) }

    /// Path of one custom cover file. Only the file name counts.
    #[must_use]
    pub fn cover_path(&self, file_name: &str) -> PathBuf { music_override_cover_path(&self.storage_dir, file_name) }

    async fn load_unlocked(&self) -> std::io::Result<BTreeMap<String, TrackMetadataOverride>> {
        load_overrides_file(&self.overrides_file()).await
    }

    /// Best-effort load for derived consumers (the index build): a
    /// torn or unreadable store reads as no overrides.
    pub async fn load_best_effort(&self) -> BTreeMap<String, TrackMetadataOverride> {
        load_music_overrides_best_effort(&self.storage_dir).await
    }

    /// Loads every override by file path.
    pub async fn load(&self) -> std::io::Result<BTreeMap<String, TrackMetadataOverride>> { self.load_unlocked().await }

    async fn save_unlocked(&self, map: &BTreeMap<String, TrackMetadataOverride>) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.storage_dir).await?;
        let json = serde_json::to_string_pretty(map)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let store_file = self.overrides_file();
        let marker = overrides_marker_path(&store_file);
        let had_store_file = tokio::fs::metadata(&store_file).await.is_ok_and(|meta| meta.is_file());
        // Stage the new store beside the live file first. A later
        // save writes the marker before the rename, so a marker
        // failure discards the staged file without touching the
        // live store. A first save writes the marker only after
        // the rename, so a marker exists only when a store file
        // has existed at least once. A failed marker write keeps
        // the renamed store: a store without a marker loads fine
        // and the next save writes the marker.
        let staged = create_unique_temp_path(&store_file);
        let ops = OwnerOnlyAtomicWriteOps;
        if let Err(err) = ops.write_temp(&staged, json.as_bytes()).await {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(err.into());
        }
        if let Err(err) = ops.sync_file(&staged).await {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(err.into());
        }
        if had_store_file {
            if let Some(marker) = &marker {
                if let Err(err) = write_file_atomic_owner_only(marker, b"").await {
                    let _ = tokio::fs::remove_file(&staged).await;
                    return Err(err);
                }
            }
        }
        if let Err(err) = ops.rename(&staged, &store_file).await {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(err.into());
        }
        ops.sync_parent(&self.storage_dir).await.map_err(std::io::Error::from)?;
        if !had_store_file {
            if let Some(marker) = &marker {
                if let Err(err) = write_file_atomic_owner_only(marker, b"").await {
                    warn!("Failed to write music overrides marker {}: {err}; keeping the store file", marker.display());
                }
            }
        }
        Ok(())
    }

    /// The override of one file path, when it carries one.
    pub async fn get(&self, path: &str) -> std::io::Result<Option<TrackMetadataOverride>> {
        Ok(self.load_unlocked().await?.get(path).cloned())
    }

    /// Applies one patch to one file and reports the stored entry.
    /// An entry whose fields all clear is removed from the store.
    pub async fn apply(
        &self,
        file_path: &str,
        field_edits: &TrackMetadataPatch,
        now_ms: i64,
    ) -> std::io::Result<Option<TrackMetadataOverride>> {
        let _guard = self.mutation_lock.lock().await;
        let mut map = self.load_unlocked().await?;
        let mut entry = map.get(file_path).cloned().unwrap_or_default();
        field_edits.apply_to(&mut entry);
        entry.updated_at_ms = now_ms;
        entry.missing_since_ms = None;
        let stored = if entry.has_no_fields() {
            map.remove(file_path);
            None
        } else {
            map.insert(file_path.to_string(), entry.clone());
            Some(entry)
        };
        self.save_unlocked(&map).await?;
        Ok(stored)
    }

    /// Applies one patch to many files in one locked write, so the
    /// batch either lands whole or not at all. With `renumber`, the
    /// track numbers follow the file name order of `paths`.
    pub async fn apply_bulk(
        &self,
        paths: &[String],
        field_edits: &TrackMetadataPatch,
        renumber: bool,
        now_ms: i64,
    ) -> std::io::Result<usize> {
        let _guard = self.mutation_lock.lock().await;
        let mut map = self.load_unlocked().await?;
        let numbers: std::collections::HashMap<String, u32> =
            if renumber { renumber_by_filename(paths).into_iter().collect() } else { std::collections::HashMap::new() };
        for path in paths {
            let mut entry = map.get(path).cloned().unwrap_or_default();
            field_edits.apply_to(&mut entry);
            if let Some(number) = numbers.get(path) {
                entry.track = Some(*number);
            }
            entry.updated_at_ms = now_ms;
            entry.missing_since_ms = None;
            if entry.has_no_fields() {
                map.remove(path);
            } else {
                map.insert(path.clone(), entry);
            }
        }
        self.save_unlocked(&map).await?;
        Ok(paths.len())
    }

    /// Retires cover files that neither the override map nor a
    /// published snapshot references. Writers never delete a
    /// superseded file themselves: the published snapshot may
    /// still point at it until the next index publication adopts
    /// the new state, so retirement runs after publication with
    /// the snapshot references passed in. The mutation lock makes
    /// the reference reading and the removals one step against
    /// concurrent commits. Returns the removed count.
    pub async fn sweep_unreferenced_cover_files(&self, published_refs: &HashSet<String>) -> std::io::Result<usize> {
        let _guard = self.mutation_lock.lock().await;
        let map = self.load_unlocked().await?;
        let mut referenced: HashSet<&str> =
            map.values().filter_map(|entry| entry.cover_file.as_deref()).filter(|name| !name.is_empty()).collect();
        referenced.extend(published_refs.iter().map(String::as_str).filter(|name| !name.is_empty()));
        let mut dir = match tokio::fs::read_dir(self.covers_dir()).await {
            Ok(dir) => dir,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        let mut removed = 0_usize;
        while let Some(entry) = dir.next_entry().await? {
            let path = entry.path();
            if !entry.file_type().await.is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else { continue };
            if !referenced.contains(file_name) && self.delete_cover_file(file_name).await {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Stores one cover image and points every assignment at it in
    /// one locked transaction: the file writes and the override
    /// commit share the mutation lock, so a concurrent clear
    /// cannot interleave between them. Assignments carry
    /// `(file path, cover file name)` pairs for the same bytes.
    /// Superseded files stay until the post-publication sweep
    /// retires them; a failed write or commit leaves its files
    /// for that sweep instead of deleting under a live snapshot.
    pub async fn set_cover_files(
        &self,
        assignments: &[(String, String)],
        bytes: &[u8],
        now_ms: i64,
    ) -> std::io::Result<()> {
        let _guard = self.mutation_lock.lock().await;
        let mut map = self.load_unlocked().await?;
        // Files a live entry already references stay even when
        // this commit fails; only files written solely for this
        // attempt retire with it. A file that already existed
        // before this attempt stays too: the published snapshot
        // may reference it even when the override map does not.
        let previously_referenced: HashSet<String> =
            map.values().filter_map(|entry| entry.cover_file.clone()).collect();
        let mut preexisting: HashSet<String> = HashSet::new();
        for (_, file_name) in assignments {
            if tokio::fs::try_exists(self.cover_path(file_name)).await.unwrap_or(true) {
                preexisting.insert(file_name.clone());
            }
        }
        tokio::fs::create_dir_all(self.covers_dir()).await?;
        let mut written: HashSet<&str> = HashSet::new();
        for (_, file_name) in assignments {
            if written.insert(file_name.as_str()) {
                write_file_atomic(&self.cover_path(file_name), bytes).await?;
            }
        }
        for (file_path, file_name) in assignments {
            let mut entry = map.get(file_path).cloned().unwrap_or_default();
            entry.cover_file = Some(file_name.clone());
            entry.updated_at_ms = now_ms;
            entry.missing_since_ms = None;
            map.insert(file_path.clone(), entry);
        }
        if let Err(err) = self.save_unlocked(&map).await {
            for file_name in written {
                if !previously_referenced.contains(file_name) && !preexisting.contains(file_name) {
                    let _ = tokio::fs::remove_file(self.cover_path(file_name)).await;
                }
            }
            return Err(err);
        }
        Ok(())
    }

    /// Clears the custom cover of every given file in one locked
    /// transaction. The superseded cover files stay until the
    /// post-publication sweep retires them. Returns the path count.
    pub async fn clear_cover_files(&self, file_paths: &[String], now_ms: i64) -> std::io::Result<usize> {
        let _guard = self.mutation_lock.lock().await;
        let mut map = self.load_unlocked().await?;
        for file_path in file_paths {
            let mut entry = map.get(file_path).cloned().unwrap_or_default();
            entry.cover_file = None;
            entry.updated_at_ms = now_ms;
            entry.missing_since_ms = None;
            if entry.has_no_fields() {
                map.remove(file_path);
            } else {
                map.insert(file_path.clone(), entry);
            }
        }
        self.save_unlocked(&map).await?;
        Ok(file_paths.len())
    }

    /// Clears the missing stamp of every live path. A rebuild
    /// runs this for its readable catalog paths even when the
    /// catalog read is incomplete, so a track that returns while
    /// another row is unreadable restarts its retention clock
    /// instead of counting a later absence from the old stamp.
    /// Returns the number of cleared stamps.
    pub async fn clear_live_stamps(&self, live_paths: &HashSet<String>) -> std::io::Result<usize> {
        let _guard = self.mutation_lock.lock().await;
        let mut map = self.load_unlocked().await?;
        let mut cleared = 0_usize;
        for path in live_paths {
            if let Some(entry) = map.get_mut(path) {
                if entry.missing_since_ms.take().is_some() {
                    cleared += 1;
                }
            }
        }
        if cleared > 0 {
            self.save_unlocked(&map).await?;
        }
        Ok(cleared)
    }

    /// Path of the persisted stamp resets still owed.
    fn pending_stamp_resets_file(&self) -> PathBuf { self.storage_dir.join(PENDING_STAMP_RESETS_FILE) }

    /// Stamp resets still owed after a failed clear save. The set is
    /// persisted beside the override store so a restart keeps the
    /// obligation: without it the first complete rebuild could prune
    /// a returning track from its old stamp. A missing file reads as
    /// no owed resets; an unreadable or torn file is an error, so no
    /// caller retires or prunes over an obligation it could not read.
    pub async fn load_pending_stamp_resets(&self) -> std::io::Result<HashSet<String>> {
        let path = self.pending_stamp_resets_file();
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => serde_json::from_str::<Vec<String>>(&content)
                .map(|paths| paths.into_iter().collect())
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(HashSet::new()),
            Err(err) => Err(err),
        }
    }

    async fn save_pending_stamp_resets_unlocked(&self, owed: &HashSet<String>) -> std::io::Result<()> {
        let path = self.pending_stamp_resets_file();
        if owed.is_empty() {
            return match tokio::fs::remove_file(&path).await {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            };
        }
        tokio::fs::create_dir_all(&self.storage_dir).await?;
        let mut paths: Vec<&String> = owed.iter().collect();
        paths.sort();
        let json = serde_json::to_string_pretty(&paths)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        write_file_atomic_owner_only(&path, json.as_bytes()).await
    }

    /// Persists the owed stamp resets under the mutation lock.
    pub async fn persist_pending_stamp_resets(&self, owed: &HashSet<String>) -> std::io::Result<()> {
        let _guard = self.mutation_lock.lock().await;
        self.save_pending_stamp_resets_unlocked(owed).await
    }

    /// Retires the persisted owed stamp resets under the mutation lock.
    pub async fn forget_pending_stamp_resets(&self) -> std::io::Result<()> {
        self.persist_pending_stamp_resets(&HashSet::new()).await
    }

    /// Prunes overrides of files that are gone: the first scan that
    /// misses a file stamps it, and a file missing for 30 days or
    /// longer loses its override. Its custom cover file stays
    /// until the post-publication sweep retires it. A file that
    /// is back clears its stamp. A path whose file still exists
    /// on disk counts as back: catalog absence alone (for example
    /// a removed scan directory) never stamps or prunes it.
    /// Returns the pruned count.
    pub async fn prune_orphans(&self, live_paths: &HashSet<String>, now_ms: i64) -> std::io::Result<usize> {
        // Probe file existence before taking the mutation lock:
        // a slow or network filesystem must not stall metadata
        // writes behind one blocking stat per override. A probe
        // races a file that appears or vanishes in between; the
        // next rebuild rechecks, and a stamp set from a stale
        // probe clears when the file shows as live or existing.
        let probe_map = self.load_unlocked().await?;
        // An owed reset from a failed clear save (possibly before a
        // restart) counts like a live path: its stamp clears here
        // instead of aging into a prune.
        let owed_resets = self.load_pending_stamp_resets().await?;
        let mut probed: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        for path in probe_map.keys() {
            if live_paths.contains(path) || owed_resets.contains(path) {
                continue;
            }
            // A lookup error (for example a directory without
            // search permission) proves nothing about the file:
            // keep the override and its stamp untouched. Only a
            // confirmed missing file starts or advances retention.
            if let Ok(exists) = tokio::fs::try_exists(Path::new(path)).await {
                probed.insert(path.clone(), exists);
            }
        }
        let _guard = self.mutation_lock.lock().await;
        let mut map = self.load_unlocked().await?;
        let mut changed = false;
        let mut pruned = 0_usize;
        let paths: Vec<String> = map.keys().cloned().collect();
        for path in paths {
            let Some(entry) = map.get_mut(&path) else { continue };
            if live_paths.contains(&path) || owed_resets.contains(&path) {
                if entry.missing_since_ms.take().is_some() {
                    changed = true;
                }
                continue;
            }
            match probed.get(&path) {
                Some(true) => {
                    if entry.missing_since_ms.take().is_some() {
                        changed = true;
                    }
                    continue;
                }
                Some(false) => {}
                None => continue,
            }
            match entry.missing_since_ms {
                None => {
                    entry.missing_since_ms = Some(now_ms);
                    changed = true;
                }
                Some(since) if now_ms.saturating_sub(since) >= ORPHAN_PRUNE_AGE_MS => {
                    map.remove(&path);
                    pruned += 1;
                    changed = true;
                }
                Some(_) => {}
            }
        }
        if changed {
            self.save_unlocked(&map).await?;
        }
        // Retire the owed resets this pass cleared. A failed retire
        // keeps the file, so the next prune clears the already-clear
        // stamps again instead of losing the obligation.
        if !owed_resets.is_empty() {
            let remaining: HashSet<String> = owed_resets
                .iter()
                .filter(|path| map.get(*path).is_some_and(|entry| entry.missing_since_ms.is_some()))
                .cloned()
                .collect();
            if remaining.len() != owed_resets.len() {
                if let Err(err) = self.save_pending_stamp_resets_unlocked(&remaining).await {
                    warn!(
                        "Failed to retire cleared stamp resets {}: {err}",
                        self.pending_stamp_resets_file().display()
                    );
                }
            }
        }
        Ok(pruned)
    }

    /// Stores one validated custom cover image.
    pub async fn store_cover(&self, file_name: &str, bytes: &[u8]) -> std::io::Result<()> {
        tokio::fs::create_dir_all(self.covers_dir()).await?;
        write_file_atomic(&self.cover_path(file_name), bytes).await
    }

    /// Removes one custom cover file; a missing file is no error.
    pub async fn delete_cover_file(&self, file_name: &str) -> bool {
        match tokio::fs::remove_file(self.cover_path(file_name)).await {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                warn!("Failed to delete custom cover {file_name}: {err}");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored() -> MusicMetadata {
        MusicMetadata {
            title: "Tag Title".to_string(),
            artist: "Tag Artist".to_string(),
            album_artist: Some("Tag Album Artist".to_string()),
            album: "Tag Album".to_string(),
            genre: Some("Rock".to_string()),
            genres: vec!["Rock".to_string()],
            year: Some(1999),
            track: Some(3),
            disc: Some(1),
            title_tagged: true,
            artist_tagged: true,
            album_artist_tagged: true,
            album_tagged: true,
            year_tagged: true,
            track_tagged: true,
            disc_tagged: true,
            ..MusicMetadata::default()
        }
    }

    fn derived() -> DerivedMusicNames {
        DerivedMusicNames {
            artist: "Folder Artist".to_string(),
            album_artist: None,
            album: "Folder Album".to_string(),
            title: "Folder Title".to_string(),
            track: Some(7),
            disc: None,
            year: Some(2001),
        }
    }

    #[test]
    fn validate_cover_bytes_rejects_a_signature_only_jpeg_and_accepts_a_real_jpeg() {
        assert_eq!(validate_cover_bytes(&[0xFF, 0xD8, 0xFF]), Err("invalid_cover_type"));
        assert_eq!(validate_cover_bytes(&[]), Err("invalid_cover_type"));
        let real_jpeg: &[u8] = include_bytes!("../../../../resources/maintenance.jpg");
        assert_eq!(validate_cover_bytes(real_jpeg), Ok("jpg"));
    }

    #[test]
    fn effective_album_artist_prefers_the_list_primary_over_the_scalar_fallback() {
        let mut stored = stored();
        stored.artist = "Singer".to_string();
        stored.album_artist = Some("Singer".to_string());
        stored.album_artists = vec!["Band A".to_string(), "Band B".to_string()];
        let effective = effective_metadata(&stored, &derived(), None);
        assert_eq!(effective.album_artist.as_deref(), Some("Band A"));
    }

    #[tokio::test]
    async fn store_round_trip_keeps_exact_values_and_clears_fields() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch {
            title: Some(Some("New Title".to_string())),
            genres: Some(Some(vec!["Jazz".to_string(), "Live".to_string()])),
            year: Some(Some(2010)),
            ..TrackMetadataPatch::default()
        };
        let stored_entry = store.apply("/music/a.mp3", &patch, 1000).await.expect("apply");
        let entry = stored_entry.expect("entry stored");
        assert_eq!(entry.title.as_deref(), Some("New Title"));
        assert_eq!(entry.genres, Some(vec!["Jazz".to_string(), "Live".to_string()]));
        assert_eq!(entry.year, Some(2010));
        assert_eq!(entry.updated_at_ms, 1000);

        let loaded = store.get("/music/a.mp3").await.expect("load").expect("present");
        assert_eq!(loaded, entry);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.overrides_file()).expect("file").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "owner-only store file");
        }

        let clear = TrackMetadataPatch { title: Some(None), ..TrackMetadataPatch::default() };
        let after_clear = store.apply("/music/a.mp3", &clear, 2000).await.expect("clear");
        let after_clear = after_clear.expect("genres and year remain");
        assert_eq!(after_clear.title, None);
        assert_eq!(after_clear.updated_at_ms, 2000);

        let clear_rest = TrackMetadataPatch { genres: Some(None), year: Some(None), ..TrackMetadataPatch::default() };
        let gone = store.apply("/music/a.mp3", &clear_rest, 3000).await.expect("clear all");
        assert_eq!(gone, None, "an entry without fields leaves the store");
        assert_eq!(store.get("/music/a.mp3").await.expect("load"), None);
    }

    #[test]
    fn override_wins_over_tag_and_derived_with_exact_sources() {
        let plain = effective_metadata(&stored(), &derived(), None);
        assert_eq!(plain.title.as_deref(), Some("Tag Title"));
        assert_eq!(plain.title_source, "tag");
        assert_eq!(plain.artist_source, "tag");
        assert_eq!(plain.album_artist_source, "tag");
        assert_eq!(plain.album_source, "tag");
        assert_eq!(plain.genres, vec!["Rock".to_string()]);
        assert_eq!(plain.genre_source, "tag");
        assert_eq!(plain.year, Some(1999));
        assert_eq!(plain.year_source, "tag");
        assert_eq!(plain.track, Some(3));
        assert_eq!(plain.track_source, "tag");
        assert_eq!(plain.disc, Some(1));
        assert_eq!(plain.disc_source, "tag");

        let override_ = TrackMetadataOverride {
            title: Some("Override Title".to_string()),
            genres: Some(vec!["Jazz".to_string()]),
            year: Some(2020),
            ..TrackMetadataOverride::default()
        };
        let effective = effective_metadata(&stored(), &derived(), Some(&override_));
        assert_eq!(effective.title.as_deref(), Some("Override Title"));
        assert_eq!(effective.title_source, "override");
        assert_eq!(effective.genres, vec!["Jazz".to_string()]);
        assert_eq!(effective.genre_source, "override");
        assert_eq!(effective.year, Some(2020));
        assert_eq!(effective.year_source, "override");
        assert_eq!(effective.artist.as_deref(), Some("Tag Artist"));
        assert_eq!(effective.artist_source, "tag");

        let mut metadata = stored();
        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.title, "Override Title");
        assert_eq!(metadata.genres, vec!["Jazz".to_string()]);
        assert_eq!(metadata.genre.as_deref(), Some("Jazz"));
        assert_eq!(metadata.year, Some(2020));
        assert_eq!(metadata.artist, "Tag Artist");
    }

    #[test]
    fn derived_values_report_the_derived_source() {
        let stored = MusicMetadata {
            title: "Folder Title".to_string(),
            artist: "Folder Artist".to_string(),
            album: "Folder Album".to_string(),
            track: Some(7),
            year: Some(2001),
            ..MusicMetadata::default()
        };
        let effective = effective_metadata(&stored, &derived(), None);
        assert_eq!(effective.title_source, "derived");
        assert_eq!(effective.artist_source, "derived");
        assert_eq!(effective.album_source, "derived");
        assert_eq!(effective.track_source, "derived");
        assert_eq!(effective.year_source, "derived");
        assert_eq!(effective.disc, None);
        assert_eq!(effective.disc_source, "derived");
        assert_eq!(effective.genres, Vec::<String>::new());
        assert_eq!(effective.genre_source, "derived");
    }

    #[tokio::test]
    async fn prune_stamps_missing_files_and_removes_them_after_30_days() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch { title: Some(Some("Gone".to_string())), ..TrackMetadataPatch::default() };
        store.apply("/music/gone.mp3", &patch, 0).await.expect("apply gone");
        store.apply("/music/live.mp3", &patch, 0).await.expect("apply live");
        let live: HashSet<String> = ["/music/live.mp3".to_string()].into_iter().collect();
        let day = 24 * 60 * 60 * 1000_i64;

        assert_eq!(store.prune_orphans(&live, 1000).await.expect("first prune"), 0);
        let stamped = store.get("/music/gone.mp3").await.expect("load").expect("kept");
        assert_eq!(stamped.missing_since_ms, Some(1000));

        assert_eq!(store.prune_orphans(&live, 1000 + 29 * day).await.expect("29 days"), 0);
        assert!(store.get("/music/gone.mp3").await.expect("load").is_some());

        assert_eq!(store.prune_orphans(&live, 1000 + 30 * day).await.expect("30 days"), 1);
        assert_eq!(store.get("/music/gone.mp3").await.expect("load"), None);
        assert!(store.get("/music/live.mp3").await.expect("load").is_some());
    }

    #[tokio::test]
    async fn prune_clears_the_stamp_when_the_file_returns() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch { title: Some(Some("Back".to_string())), ..TrackMetadataPatch::default() };
        store.apply("/music/back.mp3", &patch, 0).await.expect("apply");
        let empty: HashSet<String> = HashSet::new();
        store.prune_orphans(&empty, 5000).await.expect("prune stamps");
        let live: HashSet<String> = ["/music/back.mp3".to_string()].into_iter().collect();
        let day = 24 * 60 * 60 * 1000_i64;
        assert_eq!(store.prune_orphans(&live, 5000 + 40 * day).await.expect("prune live"), 0);
        let entry = store.get("/music/back.mp3").await.expect("load").expect("still stored");
        assert_eq!(entry.missing_since_ms, None);
    }

    #[tokio::test]
    async fn prune_keeps_an_override_whose_file_exists_outside_the_catalog() {
        let dir = tempfile::tempdir().expect("temp dir");
        let track_file = dir.path().join("Artist").join("Album").join("01 - Song.mp3");
        tokio::fs::create_dir_all(track_file.parent().expect("album dir")).await.expect("album dir creates");
        tokio::fs::write(&track_file, b"audio").await.expect("track file writes");
        let store = MusicOverrideStore::new(dir.path().join("storage"), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch { title: Some(Some("Kept".to_string())), ..TrackMetadataPatch::default() };
        let track_path = track_file.to_string_lossy().into_owned();
        store.apply(&track_path, &patch, 0).await.expect("apply");
        let empty: HashSet<String> = HashSet::new();
        let day = 24 * 60 * 60 * 1000_i64;

        assert_eq!(store.prune_orphans(&empty, 1000).await.expect("first prune"), 0);
        assert_eq!(store.prune_orphans(&empty, 1000 + 31 * day).await.expect("after retention"), 0);
        let entry = store.get(&track_path).await.expect("load").expect("override kept while its file exists");
        assert_eq!(entry.missing_since_ms, None);
    }

    #[tokio::test]
    async fn clear_live_stamps_clears_only_the_live_paths() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch { title: Some(Some("Stamped".to_string())), ..TrackMetadataPatch::default() };
        store.apply("/music/a.mp3", &patch, 0).await.expect("apply a");
        store.apply("/music/b.mp3", &patch, 0).await.expect("apply b");
        let empty: HashSet<String> = HashSet::new();
        store.prune_orphans(&empty, 1000).await.expect("prune stamps both");

        let live: HashSet<String> = ["/music/a.mp3".to_string()].into_iter().collect();
        assert_eq!(store.clear_live_stamps(&live).await.expect("clear live"), 1);
        assert_eq!(store.get("/music/a.mp3").await.expect("load a").expect("kept a").missing_since_ms, None);
        let other = store.get("/music/b.mp3").await.expect("load b").expect("kept b");
        assert_eq!(other.missing_since_ms, Some(1000), "a non-live path keeps its stamp");
        assert_eq!(store.clear_live_stamps(&live).await.expect("clear again"), 0);
    }

    #[tokio::test]
    async fn torn_pending_stamp_resets_fail_the_prune_and_stay_on_disk() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch { title: Some(Some("Back".to_string())), ..TrackMetadataPatch::default() };
        store.apply("/music/back.mp3", &patch, 0).await.expect("apply");
        let empty: HashSet<String> = HashSet::new();
        let day = 24 * 60 * 60 * 1000_i64;
        assert_eq!(store.prune_orphans(&empty, 1000).await.expect("stamp"), 0);
        let pending = dir.path().join(PENDING_STAMP_RESETS_FILE);
        std::fs::write(&pending, b"[\"/music/back.mp3\"").expect("torn pending file");

        assert_eq!(
            store.load_pending_stamp_resets().await.map_err(|err| err.kind()),
            Err(std::io::ErrorKind::InvalidData)
        );
        assert!(store.prune_orphans(&empty, 1000 + 31 * day).await.is_err(), "no prune over an unread obligation");
        assert!(store.get("/music/back.mp3").await.expect("load").is_some(), "the override survives");
        assert!(pending.exists(), "the unreadable obligation stays for a later read");
    }

    #[tokio::test]
    async fn persisted_stamp_reset_owed_survives_restart_and_blocks_the_prune() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch { title: Some(Some("Back".to_string())), ..TrackMetadataPatch::default() };
        store.apply("/music/back.mp3", &patch, 0).await.expect("apply");
        let empty: HashSet<String> = HashSet::new();
        let day = 24 * 60 * 60 * 1000_i64;
        assert_eq!(store.prune_orphans(&empty, 1000).await.expect("stamp"), 0);
        let owed: HashSet<String> = ["/music/back.mp3".to_string()].into_iter().collect();
        store.persist_pending_stamp_resets(&owed).await.expect("persist owed reset");

        // A fresh store over the same directory stands in for a restart:
        // the owed reset must still stop the prune from counting the
        // absence that started at the old stamp.
        let restarted = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        assert_eq!(restarted.load_pending_stamp_resets().await.expect("owed resets"), owed);
        assert_eq!(restarted.prune_orphans(&empty, 1000 + 31 * day).await.expect("prune after restart"), 0);
        let entry = restarted.get("/music/back.mp3").await.expect("load").expect("override kept");
        assert_eq!(entry.missing_since_ms, None, "the prune honors the owed reset instead of the old stamp");
        assert!(
            restarted.load_pending_stamp_resets().await.expect("owed resets").is_empty(),
            "the honored reset is retired"
        );
        assert_eq!(restarted.prune_orphans(&empty, 1000 + 31 * day).await.expect("stamp again"), 0);
        assert_eq!(
            restarted.get("/music/back.mp3").await.expect("load").expect("kept").missing_since_ms,
            Some(1000 + 31 * day),
            "a fresh absence stamps again from now"
        );
    }

    #[tokio::test]
    async fn failed_marker_write_does_not_commit_the_new_override_map() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let first = TrackMetadataPatch { title: Some(Some("First".to_string())), ..TrackMetadataPatch::default() };
        store.apply("/music/a.mp3", &first, 1).await.expect("first apply");
        // A directory at the marker path makes the marker write fail.
        let marker = dir.path().join(OVERRIDES_MARKER_FILE);
        tokio::fs::remove_file(&marker).await.expect("marker removed");
        tokio::fs::create_dir(&marker).await.expect("marker directory created");

        let second = TrackMetadataPatch { title: Some(Some("Second".to_string())), ..TrackMetadataPatch::default() };
        assert!(store.apply("/music/a.mp3", &second, 2).await.is_err(), "the marker failure is reported");
        let stored = store.get("/music/a.mp3").await.expect("load after failure").expect("first edit kept");
        assert_eq!(stored.title.as_deref(), Some("First"), "the failed save committed nothing");
    }

    #[tokio::test]
    async fn failed_first_save_leaves_no_marker_behind() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        // A directory at the store path makes the store commit fail.
        tokio::fs::create_dir(dir.path().join(OVERRIDES_FILE)).await.expect("store directory created");
        let mut map = BTreeMap::new();
        map.insert(
            "/music/a.mp3".to_string(),
            TrackMetadataOverride { title: Some("First".to_string()), ..TrackMetadataOverride::default() },
        );
        assert!(store.save_unlocked(&map).await.is_err(), "the failed commit is reported");
        assert!(!dir.path().join(OVERRIDES_MARKER_FILE).exists(), "a failed first save leaves no populated marker");
        tokio::fs::remove_dir(dir.path().join(OVERRIDES_FILE)).await.expect("store directory removed");
        assert!(
            load_music_overrides(dir.path()).await.expect("missing store loads empty").is_empty(),
            "strict loads keep reading the never-populated store as empty"
        );
    }

    #[tokio::test]
    async fn failed_marker_write_after_first_rename_keeps_the_new_store() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        // A directory at the marker path makes the marker write fail.
        let marker = dir.path().join(OVERRIDES_MARKER_FILE);
        tokio::fs::create_dir(&marker).await.expect("marker directory created");
        let mut map = BTreeMap::new();
        map.insert(
            "/music/a.mp3".to_string(),
            TrackMetadataOverride { title: Some("First".to_string()), ..TrackMetadataOverride::default() },
        );
        store.save_unlocked(&map).await.expect("first save keeps the store despite the marker failure");
        assert!(!marker.is_file(), "no marker file is written");
        let loaded = load_music_overrides(dir.path()).await.expect("strict load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["/music/a.mp3"].title.as_deref(), Some("First"));
        tokio::fs::remove_dir(&marker).await.expect("marker directory removed");
        store.save_unlocked(&map).await.expect("second save");
        assert!(marker.is_file(), "the next save writes the marker");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_preserves_overrides_behind_an_inaccessible_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let album_dir = dir.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.expect("album dir creates");
        let track_file = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_file, b"audio").await.expect("track file writes");
        let store = MusicOverrideStore::new(dir.path().join("storage"), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch { title: Some(Some("Kept".to_string())), ..TrackMetadataPatch::default() };
        let track_path = track_file.to_string_lossy().into_owned();
        store.apply(&track_path, &patch, 0).await.expect("apply");
        let empty: HashSet<String> = HashSet::new();
        let day = 24 * 60 * 60 * 1000_i64;

        std::fs::set_permissions(&album_dir, std::fs::Permissions::from_mode(0o000)).expect("album dir locked");
        let locked_prune = store.prune_orphans(&empty, 1000 + 31 * day).await;
        std::fs::set_permissions(&album_dir, std::fs::Permissions::from_mode(0o755)).expect("album dir restored");
        assert_eq!(locked_prune.expect("locked prune"), 0, "an inaccessible file must not be pruned");
        let entry = store.get(&track_path).await.expect("load").expect("override kept while inaccessible");
        assert_eq!(entry.missing_since_ms, None, "an inaccessible file must not be stamped missing");

        assert_eq!(store.prune_orphans(&empty, 1000 + 31 * day).await.expect("accessible prune"), 0);
        let entry = store.get(&track_path).await.expect("load").expect("kept");
        assert_eq!(entry.missing_since_ms, None, "an existing file is never stamped missing");
    }

    #[tokio::test]
    async fn strict_override_load_rejects_an_unreadable_store() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(load_music_overrides(dir.path()).await.expect("missing store loads empty").is_empty());
        tokio::fs::write(dir.path().join(OVERRIDES_FILE), "not json").await.expect("corrupt store writes");
        assert!(load_music_overrides(dir.path()).await.is_err(), "a corrupt store must not read as empty");
    }

    #[tokio::test]
    async fn bulk_renumber_assigns_track_numbers_by_file_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let paths = vec![
            "/music/album/03 - Third.mp3".to_string(),
            "/music/album/01 - First.mp3".to_string(),
            "/music/album/02 - Second.mp3".to_string(),
        ];
        assert_eq!(
            renumber_by_filename(&paths),
            vec![
                ("/music/album/01 - First.mp3".to_string(), 1),
                ("/music/album/02 - Second.mp3".to_string(), 2),
                ("/music/album/03 - Third.mp3".to_string(), 3),
            ]
        );
        store.apply_bulk(&paths, &TrackMetadataPatch::default(), true, 7000).await.expect("bulk");
        assert_eq!(store.get("/music/album/01 - First.mp3").await.expect("load").expect("one").track, Some(1));
        assert_eq!(store.get("/music/album/02 - Second.mp3").await.expect("load").expect("two").track, Some(2));
        assert_eq!(store.get("/music/album/03 - Third.mp3").await.expect("load").expect("three").track, Some(3));
    }

    #[test]
    fn validation_returns_the_exact_error_codes() {
        assert_eq!(validate_year(999), Err("invalid_year"));
        assert_eq!(validate_year(1000), Ok(()));
        assert_eq!(validate_year(9999), Ok(()));
        assert_eq!(validate_year(10_000), Err("invalid_year"));
        assert_eq!(validate_track_or_disc("track", 0), Err("invalid_track"));
        assert_eq!(validate_track_or_disc("disc", 0), Err("invalid_disc"));
        assert_eq!(validate_track_or_disc("track", 1), Ok(()));
        assert_eq!(sanitize_text("  ", MAX_TEXT_CHARS), Err("invalid_value"));
        assert_eq!(sanitize_text(&"x".repeat(501), MAX_TEXT_CHARS), Err("field_too_long"));
        assert_eq!(sanitize_text("  Jazz  ", MAX_TEXT_CHARS), Ok("Jazz".to_string()));
        assert_eq!(sanitize_genres(&[String::new()]), Err("invalid_genre"));
        assert_eq!(sanitize_genres(&vec!["Jazz".to_string(); 21]), Err("too_many_genres"));
        assert_eq!(
            sanitize_genres(&["Jazz".to_string(), "jazz".to_string(), "Live".to_string()]),
            Ok(vec!["Jazz".to_string(), "Live".to_string()])
        );
        assert_eq!(validate_cover_bytes(b"not an image"), Err("invalid_cover_type"));
        assert_eq!(
            validate_cover_bytes(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0xFF, 0xD9]),
            Ok("jpg")
        );
        let oversized = vec![0_u8; MAX_COVER_BYTES + 1];
        assert_eq!(validate_cover_bytes(&oversized), Err("cover_too_large"));
    }

    #[test]
    fn override_clears_stale_musicbrainz_ids_and_sort_tags() {
        let mut metadata = stored();
        metadata.title_sort = Some("Old Title Sort".to_string());
        metadata.artist_sort = Some("Old Artist Sort".to_string());
        metadata.album_sort = Some("Old Album Sort".to_string());
        metadata.album_artist_sort = Some("Old Album Artist Sort".to_string());
        metadata.mb_album_id = Some("mb-album-1".to_string());
        metadata.mb_artist_id = Some("mb-artist-1".to_string());
        metadata.mb_album_artist_id = Some("mb-album-artist-1".to_string());
        metadata.mb_release_group_id = Some("mb-release-group-1".to_string());
        let override_ = TrackMetadataOverride {
            title: Some("New Title".to_string()),
            artist: Some("New Artist".to_string()),
            album_artist: Some("New Album Artist".to_string()),
            album: Some("New Album".to_string()),
            ..Default::default()
        };
        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.title, "New Title");
        assert_eq!(metadata.artist, "New Artist");
        assert_eq!(metadata.album_artist.as_deref(), Some("New Album Artist"));
        assert_eq!(metadata.album, "New Album");
        assert_eq!(metadata.artists, vec!["New Artist".to_string()]);
        assert_eq!(metadata.album_artists, vec!["New Album Artist".to_string()]);
        assert_eq!(metadata.mb_artist_id, None);
        assert_eq!(metadata.mb_album_artist_id, None);
        assert_eq!(metadata.mb_album_id, None);
        assert_eq!(metadata.mb_release_group_id, None);
        assert_eq!(metadata.title_sort, None);
        assert_eq!(metadata.artist_sort, None);
        assert_eq!(metadata.album_sort, None);
        assert_eq!(metadata.album_artist_sort, None);
        assert_eq!(metadata.genre.as_deref(), Some("Rock"));
    }

    #[test]
    fn override_of_album_artist_clears_stale_musicbrainz_album_ids() {
        let mut metadata = stored();
        metadata.mb_album_id = Some("mb-album-1".to_string());
        metadata.mb_release_group_id = Some("mb-release-group-1".to_string());
        let override_ =
            TrackMetadataOverride { album_artist: Some("New Album Artist".to_string()), ..Default::default() };
        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.album_artist.as_deref(), Some("New Album Artist"));
        assert_eq!(metadata.mb_album_id, None);
        assert_eq!(metadata.mb_release_group_id, None);
    }

    #[test]
    fn override_of_artist_without_album_artist_clears_stale_musicbrainz_album_ids() {
        let mut metadata = stored();
        metadata.album_artist = None;
        metadata.album_artists = Vec::new();
        metadata.mb_album_id = Some("mb-album-1".to_string());
        metadata.mb_release_group_id = Some("mb-release-group-1".to_string());
        let override_ = TrackMetadataOverride { artist: Some("New Artist".to_string()), ..Default::default() };
        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.artist, "New Artist");
        assert_eq!(metadata.mb_album_id, None);
        assert_eq!(metadata.mb_release_group_id, None);
    }

    #[test]
    fn override_of_artist_with_album_artist_keeps_musicbrainz_album_ids() {
        let mut metadata = stored();
        metadata.mb_album_id = Some("mb-album-1".to_string());
        metadata.mb_release_group_id = Some("mb-release-group-1".to_string());
        let override_ = TrackMetadataOverride { artist: Some("New Artist".to_string()), ..Default::default() };
        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.artist, "New Artist");
        assert_eq!(metadata.mb_album_id.as_deref(), Some("mb-album-1"));
        assert_eq!(metadata.mb_release_group_id.as_deref(), Some("mb-release-group-1"));
    }

    #[tokio::test]
    async fn set_cover_files_replaces_extension_and_removes_superseded_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        store
            .set_cover_files(&[("/music/a.mp3".to_string(), "a.png".to_string())], b"png-bytes", 1000)
            .await
            .expect("set png");
        assert_eq!(tokio::fs::read(store.cover_path("a.png")).await.expect("png bytes"), b"png-bytes");
        store
            .set_cover_files(&[("/music/a.mp3".to_string(), "a.jpg".to_string())], b"jpg-bytes", 2000)
            .await
            .expect("set jpg");
        let entry = store.get("/music/a.mp3").await.expect("load").expect("entry stored");
        assert_eq!(entry.cover_file.as_deref(), Some("a.jpg"));
        assert_eq!(tokio::fs::read(store.cover_path("a.jpg")).await.expect("jpg bytes"), b"jpg-bytes");
        assert!(store.cover_path("a.png").exists(), "superseded png stays until the sweep");
        assert_eq!(store.sweep_unreferenced_cover_files(&HashSet::new()).await.expect("sweep"), 1);
        assert!(!store.cover_path("a.png").exists(), "superseded png removed by the sweep");
    }

    #[tokio::test]
    async fn set_cover_files_failure_leaves_written_files_for_the_sweep() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        tokio::fs::create_dir_all(store.covers_dir()).await.expect("covers dir");
        // A directory at the second cover path makes its atomic
        // rename fail after the first cover file already landed.
        tokio::fs::create_dir_all(store.covers_dir().join("bad.png")).await.expect("blocking dir");
        let assignments = vec![
            ("/music/a.mp3".to_string(), "ok.png".to_string()),
            ("/music/b.mp3".to_string(), "bad.png".to_string()),
        ];
        let result = store.set_cover_files(&assignments, b"cover-bytes", 1000).await;
        assert!(result.is_err(), "the blocked second write fails the call");
        assert!(store.cover_path("ok.png").exists(), "the written first file waits for the sweep");
        assert_eq!(store.sweep_unreferenced_cover_files(&HashSet::new()).await.expect("sweep"), 1);
        assert!(!store.cover_path("ok.png").exists(), "the sweep removes the orphaned first file");
        assert!(store.get("/music/a.mp3").await.expect("load").is_none(), "nothing commits");
        assert!(store.get("/music/b.mp3").await.expect("load").is_none(), "nothing commits");
    }

    #[tokio::test]
    async fn clear_cover_files_keeps_file_referenced_by_another_entry() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let assignments = vec![
            ("/music/a.mp3".to_string(), "shared.png".to_string()),
            ("/music/b.mp3".to_string(), "shared.png".to_string()),
        ];
        store.set_cover_files(&assignments, b"shared-bytes", 1000).await.expect("set shared");
        assert!(store.cover_path("shared.png").exists());

        let updated = store.clear_cover_files(&["/music/a.mp3".to_string()], 2000).await.expect("clear a");
        assert_eq!(updated, 1);
        assert!(store.cover_path("shared.png").exists(), "file still referenced by b stays");
        let kept = store.get("/music/b.mp3").await.expect("load").expect("b entry stays");
        assert_eq!(kept.cover_file.as_deref(), Some("shared.png"));

        let updated = store.clear_cover_files(&["/music/b.mp3".to_string()], 3000).await.expect("clear b");
        assert_eq!(updated, 1);
        assert!(store.cover_path("shared.png").exists(), "last reference gone waits for the sweep");
        assert_eq!(store.sweep_unreferenced_cover_files(&HashSet::new()).await.expect("sweep"), 1);
        assert!(!store.cover_path("shared.png").exists(), "the sweep removes the file");
    }

    #[tokio::test]
    async fn apply_clearing_the_cover_defers_its_file_until_the_sweep() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        store
            .set_cover_files(&[("/music/a.mp3".to_string(), "a.png".to_string())], b"png-bytes", 1000)
            .await
            .expect("set png");
        assert!(store.cover_path("a.png").exists());
        let clear = TrackMetadataPatch { cover_file: Some(None), ..Default::default() };
        let stored = store.apply("/music/a.mp3", &clear, 2000).await.expect("clear via apply");
        assert!(stored.is_none_or(|entry| entry.cover_file.is_none()));
        assert!(store.cover_path("a.png").exists(), "apply keeps the superseded file for the sweep");
        assert_eq!(store.sweep_unreferenced_cover_files(&HashSet::new()).await.expect("sweep"), 1);
        assert!(!store.cover_path("a.png").exists(), "the sweep removed the superseded cover file");
    }

    #[tokio::test]
    async fn cover_file_survives_until_the_sweep_after_publication() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        store
            .set_cover_files(&[("/music/a.mp3".to_string(), "a.png".to_string())], b"png-bytes", 1000)
            .await
            .expect("set png");
        // A published snapshot still references the file: clearing
        // the override must not delete it underneath that snapshot.
        store.clear_cover_files(&["/music/a.mp3".to_string()], 2000).await.expect("clear png");
        assert!(store.cover_path("a.png").exists(), "the file stays while a snapshot may reference it");

        let published: HashSet<String> = ["a.png".to_string()].into_iter().collect();
        assert_eq!(store.sweep_unreferenced_cover_files(&published).await.expect("sweep keeps"), 0);
        assert!(store.cover_path("a.png").exists(), "the sweep keeps a published reference");

        let published: HashSet<String> = HashSet::new();
        assert_eq!(store.sweep_unreferenced_cover_files(&published).await.expect("sweep removes"), 1);
        assert!(!store.cover_path("a.png").exists(), "the sweep removes an unreferenced file");
    }

    #[tokio::test]
    async fn concurrent_set_and_clear_cover_keep_reference_and_file_in_agreement() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let path = "/music/a.mp3".to_string();
        for round in 0..10_i64 {
            let setter = store.clone();
            let clearer = store.clone();
            let set_path = path.clone();
            let clear_path = path.clone();
            let (set_result, clear_result) = tokio::join!(
                async move {
                    setter.set_cover_files(&[(set_path, "a.png".to_string())], b"round-bytes", 1000 + round).await
                },
                async move { clearer.clear_cover_files(std::slice::from_ref(&clear_path), 2000 + round).await },
            );
            set_result.expect("set commits");
            clear_result.expect("clear commits");
            let entry = store.get(&path).await.expect("load");
            let referenced = entry.as_ref().and_then(|entry| entry.cover_file.as_deref()) == Some("a.png");
            if referenced {
                assert_eq!(tokio::fs::read(store.cover_path("a.png")).await.expect("bytes"), b"round-bytes");
            }
            store.sweep_unreferenced_cover_files(&HashSet::new()).await.expect("sweep");
            let entry = store.get(&path).await.expect("load");
            let referenced = entry.as_ref().and_then(|entry| entry.cover_file.as_deref()) == Some("a.png");
            let file_exists = store.cover_path("a.png").exists();
            assert_eq!(referenced, file_exists, "round {round}: override reference and cover file agree");
        }
    }

    #[test]
    fn override_of_artist_with_inferred_album_artist_updates_album_credit_and_clears_mb_ids() {
        let mut metadata = MusicMetadata {
            title: "Canim".to_string(),
            artist: "Unknown Artist".to_string(),
            album_artist: Some("Unknown Artist".to_string()),
            album: "Dario Moreno".to_string(),
            artists: vec!["Unknown Artist".to_string()],
            album_artists: vec!["Unknown Artist".to_string()],
            album_artist_sort: Some("Unknown Sort".to_string()),
            mb_album_id: Some("mb-album-1".to_string()),
            mb_release_group_id: Some("mb-release-group-1".to_string()),
            ..MusicMetadata::default()
        };
        let derived = DerivedMusicNames {
            artist: "Unknown Artist".to_string(),
            album_artist: None,
            album: "Dario Moreno".to_string(),
            title: "Canim".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let override_ = TrackMetadataOverride { artist: Some("Dario Moreno".to_string()), ..Default::default() };

        let effective = effective_metadata(&metadata, &derived, Some(&override_));
        assert_eq!(effective.artist.as_deref(), Some("Dario Moreno"));
        assert_eq!(effective.album_artist.as_deref(), Some("Dario Moreno"));
        assert_eq!(effective.album_artist_source, "override");

        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.artist, "Dario Moreno");
        assert_eq!(metadata.album_artist.as_deref(), Some("Dario Moreno"));
        assert_eq!(metadata.album_artists, vec!["Dario Moreno".to_string()]);
        assert_eq!(metadata.album_artist_sort, None);
        assert_eq!(metadata.mb_album_id, None);
        assert_eq!(metadata.mb_release_group_id, None);
    }

    #[test]
    fn override_of_artist_with_explicit_mb_album_artist_id_keeps_album_credit() {
        let mut metadata = MusicMetadata {
            title: "Song".to_string(),
            artist: "Miles Davis".to_string(),
            album_artist: Some("Miles Davis".to_string()),
            album: "Kind of Blue".to_string(),
            artists: vec!["Miles Davis".to_string()],
            album_artists: vec!["Miles Davis".to_string()],
            mb_album_artist_id: Some("mb-aa-1".to_string()),
            mb_album_id: Some("mb-album-1".to_string()),
            mb_release_group_id: Some("mb-rg-1".to_string()),
            ..MusicMetadata::default()
        };
        let override_ = TrackMetadataOverride { artist: Some("Miles Davis Quartet".to_string()), ..Default::default() };
        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.artist, "Miles Davis Quartet");
        assert_eq!(metadata.album_artist.as_deref(), Some("Miles Davis"));
        assert_eq!(metadata.mb_album_id.as_deref(), Some("mb-album-1"));
        assert_eq!(metadata.mb_release_group_id.as_deref(), Some("mb-rg-1"));
    }

    #[test]
    fn pattern_derived_album_artist_reports_derived_source() {
        let metadata = MusicMetadata {
            title: "Song".to_string(),
            artist: "Track Artist".to_string(),
            album_artist: Some("Various Artists".to_string()),
            album: "Soundtrack".to_string(),
            artists: vec!["Track Artist".to_string()],
            album_artists: vec!["Various Artists".to_string()],
            ..MusicMetadata::default()
        };
        let derived = DerivedMusicNames {
            artist: "Track Artist".to_string(),
            album_artist: Some("Various Artists".to_string()),
            album: "Soundtrack".to_string(),
            title: "Song".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let effective = effective_metadata(&metadata, &derived, None);
        assert_eq!(effective.album_artist.as_deref(), Some("Various Artists"));
        assert_eq!(effective.album_artist_source, "derived");
    }

    #[test]
    fn override_of_artist_with_explicit_same_name_album_artist_keeps_album_credit() {
        let mut metadata = MusicMetadata {
            title: "So What".to_string(),
            artist: "Miles Davis".to_string(),
            album_artist: Some("Miles Davis".to_string()),
            album: "Kind of Blue".to_string(),
            source: crate::library::metadata::MetadataSource::EmbeddedTags,
            artists: vec!["Miles Davis".to_string()],
            album_artists: vec!["Miles Davis".to_string()],
            album_artist_sort: Some("Davis, Miles".to_string()),
            mb_album_id: Some("mb-album-1".to_string()),
            mb_release_group_id: Some("mb-rg-1".to_string()),
            artist_tagged: true,
            album_artist_tagged: true,
            ..MusicMetadata::default()
        };
        let derived = DerivedMusicNames {
            artist: "Other Artist".to_string(),
            album_artist: None,
            album: "Kind of Blue".to_string(),
            title: "So What".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let override_ = TrackMetadataOverride { artist: Some("Miles Davis Quartet".to_string()), ..Default::default() };

        let effective = effective_metadata(&metadata, &derived, Some(&override_));
        assert_eq!(effective.artist.as_deref(), Some("Miles Davis Quartet"));
        assert_eq!(effective.album_artist.as_deref(), Some("Miles Davis"));
        assert_eq!(effective.album_artist_source, "tag");

        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.artist, "Miles Davis Quartet");
        assert_eq!(metadata.album_artist.as_deref(), Some("Miles Davis"));
        assert_eq!(metadata.album_artists, vec!["Miles Davis".to_string()]);
        assert_eq!(metadata.album_artist_sort.as_deref(), Some("Davis, Miles"));
        assert_eq!(metadata.mb_album_id.as_deref(), Some("mb-album-1"));
        assert_eq!(metadata.mb_release_group_id.as_deref(), Some("mb-rg-1"));
    }

    #[test]
    fn override_of_artist_keeps_tagged_album_credit_when_derived_names_match() {
        let mut metadata = MusicMetadata {
            title: "So What".to_string(),
            artist: "Dario Moreno".to_string(),
            album_artist: Some("Dario Moreno".to_string()),
            album: "Kind of Blue".to_string(),
            source: crate::library::metadata::MetadataSource::EmbeddedTags,
            artists: vec!["Dario Moreno".to_string()],
            album_artists: vec!["Dario Moreno".to_string()],
            album_artist_sort: Some("Moreno, Dario".to_string()),
            mb_album_id: Some("mb-album-1".to_string()),
            mb_release_group_id: Some("mb-rg-1".to_string()),
            artist_tagged: true,
            album_artist_tagged: true,
            ..MusicMetadata::default()
        };
        let derived = DerivedMusicNames {
            artist: "Dario Moreno".to_string(),
            album_artist: Some("Dario Moreno".to_string()),
            album: "Kind of Blue".to_string(),
            title: "So What".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let override_ =
            TrackMetadataOverride { artist: Some("Dario Moreno Quartet".to_string()), ..Default::default() };

        let effective = effective_metadata(&metadata, &derived, Some(&override_));
        assert_eq!(effective.artist.as_deref(), Some("Dario Moreno Quartet"));
        assert_eq!(effective.album_artist.as_deref(), Some("Dario Moreno"));
        assert_eq!(effective.album_artist_source, "tag");

        apply_override_to_metadata_with_derived(&mut metadata, &override_, Some(&derived));
        assert_eq!(metadata.artist, "Dario Moreno Quartet");
        assert_eq!(metadata.album_artist.as_deref(), Some("Dario Moreno"));
        assert_eq!(metadata.album_artists, vec!["Dario Moreno".to_string()]);
        assert_eq!(metadata.album_artist_sort.as_deref(), Some("Moreno, Dario"));
        assert_eq!(metadata.mb_album_id.as_deref(), Some("mb-album-1"));
        assert_eq!(metadata.mb_release_group_id.as_deref(), Some("mb-rg-1"));
    }

    #[test]
    fn override_with_unchanged_values_keeps_musicbrainz_ids_and_sort_tags() {
        let mut metadata = MusicMetadata {
            title: "So What".to_string(),
            artist: "Miles Davis".to_string(),
            album_artist: Some("Miles Davis".to_string()),
            album: "Kind of Blue".to_string(),
            source: crate::library::metadata::MetadataSource::FilenameParsed,
            artists: vec!["Miles Davis".to_string()],
            album_artists: vec!["Miles Davis".to_string()],
            title_sort: Some("So What Sort".to_string()),
            artist_sort: Some("Davis, Miles".to_string()),
            album_sort: Some("Kind of Blue Sort".to_string()),
            album_artist_sort: Some("Davis, Miles".to_string()),
            mb_artist_id: Some("mb-artist-1".to_string()),
            mb_album_id: Some("mb-album-1".to_string()),
            mb_release_group_id: Some("mb-rg-1".to_string()),
            ..MusicMetadata::default()
        };
        let override_ = TrackMetadataOverride {
            title: Some("So What".to_string()),
            artist: Some("Miles Davis".to_string()),
            album: Some("Kind of Blue".to_string()),
            ..Default::default()
        };
        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.title_sort.as_deref(), Some("So What Sort"));
        assert_eq!(metadata.artist_sort.as_deref(), Some("Davis, Miles"));
        assert_eq!(metadata.album_sort.as_deref(), Some("Kind of Blue Sort"));
        assert_eq!(metadata.album_artist_sort.as_deref(), Some("Davis, Miles"));
        assert_eq!(metadata.mb_artist_id.as_deref(), Some("mb-artist-1"));
        assert_eq!(metadata.mb_album_id.as_deref(), Some("mb-album-1"));
        assert_eq!(metadata.mb_release_group_id.as_deref(), Some("mb-rg-1"));
    }

    #[test]
    fn override_of_artist_with_derived_artist_updates_inferred_album_artist() {
        let mut metadata = MusicMetadata {
            title: "Canim".to_string(),
            artist: "Dario Moreno".to_string(),
            album_artist: Some("Dario Moreno".to_string()),
            album: "Greatest Hits".to_string(),
            source: crate::library::metadata::MetadataSource::FilenameParsed,
            artists: vec!["Dario Moreno".to_string()],
            album_artists: vec!["Dario Moreno".to_string()],
            ..MusicMetadata::default()
        };
        let override_ =
            TrackMetadataOverride { artist: Some("Dario Moreno Orchestra".to_string()), ..Default::default() };
        apply_override_to_metadata(&mut metadata, &override_);
        assert_eq!(metadata.artist, "Dario Moreno Orchestra");
        assert_eq!(metadata.album_artist.as_deref(), Some("Dario Moreno Orchestra"));
        assert_eq!(metadata.album_artists, vec!["Dario Moreno Orchestra".to_string()]);
    }

    #[test]
    fn explicit_album_artist_tag_matching_the_path_stays_when_artist_is_overridden() {
        // Explicit artist and album-artist tags happen to equal the
        // path-derived names. Provenance, not the text match, decides:
        // an artist-only override keeps the explicit album credit.
        let metadata = MusicMetadata {
            title: "Tag Title".to_string(),
            artist: "Folder Artist".to_string(),
            album_artist: Some("Folder Artist".to_string()),
            album: "Folder Album".to_string(),
            source: crate::library::metadata::MetadataSource::EmbeddedTags,
            artists: vec!["Folder Artist".to_string()],
            album_artists: vec!["Folder Artist".to_string()],
            artist_tagged: true,
            album_artist_tagged: true,
            album_artist_sort: Some("Folder Sort".to_string()),
            mb_album_id: Some("mb-album-1".to_string()),
            mb_release_group_id: Some("mb-release-group-1".to_string()),
            ..MusicMetadata::default()
        };
        let derived = DerivedMusicNames {
            artist: "Folder Artist".to_string(),
            album_artist: None,
            album: "Folder Album".to_string(),
            title: "Folder Title".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let override_ = TrackMetadataOverride { artist: Some("New Artist".to_string()), ..Default::default() };

        let effective = effective_metadata(&metadata, &derived, Some(&override_));
        assert_eq!(effective.artist.as_deref(), Some("New Artist"));
        assert_eq!(effective.album_artist.as_deref(), Some("Folder Artist"));
        assert_eq!(effective.album_artist_source, "tag");

        let mut applied = metadata.clone();
        apply_override_to_metadata_with_derived(&mut applied, &override_, Some(&derived));
        assert_eq!(applied.artist, "New Artist");
        assert_eq!(applied.album_artist.as_deref(), Some("Folder Artist"));
        assert_eq!(applied.album_artists, vec!["Folder Artist".to_string()]);
        assert_eq!(applied.mb_album_id.as_deref(), Some("mb-album-1"));
        assert_eq!(applied.mb_release_group_id.as_deref(), Some("mb-release-group-1"));
    }

    #[test]
    fn artist_override_follows_path_derived_album_artist_when_only_another_tag_exists() {
        // Title-only tag: the scan stores the folder artist and
        // album artist but marks the file EmbeddedTags. The stored
        // artist equals the path-derived artist, so the album
        // artist counts as inferred from the path.
        let metadata = MusicMetadata {
            title: "Tag Title".to_string(),
            artist: "Folder Artist".to_string(),
            album_artist: Some("Folder Artist".to_string()),
            album: "Folder Album".to_string(),
            source: crate::library::metadata::MetadataSource::EmbeddedTags,
            artists: vec!["Folder Artist".to_string()],
            album_artists: vec!["Folder Artist".to_string()],
            mb_album_id: Some("mb-album-1".to_string()),
            mb_release_group_id: Some("mb-rg-1".to_string()),
            ..MusicMetadata::default()
        };
        let derived = DerivedMusicNames {
            artist: "Folder Artist".to_string(),
            album_artist: None,
            album: "Folder Album".to_string(),
            title: "Folder Title".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let override_ = TrackMetadataOverride { artist: Some("New Artist".to_string()), ..Default::default() };

        let effective = effective_metadata(&metadata, &derived, Some(&override_));
        assert_eq!(effective.artist.as_deref(), Some("New Artist"));
        assert_eq!(effective.album_artist.as_deref(), Some("New Artist"));
        assert_eq!(effective.album_artist_source, "override");

        let mut applied = metadata.clone();
        apply_override_to_metadata_with_derived(&mut applied, &override_, Some(&derived));
        assert_eq!(applied.artist, "New Artist");
        assert_eq!(applied.album_artist.as_deref(), Some("New Artist"));
        assert_eq!(applied.album_artists, vec!["New Artist".to_string()]);
        assert_eq!(applied.mb_album_id, None);
        assert_eq!(applied.mb_release_group_id, None);

        // Explicit artist tags differ from the derived names, so
        // the album credit stays with the tag value.
        let mut explicit = metadata.clone();
        explicit.artist = "Tag Artist".to_string();
        explicit.artists = vec!["Tag Artist".to_string()];
        explicit.album_artist = Some("Tag Artist".to_string());
        explicit.album_artists = vec!["Tag Artist".to_string()];
        let explicit_effective = effective_metadata(&explicit, &derived, Some(&override_));
        assert_eq!(explicit_effective.album_artist.as_deref(), Some("Tag Artist"));
        apply_override_to_metadata_with_derived(&mut explicit, &override_, Some(&derived));
        assert_eq!(explicit.artist, "New Artist");
        assert_eq!(explicit.album_artist.as_deref(), Some("Tag Artist"));
    }

    #[tokio::test]
    async fn read_only_helpers_need_no_lock_and_sanitize_cover_names() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(load_music_overrides_best_effort(dir.path()).await.is_empty());
        assert_eq!(
            music_override_cover_path(dir.path(), "../evil.png"),
            dir.path().join("music_covers").join("evil.png")
        );
    }

    #[test]
    fn folder_resolved_artist_override_also_moves_the_untagged_album_artist() {
        // The folder resolution set both credits without tags and
        // another tag (the title) marks the source embedded, so
        // the stored artist matches no path-derived artist.
        let mut metadata = stored();
        metadata.title = "Song".to_string();
        metadata.artist = "Dario Moreno".to_string();
        metadata.artists = vec!["Dario Moreno".to_string()];
        metadata.album_artist = Some("Dario Moreno".to_string());
        metadata.album_artists = vec!["Dario Moreno".to_string()];
        metadata.artist_tagged = false;
        metadata.album_artist_tagged = false;
        metadata.mb_artist_id = None;
        metadata.mb_album_artist_id = None;
        metadata.source = MetadataSource::EmbeddedTags;
        let derived = DerivedMusicNames {
            artist: UNKNOWN_ARTIST.to_string(),
            album_artist: None,
            album: "DarioMoreno".to_string(),
            title: "Song".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let override_ = TrackMetadataOverride { artist: Some("X".to_string()), ..Default::default() };
        apply_override_to_metadata_with_derived(&mut metadata, &override_, Some(&derived));
        assert_eq!(metadata.artist, "X");
        assert_eq!(metadata.album_artist.as_deref(), Some("X"));
        assert_eq!(metadata.album_artists, vec!["X".to_string()]);
    }

    #[test]
    fn apply_override_to_entry_borrows_without_an_override() {
        let entry = MetadataCacheEntry {
            uuid: "uuid-1".to_string(),
            file_path: "/music/a.mp3".to_string(),
            file_size: 1,
            file_modified: 1,
            metadata: MediaMetadata::Music(stored()),
            thumbnail_hash: None,
            thumbnail_mtime: None,
        };
        let resolved = apply_override_to_entry(&entry, None);
        assert!(matches!(resolved, std::borrow::Cow::Borrowed(_)), "no override means no clone");
        let override_ = TrackMetadataOverride { artist: Some("New".to_string()), ..Default::default() };
        let resolved = apply_override_to_entry(&entry, Some(&override_));
        assert!(matches!(resolved, std::borrow::Cow::Owned(_)), "an override clones to apply");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn set_cover_files_removes_new_files_when_the_commit_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        tokio::fs::create_dir_all(store.covers_dir()).await.expect("covers dir");
        let root = dir.path().to_path_buf();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).expect("read-only root");
        let result =
            store.set_cover_files(&[("/music/a.mp3".to_string(), "new.jpg".to_string())], b"jpg-bytes", 1000).await;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).expect("restore root");
        assert!(result.is_err(), "the commit must fail on a read-only store dir");
        assert!(!store.cover_path("new.jpg").exists(), "the uncommitted cover file is removed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn set_cover_files_preserves_preexisting_file_when_the_commit_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("temp dir");
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        store
            .set_cover_files(&[("/music/a.mp3".to_string(), "a.png".to_string())], b"png-bytes", 1000)
            .await
            .expect("set png");
        store.clear_cover_files(&["/music/a.mp3".to_string()], 2000).await.expect("clear png");
        assert!(store.cover_path("a.png").exists(), "the cleared cover file waits for the sweep");

        let root = dir.path().to_path_buf();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).expect("read-only root");
        let result =
            store.set_cover_files(&[("/music/a.mp3".to_string(), "a.png".to_string())], b"png-bytes", 3000).await;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).expect("restore root");
        assert!(result.is_err(), "the commit must fail on a read-only store dir");
        assert!(
            store.cover_path("a.png").exists(),
            "a cover file that existed before the attempt survives a failed commit"
        );
    }

    #[tokio::test]
    async fn strict_load_fails_when_the_overrides_file_is_lost_after_the_store_was_populated() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(
            load_music_overrides(dir.path()).await.expect("first use reads as empty").is_empty(),
            "a store that never existed reads as empty"
        );
        let store = MusicOverrideStore::new(dir.path().to_path_buf(), Arc::new(Mutex::new(())));
        let patch = TrackMetadataPatch { title: Some(Some("New Title".to_string())), ..Default::default() };
        store.apply("/music/a.mp3", &patch, 1000).await.expect("apply");
        assert_eq!(load_music_overrides(dir.path()).await.expect("load").len(), 1);

        tokio::fs::remove_file(store.overrides_file()).await.expect("remove overrides file");
        assert!(
            load_music_overrides(dir.path()).await.is_err(),
            "a populated store whose file is gone must fail strict loads instead of reading as empty"
        );
        assert!(store.load().await.is_err(), "the store load fails closed as well");
        assert!(
            load_music_overrides_best_effort(dir.path()).await.is_empty(),
            "the best-effort display load still reads as no overrides"
        );
    }
}
