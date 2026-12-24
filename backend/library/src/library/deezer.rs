//! Deezer artwork lookup: strict matching, a rate-limited
//! public API client, a JSON cache, and the bounded background
//! job. Only artist, title and album strings leave the server;
//! no user data is sent. Results land in the `deezer` directory
//! below the metadata storage.

use crate::library::{
    derive_music_names_from_components, parse_disc_folder, primary_album_artist, rule_c_single_folder,
    scanner::root_covers_path, MediaMetadata, MetadataCacheEntry, MusicMetadata, MusicScanDir, UNKNOWN_ALBUM,
    UNKNOWN_ARTIST,
};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use shared::{model::LibraryContentType, utils::deunicode_string};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{sleep, timeout, timeout_at, Instant},
};
use tuliprox_core::{model::DeezerConfig, utils::atomic_json_store::write_file_atomic};

mod relations;
pub use relations::*;

/// Cache file name inside the Deezer directory.
pub const DEEZER_CACHE_FILE: &str = "cache.json";

/// Largest accepted downloaded image, in bytes.
pub const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;

/// Largest accepted JSON response body, in bytes.
pub const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;

const REQUEST_TIMEOUT_SECS: u64 = 10;
const IMAGE_TIMEOUT_SECS: u64 = 10;
pub(super) const DAY_SECS: i64 = 86_400;
const CACHE_SAVE_INTERVAL: usize = 20;

/// Maximum cached album/track/artist entries kept in `cache.json`.
pub const MAX_DEEZER_CACHE_ENTRIES: usize = 20_000;

/// Maximum cached folder resolutions kept in `cache.json`.
pub const MAX_DEEZER_FOLDER_ENTRIES: usize = 10_000;

pub(super) fn is_unknown_artist(artist: &str) -> bool {
    let trimmed = artist.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case(UNKNOWN_ARTIST)
}

pub(super) fn is_unknown_album(album: &str) -> bool {
    let trimmed = album.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case(UNKNOWN_ALBUM)
}

/// A search term without the characters that end or escape a quoted
/// term in the Deezer and `MusicBrainz` query syntax.
pub(super) fn query_term(value: &str) -> String { value.replace(['"', '\\'], " ").trim().to_string() }

/// Folds text for Deezer matching: diacritics fold to ASCII,
/// case folds, punctuation is removed, and space runs collapse.
#[must_use]
pub fn normalize_match_text(text: &str) -> String {
    let folded = deunicode_string(text).to_lowercase();
    let kept: String = folded.chars().filter(|ch| ch.is_alphanumeric() || ch.is_whitespace()).collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Artists match only when their folded forms are equal.
#[must_use]
pub fn artists_match(left: &str, right: &str) -> bool {
    let left = normalize_match_text(left);
    !left.is_empty() && left == normalize_match_text(right)
}

/// Titles match when equal, or when one contains the other and
/// the shorter side is at least 80 percent of the longer side.
#[must_use]
pub fn titles_match(left: &str, right: &str) -> bool {
    let left = normalize_match_text(left);
    let right = normalize_match_text(right);
    normalized_titles_match(&left, &right)
}

/// [`titles_match`] for titles that [`normalize_match_text`] already folded.
#[must_use]
pub fn normalized_titles_match(left: &str, right: &str) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let (shorter, longer) = if left.len() <= right.len() { (left, right) } else { (right, left) };
    longer.contains(shorter) && shorter.len() * 10 >= longer.len() * 8
}

#[must_use]
pub fn album_cache_key(artist: &str, album: &str) -> String {
    format!("album:{}|{}", normalize_match_text(artist), normalize_match_text(album))
}

#[must_use]
pub fn track_cache_key(artist: &str, title: &str) -> String {
    format!("track:{}|{}", normalize_match_text(artist), normalize_match_text(title))
}

#[must_use]
pub fn artist_cache_key(artist: &str) -> String { format!("artist:{}", normalize_match_text(artist)) }

pub(super) fn hash16(input: &str) -> String { blake3::hash(input.as_bytes()).to_hex().chars().take(16).collect() }

/// One cached lookup result. `file` is `None` for a miss; hits
/// stay until the artist, album or title changes (a new key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeezerCacheEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub updated_at: i64,
}

/// The role one ambiguous single folder resolved to. `Unresolved`
/// records a miss: no candidate passed the strong threshold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderRole {
    /// The folder name is the artist. `artist` holds the folder
    /// display name and `track_albums` the per-track album titles.
    Artist,
    /// The folder name stays the album. `artist` holds the album
    /// artist from the album hit.
    Album,
    #[default]
    Unresolved,
}

/// The stored resolution for one ambiguous single folder, keyed in
/// the cache by [`folder_cache_key`]. `fingerprint` covers the
/// folder file names, so adding a file recomputes the decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderDecision {
    pub role: FolderRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub track_albums: BTreeMap<String, String>,
    pub fingerprint: String,
    pub updated_at: i64,
}

fn normalize_path_key(path: &Path) -> String {
    // Lossless component identity: folders that differ only in case
    // or punctuation are distinct folders on a case-sensitive file
    // system and must not share a decision. Text folding stays for
    // Deezer matching only, never for directory identity. Every
    // component kind keeps a token, length-prefixed so a separator
    // inside one component cannot alias two different paths.
    let mut key = String::new();
    for component in path.components() {
        let token = match component {
            // The drive or share prefix belongs to the key, so the
            // same folder name below two drives stays distinct.
            Component::Prefix(prefix) => format!("prefix:{}", prefix.as_os_str().to_string_lossy()),
            Component::RootDir => "root".to_string(),
            Component::CurDir => ".".to_string(),
            Component::ParentDir => "..".to_string(),
            Component::Normal(part) => part.to_string_lossy().into_owned(),
        };
        key.push_str(&token.len().to_string());
        key.push(':');
        key.push_str(&token);
        key.push('/');
    }
    key
}

/// Cache key for one folder below a scan directory, from the
/// lossless scan root path plus the lossless folder path
/// relative to that root.
#[must_use]
pub fn folder_cache_key(root: &Path, relative: &Path) -> String {
    let root_key = normalize_path_key(root);
    let relative_key = normalize_path_key(relative);
    format!("folder:{}:{}|{}:{}", root_key.len(), root_key, relative_key.len(), relative_key)
}

fn effective_relative_folders(relative_parent: &Path) -> Vec<String> {
    let mut folders: Vec<String> = relative_parent
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if folders.last().is_some_and(|folder| parse_disc_folder(folder).is_some()) {
        folders.pop();
    }
    folders
}

/// Cache key of the effective folder holding `file_path` below
/// `root`, or `None` directly in the root. A trailing disc
/// folder resolves to its parent folder.
#[must_use]
pub fn folder_key_for_path(root: &Path, file_path: &Path) -> Option<String> {
    let relative = file_path.parent()?.strip_prefix(root).ok()?;
    let effective = effective_relative_folders(relative);
    if effective.is_empty() {
        return None;
    }
    let relative_path: PathBuf = effective.iter().collect();
    Some(folder_cache_key(root, &relative_path))
}

/// True when `decision` still covers `fingerprint`: a resolved
/// decision stays while the fingerprint matches, and a miss stays
/// until it is older than `cache_days`.
fn folder_decision_is_fresh(decision: &FolderDecision, fingerprint: &str, now_secs: i64, cache_days: u32) -> bool {
    decision.fingerprint == fingerprint
        && (decision.role != FolderRole::Unresolved
            || now_secs.saturating_sub(decision.updated_at) < i64::from(cache_days) * DAY_SECS)
}

/// The on-disk Deezer cache: hit files and miss timestamps keyed
/// by normalized artist plus album, artist plus title, or artist,
/// plus folder resolutions keyed by [`folder_cache_key`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeezerCache {
    #[serde(default)]
    pub entries: BTreeMap<String, DeezerCacheEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folders: BTreeMap<String, FolderDecision>,
}

impl DeezerCache {
    /// Loads `cache.json`, returning [`Self::default`] only when the file does not exist.
    pub async fn load_strict(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join(DEEZER_CACHE_FILE);
        match tokio::fs::read(&path).await {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    pub async fn load(dir: &Path) -> Self {
        match Self::load_strict(dir).await {
            Ok(cache) => cache,
            Err(err) => {
                warn!("Failed to load {}: {err}", dir.join(DEEZER_CACHE_FILE).display());
                Self::default()
            }
        }
    }

    pub async fn save(&self, dir: &Path) -> std::io::Result<()> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        write_file_atomic(&dir.join(DEEZER_CACHE_FILE), json.as_bytes()).await
    }

    /// The cached file for a hit whose image still exists.
    pub async fn hit_file(&self, key: &str, dir: &Path) -> Option<String> {
        let file = self.entries.get(key).and_then(|entry| entry.file.as_deref())?;
        tokio::fs::try_exists(dir.join(file)).await.ok().filter(|exists| *exists).map(|_| file.to_string())
    }

    /// True when a miss for `key` is younger than `cache_days`.
    #[must_use]
    pub fn miss_is_fresh(&self, key: &str, now_secs: i64, cache_days: u32) -> bool {
        match self.entries.get(key) {
            Some(entry) if entry.file.is_none() => {
                now_secs.saturating_sub(entry.updated_at) < i64::from(cache_days) * DAY_SECS
            }
            _ => false,
        }
    }

    fn prune_expired_misses(&mut self, now_secs: i64, cache_days: u32) -> bool {
        let before = self.entries.len();
        let max_age = i64::from(cache_days) * DAY_SECS;
        self.entries.retain(|_, entry| entry.file.is_some() || now_secs.saturating_sub(entry.updated_at) < max_age);
        self.entries.len() != before
    }

    fn prune_absent_folders(&mut self, active_keys: &HashSet<&str>) -> bool {
        let before = self.folders.len();
        self.folders.retain(|key, _| active_keys.contains(key.as_str()));
        self.folders.len() != before
    }

    fn prune_stale_entries(&mut self, active_keys: &HashSet<String>) -> bool {
        let before = self.entries.len();
        self.entries.retain(|key, _| active_keys.contains(key));
        self.entries.len() != before
    }

    fn enforce_caps(&mut self) -> bool {
        let mut changed = false;
        if self.entries.len() > MAX_DEEZER_CACHE_ENTRIES {
            let overflow = self.entries.len() - MAX_DEEZER_CACHE_ENTRIES;
            let mut order: Vec<(i64, bool, String)> =
                self.entries.iter().map(|(key, entry)| (entry.updated_at, entry.file.is_some(), key.clone())).collect();
            order.sort();
            for (_, _, key) in order.into_iter().take(overflow) {
                self.entries.remove(&key);
            }
            changed = true;
        }
        if self.folders.len() > MAX_DEEZER_FOLDER_ENTRIES {
            let overflow = self.folders.len() - MAX_DEEZER_FOLDER_ENTRIES;
            let mut order: Vec<(i64, bool, String)> = self
                .folders
                .iter()
                .map(|(key, decision)| (decision.updated_at, decision.role != FolderRole::Unresolved, key.clone()))
                .collect();
            order.sort();
            for (_, _, key) in order.into_iter().take(overflow) {
                self.folders.remove(&key);
            }
            changed = true;
        }
        changed
    }
}

/// Deezer artwork ready for index consumers: cache keys mapped
/// to image file names inside the Deezer directory, plus the
/// stored folder resolutions by folder cache key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeezerArtwork {
    pub albums: HashMap<String, String>,
    pub artists: HashMap<String, String>,
    pub folders: HashMap<String, FolderDecision>,
}

impl DeezerArtwork {
    #[must_use]
    pub fn album_cover(&self, artist: &str, album: &str) -> Option<String> {
        if is_unknown_artist(artist) || is_unknown_album(album) {
            return None;
        }
        self.albums.get(&album_cache_key(artist, album)).cloned()
    }

    #[must_use]
    pub fn track_cover(&self, artist: &str, album: &str, title: &str) -> Option<String> {
        if is_unknown_artist(artist) {
            return None;
        }
        self.album_cover(artist, album).or_else(|| self.albums.get(&track_cache_key(artist, title)).cloned())
    }

    #[must_use]
    pub fn artist_cover(&self, artist: &str) -> Option<String> {
        if is_unknown_artist(artist) {
            return None;
        }
        self.artists.get(&artist_cache_key(artist)).cloned()
    }

    /// The stored resolution for the folder holding `file_path`
    /// below `root`, when the cache carries one.
    #[must_use]
    pub fn folder_decision(&self, root: &Path, file_path: &Path) -> Option<&FolderDecision> {
        self.folders.get(&folder_key_for_path(root, file_path)?)
    }
}

/// Loads the artwork the index exposes from the Deezer
/// directory. Only hits whose files exist are included. Folder
/// resolutions ride along unchanged.
pub async fn load_artwork(dir: &Path) -> DeezerArtwork {
    let cache = DeezerCache::load(dir).await;
    let mut artwork = DeezerArtwork {
        folders: cache.folders.iter().map(|(key, value)| (key.clone(), value.clone())).collect(),
        ..DeezerArtwork::default()
    };
    for (key, entry) in &cache.entries {
        let Some(file) = &entry.file else { continue };
        if tokio::fs::try_exists(dir.join(file)).await.unwrap_or(false) {
            if key.starts_with("album:") || key.starts_with("track:") {
                artwork.albums.insert(key.clone(), file.clone());
            } else if key.starts_with("artist:") {
                artwork.artists.insert(key.clone(), file.clone());
            }
        }
    }
    artwork
}

/// The stored folder decisions for catalog consumers. A disabled
/// Deezer config adopts none of them, so names stay file-derived
/// and filters see those names in every consumer alike.
pub async fn load_folder_decisions(dir: &Path, enabled: bool) -> std::collections::BTreeMap<String, FolderDecision> {
    if !enabled {
        return std::collections::BTreeMap::new();
    }
    DeezerCache::load(dir).await.folders
}

/// One album without artwork that the lookup job may resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumCandidate {
    pub artist: String,
    pub album: Option<String>,
    pub title: String,
}

/// Albums without any artwork, grouped by album artist and
/// album. An album with embedded or folder art on any track
/// never becomes a candidate, so existing art is never replaced.
#[must_use]
pub fn candidates_from_entries<'a>(entries: impl IntoIterator<Item = &'a MetadataCacheEntry>) -> Vec<AlbumCandidate> {
    let mut sorted: Vec<&MetadataCacheEntry> = entries.into_iter().collect();
    sorted.sort_by(|left, right| left.file_path.cmp(&right.file_path));
    let mut by_album: BTreeMap<(String, String), AlbumCandidate> = BTreeMap::new();
    let mut covered: HashSet<(String, String)> = HashSet::new();
    for entry in sorted {
        let MediaMetadata::Music(metadata) = &entry.metadata else { continue };
        let artist = primary_album_artist(metadata);
        let album = metadata.album.trim();
        // Loose singles share the placeholder album: key each one by
        // its title, so cover state and lookup stay per track.
        let unknown_album = album.is_empty() || album.eq_ignore_ascii_case(UNKNOWN_ALBUM);
        let group = if unknown_album {
            (artist.to_lowercase(), format!("\u{1}track:{}", metadata.title.trim().to_lowercase()))
        } else {
            (artist.to_lowercase(), album.to_lowercase())
        };
        let has_cover = entry.thumbnail_hash.is_some()
            || metadata.cover_path.as_deref().is_some_and(|path| !path.trim().is_empty());
        if has_cover {
            covered.insert(group.clone());
        }
        by_album.entry(group).or_insert_with(|| AlbumCandidate {
            artist: artist.to_string(),
            album: (!unknown_album).then(|| album.to_string()),
            title: metadata.title.trim().to_string(),
        });
    }
    by_album
        .into_iter()
        .filter(|(group, _)| !covered.contains(group))
        .map(|(_, candidate)| candidate)
        .filter(|candidate| !is_unknown_artist(&candidate.artist) && !candidate.title.trim().is_empty())
        .collect()
}

/// Candidates derived only from entries covered by `scan_dirs`.
#[must_use]
pub fn candidates_from_scan_dirs(entries: &[MetadataCacheEntry], scan_dirs: &[MusicScanDir]) -> Vec<AlbumCandidate> {
    let roots = scan_roots(scan_dirs);
    let active: Vec<MetadataCacheEntry> = entries
        .iter()
        .filter(|entry| assign_scan_root(&roots, Path::new(&entry.file_path)).is_some())
        .cloned()
        .collect();
    candidates_from_entries(&active)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSearchHit {
    pub artist_name: String,
    pub artist_picture_xl: String,
    pub title: String,
    pub album_title: String,
    pub duration_secs: Option<u32>,
    pub cover_xl: String,
    pub cover_big: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumSearchHit {
    pub id: u64,
    pub artist_name: String,
    pub artist_picture_xl: String,
    pub title: String,
    pub cover_xl: String,
    pub cover_big: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtistSearchHit {
    /// Zero when the answer names no id.
    pub id: u64,
    pub name: String,
    pub picture_xl: String,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DeezerError {
    #[error("rate limited (429)")]
    RateLimited,
    #[error("server error ({0})")]
    Server(u16),
    #[error("unexpected status ({0})")]
    Status(u16),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("request timed out")]
    Timeout,
    #[error("image exceeds the 2 MiB cap")]
    TooLarge,
    #[error("unexpected content type: {0}")]
    BadContentType(String),
    #[error("refused image URL: {0}")]
    InvalidImageUrl(String),
    #[error("image body is not a complete image")]
    InvalidImage,
}

impl DeezerError {
    /// Rate limiting and server errors stop the whole run.
    #[must_use]
    pub fn stops_run(&self) -> bool { matches!(self, Self::RateLimited | Self::Server(_)) }

    /// Permanent image rejections cached as misses until `cache_days` elapse.
    #[must_use]
    pub fn caches_miss(&self) -> bool {
        matches!(
            self,
            Self::InvalidImageUrl(_) | Self::InvalidImage | Self::BadContentType(_) | Self::TooLarge | Self::Status(_)
        )
    }
}

/// Largest number of redirects followed for one image download.
const MAX_IMAGE_REDIRECTS: usize = 5;

/// Rate-limited Deezer public API client. The base URL is a
/// field so tests can point it at a local mock server. Image
/// downloads use `image_http`, which must not follow redirects
/// itself (`Policy::none()`): `download_image` validates every
/// hop before sending the next request.
pub struct DeezerClient {
    http: reqwest::Client,
    image_http: reqwest::Client,
    base_url: String,
    allow_base_url_images: bool,
    rate_limit_per_sec: u32,
    next_slot: Mutex<Instant>,
}

impl DeezerClient {
    pub fn new(http: reqwest::Client, image_http: reqwest::Client, rate_limit_per_sec: u32) -> Self {
        Self {
            http,
            image_http,
            base_url: "https://api.deezer.com".to_string(),
            allow_base_url_images: false,
            rate_limit_per_sec: rate_limit_per_sec.max(1),
            next_slot: Mutex::new(Instant::now()),
        }
    }

    pub fn with_base_url(
        http: reqwest::Client,
        image_http: reqwest::Client,
        rate_limit_per_sec: u32,
        base_url: &str,
    ) -> Self {
        Self {
            http,
            image_http,
            base_url: base_url.trim_end_matches('/').to_string(),
            allow_base_url_images: true,
            rate_limit_per_sec: rate_limit_per_sec.max(1),
            next_slot: Mutex::new(Instant::now()),
        }
    }

    /// Accepts only https URLs on dzcdn.net or a subdomain of it.
    /// A client built with `with_base_url` also accepts the scheme
    /// and host of its base URL, so tests can serve images locally.
    /// The production constructor stays strict.
    fn validate_image_url(&self, url: &str) -> Result<(), DeezerError> {
        let refused = || DeezerError::InvalidImageUrl(url.to_string());
        let parsed = url::Url::parse(url).map_err(|_| refused())?;
        if self.allow_base_url_images {
            if let Ok(base) = url::Url::parse(&self.base_url) {
                if parsed.scheme() == base.scheme()
                    && parsed.host_str().is_some()
                    && parsed.host_str() == base.host_str()
                {
                    return Ok(());
                }
            }
        }
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        let accepted = parsed.scheme() == "https" && (host == "dzcdn.net" || host.ends_with(".dzcdn.net"));
        if accepted {
            Ok(())
        } else {
            Err(refused())
        }
    }

    async fn reserve_slot(&self) {
        // Round the interval up: flooring 1000 / rate lets one
        // extra request into the first second at rates that do
        // not divide 1000.
        let rate = u64::from(self.rate_limit_per_sec.max(1));
        let interval = Duration::from_millis(1_000_u64.div_ceil(rate).max(1));
        let scheduled_at = {
            let mut next_slot = self.next_slot.lock().await;
            let now = Instant::now();
            let scheduled_at = if *next_slot > now { *next_slot } else { now };
            *next_slot = scheduled_at + interval;
            scheduled_at
        };
        let now = Instant::now();
        if scheduled_at > now {
            sleep(scheduled_at - now).await;
        }
    }

    async fn get_json(&self, path: &str, query: &str) -> Result<serde_json::Value, DeezerError> {
        self.get_json_at(path, Some(query)).await
    }

    async fn get_json_at(&self, path: &str, query: Option<&str>) -> Result<serde_json::Value, DeezerError> {
        self.reserve_slot().await;
        let url = format!("{}/{path}", self.base_url);
        let request = self.http.get(&url);
        let request = match query {
            Some(query) => request.query(&[("q", query)]),
            None => request,
        };
        let json = read_json(request).await?;
        // Deezer reports its quota as HTTP 200 with error code 4.
        if json.pointer("/error/code").and_then(serde_json::Value::as_i64) == Some(4) {
            return Err(DeezerError::RateLimited);
        }
        Ok(json)
    }

    /// Searches tracks with `artist:"X" track:"Y"`.
    pub async fn search_track(&self, artist: &str, title: &str) -> Result<Vec<TrackSearchHit>, DeezerError> {
        let query = format!("artist:\"{}\" track:\"{}\"", query_term(artist), query_term(title));
        let json = self.get_json("search", &query).await?;
        Ok(json
            .get("data")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter_map(parse_track_hit).collect())
            .unwrap_or_default())
    }

    /// Searches albums with `artist:"X" album:"Y"`.
    pub async fn search_album(&self, artist: &str, album: &str) -> Result<Vec<AlbumSearchHit>, DeezerError> {
        let query = format!("artist:\"{}\" album:\"{}\"", query_term(artist), query_term(album));
        let json = self.get_json("search/album", &query).await?;
        Ok(json
            .get("data")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter_map(parse_album_hit).collect())
            .unwrap_or_default())
    }

    /// Searches albums by title alone with `album:"Y"`, for the
    /// folder resolution album candidate.
    pub async fn search_album_by_title(&self, album: &str) -> Result<Vec<AlbumSearchHit>, DeezerError> {
        let query = format!("album:\"{}\"", query_term(album));
        let json = self.get_json("search/album", &query).await?;
        Ok(json
            .get("data")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter_map(parse_album_hit).collect())
            .unwrap_or_default())
    }

    /// Lists the tracks of one album by id, for scoring the
    /// folder resolution album candidate against sampled titles.
    pub async fn album_tracks(&self, album_id: u64) -> Result<Vec<TrackSearchHit>, DeezerError> {
        let json = self.get_json_at(&format!("album/{album_id}/tracks"), None).await?;
        Ok(json
            .get("data")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter_map(parse_track_hit).collect())
            .unwrap_or_default())
    }

    /// Searches artists by name for the artist picture lookup.
    pub async fn search_artist(&self, artist: &str) -> Result<Vec<ArtistSearchHit>, DeezerError> {
        let query = format!("artist:\"{}\"", query_term(artist));
        let json = self.get_json("search/artist", &query).await?;
        Ok(json
            .get("data")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().map(parse_artist_hit).collect())
            .unwrap_or_default())
    }

    /// Downloads one image with the 10 second timeout, a
    /// content-type check (JPEG or PNG), and the 2 MiB cap.
    /// Returns the bytes and the file extension to store.
    pub async fn download_image(&self, url: &str) -> Result<(Vec<u8>, &'static str), DeezerError> {
        self.validate_image_url(url)?;
        self.reserve_slot().await;
        read_image(&self.image_http, url, &|url| self.validate_image_url(url)).await
    }
}

/// Sends the request and parses the JSON answer, bounded in time and size.
pub(super) async fn read_json(request: reqwest::RequestBuilder) -> Result<serde_json::Value, DeezerError> {
    // One total deadline covers the send and the bounded body
    // read, so a stalled or endless response cannot hold the run.
    let deadline = Instant::now() + Duration::from_secs(REQUEST_TIMEOUT_SECS);
    let send = request.send();
    let mut response = timeout_at(deadline, send)
        .await
        .map_err(|_| DeezerError::Timeout)?
        .map_err(|err| DeezerError::Transport(err.without_url().to_string()))?;
    let status = response.status().as_u16();
    if status == 429 {
        return Err(DeezerError::RateLimited);
    }
    if (500..600).contains(&status) {
        return Err(DeezerError::Server(status));
    }
    if !response.status().is_success() {
        return Err(DeezerError::Status(status));
    }
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DeezerError::Timeout);
        }
        let chunk = timeout(remaining, response.chunk())
            .await
            .map_err(|_| DeezerError::Timeout)?
            .map_err(|err| DeezerError::Transport(err.without_url().to_string()))?;
        let Some(chunk) = chunk else { break };
        if bytes.len() + chunk.len() > MAX_JSON_BYTES {
            return Err(DeezerError::Transport(format!("JSON response exceeds {MAX_JSON_BYTES} bytes")));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|err| DeezerError::Transport(format!("invalid JSON: {err}")))
}

/// Downloads one image and returns the bytes and the file extension.
/// `image_http` must not follow redirects itself: `check_url` sees every hop
/// before the next request is sent.
pub(super) async fn read_image(
    image_http: &reqwest::Client,
    url: &str,
    check_url: &(dyn Fn(&str) -> Result<(), DeezerError> + Send + Sync),
) -> Result<(Vec<u8>, &'static str), DeezerError> {
    // One total deadline covers every hop and chunk, so a slow
    // drip cannot extend the download without bound.
    let deadline = Instant::now() + Duration::from_secs(IMAGE_TIMEOUT_SECS);
    // The image client follows no redirect itself, so each hop
    // is validated here before the next request is sent. A
    // refused redirect target never receives a request.
    let mut current_url = url.to_string();
    let mut redirects_followed = 0usize;
    let mut response = loop {
        check_url(&current_url)?;
        let send = image_http.get(&current_url).send();
        let response = timeout_at(deadline, send)
            .await
            .map_err(|_| DeezerError::Timeout)?
            .map_err(|err| DeezerError::Transport(err.to_string()))?;
        let status = response.status().as_u16();
        if !matches!(status, 301 | 302 | 303 | 307 | 308) {
            break response;
        }
        if redirects_followed >= MAX_IMAGE_REDIRECTS {
            return Err(DeezerError::Transport("too many image redirects".to_string()));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string);
        let Some(location) = location else {
            return Err(DeezerError::Status(status));
        };
        let next_url = url::Url::parse(&current_url)
            .map_err(|_| DeezerError::InvalidImageUrl(location.clone()))?
            .join(&location)
            .map_err(|_| DeezerError::InvalidImageUrl(location.clone()))?
            .to_string();
        check_url(&next_url)?;
        redirects_followed += 1;
        current_url = next_url;
    };
    check_url(response.url().as_str())?;
    let status = response.status().as_u16();
    if status == 429 {
        return Err(DeezerError::RateLimited);
    }
    if (500..600).contains(&status) {
        return Err(DeezerError::Server(status));
    }
    if !response.status().is_success() {
        return Err(DeezerError::Status(status));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let mime = content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    let extension = match mime.as_str() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        other => return Err(DeezerError::BadContentType(other.to_string())),
    };
    if response.content_length().is_some_and(|len| len > MAX_IMAGE_BYTES as u64) {
        return Err(DeezerError::TooLarge);
    }
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DeezerError::Timeout);
        }
        let chunk = timeout(remaining, response.chunk())
            .await
            .map_err(|_| DeezerError::Timeout)?
            .map_err(|err| DeezerError::Transport(err.to_string()))?;
        let Some(chunk) = chunk else { break };
        if bytes.len() + chunk.len() > MAX_IMAGE_BYTES {
            return Err(DeezerError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !crate::library::image_bytes_valid(&bytes, extension) {
        return Err(DeezerError::InvalidImage);
    }
    Ok((bytes, extension))
}

pub(super) fn json_text(value: &serde_json::Value, key: &str) -> String {
    value.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().trim().to_string()
}

fn parse_track_hit(value: &serde_json::Value) -> Option<TrackSearchHit> {
    let artist = value.get("artist")?;
    // Album track listings omit the album object: title and duration
    // still count, album fields stay empty.
    let album = value.get("album");
    Some(TrackSearchHit {
        artist_name: json_text(artist, "name"),
        artist_picture_xl: json_text(artist, "picture_xl"),
        title: json_text(value, "title"),
        album_title: album.map_or_else(String::new, |album| json_text(album, "title")),
        duration_secs: value
            .get("duration")
            .and_then(serde_json::Value::as_u64)
            .map(|secs| u32::try_from(secs).unwrap_or(u32::MAX)),
        cover_xl: album.map_or_else(String::new, |album| json_text(album, "cover_xl")),
        cover_big: album.map_or_else(String::new, |album| json_text(album, "cover_big")),
    })
}

fn parse_album_hit(value: &serde_json::Value) -> Option<AlbumSearchHit> {
    let artist = value.get("artist")?;
    Some(AlbumSearchHit {
        id: value.get("id").and_then(serde_json::Value::as_u64).unwrap_or(0),
        artist_name: json_text(artist, "name"),
        artist_picture_xl: json_text(artist, "picture_xl"),
        title: json_text(value, "title"),
        cover_xl: json_text(value, "cover_xl"),
        cover_big: json_text(value, "cover_big"),
    })
}

fn parse_artist_hit(value: &serde_json::Value) -> ArtistSearchHit {
    ArtistSearchHit {
        id: value.get("id").and_then(serde_json::Value::as_u64).unwrap_or_default(),
        name: json_text(value, "name"),
        picture_xl: json_text(value, "picture_xl"),
    }
}

/// First hit whose artist matches strictly and whose title
/// matches by the containment rule. No strict hit, no match.
#[must_use]
pub(crate) fn pick_track_hit<'a>(hits: &'a [TrackSearchHit], artist: &str, title: &str) -> Option<&'a TrackSearchHit> {
    hits.iter().find(|hit| artists_match(&hit.artist_name, artist) && titles_match(&hit.title, title))
}

#[must_use]
pub(crate) fn pick_album_hit<'a>(hits: &'a [AlbumSearchHit], artist: &str, album: &str) -> Option<&'a AlbumSearchHit> {
    hits.iter().find(|hit| artists_match(&hit.artist_name, artist) && titles_match(&hit.title, album))
}

#[must_use]
pub(crate) fn pick_artist_hit<'a>(hits: &'a [ArtistSearchHit], artist: &str) -> Option<&'a ArtistSearchHit> {
    hits.iter().find(|hit| artists_match(&hit.name, artist))
}

/// One scan root for folder resolution. The deepest root that
/// covers a path owns it; ties keep scan order.
struct ScanRoot {
    path: PathBuf,
    recursive: bool,
    has_name_pattern: bool,
}

fn scan_roots(scan_dirs: &[MusicScanDir]) -> Vec<ScanRoot> {
    scan_dirs
        .iter()
        .filter(|dir| matches!(dir.content_type, LibraryContentType::Music | LibraryContentType::Auto))
        .map(|dir| ScanRoot {
            path: PathBuf::from(dir.path.trim()),
            recursive: dir.recursive,
            has_name_pattern: dir.has_name_pattern(),
        })
        .collect()
}

fn assign_scan_root(roots: &[ScanRoot], path: &Path) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (position, root) in roots.iter().enumerate() {
        let deeper =
            best.is_none_or(|current| root.path.components().count() > roots[current].path.components().count());
        if root_covers_path(&root.path, root.recursive, path) && deeper {
            best = Some(position);
        }
    }
    best
}

/// Folder names below `root` holding `file_path`, plus the file
/// name. `None` when the path sits outside the root.
fn relative_folders_and_name(root: &Path, file_path: &Path) -> Option<(Vec<String>, String)> {
    let parent = file_path.parent()?;
    let relative = parent.strip_prefix(root).ok()?;
    let folders = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    Some((folders, file_path.file_name()?.to_string_lossy().into_owned()))
}

fn track_cluster_key(relative_folders: &[String], file_name: &str) -> String {
    if relative_folders.len() <= 1 {
        file_name.to_string()
    } else {
        let mut parts: Vec<&str> = relative_folders[1..].iter().map(String::as_str).collect();
        parts.push(file_name);
        parts.join("/")
    }
}

/// One rule-(c) track inside a folder cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderTrack {
    pub file_path: String,
    pub file_name: String,
    pub relative_path: String,
    pub title: String,
    pub duration_secs: Option<u32>,
}

/// All rule-(c) tracks of one ambiguous single folder: the
/// cluster the resolution looks up as one unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderCluster {
    pub key: String,
    pub display_name: String,
    pub fingerprint: String,
    pub tracks: Vec<FolderTrack>,
}

/// Groups the rule-(c) tracks of every ambiguous single folder.
/// A track joins only when its path below its scan root derives
/// rule (c) exactly, so tagged values never change membership.
/// Tracks sort by file name, then path; clusters sort by key.
#[must_use]
pub fn folder_clusters_from_entries<'a>(
    entries: impl IntoIterator<Item = &'a MetadataCacheEntry>,
    scan_dirs: &[MusicScanDir],
) -> Vec<FolderCluster> {
    let roots = scan_roots(scan_dirs);
    let mut by_key: BTreeMap<String, FolderCluster> = BTreeMap::new();
    for entry in entries {
        let MediaMetadata::Music(metadata) = &entry.metadata else { continue };
        let path = Path::new(&entry.file_path);
        let Some(root_index) = assign_scan_root(&roots, path) else { continue };
        let root = &roots[root_index];
        if root.has_name_pattern {
            continue;
        }
        let Some((folders, file_name)) = relative_folders_and_name(&root.path, path) else { continue };
        if rule_c_single_folder(&folders, &file_name).is_none() {
            continue;
        }
        let derived = derive_music_names_from_components(&folders, &file_name);
        let Some(key) = folder_key_for_path(&root.path, path) else { continue };
        let title = metadata.title.trim();
        let relative_path = track_cluster_key(&folders, &file_name);
        let track = FolderTrack {
            file_path: entry.file_path.clone(),
            file_name,
            relative_path,
            title: if title.is_empty() { derived.title.clone() } else { title.to_string() },
            duration_secs: metadata.duration_secs,
        };
        by_key
            .entry(key.clone())
            .or_insert_with(|| FolderCluster {
                key,
                display_name: derived.album.clone(),
                fingerprint: String::new(),
                tracks: Vec::new(),
            })
            .tracks
            .push(track);
    }
    by_key
        .into_values()
        .map(|mut cluster| {
            cluster.tracks.sort_by(|left, right| {
                left.relative_path.cmp(&right.relative_path).then_with(|| left.file_path.cmp(&right.file_path))
            });
            let names: Vec<&str> = cluster.tracks.iter().map(|track| track.relative_path.as_str()).collect();
            cluster.fingerprint = hash16(&names.join("\n"));
            cluster
        })
        .collect()
}

/// Applies one folder decision to one track. Tags win: a field
/// changes only when the scanner recorded it as untagged, even
/// when an explicit tag equals the derived folder value. The
/// artist role also sets each track album from its own hit, or
/// the unknown album without one.
pub fn apply_folder_decision(
    metadata: &mut MusicMetadata,
    relative_folders: &[String],
    file_name: &str,
    decision: &FolderDecision,
) {
    if decision.role == FolderRole::Unresolved || rule_c_single_folder(relative_folders, file_name).is_none() {
        return;
    }
    let Some(resolved_artist) = decision.artist.as_deref().map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    match decision.role {
        FolderRole::Artist => {
            if !metadata.artist_tagged {
                metadata.artist = resolved_artist.to_string();
                metadata.artists = vec![resolved_artist.to_string()];
            }
            if !metadata.album_artist_tagged {
                metadata.album_artist = Some(resolved_artist.to_string());
                metadata.album_artists = vec![resolved_artist.to_string()];
            }
            if !metadata.album_tagged {
                let track_key = track_cluster_key(relative_folders, file_name);
                metadata.album =
                    decision.track_albums.get(&track_key).cloned().unwrap_or_else(|| UNKNOWN_ALBUM.to_string());
            }
        }
        FolderRole::Album => {
            if !metadata.album_artist_tagged {
                metadata.album_artist = Some(resolved_artist.to_string());
                metadata.album_artists = vec![resolved_artist.to_string()];
            }
        }
        FolderRole::Unresolved => {}
    }
}

/// One entry with its folder decision applied, borrowing the
/// entry unchanged when no decision covers its folder. The
/// decision is resolved before cloning, so uncovered entries
/// never pay for a copy.
#[must_use]
pub fn apply_resolutions_to_entry<'a>(
    entry: &'a MetadataCacheEntry,
    scan_dirs: &[MusicScanDir],
    folders: &BTreeMap<String, FolderDecision>,
) -> std::borrow::Cow<'a, MetadataCacheEntry> {
    if folders.is_empty() {
        return std::borrow::Cow::Borrowed(entry);
    }
    let roots = scan_roots(scan_dirs);
    if !matches!(entry.metadata, MediaMetadata::Music(_)) {
        return std::borrow::Cow::Borrowed(entry);
    }
    let path = Path::new(&entry.file_path);
    let Some(root_index) = assign_scan_root(&roots, path) else {
        return std::borrow::Cow::Borrowed(entry);
    };
    let root = &roots[root_index];
    if root.has_name_pattern {
        return std::borrow::Cow::Borrowed(entry);
    }
    let Some((relative, file_name)) = relative_folders_and_name(&root.path, path) else {
        return std::borrow::Cow::Borrowed(entry);
    };
    let Some(key) = folder_key_for_path(&root.path, path) else {
        return std::borrow::Cow::Borrowed(entry);
    };
    let Some(decision) = folders.get(&key) else {
        return std::borrow::Cow::Borrowed(entry);
    };
    let mut resolved = entry.clone();
    if let MediaMetadata::Music(metadata) = &mut resolved.metadata {
        apply_folder_decision(metadata, &relative, &file_name, decision);
    }
    std::borrow::Cow::Owned(resolved)
}

/// Entries with every covered folder decision applied. Tags win
/// over resolutions, field by field.
#[must_use]
pub fn apply_folder_resolutions<'a>(
    entries: &'a [MetadataCacheEntry],
    scan_dirs: &[MusicScanDir],
    folders: &BTreeMap<String, FolderDecision>,
) -> Vec<std::borrow::Cow<'a, MetadataCacheEntry>> {
    entries.iter().map(|entry| apply_resolutions_to_entry(entry, scan_dirs, folders)).collect()
}

/// [`apply_folder_resolutions`] over entry references, so a
/// caller holding references clones nothing to filter first.
#[must_use]
pub fn apply_folder_resolutions_from_refs<'a>(
    entries: &[&'a MetadataCacheEntry],
    scan_dirs: &[MusicScanDir],
    folders: &BTreeMap<String, FolderDecision>,
) -> Vec<std::borrow::Cow<'a, MetadataCacheEntry>> {
    entries.iter().map(|entry| apply_resolutions_to_entry(entry, scan_dirs, folders)).collect()
}

/// Outcome of one lookup run. Counts let callers log once per
/// run instead of once per track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeezerRunSummary {
    pub looked_up: usize,
    pub hits: usize,
    pub misses: usize,
    pub downloads: usize,
    pub stopped: bool,
    pub skipped_running: bool,
    /// True when every artwork change of this pass reached the
    /// disk cache. Callers must not rebuild the index from an
    /// unpersisted download: the next job would reload the old
    /// cache and repeat the same download forever.
    pub cache_persisted: bool,
}

/// Per-folder outcome of one resolution pass. `changed` is true
/// when a stored decision appeared, disappeared, or was replaced
/// by a different resolved role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct FolderRunSummary {
    pub folders: usize,
    pub artist: usize,
    pub album: usize,
    pub unresolved: usize,
    pub errors: usize,
    pub stopped: bool,
    pub changed: bool,
    /// True when every folder change of this pass is persisted on
    /// disk (or none was made). Image sweeps require this.
    pub cache_persisted: bool,
    /// True when at least one changed folder decision of this pass
    /// reached disk, even if a later save in the same run failed.
    /// Callers rebuild the index from this bit alone: the committed
    /// decision is already on disk and stays unpublished otherwise.
    pub persisted_changed: bool,
}

/// The inputs of one combined folder and artwork pass. An
/// incomplete catalog keeps the cache of skipped albums instead
/// of pruning it as removed.
pub struct ResolutionPass<'a> {
    pub config: &'a DeezerConfig,
    pub entries: &'a [MetadataCacheEntry],
    pub scan_dirs: &'a [MusicScanDir],
    pub overrides: &'a BTreeMap<String, crate::library::TrackMetadataOverride>,
    pub now_secs: i64,
    pub catalog_complete: bool,
    pub cancelled: &'a (dyn Fn() -> bool + Send + Sync),
}

/// Artwork and folder outcomes of one combined job run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolutionRunOutcome {
    pub artwork: DeezerRunSummary,
    pub folders: FolderRunSummary,
    /// True when both passes persisted every change on disk.
    pub cache_persisted: bool,
}

/// Sampled tracks per folder cluster, sorted by file name.
const FOLDER_SAMPLE_LIMIT: usize = 5;
/// Strong thresholds on the 0 to 1000 milli scores below.
const ARTIST_STRONG_SCORE: u32 = 400;
const ALBUM_STRONG_SCORE: u32 = 500;

fn durations_close(local: Option<u32>, remote: Option<u32>) -> bool {
    match (local, remote) {
        (Some(local), Some(remote)) => local.abs_diff(remote) <= 3,
        _ => false,
    }
}

enum FolderAbort {
    /// Rate limited, a server error, or cancelled: stop the run
    /// and write no decision for the current folder.
    Stopped,
    /// A non-stopping error: write no decision, keep going.
    Failed,
}

fn active_cache_keys_from_entries<'a>(entries: impl IntoIterator<Item = &'a MetadataCacheEntry>) -> HashSet<String> {
    let mut keys = HashSet::new();
    for entry in entries {
        let MediaMetadata::Music(metadata) = &entry.metadata else { continue };
        let artist = primary_album_artist(metadata);
        if !is_unknown_artist(artist) {
            keys.insert(artist_cache_key(artist));
            let album = metadata.album.trim();
            if !is_unknown_album(album) {
                keys.insert(album_cache_key(artist, album));
            } else if !metadata.title.trim().is_empty() {
                keys.insert(track_cache_key(artist, metadata.title.trim()));
            }
        }
        if !is_unknown_artist(&metadata.artist) {
            keys.insert(artist_cache_key(&metadata.artist));
        }
    }
    keys
}

/// Saves the cache, reporting success. Callers sweep unreferenced
/// images only after a successful save, never against memory alone:
/// a failed save leaves the previous cache.json referencing its
/// images on disk.
async fn save_cache(cache: &DeezerCache, dir: &Path) -> bool {
    match cache.save(dir).await {
        Ok(()) => true,
        Err(err) => {
            warn!("Deezer cache save in {} failed: {err}", dir.display());
            false
        }
    }
}

async fn prune_unreferenced_images(dir: &Path, cache: &DeezerCache) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else { return };
    let referenced: HashSet<&str> = cache.entries.values().filter_map(|entry| entry.file.as_deref()).collect();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(file_type) = entry.file_type().await else { continue };
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if name_str == DEEZER_CACHE_FILE || name_str.starts_with('.') || referenced.contains(name_str) {
            continue;
        }
        let is_image = Path::new(name_str)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "webp"));
        if is_image {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// The background artwork job. One run at a time per service
/// (singleflight); a run started while another runs is skipped.
/// Callers that spawn runs share one service or guard the spawn.
pub struct DeezerService {
    client: DeezerClient,
    dir: PathBuf,
    run_lock: std::sync::Arc<Mutex<()>>,
}

impl DeezerService {
    #[must_use]
    pub fn new(client: DeezerClient, dir: PathBuf) -> Self {
        Self { client, dir, run_lock: std::sync::Arc::new(Mutex::new(())) }
    }

    async fn store_image(
        &self,
        key: &str,
        url: &str,
        summary: &mut DeezerRunSummary,
    ) -> Result<Option<String>, DeezerError> {
        if url.trim().is_empty() {
            return Ok(None);
        }
        let (bytes, extension) = self.client.download_image(url).await?;
        let file_name = format!("{}.{}", hash16(key), extension);
        tokio::fs::create_dir_all(&self.dir).await.map_err(|err| DeezerError::Transport(err.to_string()))?;
        write_file_atomic(&self.dir.join(&file_name), &bytes)
            .await
            .map_err(|err| DeezerError::Transport(err.to_string()))?;
        summary.downloads += 1;
        Ok(Some(file_name))
    }

    /// Runs lookups for `candidates` (albums without artwork)
    /// plus artists still missing a picture. `now_secs` is the
    /// caller's clock so tests can move time without sleeping.
    /// `cancelled` is polled between lookups; true stops the run
    /// quietly. Errors are counted and reported once in the log
    /// line at the end of the run. Rate limiting and server
    /// errors stop the run immediately.
    pub async fn run(
        &self,
        config: &DeezerConfig,
        candidates: &[AlbumCandidate],
        now_secs: i64,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> DeezerRunSummary {
        let mut summary = DeezerRunSummary::default();
        if !config.enabled {
            return summary;
        }
        let Ok(_guard) = self.run_lock.try_lock() else {
            summary.skipped_running = true;
            return summary;
        };
        if let Err(err) = tokio::fs::create_dir_all(&self.dir).await {
            warn!("Deezer artwork lookup cannot create {}: {err}", self.dir.display());
            summary.stopped = true;
            return summary;
        }
        let mut cache = match DeezerCache::load_strict(&self.dir).await {
            Ok(cache) => cache,
            Err(err) => {
                warn!("Deezer artwork lookup cannot load cache in {}: {err}", self.dir.display());
                summary.stopped = true;
                return summary;
            }
        };
        let dirty = cache.prune_expired_misses(now_secs, config.cache_days);
        let persisted_artwork =
            self.run_artwork(config, candidates, now_secs, cancelled, &mut cache, &mut summary).await;
        let capped = cache.enforce_caps();
        let mut persisted = persisted_artwork;
        if capped || dirty || !persisted_artwork {
            persisted = save_cache(&cache, &self.dir).await;
        }
        if persisted {
            prune_unreferenced_images(&self.dir, &cache).await;
        }
        summary.cache_persisted = persisted;
        summary
    }

    /// Resolves ambiguous single folders, then runs the artwork
    /// pass over the resolved entries, so artwork lookups use the
    /// resolved artist and album. Admin overrides apply after the
    /// folder decisions, like the index build, so candidates and
    /// cache keys name the same albums the index publishes. One
    /// lock and one cache file cover both passes. A stopped
    /// resolution (rate limit, server error, or cancel) skips the
    /// artwork pass.
    pub async fn run_with_resolution(
        &self,
        config: &DeezerConfig,
        entries: &[MetadataCacheEntry],
        scan_dirs: &[MusicScanDir],
        overrides: &BTreeMap<String, crate::library::TrackMetadataOverride>,
        now_secs: i64,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> ResolutionRunOutcome {
        self.run_resolution_pass(ResolutionPass {
            config,
            entries,
            scan_dirs,
            overrides,
            now_secs,
            catalog_complete: true,
            cancelled,
        })
        .await
    }

    /// Runs one pass from [`ResolutionPass`]. An incomplete catalog
    /// keeps the cache entries and folder decisions of albums whose
    /// rows were skipped: their absence is unknown state, not a removal.
    pub async fn run_resolution_pass(&self, pass: ResolutionPass<'_>) -> ResolutionRunOutcome {
        let ResolutionPass { config, entries, scan_dirs, overrides, now_secs, catalog_complete, cancelled } = pass;
        let mut outcome = ResolutionRunOutcome::default();
        if !config.enabled {
            return outcome;
        }
        let Ok(_guard) = self.run_lock.try_lock() else {
            outcome.artwork.skipped_running = true;
            return outcome;
        };
        if let Err(err) = tokio::fs::create_dir_all(&self.dir).await {
            warn!("Deezer lookup cannot create {}: {err}", self.dir.display());
            outcome.artwork.stopped = true;
            outcome.folders.stopped = true;
            return outcome;
        }
        let mut cache = match DeezerCache::load_strict(&self.dir).await {
            Ok(cache) => cache,
            Err(err) => {
                warn!("Deezer lookup cannot load cache in {}: {err}", self.dir.display());
                outcome.artwork.stopped = true;
                outcome.folders.stopped = true;
                return outcome;
            }
        };
        let roots = scan_roots(scan_dirs);
        let active_entries: Vec<&MetadataCacheEntry> =
            entries.iter().filter(|entry| assign_scan_root(&roots, Path::new(&entry.file_path)).is_some()).collect();
        let clusters = folder_clusters_from_entries(active_entries.iter().copied(), scan_dirs);
        let active_folder_keys: HashSet<&str> = clusters.iter().map(|cluster| cluster.key.as_str()).collect();
        let mut dirty = catalog_complete && cache.prune_absent_folders(&active_folder_keys);
        dirty |= cache.prune_expired_misses(now_secs, config.cache_days);
        outcome.folders = self.resolve_folders(config, &clusters, now_secs, cancelled, &mut cache).await;
        let folders_persisted = outcome.folders.cache_persisted;
        if outcome.folders.stopped {
            dirty |= cache.enforce_caps();
            let mut persisted = folders_persisted;
            if dirty || !persisted {
                persisted = save_cache(&cache, &self.dir).await;
            }
            outcome.folders.cache_persisted = persisted;
            outcome.cache_persisted = persisted;
            if persisted && outcome.folders.changed {
                outcome.folders.persisted_changed = true;
            }
            if persisted {
                prune_unreferenced_images(&self.dir, &cache).await;
            }
            return outcome;
        }
        let resolved = apply_folder_resolutions_from_refs(&active_entries, scan_dirs, &cache.folders);
        let root_tuples: Vec<(PathBuf, bool, String)> =
            scan_dirs.iter().map(|dir| (PathBuf::from(&dir.path), dir.recursive, dir.name_pattern.clone())).collect();
        let effective: Vec<std::borrow::Cow<'_, MetadataCacheEntry>> = resolved
            .iter()
            .map(|entry| {
                let track_override = overrides.get(&entry.file_path);
                let derived = track_override
                    .map(|_| crate::library::derive_music_names_for_path(Path::new(&entry.file_path), &root_tuples));
                crate::library::apply_override_to_entry_with_derived(entry, track_override, derived.as_ref())
            })
            .collect();
        let effective_refs: Vec<&MetadataCacheEntry> = effective.iter().map(|entry| &**entry).collect();
        let active_entry_keys = active_cache_keys_from_entries(effective_refs.iter().copied());
        dirty |= catalog_complete && cache.prune_stale_entries(&active_entry_keys);
        let candidates = candidates_from_entries(effective_refs.iter().copied());
        let persisted_artwork =
            self.run_artwork(config, &candidates, now_secs, cancelled, &mut cache, &mut outcome.artwork).await;
        let capped = cache.enforce_caps();
        let mut persisted = folders_persisted && persisted_artwork;
        if capped || dirty || !persisted {
            persisted = save_cache(&cache, &self.dir).await;
        }
        outcome.artwork.cache_persisted = persisted;
        outcome.folders.cache_persisted = persisted;
        outcome.cache_persisted = persisted;
        if persisted && outcome.folders.changed {
            outcome.folders.persisted_changed = true;
        }
        if persisted {
            prune_unreferenced_images(&self.dir, &cache).await;
        }
        outcome
    }

    /// Resolves every cluster whose stored decision is stale and
    /// saves periodically and on exit, so a stopped run keeps
    /// the folders finished so far without rewriting on every folder.
    ///
    /// A folder is a cluster, as in the `MusicBrainz` Picard
    /// cluster lookup: the sampled tracks vote as one release,
    /// never one file at a time. Candidates score like the beets
    /// autotagger weighted distance, in milli points: a strict
    /// artist plus title match scores 500 plus 300 per track,
    /// a duration within 3 seconds adds 200, and the album
    /// candidate scores 500 for a strict album title match plus
    /// 300 for sampled titles in its track list and 200 for
    /// matching durations. Only a candidate at or above the
    /// strong threshold applies; the artist candidate needs a
    /// strict majority of the sample, and below every threshold
    /// the folder stays unchanged and the miss is cached.
    pub async fn resolve_folders(
        &self,
        config: &DeezerConfig,
        clusters: &[FolderCluster],
        now_secs: i64,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
        cache: &mut DeezerCache,
    ) -> FolderRunSummary {
        let mut summary = FolderRunSummary { cache_persisted: true, ..FolderRunSummary::default() };
        let mut unsaved = 0usize;
        let mut changed_unsaved = false;
        for cluster in clusters {
            summary.folders += 1;
            if cancelled() {
                summary.stopped = true;
                break;
            }
            if let Some(existing) = cache.folders.get(&cluster.key) {
                if folder_decision_is_fresh(existing, &cluster.fingerprint, now_secs, config.cache_days) {
                    continue;
                }
            }
            match self.resolve_one_folder(cluster, now_secs, cancelled).await {
                Ok(decision) => {
                    let previous = cache.folders.get(&cluster.key);
                    let differs = previous != Some(&decision)
                        && (decision.role != FolderRole::Unresolved
                            || previous.is_some_and(|previous| previous.role != FolderRole::Unresolved));
                    summary.changed |= differs;
                    changed_unsaved |= differs;
                    match decision.role {
                        FolderRole::Artist => summary.artist += 1,
                        FolderRole::Album => summary.album += 1,
                        FolderRole::Unresolved => summary.unresolved += 1,
                    }
                    cache.folders.insert(cluster.key.clone(), decision);
                    unsaved += 1;
                    summary.cache_persisted = false;
                    if unsaved >= CACHE_SAVE_INTERVAL && save_cache(cache, &self.dir).await {
                        unsaved = 0;
                        summary.cache_persisted = true;
                        if changed_unsaved {
                            summary.persisted_changed = true;
                            changed_unsaved = false;
                        }
                    }
                }
                Err(FolderAbort::Failed) => {
                    summary.errors += 1;
                }
                Err(FolderAbort::Stopped) => {
                    warn!("Deezer folder resolution stopped at {}", cluster.display_name);
                    summary.stopped = true;
                    break;
                }
            }
        }
        if unsaved > 0 {
            summary.cache_persisted = save_cache(cache, &self.dir).await;
            if summary.cache_persisted && changed_unsaved {
                summary.persisted_changed = true;
            }
        }
        summary
    }

    async fn resolve_one_folder(
        &self,
        cluster: &FolderCluster,
        now_secs: i64,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<FolderDecision, FolderAbort> {
        let unresolved = || FolderDecision {
            role: FolderRole::Unresolved,
            artist: None,
            track_albums: BTreeMap::new(),
            fingerprint: cluster.fingerprint.clone(),
            updated_at: now_secs,
        };
        let sampled: Vec<&FolderTrack> = cluster.tracks.iter().take(FOLDER_SAMPLE_LIMIT).collect();
        let sampled_count = u32::try_from(sampled.len()).unwrap_or(u32::MAX).max(1);
        let mut strict_matches = 0u32;
        let mut duration_matches = 0u32;
        let mut track_albums: BTreeMap<String, String> = BTreeMap::new();
        for track in &sampled {
            if cancelled() {
                return Err(FolderAbort::Stopped);
            }
            match self.client.search_track(&cluster.display_name, &track.title).await {
                Ok(hits) => {
                    if let Some(hit) = pick_track_hit(&hits, &cluster.display_name, &track.title) {
                        strict_matches += 1;
                        if durations_close(track.duration_secs, hit.duration_secs) {
                            duration_matches += 1;
                        }
                        if !hit.album_title.trim().is_empty() {
                            track_albums.insert(track.relative_path.clone(), hit.album_title.trim().to_string());
                        }
                    }
                }
                Err(err) if err.stops_run() => return Err(FolderAbort::Stopped),
                Err(_) => return Err(FolderAbort::Failed),
            }
        }
        let needed = sampled_count / 2 + 1;
        let artist_score = (strict_matches * 800 + duration_matches * 200) / sampled_count;
        if strict_matches > 0 && strict_matches >= needed && artist_score >= ARTIST_STRONG_SCORE {
            return Ok(FolderDecision {
                role: FolderRole::Artist,
                artist: Some(cluster.display_name.clone()),
                track_albums,
                fingerprint: cluster.fingerprint.clone(),
                updated_at: now_secs,
            });
        }
        if cancelled() {
            return Err(FolderAbort::Stopped);
        }
        let hits = match self.client.search_album_by_title(&cluster.display_name).await {
            Ok(hits) => hits,
            Err(err) if err.stops_run() => return Err(FolderAbort::Stopped),
            Err(_) => return Err(FolderAbort::Failed),
        };
        let Some(hit) = hits.iter().find(|hit| titles_match(&hit.title, &cluster.display_name)) else {
            return Ok(unresolved());
        };
        let mut title_found = 0u32;
        let mut duration_found = 0u32;
        if hit.id > 0 {
            if cancelled() {
                return Err(FolderAbort::Stopped);
            }
            match self.client.album_tracks(hit.id).await {
                Ok(album_tracks) => {
                    for track in &sampled {
                        if let Some(found) = album_tracks.iter().find(|found| titles_match(&found.title, &track.title))
                        {
                            title_found += 1;
                            if durations_close(track.duration_secs, found.duration_secs) {
                                duration_found += 1;
                            }
                        }
                    }
                }
                Err(err) if err.stops_run() => return Err(FolderAbort::Stopped),
                Err(_) => return Err(FolderAbort::Failed),
            }
        }
        let album_score = 500 + 300 * title_found / sampled_count + 200 * duration_found / sampled_count;
        let album_artist = hit.artist_name.trim();
        // The 500 point base alone never resolves a folder: at least
        // one sampled track must appear in the album track list.
        if title_found > 0 && album_score > ALBUM_STRONG_SCORE && !album_artist.is_empty() {
            return Ok(FolderDecision {
                role: FolderRole::Album,
                artist: Some(album_artist.to_string()),
                track_albums: BTreeMap::new(),
                fingerprint: cluster.fingerprint.clone(),
                updated_at: now_secs,
            });
        }
        Ok(unresolved())
    }

    /// The artwork loops of [`DeezerService::run`] over an already
    /// loaded cache. Callers hold the run lock. Returns true when
    /// every change it made is persisted on disk.
    #[allow(clippy::too_many_lines)]
    async fn run_artwork(
        &self,
        config: &DeezerConfig,
        candidates: &[AlbumCandidate],
        now_secs: i64,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
        cache: &mut DeezerCache,
        summary: &mut DeezerRunSummary,
    ) -> bool {
        let mut error_count = 0usize;
        let mut first_error = String::new();
        let mut unsaved = 0usize;
        let mut note_error = |summary: &mut DeezerRunSummary, err: &DeezerError| {
            error_count += 1;
            if first_error.is_empty() {
                first_error = err.to_string();
            }
            summary.misses += 1;
        };

        for candidate in candidates {
            if summary.stopped || cancelled() {
                summary.stopped = true;
                break;
            }
            if is_unknown_artist(&candidate.artist) {
                continue;
            }
            let key = match &candidate.album {
                Some(album) => album_cache_key(&candidate.artist, album),
                None => track_cache_key(&candidate.artist, &candidate.title),
            };
            if cache.hit_file(&key, &self.dir).await.is_some() {
                continue;
            }
            if cache.miss_is_fresh(&key, now_secs, config.cache_days) {
                continue;
            }
            summary.looked_up += 1;
            let outcome = match &candidate.album {
                Some(album) => match self.client.search_album(&candidate.artist, album).await {
                    Ok(hits) => pick_album_hit(&hits, &candidate.artist, album)
                        .map(|hit| (hit.cover_xl.clone(), hit.cover_big.clone(), hit.artist_picture_xl.clone())),
                    Err(err) => {
                        if err.stops_run() {
                            warn!("Deezer artwork lookup stopped: {err}");
                            summary.stopped = true;
                        } else {
                            note_error(&mut *summary, &err);
                        }
                        continue;
                    }
                },
                None => match self.client.search_track(&candidate.artist, &candidate.title).await {
                    Ok(hits) => pick_track_hit(&hits, &candidate.artist, &candidate.title)
                        .map(|hit| (hit.cover_xl.clone(), hit.cover_big.clone(), hit.artist_picture_xl.clone())),
                    Err(err) => {
                        if err.stops_run() {
                            warn!("Deezer artwork lookup stopped: {err}");
                            summary.stopped = true;
                        } else {
                            note_error(&mut *summary, &err);
                        }
                        continue;
                    }
                },
            };
            let Some((cover_xl, cover_big, artist_picture)) = outcome else {
                cache.entries.insert(key, DeezerCacheEntry { file: None, updated_at: now_secs });
                summary.misses += 1;
                unsaved += 1;
                if unsaved >= CACHE_SAVE_INTERVAL && save_cache(cache, &self.dir).await {
                    unsaved = 0;
                }
                continue;
            };
            let cover_url = if cover_xl.trim().is_empty() { cover_big } else { cover_xl };
            match self.store_image(&key, &cover_url, &mut *summary).await {
                Ok(Some(file_name)) => {
                    cache.entries.insert(key.clone(), DeezerCacheEntry { file: Some(file_name), updated_at: now_secs });
                    summary.hits += 1;
                    unsaved += 1;
                }
                Ok(None) => {
                    cache.entries.insert(key.clone(), DeezerCacheEntry { file: None, updated_at: now_secs });
                    summary.misses += 1;
                    unsaved += 1;
                }
                Err(err) => {
                    if err.stops_run() {
                        warn!("Deezer artwork lookup stopped: {err}");
                        summary.stopped = true;
                        break;
                    }
                    note_error(&mut *summary, &err);
                    if err.caches_miss() {
                        cache.entries.insert(key.clone(), DeezerCacheEntry { file: None, updated_at: now_secs });
                        unsaved += 1;
                    }
                }
            }
            if unsaved >= CACHE_SAVE_INTERVAL && save_cache(cache, &self.dir).await {
                unsaved = 0;
            }
            // The artist picture rides along with a hit. A failed
            // picture download never discards the album cover.
            let artist_key = artist_cache_key(&candidate.artist);
            if !artist_picture.trim().is_empty()
                && cache.hit_file(&artist_key, &self.dir).await.is_none()
                && !cache.miss_is_fresh(&artist_key, now_secs, config.cache_days)
            {
                match self.store_image(&artist_key, &artist_picture, &mut *summary).await {
                    Ok(Some(file_name)) => {
                        cache
                            .entries
                            .insert(artist_key, DeezerCacheEntry { file: Some(file_name), updated_at: now_secs });
                        unsaved += 1;
                        if unsaved >= CACHE_SAVE_INTERVAL && save_cache(cache, &self.dir).await {
                            unsaved = 0;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if err.stops_run() {
                            warn!("Deezer artwork lookup stopped: {err}");
                            summary.stopped = true;
                            break;
                        }
                        debug!("Deezer artist picture for {} failed: {err}", candidate.artist);
                        if err.caches_miss() {
                            cache
                                .entries
                                .insert(artist_key.clone(), DeezerCacheEntry { file: None, updated_at: now_secs });
                            unsaved += 1;
                        }
                    }
                }
            }
        }

        if !summary.stopped {
            let mut seen_artists: HashSet<String> = HashSet::new();
            for candidate in candidates {
                if cancelled() {
                    summary.stopped = true;
                    break;
                }
                if is_unknown_artist(&candidate.artist) {
                    continue;
                }
                let artist_key = artist_cache_key(&candidate.artist);
                if !seen_artists.insert(artist_key.clone()) {
                    continue;
                }
                if cache.hit_file(&artist_key, &self.dir).await.is_some()
                    || cache.miss_is_fresh(&artist_key, now_secs, config.cache_days)
                {
                    continue;
                }
                summary.looked_up += 1;
                match self.client.search_artist(&candidate.artist).await {
                    Ok(hits) => {
                        if let Some(hit) = pick_artist_hit(&hits, &candidate.artist) {
                            match self.store_image(&artist_key, &hit.picture_xl.clone(), &mut *summary).await {
                                Ok(Some(file_name)) => {
                                    cache.entries.insert(
                                        artist_key,
                                        DeezerCacheEntry { file: Some(file_name), updated_at: now_secs },
                                    );
                                    summary.hits += 1;
                                    unsaved += 1;
                                }
                                Ok(None) => {
                                    cache
                                        .entries
                                        .insert(artist_key, DeezerCacheEntry { file: None, updated_at: now_secs });
                                    summary.misses += 1;
                                    unsaved += 1;
                                }
                                Err(err) => {
                                    if err.stops_run() {
                                        warn!("Deezer artwork lookup stopped: {err}");
                                        summary.stopped = true;
                                        break;
                                    }
                                    note_error(&mut *summary, &err);
                                    if err.caches_miss() {
                                        cache
                                            .entries
                                            .insert(artist_key, DeezerCacheEntry { file: None, updated_at: now_secs });
                                        unsaved += 1;
                                    }
                                }
                            }
                        } else {
                            cache.entries.insert(artist_key, DeezerCacheEntry { file: None, updated_at: now_secs });
                            summary.misses += 1;
                            unsaved += 1;
                        }
                    }
                    Err(err) => {
                        if err.stops_run() {
                            warn!("Deezer artwork lookup stopped: {err}");
                            summary.stopped = true;
                            break;
                        }
                        note_error(&mut *summary, &err);
                        continue;
                    }
                }
                if unsaved >= CACHE_SAVE_INTERVAL && save_cache(cache, &self.dir).await {
                    unsaved = 0;
                }
            }
        }

        if unsaved > 0 && save_cache(cache, &self.dir).await {
            unsaved = 0;
        }
        if error_count > 0 {
            warn!("Deezer artwork lookup finished with {error_count} errors (first: {first_error})");
        }
        if summary.hits > 0 || summary.downloads > 0 {
            info!(
                "Deezer artwork lookup: {} hits, {} misses, {} downloads",
                summary.hits, summary.misses, summary.downloads
            );
        }
        unsaved == 0
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::library::{MusicMetadata, UNKNOWN_ARTIST};
    use std::sync::Arc as StdArc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(in crate::library) const REAL_JPEG: &[u8] = include_bytes!("../../../../resources/maintenance.jpg");

    fn track_hit(artist: &str, title: &str) -> TrackSearchHit {
        TrackSearchHit {
            artist_name: artist.to_string(),
            artist_picture_xl: String::new(),
            title: title.to_string(),
            album_title: String::new(),
            duration_secs: None,
            cover_xl: "xl".to_string(),
            cover_big: "big".to_string(),
        }
    }

    #[test]
    fn match_matrix_exact_contained_ratio_diacritics_and_wrong_artist() {
        assert!(artists_match("The Artist", "the artist"));
        assert!(artists_match("Beyoncé", "beyonce"));
        assert!(artists_match("AC/DC!", "acdc"));
        assert!(!artists_match("The Artist", "Other Artist"));
        assert!(!artists_match("", "The Artist"));
        assert!(!artists_match("The Artist", ""));

        assert!(titles_match("Song", "S!ong"));
        assert!(titles_match("Song", "Songx"));
        assert!(!titles_match("Song", "Songxy"));
        assert!(!titles_match("Blue Sky", "Blue Skies Tonight"));
        assert!(titles_match("Café del Mar", "cafe del mar"));
        assert!(!titles_match("", "Song"));
        assert!(!titles_match("Song", ""));
    }

    #[test]
    fn pick_functions_require_strict_artist_and_title() {
        let hits = vec![track_hit("Other", "Song"), track_hit("The Artist", "Wrong"), track_hit("The Artist", "Song")];
        let picked = pick_track_hit(&hits, "The Artist", "Song").expect("strict hit");
        assert_eq!(picked.title, "Song");
        assert_eq!(picked.artist_name, "The Artist");
        assert!(pick_track_hit(&hits, "The Artist", "Missing").is_none());
        assert!(pick_track_hit(&hits, "Nobody", "Song").is_none());

        let albums = vec![AlbumSearchHit {
            id: 1,
            artist_name: "A".to_string(),
            artist_picture_xl: String::new(),
            title: "Alb".to_string(),
            cover_xl: "x".to_string(),
            cover_big: String::new(),
        }];
        assert!(pick_album_hit(&albums, "A", "Alb").is_some());
        assert!(pick_album_hit(&albums, "B", "Alb").is_none());
    }

    fn entry(path: &str, artist: &str, album: &str, title: &str, cover: Option<&str>) -> MetadataCacheEntry {
        MetadataCacheEntry {
            uuid: format!("uuid-{path}"),
            file_path: path.to_string(),
            file_size: 1,
            file_modified: 1,
            metadata: MediaMetadata::Music(MusicMetadata {
                title: title.to_string(),
                artist: artist.to_string(),
                album_artist: Some(artist.to_string()),
                album: album.to_string(),
                cover_path: cover.map(str::to_string),
                ..MusicMetadata::default()
            }),
            thumbnail_hash: None,
            thumbnail_mtime: None,
        }
    }

    #[test]
    fn candidates_skip_albums_with_existing_art() {
        let entries = vec![
            entry("/m/a/01.mp3", "Art", "Covered", "One", Some("/m/a/cover.jpg")),
            entry("/m/a/02.mp3", "Art", "Covered", "Two", None),
            entry("/m/b/01.mp3", "Solo", "Open", "Three", None),
            entry("/m/c/01.mp3", "Thumb", "HasThumb", "Four", None),
        ];
        let mut thumb = entry("/m/c/02.mp3", "Thumb", "HasThumb", "Five", None);
        thumb.thumbnail_hash = Some("hash".to_string());
        let entries = [entries.as_slice(), &[thumb]].concat();
        let candidates = candidates_from_entries(&entries);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].artist, "Solo");
        assert_eq!(candidates[0].album.as_deref(), Some("Open"));
        assert_eq!(candidates[0].title, "Three");
    }

    #[test]
    fn unknown_album_singles_are_candidates_individually() {
        let entries = vec![
            entry("/m/a/one.mp3", "Art", "Unknown Album", "One", None),
            entry("/m/a/two.mp3", "Art", "Unknown Album", "Two", None),
            entry("/m/b/one.mp3", "Art", "unknown album", "One", Some("/m/b/cover.jpg")),
        ];
        let candidates = candidates_from_entries(&entries);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].artist, "Art");
        assert_eq!(candidates[0].album, None);
        assert_eq!(candidates[0].title, "Two");
    }

    pub(in crate::library) struct MockServer {
        pub(in crate::library) base: String,
        requests: StdArc<Mutex<Vec<String>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl MockServer {
        pub(in crate::library) fn count(&self, needle: &str) -> usize {
            self.requests
                .try_lock()
                .map_or(0, |requests| requests.iter().filter(|request| request.contains(needle)).count())
        }

        pub(in crate::library) fn stop(self) { self.handle.abort(); }
    }

    pub(in crate::library) async fn start_mock<F>(handler: F) -> MockServer
    where
        F: Fn(&str, &str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let port = listener.local_addr().expect("mock addr").port();
        let requests: StdArc<Mutex<Vec<String>>> = StdArc::new(Mutex::new(Vec::new()));
        let logged = StdArc::clone(&requests);
        let handler = StdArc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let logged = StdArc::clone(&logged);
                let handler = StdArc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => buf.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let request_line = text.lines().next().unwrap_or_default().to_string();
                    let path = request_line.split_whitespace().nth(1).unwrap_or_default().to_string();
                    logged.lock().await.push(request_line.clone());
                    let (status, content_type, body) = handler(&path, &text);
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.flush().await;
                });
            }
        });
        MockServer { base: format!("http://127.0.0.1:{port}"), requests, handle }
    }

    pub(super) fn test_client(base: &str) -> DeezerClient {
        let http = reqwest::Client::builder().no_proxy().build().expect("test client");
        let image_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("test image client");
        DeezerClient::with_base_url(http, image_http, 10, base)
    }

    pub(super) fn enabled_config() -> DeezerConfig {
        DeezerConfig { enabled: true, rate_limit_per_sec: 10, cache_days: 30, similar_artists: false }
    }

    fn album_candidate() -> AlbumCandidate {
        AlbumCandidate {
            artist: "Nilufer".to_string(),
            album: Some("Test Album".to_string()),
            title: "Song".to_string(),
        }
    }

    #[tokio::test]
    async fn hit_downloads_album_and_artist_images_and_caches() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Image URLs in the mock reply use the request Host, so
        // the handler needs no server address up front.
        let server = start_mock(move |path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") {
                let body = format!(
                    "{{\"data\":[{{\"title\":\"Test Album\",\"cover_xl\":\"http://{host}/img.jpg\",\"cover_big\":\"http://{host}/img-big.jpg\",\"artist\":{{\"name\":\"Nilufer\",\"picture_xl\":\"http://{host}/artist.jpg\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/img") || path.starts_with("/artist") {
                (200, "image/jpeg", REAL_JPEG.to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let summary = service.run(&enabled_config(), &[album_candidate()], 1_700_000_000, &|| false).await;
        assert_eq!(summary.looked_up, 1);
        assert_eq!(summary.hits, 1);
        assert_eq!(summary.downloads, 2);
        assert_eq!(summary.misses, 0);
        assert!(!summary.stopped);

        let cache = DeezerCache::load(&dir.path().join("deezer")).await;
        let key = album_cache_key("Nilufer", "Test Album");
        let file = cache.entries.get(&key).and_then(|entry| entry.file.clone()).expect("cached album file");
        let stored = tokio::fs::read(dir.path().join("deezer").join(&file)).await.expect("stored image");
        assert_eq!(stored, REAL_JPEG);

        let artwork = load_artwork(&dir.path().join("deezer")).await;
        assert_eq!(artwork.album_cover("Nilufer", "Test Album"), Some(file));
        assert!(artwork.artist_cover("Nilufer").is_some());
        assert_eq!(server.count("/search/album"), 1);
        assert_eq!(server.count("/img.jpg"), 1);

        // A second run serves the hit from cache without requests.
        let before = server.requests.lock().await.len();
        let again = service.run(&enabled_config(), &[album_candidate()], 1_700_000_100, &|| false).await;
        assert_eq!(again.looked_up, 0);
        assert_eq!(server.requests.lock().await.len(), before);
        server.stop();
    }

    #[tokio::test]
    async fn miss_is_cached_until_cache_days_pass() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.starts_with("/search") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let now = 1_700_000_000i64;
        let first = service.run(&enabled_config(), &[album_candidate()], now, &|| false).await;
        assert_eq!(first.hits, 0);
        assert!(first.misses >= 1);
        assert_eq!(server.count("/search/album"), 1);

        let second = service.run(&enabled_config(), &[album_candidate()], now + DAY_SECS, &|| false).await;
        assert_eq!(second.looked_up, 0);
        assert_eq!(server.count("/search/album"), 1);

        let third = service.run(&enabled_config(), &[album_candidate()], now + 31 * DAY_SECS, &|| false).await;
        assert_eq!(third.looked_up, 2);
        assert_eq!(server.count("/search/album"), 2);
        server.stop();
    }

    #[tokio::test]
    async fn rate_limit_response_stops_the_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.starts_with("/search") {
                (429, "application/json", b"{\"error\":\"slow down\"}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let second = AlbumCandidate {
            artist: "Other".to_string(),
            album: Some("Elsewhere".to_string()),
            title: "Tune".to_string(),
        };
        let summary = service.run(&enabled_config(), &[album_candidate(), second], 1_700_000_000, &|| false).await;
        assert!(summary.stopped);
        assert_eq!(summary.looked_up, 1);
        assert_eq!(server.count("/search/album"), 1);
        server.stop();
    }

    #[tokio::test]
    async fn quota_error_in_a_200_body_stops_the_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.starts_with("/search") {
                (200, "application/json", b"{\"error\":{\"type\":\"Exception\",\"code\":4}}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let second = AlbumCandidate {
            artist: "Other".to_string(),
            album: Some("Elsewhere".to_string()),
            title: "Tune".to_string(),
        };
        let summary = service.run(&enabled_config(), &[album_candidate(), second], 1_700_000_000, &|| false).await;
        assert!(summary.stopped);
        assert_eq!(summary.looked_up, 1);
        assert_eq!(server.count("/search/album"), 1);
        server.stop();
    }

    #[tokio::test]
    async fn quotes_in_names_do_not_break_the_query() {
        let server = start_mock(|_path: &str, _text: &str| (200, "application/json", b"{\"data\":[]}".to_vec())).await;
        let client = DeezerClient::with_base_url(reqwest::Client::new(), reqwest::Client::new(), 10, &server.base);
        let hits = client.search_track("The \"Band\"", "Song \"Live\"").await.expect("search");
        assert_eq!(hits, Vec::new());
        let logged = server.requests.lock().await.clone();
        assert_eq!(logged.len(), 1);
        assert!(!logged[0].contains("%22Band%22"), "inner quotes removed: {}", logged[0]);
        assert_eq!(query_term("a \"b\" c"), "a  b  c");
        assert_eq!(query_term("\"x\""), "x");
        server.stop();
    }

    #[tokio::test]
    async fn artist_search_quotes_do_not_break_the_query() {
        let server = start_mock(|_path: &str, _text: &str| (200, "application/json", b"{\"data\":[]}".to_vec())).await;
        let client = test_client(&server.base);
        let hits = client.search_artist("The \"Band\"").await.expect("artist search");
        assert_eq!(hits, Vec::new());
        let logged = server.requests.lock().await.clone();
        assert_eq!(logged.len(), 1);
        assert!(!logged[0].contains("%22Band%22"), "inner quotes removed: {}", logged[0]);
        server.stop();
    }

    #[tokio::test]
    async fn oversized_json_response_is_rejected() {
        let server = start_mock(|path: &str, _text: &str| {
            if path.starts_with("/search") {
                (200, "application/json", vec![b'x'; 4 * 1024 * 1024 + 1])
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let client = test_client(&server.base);
        assert_eq!(
            client.search_track("Artist", "Title").await,
            Err(DeezerError::Transport("JSON response exceeds 4194304 bytes".to_string()))
        );
        server.stop();
    }

    #[tokio::test]
    async fn album_candidate_without_track_matches_stays_unresolved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.starts_with("/album/42/tracks") {
                // Album track items carry no album object.
                let body = "{\"data\":[\
                    {\"title\":\"Other One\",\"duration\":180,\"artist\":{\"name\":\"Someone Else\",\"picture_xl\":\"\"}},\
                    {\"title\":\"Other Two\",\"duration\":180,\"artist\":{\"name\":\"Someone Else\",\"picture_xl\":\"\"}}\
                ]}";
                (200, "application/json", body.as_bytes().to_vec())
            } else if path.starts_with("/search/album") {
                let body = "{\"data\":[{\"id\":42,\"title\":\"Mix\",\
                            \"cover_xl\":\"\",\"cover_big\":\"\",\
                            \"artist\":{\"name\":\"Someone Else\",\"picture_xl\":\"\"}}]}";
                (200, "application/json", body.as_bytes().to_vec())
            } else if path.starts_with("/search") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries =
            vec![rule_c_entry("/lib/Mix/Alpha.mp3", "Mix", "Alpha"), rule_c_entry("/lib/Mix/Beta.mp3", "Mix", "Beta")];
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].display_name, "Mix");
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert_eq!(summary.album, 0);
        assert_eq!(summary.unresolved, 1);
        assert_eq!(summary.errors, 0);
        let decision = &cache.folders[&clusters[0].key];
        assert_eq!(decision.role, FolderRole::Unresolved);
        assert_eq!(decision.artist, None);
        server.stop();
    }

    #[tokio::test]
    async fn album_tracks_failure_writes_no_folder_decision() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.starts_with("/album/42/tracks") {
                (404, "text/plain", b"no".to_vec())
            } else if path.starts_with("/search/album") {
                let body = "{\"data\":[{\"id\":42,\"title\":\"Mix\",\
                            \"cover_xl\":\"\",\"cover_big\":\"\",\
                            \"artist\":{\"name\":\"Someone Else\",\"picture_xl\":\"\"}}]}";
                (200, "application/json", body.as_bytes().to_vec())
            } else if path.starts_with("/search") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![rule_c_entry("/lib/Mix/Alpha.mp3", "Mix", "Alpha")];
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        assert_eq!(clusters.len(), 1);
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.album, 0);
        assert!(cache.folders.is_empty(), "a failed album track lookup writes no decision");
        server.stop();
    }

    #[tokio::test]
    async fn half_of_sample_does_not_resolve_folder_as_artist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            if path.starts_with("/search/album") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else if path.starts_with("/search") && text.contains("Alpha") {
                (200, "application/json", track_hit_json("Half", "Alpha", "Some Album", 202))
            } else if path.starts_with("/search") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![
            rule_c_entry("/lib/Half/Alpha.mp3", "Half", "Alpha"),
            rule_c_entry("/lib/Half/Beta.mp3", "Half", "Beta"),
        ];
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        assert_eq!(clusters.len(), 1);
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert_eq!(summary.artist, 0);
        assert_eq!(summary.unresolved, 1);
        let decision = &cache.folders[&clusters[0].key];
        assert_eq!(decision.role, FolderRole::Unresolved);
        server.stop();
    }

    #[tokio::test]
    async fn oversized_and_non_image_downloads_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock({
            move |path: &str, text: &str| {
                let host = text
                    .lines()
                    .find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                    })
                    .unwrap_or_else(|| "127.0.0.1".to_string());
                if path.starts_with("/search/album") {
                    let body = format!(
                        "{{\"data\":[{{\"title\":\"Test Album\",\"cover_xl\":\"http://{host}/big.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Nilufer\",\"picture_xl\":\"\"}}}}]}}"
                    );
                    (200, "application/json", body.into_bytes())
                } else if path.starts_with("/big.jpg") {
                    (200, "image/jpeg", vec![7u8; MAX_IMAGE_BYTES + 16])
                } else if path.starts_with("/text.jpg") {
                    (200, "text/plain", b"not an image".to_vec())
                } else {
                    (404, "text/plain", b"no".to_vec())
                }
            }
        })
        .await;
        let client = test_client(&server.base);
        assert!(matches!(client.download_image(&format!("{}/big.jpg", server.base)).await, Err(DeezerError::TooLarge)));
        assert!(matches!(
            client.download_image(&format!("{}/text.jpg", server.base)).await,
            Err(DeezerError::BadContentType(_))
        ));

        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let summary = service.run(&enabled_config(), &[album_candidate()], 1_700_000_000, &|| false).await;
        assert_eq!(summary.hits, 0);
        assert_eq!(summary.downloads, 0);
        let cache = DeezerCache::load(&dir.path().join("deezer")).await;
        let key = album_cache_key("Nilufer", "Test Album");
        assert_eq!(cache.entries.get(&key).and_then(|entry| entry.file.as_deref()), None);
        server.stop();
    }

    #[test]
    fn image_url_check_accepts_only_https_dzcdn_hosts() {
        let client = DeezerClient::new(reqwest::Client::new(), reqwest::Client::new(), 10);
        for accepted in [
            "https://cdn-images.dzcdn.net/images/cover/1000x1000-000000.jpg",
            "https://E-CDNS-IMAGES.DZCDN.NET/images/cover/1000x1000-000000.jpg",
            "https://dzcdn.net/images/cover/1000x1000-000000.jpg",
        ] {
            assert_eq!(client.validate_image_url(accepted), Ok(()), "accepted: {accepted}");
        }
        for rejected in [
            "http://cdn-images.dzcdn.net/images/cover/1000x1000-000000.jpg",
            "https://evildzcdn.net/images/cover/1000x1000-000000.jpg",
            "https://dzcdn.net.evil.com/images/cover/1000x1000-000000.jpg",
            "https://127.0.0.1/images/cover/1000x1000-000000.jpg",
            "file:///etc/passwd",
            "not-a-url",
        ] {
            assert_eq!(
                client.validate_image_url(rejected),
                Err(DeezerError::InvalidImageUrl(rejected.to_string())),
                "rejected: {rejected}"
            );
            assert!(!DeezerError::InvalidImageUrl(rejected.to_string()).stops_run());
        }
    }

    #[tokio::test]
    async fn rejected_image_url_sends_no_request() {
        let server = start_mock(|_path: &str, _text: &str| (200, "image/jpeg", REAL_JPEG.to_vec())).await;
        let port = server.base.rsplit(':').next().expect("mock port");
        let client = test_client(&server.base);
        for rejected in [
            "http://cdn-images.dzcdn.net/img.jpg",
            "https://evildzcdn.net/img.jpg",
            "https://dzcdn.net.evil.com/img.jpg",
            "file:///etc/passwd",
            "not-a-url",
        ] {
            assert_eq!(
                client.download_image(rejected).await,
                Err(DeezerError::InvalidImageUrl(rejected.to_string())),
                "rejected: {rejected}"
            );
        }
        let loopback_https = format!("https://127.0.0.1:{port}/img.jpg");
        assert_eq!(
            client.download_image(&loopback_https).await,
            Err(DeezerError::InvalidImageUrl(loopback_https.clone()))
        );
        // The production constructor refuses even the base URL host.
        let strict = DeezerClient::new(
            reqwest::Client::builder().no_proxy().build().expect("strict client"),
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("strict image client"),
            10,
        );
        let local = format!("{}/img.jpg", server.base);
        assert_eq!(strict.download_image(&local).await, Err(DeezerError::InvalidImageUrl(local.clone())));
        assert_eq!(server.requests.lock().await.len(), 0);
        server.stop();
    }

    #[tokio::test]
    async fn image_redirect_to_refused_host_is_rejected() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.expect("bind redirect mock");
        let port = listener.local_addr().expect("redirect mock addr").port();
        let base = format!("http://127.0.0.1:{port}");
        let seen_paths = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let seen_for_server = std::sync::Arc::clone(&seen_paths);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let seen_for_connection = std::sync::Arc::clone(&seen_for_server);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let Ok(read) = socket.read(&mut buf).await else { return };
                    let text = String::from_utf8_lossy(&buf[..read]).into_owned();
                    let path = text
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_string();
                    seen_for_connection.lock().await.push(path.clone());
                    let response = if path.starts_with("/redir.jpg") {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.2:{port}/secret.jpg\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: 10\r\nConnection: close\r\n\r\njpeg-bytes"
                            .to_string()
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let client = test_client(&base);
        assert_eq!(
            client.download_image(&format!("{base}/redir.jpg")).await,
            Err(DeezerError::InvalidImageUrl(format!("http://127.0.0.2:{port}/secret.jpg")))
        );
        assert_eq!(*seen_paths.lock().await, vec!["/redir.jpg".to_string()]);
        handle.abort();
    }

    #[tokio::test]
    async fn image_redirect_to_allowed_host_is_followed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind redirect mock");
        let port = listener.local_addr().expect("redirect mock addr").port();
        let base = format!("http://127.0.0.1:{port}");
        let seen_paths = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let seen_for_server = std::sync::Arc::clone(&seen_paths);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let seen_for_connection = std::sync::Arc::clone(&seen_for_server);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let Ok(read) = socket.read(&mut buf).await else { return };
                    let text = String::from_utf8_lossy(&buf[..read]).into_owned();
                    let path = text
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_string();
                    seen_for_connection.lock().await.push(path.clone());
                    let response = if path.starts_with("/redir.jpg") {
                        "HTTP/1.1 302 Found\r\nLocation: /cover.jpg\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .as_bytes()
                            .to_vec()
                    } else {
                        let mut response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            REAL_JPEG.len()
                        )
                        .into_bytes();
                        response.extend_from_slice(REAL_JPEG);
                        response
                    };
                    let _ = socket.write_all(&response).await;
                });
            }
        });
        let client = test_client(&base);
        assert_eq!(client.download_image(&format!("{base}/redir.jpg")).await, Ok((REAL_JPEG.to_vec(), "jpg")));
        assert_eq!(*seen_paths.lock().await, vec!["/redir.jpg".to_string(), "/cover.jpg".to_string()]);
        handle.abort();
    }

    #[tokio::test]
    async fn downloaded_image_is_stored_fully_without_temp_leftovers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock({
            move |path: &str, text: &str| {
                let host = text
                    .lines()
                    .find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                    })
                    .unwrap_or_else(|| "127.0.0.1".to_string());
                if path.starts_with("/search/album") {
                    let body = format!(
                        "{{\"data\":[{{\"title\":\"Test Album\",\"cover_xl\":\"http://{host}/cover.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Nilufer\",\"picture_xl\":\"\"}}}}]}}"
                    );
                    (200, "application/json", body.into_bytes())
                } else if path.starts_with("/search/artist") {
                    (200, "application/json", b"{\"data\":[]}".to_vec())
                } else if path.starts_with("/cover.jpg") {
                    (200, "image/jpeg", REAL_JPEG.to_vec())
                } else {
                    (404, "text/plain", b"no".to_vec())
                }
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let summary = service.run(&enabled_config(), &[album_candidate()], 1_700_000_000, &|| false).await;
        assert_eq!(summary.downloads, 1);
        let deezer_dir = dir.path().join("deezer");
        let cache = DeezerCache::load(&deezer_dir).await;
        let key = album_cache_key("Nilufer", "Test Album");
        let file = cache.entries.get(&key).and_then(|entry| entry.file.as_deref()).expect("hit stored").to_string();
        assert_eq!(tokio::fs::read(deezer_dir.join(&file)).await.expect("image stored"), REAL_JPEG);
        let mut names = Vec::new();
        let mut entries = tokio::fs::read_dir(&deezer_dir).await.expect("deezer dir");
        while let Some(entry) = entries.next_entry().await.expect("dir entry") {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        let mut expected = vec!["cache.json".to_string(), file];
        expected.sort();
        assert_eq!(names, expected);
        server.stop();
    }

    #[cfg(windows)]
    #[test]
    fn folder_cache_key_keeps_windows_drive_prefix() {
        assert_ne!(
            folder_cache_key(Path::new(r"C:\Music"), Path::new("Foo")),
            folder_cache_key(Path::new(r"D:\Music"), Path::new("Foo"))
        );
    }

    #[tokio::test]
    async fn refused_cover_url_counts_as_a_miss_without_a_download() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.starts_with("/search/album") {
                let body = "{\"data\":[{\"title\":\"Test Album\",\"cover_xl\":\"https://evildzcdn.net/img.jpg\",\
                            \"cover_big\":\"\",\"artist\":{\"name\":\"Nilufer\",\"picture_xl\":\"\"}}]}";
                (200, "application/json", body.as_bytes().to_vec())
            } else if path.starts_with("/search/artist") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let summary = service.run(&enabled_config(), &[album_candidate()], 1_700_000_000, &|| false).await;
        assert_eq!(summary.looked_up, 2);
        assert_eq!(summary.hits, 0);
        assert_eq!(summary.downloads, 0);
        assert_eq!(summary.misses, 2);
        assert!(!summary.stopped);
        assert_eq!(server.count("/img.jpg"), 0);
        server.stop();
    }

    #[tokio::test]
    async fn disabled_config_makes_zero_requests() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|_path: &str, _text: &str| (200, "application/json", b"{\"data\":[]}".to_vec())).await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut config = enabled_config();
        config.enabled = false;
        let summary = service.run(&config, &[album_candidate()], 1_700_000_000, &|| false).await;
        assert_eq!(summary, DeezerRunSummary::default());
        assert_eq!(server.requests.lock().await.len(), 0);
        server.stop();
    }

    fn scan_dirs() -> Vec<MusicScanDir> {
        vec![MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }]
    }

    fn rule_c_entry(path: &str, album: &str, title: &str) -> MetadataCacheEntry {
        MetadataCacheEntry {
            uuid: format!("uuid-{path}"),
            file_path: path.to_string(),
            file_size: 1,
            file_modified: 1,
            metadata: MediaMetadata::Music(MusicMetadata {
                title: title.to_string(),
                artist: UNKNOWN_ARTIST.to_string(),
                album_artist: Some(UNKNOWN_ARTIST.to_string()),
                album: album.to_string(),
                duration_secs: Some(200),
                artists: vec![UNKNOWN_ARTIST.to_string()],
                album_artists: vec![UNKNOWN_ARTIST.to_string()],
                ..MusicMetadata::default()
            }),
            thumbnail_hash: None,
            thumbnail_mtime: None,
        }
    }

    fn music_of(entry: &MetadataCacheEntry) -> &MusicMetadata {
        match &entry.metadata {
            MediaMetadata::Music(metadata) => metadata,
            _ => panic!("music entry expected"),
        }
    }

    fn track_hit_json(artist: &str, title: &str, album: &str, duration: u32) -> Vec<u8> {
        format!(
            "{{\"data\":[{{\"title\":\"{title}\",\"duration\":{duration},\"artist\":{{\"name\":\"{artist}\",\"picture_xl\":\"\"}},\"album\":{{\"title\":\"{album}\",\"cover_xl\":\"\",\"cover_big\":\"\"}}}}]}}"
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn majority_artist_match_resolves_folder_as_artist_with_track_albums() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            if path.starts_with("/search/album") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else if path.starts_with("/search") {
                let (title, album) = if text.contains("Away") {
                    ("Away", "First Album")
                } else if text.contains("Canim") {
                    ("Canim", "Second Album")
                } else {
                    ("Sevgilim", "First Album")
                };
                (200, "application/json", track_hit_json("Dario Moreno", title, album, 202))
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![
            rule_c_entry("/lib/DarioMoreno/Sevgilim.mp3", "Dario Moreno", "Sevgilim"),
            rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away"),
            rule_c_entry("/lib/DarioMoreno/Canim.mp3", "Dario Moreno", "Canim"),
        ];
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].key, folder_cache_key(Path::new("/lib"), Path::new("DarioMoreno")));
        assert_eq!(clusters[0].display_name, "Dario Moreno");
        assert_eq!(
            clusters[0].tracks.iter().map(|track| track.file_name.as_str()).collect::<Vec<_>>(),
            vec!["Away.mp3", "Canim.mp3", "Sevgilim.mp3"]
        );

        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert_eq!(
            summary,
            FolderRunSummary {
                folders: 1,
                artist: 1,
                album: 0,
                unresolved: 0,
                errors: 0,
                stopped: false,
                changed: true,
                cache_persisted: true,
                persisted_changed: true
            }
        );
        let decision = &cache.folders[&clusters[0].key];
        assert_eq!(decision.role, FolderRole::Artist);
        assert_eq!(decision.artist.as_deref(), Some("Dario Moreno"));
        assert_eq!(decision.fingerprint, clusters[0].fingerprint);
        assert_eq!(decision.updated_at, 1_700_000_000);
        assert_eq!(
            decision.track_albums,
            BTreeMap::from([
                ("Away.mp3".to_string(), "First Album".to_string()),
                ("Canim.mp3".to_string(), "Second Album".to_string()),
                ("Sevgilim.mp3".to_string(), "First Album".to_string()),
            ])
        );
        assert_eq!(server.count("/search?"), 3);
        assert_eq!(server.count("/search/album"), 0);

        let resolved = apply_folder_resolutions(&entries, &scan_dirs(), &cache.folders);
        let by_name: BTreeMap<&str, &MusicMetadata> = resolved
            .iter()
            .map(|entry| (Path::new(&entry.file_path).file_name().unwrap().to_str().unwrap(), music_of(entry)))
            .collect();
        assert_eq!(by_name["Away.mp3"].artist, "Dario Moreno");
        assert_eq!(by_name["Away.mp3"].album, "First Album");
        assert_eq!(by_name["Away.mp3"].album_artist.as_deref(), Some("Dario Moreno"));
        assert_eq!(by_name["Canim.mp3"].album, "Second Album");
        assert_eq!(by_name["Sevgilim.mp3"].album, "First Album");
        server.stop();
    }

    #[tokio::test]
    async fn minority_then_album_hit_sets_the_album_artist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            if path.starts_with("/album/42/tracks") {
                let body = "{\"data\":[\
                    {\"title\":\"Alpha\",\"duration\":180,\"artist\":{\"name\":\"Various Artists\",\"picture_xl\":\"\"},\"album\":{\"title\":\"Derleme\",\"cover_xl\":\"\",\"cover_big\":\"\"}},\
                    {\"title\":\"Beta\",\"duration\":179,\"artist\":{\"name\":\"Various Artists\",\"picture_xl\":\"\"},\"album\":{\"title\":\"Derleme\",\"cover_xl\":\"\",\"cover_big\":\"\"}}\
                ]}";
                (200, "application/json", body.as_bytes().to_vec())
            } else if path.starts_with("/search/album") {
                let body = "{\"data\":[{\"id\":42,\"title\":\"Derleme\",\"cover_xl\":\"\",\"cover_big\":\"\",\"artist\":{\"name\":\"Various Artists\",\"picture_xl\":\"\"}}]}";
                (200, "application/json", body.as_bytes().to_vec())
            } else if path.starts_with("/search") {
                if text.contains("Alpha") {
                    (200, "application/json", track_hit_json("Derleme", "Alpha", "Fake Album", 180))
                } else {
                    (200, "application/json", b"{\"data\":[]}".to_vec())
                }
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![
            rule_c_entry("/lib/Derleme/Alpha.mp3", "Derleme", "Alpha"),
            rule_c_entry("/lib/Derleme/Beta.mp3", "Derleme", "Beta"),
            rule_c_entry("/lib/Derleme/Gamma.mp3", "Derleme", "Gamma"),
        ];
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].display_name, "Derleme");

        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert_eq!(
            summary,
            FolderRunSummary {
                folders: 1,
                artist: 0,
                album: 1,
                unresolved: 0,
                errors: 0,
                stopped: false,
                changed: true,
                cache_persisted: true,
                persisted_changed: true
            }
        );
        let decision = &cache.folders[&clusters[0].key];
        assert_eq!(decision.role, FolderRole::Album);
        assert_eq!(decision.artist.as_deref(), Some("Various Artists"));
        assert!(decision.track_albums.is_empty());
        assert_eq!(server.count("/search/album"), 1);
        assert_eq!(server.count("/album/42/tracks"), 1);

        let resolved = apply_folder_resolutions(&entries, &scan_dirs(), &cache.folders);
        let music = music_of(&resolved[0]);
        assert_eq!(music.artist, UNKNOWN_ARTIST);
        assert_eq!(music.album, "Derleme");
        assert_eq!(music.album_artist.as_deref(), Some("Various Artists"));
        assert_eq!(music.album_artists, vec!["Various Artists".to_string()]);
        server.stop();
    }

    #[tokio::test]
    async fn no_hit_leaves_the_folder_unresolved_and_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.starts_with("/search") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![rule_c_entry("/lib/Guncel/Sir.mp3", "Guncel", "Sir")];
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert_eq!(
            summary,
            FolderRunSummary {
                folders: 1,
                artist: 0,
                album: 0,
                unresolved: 1,
                errors: 0,
                stopped: false,
                changed: false,
                cache_persisted: true,
                persisted_changed: false
            }
        );
        let decision = &cache.folders[&clusters[0].key];
        assert_eq!(decision.role, FolderRole::Unresolved);
        assert_eq!(decision.artist, None);
        let resolved = apply_folder_resolutions(&entries, &scan_dirs(), &cache.folders);
        let music = music_of(&resolved[0]);
        assert_eq!(music.artist, UNKNOWN_ARTIST);
        assert_eq!(music.album, "Guncel");
        assert_eq!(music.album_artist.as_deref(), Some(UNKNOWN_ARTIST));
        server.stop();
    }

    #[tokio::test]
    async fn fingerprint_gates_recomputation_and_misses_expire() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            if path.starts_with("/search/album") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else if path.starts_with("/search") {
                let title =
                    ["Away", "Canim", "Sevgilim", "Zen"].iter().find(|title| text.contains(**title)).unwrap_or(&"Away");
                (200, "application/json", track_hit_json("Dario Moreno", title, "First Album", 200))
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let config = enabled_config();
        let now = 1_700_000_000i64;
        let mut entries = vec![
            rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away"),
            rule_c_entry("/lib/DarioMoreno/Canim.mp3", "Dario Moreno", "Canim"),
            rule_c_entry("/lib/DarioMoreno/Sevgilim.mp3", "Dario Moreno", "Sevgilim"),
        ];
        let mut cache = DeezerCache::default();
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        let first = service.resolve_folders(&config, &clusters, now, &|| false, &mut cache).await;
        assert_eq!(first.artist, 1);
        assert_eq!(server.count("/search?"), 3);

        // Same fingerprint: fresh, no new requests.
        let again = service.resolve_folders(&config, &clusters, now + 90 * DAY_SECS, &|| false, &mut cache).await;
        assert_eq!(again, FolderRunSummary { folders: 1, cache_persisted: true, ..FolderRunSummary::default() });
        assert_eq!(server.count("/search?"), 3);

        // A miss stays cached until cache_days pass, then retries.
        let miss_entries = vec![rule_c_entry("/lib/Nowhere/Sir.mp3", "Nowhere", "Sir")];
        let miss_clusters = folder_clusters_from_entries(&miss_entries, &scan_dirs());
        let miss = service.resolve_folders(&config, &miss_clusters, now, &|| false, &mut cache).await;
        assert_eq!(miss.unresolved, 1);
        let searches_after_miss = server.count("/search?");
        let held = service.resolve_folders(&config, &miss_clusters, now + DAY_SECS, &|| false, &mut cache).await;
        assert_eq!(held.unresolved, 0);
        assert_eq!(server.count("/search?"), searches_after_miss);
        let retried =
            service.resolve_folders(&config, &miss_clusters, now + 31 * DAY_SECS, &|| false, &mut cache).await;
        assert_eq!(retried.unresolved, 1);
        assert!(server.count("/search?") > searches_after_miss);

        // A new file changes the fingerprint and recomputes.
        entries.push(rule_c_entry("/lib/DarioMoreno/Zen.mp3", "Dario Moreno", "Zen"));
        let grown = folder_clusters_from_entries(&entries, &scan_dirs());
        assert_ne!(grown[0].fingerprint, clusters[0].fingerprint);
        let before = server.count("/search?");
        let recomputed = service.resolve_folders(&config, &grown, now + 100 * DAY_SECS, &|| false, &mut cache).await;
        assert_eq!(recomputed.artist, 1);
        assert!(recomputed.changed);
        assert_eq!(server.count("/search?") - before, 4);
        server.stop();
    }

    #[tokio::test]
    async fn rate_limit_mid_run_keeps_finished_folders_and_writes_no_wrong_decision() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            if text.contains("Ikinci") {
                (429, "application/json", b"{\"error\":\"slow down\"}".to_vec())
            } else if path.starts_with("/search") {
                let title = if text.contains("Away") { "Away" } else { "Canim" };
                (200, "application/json", track_hit_json("Dario Moreno", title, "First Album", 200))
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![
            rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away"),
            rule_c_entry("/lib/DarioMoreno/Canim.mp3", "Dario Moreno", "Canim"),
            rule_c_entry("/lib/Ikinci/Sir.mp3", "Ikinci", "Sir"),
        ];
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        assert_eq!(clusters.len(), 2);
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert!(summary.stopped);
        assert_eq!(summary.artist, 1);
        assert_eq!(summary.folders, 2);
        let reloaded = DeezerCache::load(&dir.path().join("deezer")).await;
        let finished = folder_cache_key(Path::new("/lib"), Path::new("DarioMoreno"));
        let stopped = folder_cache_key(Path::new("/lib"), Path::new("Ikinci"));
        assert_eq!(reloaded.folders[&finished].role, FolderRole::Artist);
        assert_eq!(reloaded.folders[&finished].artist.as_deref(), Some("Dario Moreno"));
        assert!(!reloaded.folders.contains_key(&stopped));
        server.stop();
    }

    #[tokio::test]
    async fn disabled_resolution_makes_zero_requests() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|_path: &str, _text: &str| (200, "application/json", b"{\"data\":[]}".to_vec())).await;
        let entries = vec![rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away")];
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut config = enabled_config();
        config.enabled = false;
        let outcome = service
            .run_with_resolution(&config, &entries, &scan_dirs(), &BTreeMap::new(), 1_700_000_000, &|| false)
            .await;
        assert_eq!(outcome, ResolutionRunOutcome::default());
        assert_eq!(server.requests.lock().await.len(), 0);
        server.stop();
    }

    #[test]
    fn tags_win_over_the_folder_resolution() {
        let key = folder_cache_key(Path::new("/lib"), Path::new("DarioMoreno"));
        let folders = BTreeMap::from([(
            key,
            FolderDecision {
                role: FolderRole::Artist,
                artist: Some("Dario Moreno".to_string()),
                track_albums: BTreeMap::from([("Sevgilim.mp3".to_string(), "Hits Album".to_string())]),
                fingerprint: "fp".to_string(),
                updated_at: 1,
            },
        )]);
        let mut tagged = rule_c_entry("/lib/DarioMoreno/Sevgilim.mp3", "Tag Album", "Sevgilim");
        if let MediaMetadata::Music(metadata) = &mut tagged.metadata {
            metadata.artist = "Tag Artist".to_string();
            metadata.album_artist = Some("Tag Artist".to_string());
            metadata.artists = vec!["Tag Artist".to_string()];
            metadata.album_artists = vec!["Tag Artist".to_string()];
            metadata.artist_tagged = true;
            metadata.album_artist_tagged = true;
            metadata.album_tagged = true;
        }
        let plain = rule_c_entry("/lib/DarioMoreno/Sevgilim.mp3", "Dario Moreno", "Sevgilim");
        let entries = vec![tagged, plain];
        let resolved = apply_folder_resolutions(&entries, &scan_dirs(), &folders);
        let tagged_music = music_of(&resolved[0]);
        assert_eq!(tagged_music.artist, "Tag Artist");
        assert_eq!(tagged_music.album, "Tag Album");
        assert_eq!(tagged_music.album_artist.as_deref(), Some("Tag Artist"));
        assert_eq!(tagged_music.artists, vec!["Tag Artist".to_string()]);
        let plain_music = music_of(&resolved[1]);
        assert_eq!(plain_music.artist, "Dario Moreno");
        assert_eq!(plain_music.album, "Hits Album");
    }

    #[test]
    fn folder_cache_keys_keep_punctuation_and_case_distinct_folders_distinct() {
        assert_ne!(
            folder_cache_key(Path::new("/lib"), Path::new("AB-C")),
            folder_cache_key(Path::new("/lib"), Path::new("ABC")),
            "case-sensitive folders AB-C and ABC must not share a decision key"
        );
        assert_ne!(
            folder_cache_key(Path::new("/lib"), Path::new("abc")),
            folder_cache_key(Path::new("/lib"), Path::new("ABC")),
            "case-distinct folders must not share a decision key"
        );
        assert_eq!(
            folder_cache_key(Path::new("/lib/"), Path::new("AB-C")),
            folder_cache_key(Path::new("/lib"), Path::new("AB-C")),
            "a trailing slash on the root keeps the same key"
        );
    }

    #[test]
    fn candidates_use_the_album_artists_list_primary_over_the_scalar_fallback() {
        let mut entry = entry("/lib/x/song.mp3", "Track Artist", "Album", "Song", None);
        if let MediaMetadata::Music(metadata) = &mut entry.metadata {
            metadata.album_artist = Some("Track Artist".to_string());
            metadata.album_artists = vec!["Album Lead".to_string(), "Second".to_string()];
        }
        let candidates = candidates_from_entries(&[entry]);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].artist, "Album Lead");
        assert_eq!(candidates[0].album.as_deref(), Some("Album"));
    }

    #[tokio::test]
    async fn empty_image_body_is_not_stored_as_a_hit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(move |path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") {
                let body = format!(
                    "{{\"data\":[{{\"title\":\"Test Album\",\"cover_xl\":\"http://{host}/img.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Nilufer\",\"picture_xl\":\"\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/img.jpg") {
                (200, "image/jpeg", Vec::new())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let summary = service.run(&enabled_config(), &[album_candidate()], 1_700_000_000, &|| false).await;
        assert_eq!(summary.hits, 0, "an empty image body must not become a hit");
        assert_eq!(summary.downloads, 0);
        let cache = DeezerCache::load(&dir.path().join("deezer")).await;
        let key = album_cache_key("Nilufer", "Test Album");
        assert_eq!(cache.entries.get(&key).and_then(|entry| entry.file.as_deref()), None);
        server.stop();
    }

    #[tokio::test]
    async fn failed_cache_save_keeps_images_the_disk_cache_still_references() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("create deezer dir");
        let now = 1_700_000_000_i64;
        let stale_key = album_cache_key("Stale Artist", "Stale Album");
        let seeded = DeezerCache {
            entries: BTreeMap::from([(
                stale_key,
                DeezerCacheEntry { file: Some("stale123.jpg".to_string()), updated_at: now },
            )]),
            folders: BTreeMap::new(),
        };
        seeded.save(&deezer_dir).await.expect("seed cache");
        tokio::fs::write(deezer_dir.join("stale123.jpg"), b"stale").await.expect("seed image");

        let sabotaged = StdArc::new(std::sync::atomic::AtomicBool::new(false));
        let sabotage_dir = deezer_dir.clone();
        let sabotaged_flag = StdArc::clone(&sabotaged);
        let server = start_mock(move |path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") {
                let body = format!(
                    "{{\"data\":[{{\"id\":9,\"title\":\"First Album\",\"cover_xl\":\"http://{host}/img.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Dario Moreno\",\"picture_xl\":\"\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/search") {
                if !sabotaged_flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let cache_path = sabotage_dir.join(DEEZER_CACHE_FILE);
                    let _ = std::fs::remove_file(&cache_path);
                    let _ = std::fs::create_dir(&cache_path);
                }
                (200, "application/json", track_hit_json("Dario Moreno", "Away", "First Album", 200))
            } else if path.starts_with("/img.jpg") {
                (200, "image/jpeg", REAL_JPEG.to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away")];
        let service = DeezerService::new(test_client(&server.base), deezer_dir.clone());
        service.run_with_resolution(&enabled_config(), &entries, &scan_dirs(), &BTreeMap::new(), now, &|| false).await;
        assert!(
            deezer_dir.join("stale123.jpg").exists(),
            "an image the on-disk cache still references must survive a failed cache save"
        );
        server.stop();
    }

    fn pattern_scan_dir(path: &str) -> MusicScanDir {
        MusicScanDir {
            path: path.to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: "{artist}/{album}/{title}".to_string(),
        }
    }

    #[test]
    fn pattern_root_folder_produces_no_cluster_but_plain_root_still_does() {
        let entries = vec![
            rule_c_entry("/pattern/DarioMoreno/Away.mp3", "Dario Moreno", "Away"),
            rule_c_entry("/lib/DarioMoreno/Canim.mp3", "Dario Moreno", "Canim"),
        ];
        let dirs = vec![pattern_scan_dir("/pattern"), scan_dirs()[0].clone()];
        let clusters = folder_clusters_from_entries(&entries, &dirs);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].key, folder_cache_key(Path::new("/lib"), Path::new("DarioMoreno")));
        assert_eq!(clusters[0].tracks.len(), 1);
        assert_eq!(clusters[0].tracks[0].file_path, "/lib/DarioMoreno/Canim.mp3");

        let pattern_only = folder_clusters_from_entries(&entries[..1], &dirs);
        assert_eq!(pattern_only, Vec::<FolderCluster>::new());
    }

    #[tokio::test]
    async fn pattern_root_folder_resolution_makes_zero_requests() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            let _ = (path, text);
            (200, "application/json", track_hit_json("Dario Moreno", "Away", "First Album", 200))
        })
        .await;
        let entries = vec![rule_c_entry("/pattern/DarioMoreno/Away.mp3", "Dario Moreno", "Away")];
        let dirs = vec![pattern_scan_dir("/pattern")];
        let clusters = folder_clusters_from_entries(&entries, &dirs);
        assert_eq!(clusters, Vec::<FolderCluster>::new());
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert_eq!(summary, FolderRunSummary { cache_persisted: true, ..FolderRunSummary::default() });
        assert_eq!(cache.folders, BTreeMap::new());
        assert_eq!(server.requests.lock().await.len(), 0);
        server.stop();
    }

    #[test]
    fn folder_overlay_never_touches_pattern_root_but_resolves_plain_root() {
        let decision = |artist: &str| FolderDecision {
            role: FolderRole::Artist,
            artist: Some(artist.to_string()),
            track_albums: BTreeMap::from([("Away.mp3".to_string(), "First Album".to_string())]),
            fingerprint: "fp".to_string(),
            updated_at: 1,
        };
        let folders = BTreeMap::from([
            (folder_cache_key(Path::new("/pattern"), Path::new("DarioMoreno")), decision("Pattern Wrong")),
            (folder_cache_key(Path::new("/lib"), Path::new("DarioMoreno")), decision("Dario Moreno")),
        ]);
        let dirs = vec![pattern_scan_dir("/pattern"), scan_dirs()[0].clone()];
        let entries = vec![
            rule_c_entry("/pattern/DarioMoreno/Away.mp3", "Dario Moreno", "Away"),
            rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away"),
        ];
        let resolved = apply_folder_resolutions(&entries, &dirs, &folders);
        let pattern_music = music_of(&resolved[0]);
        assert_eq!(pattern_music.artist, UNKNOWN_ARTIST);
        assert_eq!(pattern_music.album, "Dario Moreno");
        assert_eq!(pattern_music.album_artist.as_deref(), Some(UNKNOWN_ARTIST));
        assert_eq!(pattern_music.artists, vec![UNKNOWN_ARTIST.to_string()]);
        assert_eq!(pattern_music.album_artists, vec![UNKNOWN_ARTIST.to_string()]);
        let plain_music = music_of(&resolved[1]);
        assert_eq!(plain_music.artist, "Dario Moreno");
        assert_eq!(plain_music.album, "First Album");
        assert_eq!(plain_music.album_artist.as_deref(), Some("Dario Moreno"));
        assert_eq!(plain_music.artists, vec!["Dario Moreno".to_string()]);
        assert_eq!(plain_music.album_artists, vec!["Dario Moreno".to_string()]);
    }

    #[tokio::test]
    async fn combined_run_looks_up_artwork_with_resolved_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") {
                let body = format!(
                    "{{\"data\":[{{\"id\":9,\"title\":\"Hits Album\",\"cover_xl\":\"http://{host}/img.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Dario Moreno\",\"picture_xl\":\"\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/search") {
                let title = if text.contains("Away") { "Away" } else { "Canim" };
                (200, "application/json", track_hit_json("Dario Moreno", title, "Hits Album", 200))
            } else if path.starts_with("/img.jpg") {
                (200, "image/jpeg", REAL_JPEG.to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![
            rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away"),
            rule_c_entry("/lib/DarioMoreno/Canim.mp3", "Dario Moreno", "Canim"),
        ];
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let outcome = service
            .run_with_resolution(&enabled_config(), &entries, &scan_dirs(), &BTreeMap::new(), 1_700_000_000, &|| false)
            .await;
        assert_eq!(outcome.folders.artist, 1);
        assert!(outcome.folders.changed);
        assert_eq!(outcome.artwork.hits, 1);
        assert_eq!(outcome.artwork.downloads, 1);
        let cache = DeezerCache::load(&dir.path().join("deezer")).await;
        let key = album_cache_key("Dario Moreno", "Hits Album");
        assert!(cache.entries.get(&key).and_then(|entry| entry.file.as_deref()).is_some());
        server.stop();
    }

    #[tokio::test]
    async fn unknown_artist_candidates_are_skipped_and_never_queried() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|_path: &str, _text: &str| (200, "application/json", b"{\"data\":[]}".to_vec())).await;
        let root_entry = rule_c_entry("/lib/Plain.mp3", UNKNOWN_ALBUM, "Plain");
        let folder_entry = rule_c_entry("/lib/Mix/Song.mp3", "Mix", "Song");
        assert_eq!(candidates_from_entries(&[root_entry, folder_entry]), Vec::new());

        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let bogus = vec![
            AlbumCandidate {
                artist: UNKNOWN_ARTIST.to_string(),
                album: Some("Mix".to_string()),
                title: "Song".to_string(),
            },
            AlbumCandidate { artist: "   ".to_string(), album: None, title: "Plain".to_string() },
        ];
        let summary = service.run(&enabled_config(), &bogus, 1_700_000_000, &|| false).await;
        assert_eq!(summary.looked_up, 0);
        assert_eq!(server.requests.lock().await.len(), 0);
        server.stop();
    }

    #[tokio::test]
    async fn corrupt_cache_aborts_run_without_overwriting_cache_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("create dir");
        let raw_corrupt = b"{corrupt json";
        tokio::fs::write(deezer_dir.join(DEEZER_CACHE_FILE), raw_corrupt).await.expect("seed corrupt");
        let server = start_mock(|_path: &str, _text: &str| (200, "application/json", b"{\"data\":[]}".to_vec())).await;

        let service = DeezerService::new(test_client(&server.base), deezer_dir.clone());
        let summary = service.run(&enabled_config(), &[album_candidate()], 1_700_000_000, &|| false).await;
        assert!(summary.stopped, "corrupt cache must stop run");
        assert_eq!(tokio::fs::read(deezer_dir.join(DEEZER_CACHE_FILE)).await.expect("read"), raw_corrupt);

        let entries = vec![rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away")];
        let outcome = service
            .run_with_resolution(&enabled_config(), &entries, &scan_dirs(), &BTreeMap::new(), 1_700_000_000, &|| false)
            .await;
        assert!(outcome.artwork.stopped, "corrupt cache must stop run_with_resolution");
        assert!(outcome.folders.stopped);
        assert_eq!(tokio::fs::read(deezer_dir.join(DEEZER_CACHE_FILE)).await.expect("read"), raw_corrupt);
        assert_eq!(server.requests.lock().await.len(), 0);
        server.stop();
    }

    #[tokio::test]
    async fn run_with_resolution_skips_disabled_dirs_and_prunes_stale_state_and_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("create dir");
        let now = 1_700_000_000_i64;
        let stale_folder = folder_cache_key(Path::new("/lib"), Path::new("DeletedFolder"));
        let expired_miss_key = album_cache_key("Gone", "Expired");
        let stale_hit_key = album_cache_key("Old Artist", "Old Album");
        let seeded = DeezerCache {
            entries: BTreeMap::from([
                (expired_miss_key.clone(), DeezerCacheEntry { file: None, updated_at: now - 31 * DAY_SECS }),
                (stale_hit_key.clone(), DeezerCacheEntry { file: Some("stale123.jpg".to_string()), updated_at: now }),
            ]),
            folders: BTreeMap::from([(
                stale_folder.clone(),
                FolderDecision {
                    role: FolderRole::Artist,
                    artist: Some("Deleted".to_string()),
                    track_albums: BTreeMap::new(),
                    fingerprint: "fp".to_string(),
                    updated_at: now,
                },
            )]),
        };
        seeded.save(&deezer_dir).await.expect("seed cache");
        tokio::fs::write(deezer_dir.join("stale123.jpg"), b"old").await.expect("seed stale img");
        tokio::fs::write(deezer_dir.join("orphan99.jpg"), b"orphan").await.expect("seed orphan img");

        let server = start_mock(|_path: &str, _text: &str| (200, "application/json", b"{\"data\":[]}".to_vec())).await;
        let disabled_entry = MetadataCacheEntry {
            uuid: "u-disabled".to_string(),
            file_path: "/disabled/Artist/Album/01.mp3".to_string(),
            file_size: 1,
            file_modified: 1,
            metadata: MediaMetadata::Music(MusicMetadata {
                title: "Song".to_string(),
                artist: "Disabled Artist".to_string(),
                album_artist: Some("Disabled Artist".to_string()),
                album: "Disabled Album".to_string(),
                ..MusicMetadata::default()
            }),
            thumbnail_hash: None,
            thumbnail_mtime: None,
        };
        let service = DeezerService::new(test_client(&server.base), deezer_dir.clone());
        let outcome = service
            .run_with_resolution(&enabled_config(), &[disabled_entry], &scan_dirs(), &BTreeMap::new(), now, &|| false)
            .await;
        assert_eq!(outcome.artwork.looked_up, 0);
        assert_eq!(server.requests.lock().await.len(), 0, "disabled dir entry must not trigger Deezer lookups");

        let reloaded = DeezerCache::load(&deezer_dir).await;
        assert!(!reloaded.folders.contains_key(&stale_folder), "absent folder must be pruned");
        assert!(!reloaded.entries.contains_key(&expired_miss_key), "expired miss must be pruned");
        assert!(!reloaded.entries.contains_key(&stale_hit_key), "stale hit must be pruned");
        assert!(!deezer_dir.join("stale123.jpg").exists(), "stale image file must be removed");
        assert!(!deezer_dir.join("orphan99.jpg").exists(), "orphan image file must be removed");
        server.stop();
    }

    #[tokio::test]
    async fn incomplete_catalog_keeps_cache_of_skipped_albums() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("create dir");
        let now = 1_700_000_000_i64;
        let skipped_folder = folder_cache_key(Path::new("/lib"), Path::new("SkippedFolder"));
        let skipped_key = album_cache_key("Skipped Artist", "Skipped Album");
        let seeded = DeezerCache {
            entries: BTreeMap::from([(
                skipped_key.clone(),
                DeezerCacheEntry { file: Some("skipped123.jpg".to_string()), updated_at: now },
            )]),
            folders: BTreeMap::from([(
                skipped_folder.clone(),
                FolderDecision {
                    role: FolderRole::Artist,
                    artist: Some("Skipped".to_string()),
                    track_albums: BTreeMap::new(),
                    fingerprint: "fp".to_string(),
                    updated_at: now,
                },
            )]),
        };
        seeded.save(&deezer_dir).await.expect("seed cache");
        tokio::fs::write(deezer_dir.join("skipped123.jpg"), b"skipped").await.expect("seed image");

        let server = start_mock(|_path: &str, _text: &str| (200, "application/json", b"{\"data\":[]}".to_vec())).await;
        let service = DeezerService::new(test_client(&server.base), deezer_dir.clone());
        let config = enabled_config();
        let dirs = scan_dirs();
        let overrides = BTreeMap::new();
        let never = || false;
        let run_pass = |complete: bool| ResolutionPass {
            config: &config,
            entries: &[],
            scan_dirs: &dirs,
            overrides: &overrides,
            now_secs: now,
            catalog_complete: complete,
            cancelled: &never,
        };
        service.run_resolution_pass(run_pass(false)).await;

        let kept = DeezerCache::load(&deezer_dir).await;
        assert_eq!(kept.folders.len(), 1, "an incomplete catalog keeps the skipped folder decision");
        assert!(kept.folders.contains_key(&skipped_folder));
        assert_eq!(kept.entries.len(), 1, "an incomplete catalog keeps the skipped album entry");
        assert!(kept.entries.contains_key(&skipped_key));
        assert!(deezer_dir.join("skipped123.jpg").exists(), "the skipped album image stays");

        service.run_resolution_pass(run_pass(true)).await;
        let pruned = DeezerCache::load(&deezer_dir).await;
        assert_eq!(pruned.folders.len(), 0, "a complete catalog prunes the absent folder");
        assert_eq!(pruned.entries.len(), 0, "a complete catalog prunes the absent album");
        assert!(!deezer_dir.join("skipped123.jpg").exists(), "the pruned album image is removed");
        server.stop();
    }

    #[tokio::test]
    async fn run_with_resolution_prunes_cap_evicted_images_when_folder_resolution_stops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("create dir");
        let now = 1_700_000_000_i64;
        let mut cache = DeezerCache::default();
        for idx in 0..MAX_DEEZER_CACHE_ENTRIES {
            let file_name = if idx == 0 { "evicted0.jpg".to_string() } else { format!("kept{idx}.jpg") };
            cache.entries.insert(
                format!("album:artist:{idx}"),
                DeezerCacheEntry { file: Some(file_name), updated_at: now + i64::try_from(idx).unwrap_or(0) },
            );
        }
        cache.entries.insert(
            "album:newest:extra".to_string(),
            DeezerCacheEntry { file: Some("kept_extra.jpg".to_string()), updated_at: now + 100_000 },
        );
        cache.save(&deezer_dir).await.expect("seed cache");
        tokio::fs::write(deezer_dir.join("evicted0.jpg"), b"evicted").await.expect("seed evicted img");
        tokio::fs::write(deezer_dir.join("kept_extra.jpg"), b"kept").await.expect("seed kept img");

        let server =
            start_mock(|_path: &str, _text: &str| (429, "application/json", b"{\"error\":\"rate\"}".to_vec())).await;
        let entries = vec![rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away")];
        let service = DeezerService::new(test_client(&server.base), deezer_dir.clone());
        let outcome = service
            .run_with_resolution(&enabled_config(), &entries, &scan_dirs(), &BTreeMap::new(), now + 200_000, &|| false)
            .await;
        assert!(outcome.folders.stopped, "rate limit must stop folder resolution");
        assert!(!deezer_dir.join("evicted0.jpg").exists(), "cap-evicted image file must be pruned on stopped path");
        assert!(deezer_dir.join("kept_extra.jpg").exists(), "retained image file must stay on disk");
        server.stop();
    }

    #[tokio::test]
    async fn transient_image_download_errors_are_not_cached_as_misses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let base = format!("http://127.0.0.1:{port}");
        let img_hits = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        let img_hits_srv = StdArc::clone(&img_hits);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let img_hits_conn = StdArc::clone(&img_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(read) = socket.read(&mut buf).await else { return };
                    let text = String::from_utf8_lossy(&buf[..read]);
                    let path = text.lines().next().unwrap_or_default().split_whitespace().nth(1).unwrap_or_default();
                    if path.starts_with("/broken.jpg") || path.starts_with("/broken-artist.jpg") {
                        img_hits_conn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        drop(socket);
                        return;
                    }
                    let (status, ct, body) = if path.starts_with("/search/album") {
                        (
                            200,
                            "application/json",
                            format!(
                                "{{\"data\":[{{\"title\":\"Test Album\",\"cover_xl\":\"http://127.0.0.1:{port}/broken.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Nilufer\",\"picture_xl\":\"\"}}}}]}}"
                            )
                            .into_bytes(),
                        )
                    } else if path.starts_with("/search/artist") {
                        (
                            200,
                            "application/json",
                            format!(
                                "{{\"data\":[{{\"name\":\"Nilufer\",\"picture_xl\":\"http://127.0.0.1:{port}/broken-artist.jpg\"}}]}}"
                            )
                            .into_bytes(),
                        )
                    } else {
                        (404, "text/plain", b"no".to_vec())
                    };
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        let service = DeezerService::new(test_client(&base), deezer_dir.clone());
        let first = service.run(&enabled_config(), &[album_candidate()], 1_700_000_000, &|| false).await;
        assert_eq!(first.misses, 2);
        let cache = DeezerCache::load(&deezer_dir).await;
        assert_eq!(
            cache.entries.get(&album_cache_key("Nilufer", "Test Album")),
            None,
            "transport error on album cover must not cache a 30-day miss"
        );
        assert_eq!(
            cache.entries.get(&artist_cache_key("Nilufer")),
            None,
            "transport error on artist cover must not cache a 30-day miss"
        );

        let _second = service.run(&enabled_config(), &[album_candidate()], 1_700_000_100, &|| false).await;
        assert_eq!(img_hits.load(std::sync::atomic::Ordering::SeqCst), 4, "both images retried on next run");
        handle.abort();
    }

    #[tokio::test]
    async fn disc_subfolders_keep_distinct_track_albums_and_fingerprint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            if path.starts_with("/search/album") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else if path.starts_with("/search") {
                let (title, album) = if text.contains("Away") { ("Away", "Album One") } else { ("Canim", "Album Two") };
                (200, "application/json", track_hit_json("Dario Moreno", title, album, 200))
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![
            rule_c_entry("/lib/DarioMoreno/CD1/01.mp3", "Dario Moreno", "Away"),
            rule_c_entry("/lib/DarioMoreno/CD2/01.mp3", "Dario Moreno", "Canim"),
        ];
        let clusters = folder_clusters_from_entries(&entries, &scan_dirs());
        assert_eq!(clusters.len(), 1);
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let mut cache = DeezerCache::default();
        let summary = service.resolve_folders(&enabled_config(), &clusters, 1_700_000_000, &|| false, &mut cache).await;
        assert_eq!(summary.artist, 1);

        let decision = &cache.folders[&clusters[0].key];
        assert_eq!(decision.track_albums.get("CD1/01.mp3").map(String::as_str), Some("Album One"));
        assert_eq!(decision.track_albums.get("CD2/01.mp3").map(String::as_str), Some("Album Two"));

        let resolved = apply_folder_resolutions(&entries, &scan_dirs(), &cache.folders);
        assert_eq!(music_of(&resolved[0]).album, "Album One");
        assert_eq!(music_of(&resolved[1]).album, "Album Two");

        let moved = vec![
            rule_c_entry("/lib/DarioMoreno/CD3/01.mp3", "Dario Moreno", "Away"),
            rule_c_entry("/lib/DarioMoreno/CD2/01.mp3", "Dario Moreno", "Canim"),
        ];
        let moved_clusters = folder_clusters_from_entries(&moved, &scan_dirs());
        assert_ne!(moved_clusters[0].fingerprint, clusters[0].fingerprint);
        server.stop();
    }

    #[tokio::test]
    async fn permanent_image_rejection_and_cap_eviction_work_as_specified() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("mkdir");
        assert_eq!(DeezerCache::load_strict(&deezer_dir).await.expect("not found is default"), DeezerCache::default());

        let mut seeded = DeezerCache::default();
        for idx in 0..=(MAX_DEEZER_CACHE_ENTRIES + 1) {
            let key = format!("album:artist {idx}|album {idx}");
            let file = format!("img_{idx:05}.jpg");
            seeded
                .entries
                .insert(key, DeezerCacheEntry { file: Some(file), updated_at: 1_000 + i64::try_from(idx).unwrap() });
        }
        tokio::fs::write(deezer_dir.join("img_00000.jpg"), b"old0").await.expect("seed old0");
        tokio::fs::write(deezer_dir.join("img_00001.jpg"), b"old1").await.expect("seed old1");
        seeded.save(&deezer_dir).await.expect("seed cache");

        let server = start_mock(|path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("host:")
                        .map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") {
                let body = format!(
                    "{{\"data\":[{{\"title\":\"Test Album\",\"cover_xl\":\"http://{host}/missing.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Nilufer\",\"picture_xl\":\"\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/search/artist") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), deezer_dir.clone());
        let summary = service.run(&enabled_config(), &[album_candidate()], 1_700_000_000, &|| false).await;
        assert_eq!(summary.misses, 2);
        let cache = DeezerCache::load_strict(&deezer_dir).await.expect("load strict");
        assert_eq!(cache.entries.len(), MAX_DEEZER_CACHE_ENTRIES);
        assert!(!cache.entries.contains_key("album:artist 0|album 0"));
        assert!(!cache.entries.contains_key("album:artist 1|album 1"));
        assert!(!deezer_dir.join("img_00000.jpg").exists(), "evicted image file removed");
        assert!(!deezer_dir.join("img_00001.jpg").exists(), "evicted image file removed");
        assert_eq!(
            cache.entries.get(&album_cache_key("Nilufer", "Test Album")),
            Some(&DeezerCacheEntry { file: None, updated_at: 1_700_000_000 }),
            "404 image response caches permanent miss"
        );
        server.stop();
    }

    #[test]
    fn folder_cache_keys_do_not_alias_separator_or_parent_components() {
        assert_ne!(
            folder_cache_key(Path::new("/a|b"), Path::new("c")),
            folder_cache_key(Path::new("/a"), Path::new("b|c")),
            "a separator inside one component must not alias another split"
        );
        assert_ne!(
            folder_cache_key(Path::new("/a/../x"), Path::new("y")),
            folder_cache_key(Path::new("/a/x"), Path::new("y")),
            "a parent component is part of the folder identity"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_never_exceeds_configured_requests_in_the_first_second() {
        let client = DeezerClient::with_base_url(reqwest::Client::new(), reqwest::Client::new(), 3, "http://127.0.0.1");
        let start = Instant::now();
        let mut slots = Vec::new();
        for _ in 0..4 {
            client.reserve_slot().await;
            slots.push(start.elapsed());
        }
        assert_eq!(slots[0], Duration::ZERO);
        assert!(
            slots[3] >= Duration::from_millis(1_000),
            "the fourth request at rate 3 starts at {:?}, inside the first second",
            slots[3]
        );
    }

    #[tokio::test]
    async fn artist_picture_miss_from_a_hit_is_cached_and_not_retried_per_album() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(move |path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") {
                let album = if text.contains("Two") { "Two" } else { "One" };
                let body = format!(
                    "{{\"data\":[{{\"title\":\"{album}\",\"cover_xl\":\"http://{host}/{album}.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Nilufer\",\"picture_xl\":\"http://{host}/artist.jpg\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/artist.jpg") {
                (404, "text/plain", b"no".to_vec())
            } else if path.starts_with("/search/artist") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else if path.contains(".jpg") {
                (200, "image/jpeg", REAL_JPEG.to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let candidates = vec![
            AlbumCandidate { artist: "Nilufer".to_string(), album: Some("One".to_string()), title: "Song".to_string() },
            AlbumCandidate { artist: "Nilufer".to_string(), album: Some("Two".to_string()), title: "Song".to_string() },
        ];
        let summary = service.run(&enabled_config(), &candidates, 1_700_000_000, &|| false).await;
        assert_eq!(summary.downloads, 2);
        assert_eq!(server.count("/artist.jpg"), 1, "a cached artist miss stops the per-album retries");
        let cache = DeezerCache::load(&dir.path().join("deezer")).await;
        assert_eq!(cache.entries.get(&artist_cache_key("Nilufer")).and_then(|entry| entry.file.as_deref()), None);
        assert!(cache.entries.contains_key(&artist_cache_key("Nilufer")), "the artist miss is stored");
        server.stop();
    }

    #[tokio::test]
    async fn run_with_resolution_keys_artwork_by_the_override_album() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(move |path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") && text.contains("Bar") {
                let body = format!(
                    "{{\"data\":[{{\"title\":\"Bar\",\"cover_xl\":\"http://{host}/img.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Singer\",\"picture_xl\":\"\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/search") {
                (200, "application/json", b"{\"data\":[]}".to_vec())
            } else if path.starts_with("/img.jpg") {
                (200, "image/jpeg", REAL_JPEG.to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().join("deezer"));
        let entries = vec![entry("/lib/x/song.mp3", "Singer", "Foo", "Song", None)];
        let overrides = BTreeMap::from([(
            "/lib/x/song.mp3".to_string(),
            crate::library::TrackMetadataOverride { album: Some("Bar".to_string()), ..Default::default() },
        )]);
        let outcome = service
            .run_with_resolution(&enabled_config(), &entries, &scan_dirs(), &overrides, 1_700_000_000, &|| false)
            .await;
        assert_eq!(outcome.artwork.downloads, 1);
        assert!(outcome.cache_persisted);
        let cache = DeezerCache::load(&dir.path().join("deezer")).await;
        let bar_key = album_cache_key("Singer", "Bar");
        assert!(
            cache.entries.get(&bar_key).and_then(|entry| entry.file.as_deref()).is_some(),
            "the cover lands under the override album key"
        );
        assert!(!cache.entries.contains_key(&album_cache_key("Singer", "Foo")), "no entry under the raw album");
        server.stop();
    }

    #[tokio::test]
    async fn run_with_resolution_reports_unpersisted_changes_when_the_cache_save_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("create deezer dir");
        let sabotaged = StdArc::new(std::sync::atomic::AtomicBool::new(false));
        let sabotage_dir = deezer_dir.clone();
        let sabotaged_flag = StdArc::clone(&sabotaged);
        let server = start_mock(move |path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") {
                let body = format!(
                    "{{\"data\":[{{\"id\":9,\"title\":\"First Album\",\"cover_xl\":\"http://{host}/img.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Dario Moreno\",\"picture_xl\":\"\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/search") {
                if !sabotaged_flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let cache_path = sabotage_dir.join(DEEZER_CACHE_FILE);
                    let _ = std::fs::remove_file(&cache_path);
                    let _ = std::fs::create_dir(&cache_path);
                }
                (200, "application/json", track_hit_json("Dario Moreno", "Away", "First Album", 200))
            } else if path.starts_with("/img.jpg") {
                (200, "image/jpeg", REAL_JPEG.to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away")];
        let service = DeezerService::new(test_client(&server.base), deezer_dir);
        let outcome = service
            .run_with_resolution(&enabled_config(), &entries, &scan_dirs(), &BTreeMap::new(), 1_700_000_000, &|| false)
            .await;
        assert_eq!(outcome.artwork.downloads, 1);
        assert!(!outcome.artwork.cache_persisted, "an unsaved download must not read as persisted");
        assert!(!outcome.cache_persisted, "the combined outcome must not read as persisted");
        assert!(!outcome.folders.persisted_changed, "no folder decision reached disk before the sabotage");
        server.stop();
    }

    #[tokio::test]
    async fn run_with_resolution_reports_persisted_folder_change_when_the_artwork_save_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deezer_dir = dir.path().join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("create deezer dir");
        let sabotaged = StdArc::new(std::sync::atomic::AtomicBool::new(false));
        let sabotage_dir = deezer_dir.clone();
        let sabotaged_flag = StdArc::clone(&sabotaged);
        let server = start_mock(move |path: &str, text: &str| {
            let host = text
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("host:").map(|_| line.split_once(':').map_or("127.0.0.1", |(_, v)| v.trim()).to_string())
                })
                .unwrap_or_else(|| "127.0.0.1".to_string());
            if path.starts_with("/search/album") {
                let body = format!(
                    "{{\"data\":[{{\"id\":9,\"title\":\"First Album\",\"cover_xl\":\"http://{host}/img.jpg\",\"cover_big\":\"\",\"artist\":{{\"name\":\"Dario Moreno\",\"picture_xl\":\"\"}}}}]}}"
                );
                (200, "application/json", body.into_bytes())
            } else if path.starts_with("/search") {
                (200, "application/json", track_hit_json("Dario Moreno", "Away", "First Album", 200))
            } else if path.starts_with("/img.jpg") {
                // Sabotage only once the artwork download runs: by
                // then the folder pass has already saved its decision,
                // so only the combined save below can fail.
                if !sabotaged_flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let cache_path = sabotage_dir.join(DEEZER_CACHE_FILE);
                    let _ = std::fs::remove_file(&cache_path);
                    let _ = std::fs::create_dir(&cache_path);
                }
                (200, "image/jpeg", REAL_JPEG.to_vec())
            } else {
                (404, "text/plain", b"no".to_vec())
            }
        })
        .await;
        let entries = vec![rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away")];
        let service = DeezerService::new(test_client(&server.base), deezer_dir);
        let outcome = service
            .run_with_resolution(&enabled_config(), &entries, &scan_dirs(), &BTreeMap::new(), 1_700_000_000, &|| false)
            .await;
        assert_eq!(outcome.artwork.downloads, 1);
        assert!(!outcome.cache_persisted, "the combined outcome must not read as persisted");
        assert!(outcome.folders.persisted_changed, "the folder decision reached disk before the artwork save failed");
        server.stop();
    }

    #[test]
    fn apply_resolutions_borrows_entries_without_a_covering_decision() {
        let entry = rule_c_entry("/lib/DarioMoreno/Away.mp3", "Dario Moreno", "Away");
        let resolved = apply_resolutions_to_entry(&entry, &scan_dirs(), &BTreeMap::new());
        assert!(matches!(resolved, std::borrow::Cow::Borrowed(_)), "uncovered entries borrow without cloning");
        let key = folder_cache_key(Path::new("/lib"), Path::new("DarioMoreno"));
        let folders = BTreeMap::from([(
            key,
            FolderDecision {
                role: FolderRole::Artist,
                artist: Some("Dario Moreno".to_string()),
                track_albums: BTreeMap::from([("Away.mp3".to_string(), "First Album".to_string())]),
                fingerprint: "fp".to_string(),
                updated_at: 1,
            },
        )]);
        let resolved = apply_resolutions_to_entry(&entry, &scan_dirs(), &folders);
        assert!(matches!(resolved, std::borrow::Cow::Owned(_)), "covered entries clone to apply the decision");
        assert_eq!(music_of(&resolved).album, "First Album");
    }
}
