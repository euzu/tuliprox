use crate::library::{
    metadata::{
        EpisodeMetadata, MediaMetadata, MetadataCacheEntry, MetadataSource, MusicMetadata, SeriesMetadata,
        TechnicalMetadata,
    },
    metadata_resolver::MetadataResolver,
    metadata_storage::MetadataStorage,
    music::{
        album_directory, find_cover_image_name, find_lyrics_file_name, parse_music_probe, DerivedMusicNames, MusicTags,
        ParsedMusicProbe,
    },
    scanner::{
        accepts_extension, consumption_from_inputs, DirectoryConsumption, LibraryScanner, ScannedMediaFile,
        SeriesEpisodeFile,
    },
    thumbnail::{self, ThumbnailExtractor},
    MediaGroup, MediaGrouper,
};
use log::{debug, error, info, warn};
use path_clean::PathClean;
use shared::model::{LibraryContentType, LibraryMetadataFormat, LibraryScanResult, LibraryStatus};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};
use tuliprox_core::{
    model::{LibraryConfig, LibraryScanDirectory, MetadataUpdateConfig},
    utils::{
        ffmpeg::{FfmpegExecutor, ProbeUrlOutcome},
        network::request::content_type_from_ext,
    },
};

type FfprobeAvailabilityFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
type FfprobeAvailabilityChecker = Arc<dyn Fn() -> FfprobeAvailabilityFuture + Send + Sync>;

/// The two media-tool capabilities the processor needs from its host.
///
/// This replaces a `Option<Arc<AppConfig>>` field. The processor asked that
/// whole value exactly two questions - is ffprobe enabled, is ffmpeg available -
/// so it now receives those two answers instead of the application's global
/// configuration. Both are resolved once per scan, never on a hot path.
#[derive(Clone)]
pub struct MediaToolProbes {
    ffprobe_enabled: FfprobeAvailabilityChecker,
    ffmpeg_available: FfprobeAvailabilityChecker,
}

impl MediaToolProbes {
    pub fn new(ffprobe_enabled: FfprobeAvailabilityChecker, ffmpeg_available: FfprobeAvailabilityChecker) -> Self {
        Self { ffprobe_enabled, ffmpeg_available }
    }
}

impl fmt::Debug for MediaToolProbes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaToolProbes").finish_non_exhaustive()
    }
}

use uuid::Uuid;

/// Uuids claimed, confirmed, deferred and deleted in one scan. A uuid
/// enters `claimed` when a group takes it for its row, `confirmed` once
/// the row is stored or found unchanged, `deferred` when a series merge
/// or split waits for a protected owner row, and `deleted` after a
/// reconcile delete succeeds. No two groups in one scan claim the same
/// uuid. A failed superseded delete adds its uuid to
/// `superseded_delete_failures`, which the scan drains into its error
/// count and the incomplete-root set per group. Every superseded delete
/// attempt lands in `superseded_attempted`, so the orphan cleanup does
/// not retry it in the same scan. A deferred series group that holds
/// a new or changed episode, or a stored episode the scan did not
/// discover in a consumed, unfrozen root, adds one to
/// `deferred_incomplete_groups`, which the scan drains into its error
/// count per group.
#[derive(Debug, Default)]
struct ScanUuidClaims {
    claimed: HashSet<String>,
    confirmed: HashSet<String>,
    deferred: HashSet<String>,
    deleted: HashSet<String>,
    superseded_attempted: HashSet<String>,
    superseded_delete_failures: Vec<String>,
    deferred_incomplete_groups: usize,
}

/// Derives a stable uuid from a key. Only the allocation fallback
/// uses it, when the normally derived uuid is already claimed.
fn stable_scan_uuid(key: &str) -> String {
    let hash = blake3::hash(key.as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).to_string()
}

/// Allocates the normally derived uuid, or a distinct stable one
/// derived from `stable_key` when that uuid is already claimed.
fn allocate_scan_uuid(claims: &mut ScanUuidClaims, stable_key: &str) -> String {
    let candidate = MetadataCacheEntry::generate_uuid();
    let uuid = if claims.claimed.contains(&candidate) {
        let mut attempt = 0_u32;
        loop {
            let derived = stable_scan_uuid(&format!("{stable_key}:{attempt}"));
            if !claims.claimed.contains(&derived) {
                break derived;
            }
            attempt = attempt.wrapping_add(1);
        }
    } else {
        candidate
    };
    claims.claimed.insert(uuid.clone());
    uuid
}

/// Claims `preferred` for this scan. Returns the uuid to write and
/// whether `preferred` itself was free to reuse.
fn claim_scan_uuid(claims: &mut ScanUuidClaims, preferred: &str, stable_key: &str) -> (String, bool) {
    if !claims.claimed.contains(preferred) {
        claims.claimed.insert(preferred.to_string());
        return (preferred.to_string(), true);
    }
    (allocate_scan_uuid(claims, stable_key), false)
}

/// Path -> snapshot positions, built once per scan. A series row
/// registers under its own file path and every stored episode path;
/// a per-file row registers under its file path. Every owner of a
/// path stays registered, so a series group reads its owner rows
/// and per-file rows from here instead of walking the snapshot.
struct PathOwnerIndex<'a> {
    entries: &'a [MetadataCacheEntry],
    by_path: HashMap<&'a str, Vec<usize>>,
}

impl<'a> PathOwnerIndex<'a> {
    fn build(entries: &'a [MetadataCacheEntry]) -> Self {
        let mut by_path: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, entry) in entries.iter().enumerate() {
            by_path.entry(entry.file_path.as_str()).or_default().push(index);
            if let MediaMetadata::Series(series) = &entry.metadata {
                if let Some(episodes) = &series.episodes {
                    for episode in episodes {
                        by_path.entry(episode.file_path.as_str()).or_default().push(index);
                    }
                }
            }
        }
        Self { entries, by_path }
    }

    /// The entries registered under any of `keys`, each once, in
    /// snapshot order.
    fn entries_for(&self, keys: &[&str]) -> Vec<&'a MetadataCacheEntry> {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut positions: Vec<usize> = Vec::new();
        for key in keys {
            if let Some(found) = self.by_path.get(key) {
                for position in found {
                    if seen.insert(*position) {
                        positions.push(*position);
                    }
                }
            }
        }
        positions.sort_unstable();
        positions.into_iter().map(|position| &self.entries[position]).collect()
    }
}

/// The stored row a scanned file continues when several rows share
/// its path: the row of the kind the scan builds for the path wins,
/// so a track row beside a retained series row is continued instead
/// of replaced by a fresh row on every scan. Without a row of that
/// kind, a per-file row of another kind is the candidate for
/// continuing in place (reclassification); the caller decides by
/// consumption whether it continues or a replacement row writes
/// beside it. A series row is the last resort.
fn preferred_existing(rows: &[MetadataCacheEntry], want_music: bool) -> Option<&MetadataCacheEntry> {
    let kind_matches = rows.iter().find(|entry| {
        matches!((&entry.metadata, want_music), (MediaMetadata::Music(_), true) | (MediaMetadata::Movie(_), false))
    });
    kind_matches
        .or_else(|| rows.iter().find(|entry| !matches!(entry.metadata, MediaMetadata::Series(_))))
        .or_else(|| rows.first())
}

/// The stored rows of one file path, picked for the kind the
/// current classification builds for the path.
fn existing_for_path<'a>(
    existing_map: &'a HashMap<String, Vec<MetadataCacheEntry>>,
    path: &str,
    want_music: bool,
) -> Option<&'a MetadataCacheEntry> {
    existing_map.get(path).and_then(|rows| preferred_existing(rows, want_music))
}

/// Normalizes an extension list for fingerprinting: trimmed,
/// dot-stripped, lowercased, sorted, deduplicated.
fn normalized_extensions(extensions: &[String]) -> Vec<String> {
    let mut normalized: Vec<String> = extensions
        .iter()
        .map(|extension| extension.trim().trim_start_matches('.').to_lowercase())
        .filter(|extension| !extension.is_empty())
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

/// Appends one normalized extension list to a fingerprint input as
/// a count followed by length-prefixed entries, so list boundaries
/// stay unambiguous: the list `avi`, `mkv,mp4` hashes differently
/// from the list `avi`, `mkv`, `mp4`.
fn fingerprint_list(input: &mut String, label: &str, extensions: &[String]) {
    let normalized = normalized_extensions(extensions);
    input.push_str(label);
    input.push(':');
    input.push_str(&normalized.len().to_string());
    input.push(';');
    for extension in &normalized {
        input.push_str(&extension.len().to_string());
        input.push(':');
        input.push_str(extension);
        input.push(';');
    }
}

/// The classification fingerprint of one scan root: everything that
/// decides a file's kind below the root. The scanner routes files by
/// the two extension lists and the root `content_type`; the classifier
/// routes by the resulting audio flag and the same `content_type`.
fn classification_fingerprint(config: &LibraryConfig, directory: &LibraryScanDirectory) -> String {
    let mut input = String::new();
    fingerprint_list(&mut input, "vod", &config.supported_vod_extensions);
    fingerprint_list(&mut input, "audio", &config.supported_audio_extensions);
    let content_type = format!("{:?}", directory.content_type);
    input.push_str("content_type:");
    input.push_str(&content_type.len().to_string());
    input.push(':');
    input.push_str(&content_type);
    input.push(';');
    let name_pattern = directory.name_pattern.trim();
    input.push_str("name_pattern:");
    input.push_str(&name_pattern.len().to_string());
    input.push(':');
    input.push_str(name_pattern);
    input.push(';');
    blake3::hash(input.as_bytes()).to_hex().to_string()
}

/// The video-relevant fingerprint: classification without the music
/// naming pattern, so a pattern edit alone never reclassifies video.
fn video_classification_fingerprint(config: &LibraryConfig, directory: &LibraryScanDirectory) -> String {
    let mut video_only = directory.clone();
    video_only.name_pattern.clear();
    classification_fingerprint(config, &video_only)
}

/// Storage key of the applied video fingerprint of one named directory.
fn fingerprint_video_key(path: &str, name: &str) -> String { format!("{path}\u{1f}{name}\u{1f}video") }

/// The fingerprint stored for one path: the single directory's
/// fingerprint, or a hash of every ordinary directory fingerprint on
/// a shared path, so a change to any one of them counts.
fn combined_fingerprint(fingerprints: &[String]) -> String {
    if fingerprints.len() == 1 {
        return fingerprints[0].clone();
    }
    let mut input = String::new();
    input.push_str("roots:");
    input.push_str(&fingerprints.len().to_string());
    input.push(';');
    for fingerprint in fingerprints {
        input.push_str(&fingerprint.len().to_string());
        input.push(':');
        input.push_str(fingerprint);
        input.push(';');
    }
    blake3::hash(input.as_bytes()).to_hex().to_string()
}

/// Ordinary scan directories grouped by path, in config order.
/// Recording roots stay out: they feed the DVR projection, not the
/// ordinary catalog.
fn ordinary_directories_by_path(config: &LibraryConfig) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, directory) in config.scan_directories.iter().enumerate() {
        if directory.content_type == LibraryContentType::Recording {
            continue;
        }
        match groups.iter_mut().find(|(path, _)| path == &directory.path) {
            Some((_, indexes)) => indexes.push(index),
            None => groups.push((directory.path.clone(), vec![index])),
        }
    }
    groups
}

/// Storage key of the applied fingerprint of one named directory.
/// Directories on a shared path track completion separately, so a
/// disabled or incomplete sibling never blocks the others.
fn fingerprint_key(path: &str, name: &str) -> String { format!("{path}\u{1f}{name}") }

/// One scan root a scan froze or marked for reclassification, with
/// the reach the scanner uses: a non-recursive root covers only the
/// files directly inside it, never a healthy nested root below it.
#[derive(Debug, Clone)]
struct RootReach {
    path: PathBuf,
    recursive: bool,
    video: bool,
    music: bool,
}

impl RootReach {
    fn from_directory(directory: &LibraryScanDirectory) -> Self {
        Self {
            path: PathBuf::from(&directory.path),
            recursive: directory.recursive,
            video: accepts_extension(directory.content_type, false),
            music: accepts_extension(directory.content_type, true),
        }
    }

    fn covers(&self, path: &Path) -> bool { super::scanner::root_covers_path(&self.path, self.recursive, path) }
}

/// Whether any of `roots` reaches `path`.
fn reaches_any_root(path: &Path, roots: &[RootReach]) -> bool { roots.iter().any(|root| root.covers(path)) }

/// Whether any of `roots` reaches `path` for the given media kind:
/// a pending music-only directory never reclassifies movie rows on
/// a shared path, and the other way round.
fn reaches_any_root_for_kind(path: &Path, roots: &[RootReach], music: bool) -> bool {
    roots.iter().any(|root| root.covers(path) && if music { root.music } else { root.video })
}

/// Whether any of `roots` reaches the file at `path`.
fn path_reaches_any_root(path: &str, roots: &[RootReach]) -> bool { reaches_any_root(Path::new(path), roots) }

/// Whether a scan of `root` reaches `path`, with the scanner reach
/// rule from [`super::scanner::root_covers_path`].
fn root_reaches_path(root: &LibraryScanDirectory, path: &Path) -> bool {
    super::scanner::root_covers_path(Path::new(&root.path), root.recursive, path)
}

/// The file paths of one scanned group: the movie or track file, or
/// every series episode file.
fn group_file_paths(group: &MediaGroup) -> Vec<&str> {
    match group {
        MediaGroup::Movie { file, .. } | MediaGroup::Track { file, .. } => vec![file.file_path.as_str()],
        MediaGroup::Series { episodes, .. } => episodes.iter().map(|episode| episode.file.file_path.as_str()).collect(),
    }
}

/// The file paths of one stored entry: its own path, plus every
/// file-backed stored episode path of a series row.
fn entry_file_paths(entry: &MetadataCacheEntry) -> Vec<&str> {
    let mut paths = vec![entry.file_path.as_str()];
    if let MediaMetadata::Series(series) = &entry.metadata {
        if let Some(episodes) = &series.episodes {
            paths.extend(episodes.iter().map(|episode| episode.file_path.as_str()).filter(|path| !path.is_empty()));
        }
    }
    paths
}

/// The media kind of a scanned group or a stored row. Kept
/// three-way: a movie and a series differ even though neither
/// is music.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Movie,
    Series,
    Music,
}

fn group_kind(group: &MediaGroup) -> MediaKind {
    match group {
        MediaGroup::Movie { .. } => MediaKind::Movie,
        MediaGroup::Series { .. } => MediaKind::Series,
        MediaGroup::Track { .. } => MediaKind::Music,
    }
}

fn metadata_kind(metadata: &MediaMetadata) -> MediaKind {
    match metadata {
        MediaMetadata::Movie(_) => MediaKind::Movie,
        MediaMetadata::Series(_) => MediaKind::Series,
        MediaMetadata::Music(_) => MediaKind::Music,
    }
}

/// Marks every configured scan directory that reaches one of
/// `paths` as scanned incompletely in this run, by directory
/// index. Such a directory keeps its stored fingerprint, so the
/// next scan retries its reclassification. Tracking the index,
/// not the path, keeps a failure below a recursive directory from
/// blocking a non-recursive sibling on the same path that never
/// reaches the failed file. A directory counts when it reaches
/// the path for the failed kind `music`, or when the path is in
/// `reconcile_paths`: a stored row of another kind, or the failed
/// row itself at a delete site, still waits there, so every
/// directory covering the path has reconciliation left even when
/// its `content_type` no longer accepts the old kind. Callers
/// pass the failed group's kind for `music`, or `None` when no
/// new row is involved.
fn mark_incomplete_roots(
    incomplete_roots: &mut HashSet<usize>,
    directories: &[LibraryScanDirectory],
    paths: &[&str],
    music: Option<bool>,
    reconcile_paths: &HashSet<String>,
) {
    for (index, directory) in directories.iter().enumerate() {
        let marked = paths.iter().any(|path| {
            root_reaches_path(directory, Path::new(path))
                && (music.is_some_and(|kind| accepts_extension(directory.content_type, kind))
                    || reconcile_paths.contains(*path))
        });
        if marked {
            incomplete_roots.insert(index);
        }
    }
}

/// Marks every directory covering a stored row incomplete. The
/// row stays unresolved, so every directory covering one of its
/// paths has reconciliation left, even one whose content type
/// no longer accepts the row kind.
fn mark_entry_roots_incomplete(
    incomplete_roots: &mut HashSet<usize>,
    directories: &[LibraryScanDirectory],
    entry: &MetadataCacheEntry,
    music: Option<bool>,
) {
    let entry_paths = entry_file_paths(entry);
    let reconcile: HashSet<String> = entry_paths.iter().map(|path| (*path).to_string()).collect();
    mark_incomplete_roots(incomplete_roots, directories, &entry_paths, music, &reconcile);
}

/// Marks the roots of one group that failed or stayed
/// unconfirmed. Roots covering a failed path for the group
/// kind stay incomplete. A stored row of another kind at a
/// failed path, and any series row at a failed path, also
/// stays unresolved, so every root covering any of its stored
/// paths stays incomplete too; a series row lists episode
/// paths in several roots. With no such row, only roots
/// accepting the group kind at the failed path stay
/// incomplete, so unrelated roots still advance.
fn mark_failed_group_roots(
    incomplete_roots: &mut HashSet<usize>,
    directories: &[LibraryScanDirectory],
    paths: &[&str],
    kind: MediaKind,
    path_owners: &PathOwnerIndex<'_>,
) {
    let music = kind == MediaKind::Music;
    mark_incomplete_roots(incomplete_roots, directories, paths, Some(music), &HashSet::new());
    for owner in path_owners.entries_for(paths) {
        let stays_unresolved = metadata_kind(&owner.metadata) != kind || owner.metadata.is_series();
        if stays_unresolved {
            mark_entry_roots_incomplete(incomplete_roots, directories, owner, Some(music));
        }
    }
}

/// Primary file path of a scanned series group: the first non-empty
/// episode path, or the rendered show key when none exists.
fn primary_series_file_path(show_key: &super::scanner::SeriesKey, episodes: &[SeriesEpisodeFile]) -> String {
    episodes
        .iter()
        .find_map(|episode| if episode.file.file_path.is_empty() { None } else { Some(episode.file.file_path.clone()) })
        .unwrap_or_else(|| show_key.to_string())
}

/// Stored series owner uuids that more than one scanned series group
/// touches in this scan. Reconciling any of those groups while the
/// owner is protected would either rewrite it for one group or write
/// a second series row for the other.
fn shared_series_owner_uuids(media_groups: &[MediaGroup], path_owners: &PathOwnerIndex<'_>) -> HashSet<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for group in media_groups {
        for entry in series_owner_rows(group, path_owners) {
            *counts.entry(entry.uuid.as_str()).or_insert(0) += 1;
        }
    }
    counts.into_iter().filter(|&(_, count)| count > 1).map(|(uuid, _)| uuid.to_string()).collect()
}

/// The stored series owner rows one scanned series group touches:
/// the rows registered under its episode paths and its primary path.
fn series_owner_rows<'a>(group: &MediaGroup, path_owners: &PathOwnerIndex<'a>) -> Vec<&'a MetadataCacheEntry> {
    let MediaGroup::Series { show_key, episodes } = group else {
        return Vec::new();
    };
    let series_file_path = primary_series_file_path(show_key, episodes);
    let mut owner_keys: Vec<&str> = episodes.iter().map(|episode| episode.file.file_path.as_str()).collect();
    owner_keys.push(series_file_path.as_str());
    path_owners
        .entries_for(&owner_keys)
        .into_iter()
        .filter(|entry| matches!(entry.metadata, MediaMetadata::Series(_)))
        .collect()
}

/// Whether a deferred series group holds an episode the stored
/// owner rows do not hold yet, or hold under a different file
/// identity (path, size and modification time). Such a group did
/// not store everything it scanned, so the scan reads incomplete.
fn deferred_group_has_new_or_changed_episode(
    episodes: &[SeriesEpisodeFile],
    owner_rows: &[&MetadataCacheEntry],
) -> bool {
    episodes.iter().any(|episode| {
        let stored = owner_rows
            .iter()
            .filter_map(|owner| match &owner.metadata {
                MediaMetadata::Series(series) => series.episodes.as_ref(),
                MediaMetadata::Movie(_) | MediaMetadata::Music(_) => None,
            })
            .flatten()
            .find(|stored| stored.file_path == episode.file.file_path);
        match stored {
            None => true,
            Some(stored) => {
                stored.file_size != episode.file.size_bytes || stored.file_modified != episode.file.modified_timestamp
            }
        }
    })
}

/// Whether a stored entry belongs to a frozen root: its own path, or
/// for a series row any stored episode path, is reached by the root.
fn entry_under_any_root(entry: &MetadataCacheEntry, roots: &[RootReach]) -> bool {
    if path_reaches_any_root(&entry.file_path, roots) {
        return true;
    }
    match &entry.metadata {
        MediaMetadata::Series(series) => series
            .episodes
            .as_ref()
            .is_some_and(|episodes| episodes.iter().any(|episode| path_reaches_any_root(&episode.file_path, roots))),
        MediaMetadata::Movie(_) | MediaMetadata::Music(_) => false,
    }
}

// Action taken when processing a file
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessAction {
    Added,
    Updated,
    Unchanged,
}

/// Folder cover cache, keyed by directory and the deciding root's
/// symlink rule: `Some(Some(path))` found, `Some(None)` no cover in
/// a readable folder, `None` the listing failed this scan.
type FolderCoverCache = HashMap<(PathBuf, bool), Option<Option<PathBuf>>>;

/// Largest accepted extracted cover. Larger output counts as a
/// failed extraction attempt for the folder.
const MAX_EXTRACTED_COVER_BYTES: usize = 10 * 1024 * 1024;

/// Per-scan music state. Embedded covers extract once per album folder.
/// Folder cover lookups read each directory once per scan.
struct MusicScanState {
    can_probe: bool,
    cover_hashes: HashMap<PathBuf, Option<String>>,
    cover_attempts: HashMap<PathBuf, u32>,
    folder_covers: FolderCoverCache,
    folder_listings: HashMap<(PathBuf, bool), Option<DirListing>>,
    ffmpeg_available: Option<bool>,
    cover_extracted: bool,
}

fn cover_output_acceptable(len: usize) -> bool { len <= MAX_EXTRACTED_COVER_BYTES }

/// The orphan thumbnail sweep runs for thumbnail scans and for scans
/// that extracted a music cover, even with thumbnails off.
fn orphan_thumbnail_sweep_needed(ffmpeg_available: bool, cover_extracted: bool) -> bool {
    ffmpeg_available || cover_extracted
}

#[derive(Debug, thiserror::Error)]
enum LibraryProcessError {
    #[error("{0}")]
    Resolve(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

// VOD processor that orchestrates scanning, classification, metadata resolution, and storage
pub struct LibraryProcessor {
    config: LibraryConfig,
    scanner: LibraryScanner,
    resolver: MetadataResolver,
    storage: MetadataStorage,
    thumbnail_extractor: Option<ThumbnailExtractor>,
    metadata_update_config: Option<MetadataUpdateConfig>,
    tool_probes: Option<MediaToolProbes>,
    ffprobe_availability_checker: FfprobeAvailabilityChecker,
}

pub fn resolve_metadata_storage_path(
    metadata_update_config: Option<&MetadataUpdateConfig>,
    storage_dir: &str,
) -> PathBuf {
    let configured_path = metadata_update_config.map_or_else(
        || PathBuf::from(shared::defaults::default_metadata_path()),
        |c| {
            if c.cache_path.is_empty() {
                PathBuf::from(shared::defaults::default_metadata_path())
            } else {
                PathBuf::from(c.cache_path.clone())
            }
        },
    );
    if configured_path.is_absolute() {
        configured_path.clean()
    } else {
        PathBuf::from(storage_dir).join(configured_path).clean()
    }
}

impl LibraryProcessor {
    fn default_ffprobe_availability_checker() -> FfprobeAvailabilityChecker {
        Arc::new(|| Box::pin(async { FfmpegExecutor::new().check_ffprobe_availability().await }))
    }

    /// Attaches the host's media-tool capability probes.
    ///
    /// Without them the processor falls back to its own configuration and a
    /// direct `FfmpegExecutor` check, which is what the CLI and tests use.
    #[must_use]
    pub fn with_tool_probes(mut self, probes: MediaToolProbes) -> Self {
        self.tool_probes = Some(probes);
        self
    }

    /// Scans only what the given enabled inputs consume. Without this
    /// call every directory scans for both kinds, as before.
    #[must_use]
    pub fn with_scan_inputs(self, inputs: &[Arc<tuliprox_core::model::ConfigInput>]) -> Self {
        let consumption = consumption_from_inputs(inputs, &self.config.scan_directories);
        self.with_directory_consumption(consumption)
    }

    /// Scans only the given per-directory consumption, in scan
    /// directory order.
    #[must_use]
    pub fn with_directory_consumption(mut self, consumption: Vec<DirectoryConsumption>) -> Self {
        self.scanner = LibraryScanner::new(self.config.clone()).with_consumption(consumption);
        self
    }

    // Creates a new Library processor with the given configuration
    pub fn new(
        config: LibraryConfig,
        metadata_update_config: Option<&MetadataUpdateConfig>,
        client: reqwest::Client,
        storage_dir: &str,
    ) -> Self {
        Self::new_with_ffprobe_availability_checker(
            config,
            metadata_update_config,
            client,
            storage_dir,
            Self::default_ffprobe_availability_checker(),
        )
    }

    fn new_with_ffprobe_availability_checker(
        config: LibraryConfig,
        metadata_update_config: Option<&MetadataUpdateConfig>,
        client: reqwest::Client,
        storage_dir: &str,
        ffprobe_availability_checker: FfprobeAvailabilityChecker,
    ) -> Self {
        let storage_path = resolve_metadata_storage_path(metadata_update_config, storage_dir);
        let scanner = LibraryScanner::new(config.clone());
        let storage = MetadataStorage::new(storage_path);
        let resolver =
            MetadataResolver::from_config(Some(&config), metadata_update_config, client, Some(storage.clone()));

        let thumbnail_extractor =
            if config.thumbnails.enabled { Some(ThumbnailExtractor::new(config.thumbnails.clone())) } else { None };

        Self {
            config,
            scanner,
            resolver,
            storage,
            thumbnail_extractor,
            metadata_update_config: metadata_update_config.cloned(),
            tool_probes: None,
            ffprobe_availability_checker,
        }
    }

    // Performs a full Library scan with the existing standalone best-effort behavior.
    pub async fn scan(&self, force_rescan: bool) -> Result<LibraryScanResult, std::io::Error> {
        self.scan_with_completeness(force_rescan, super::scanner::ScanCompleteness::BestEffort, None).await
    }

    /// Uses the same scanner and writer, but refuses incomplete discovery before a target rebuild.
    pub async fn scan_for_target_rebuild(&self) -> Result<LibraryScanResult, std::io::Error> {
        self.scan_with_completeness(false, super::scanner::ScanCompleteness::Complete, None).await
    }

    #[cfg(test)]
    async fn scan_with_series_order(&self, reverse_series: bool) -> Result<LibraryScanResult, std::io::Error> {
        self.scan_with_completeness(false, super::scanner::ScanCompleteness::BestEffort, Some(reverse_series)).await
    }

    #[allow(clippy::too_many_lines)]
    async fn scan_with_completeness(
        &self,
        force_rescan: bool,
        completeness: super::scanner::ScanCompleteness,
        series_reverse_order: Option<bool>,
    ) -> Result<LibraryScanResult, std::io::Error> {
        info!("Starting Library scan (force_rescan: {force_rescan})");

        // Initialize storage
        self.storage.initialize().await?;

        // Load existing metadata cache
        let existing_entries = match completeness {
            super::scanner::ScanCompleteness::Complete => self.storage.load_all_complete().await?,
            super::scanner::ScanCompleteness::BestEffort => self.storage.load_all().await?,
        };
        let stored_fingerprints = self.storage.load_scan_fingerprints().await;

        // Scan for media files
        let outcome = self.scanner.scan_all_with_completeness(completeness).await?;
        let scanned_files = outcome.files;
        let failed_paths = outcome.failed_paths;
        let files_skipped = outcome.files_skipped;
        let scanned_files_count = scanned_files.len();
        info!("Scanned {scanned_files_count} media files");
        let mut media_groups = MediaGrouper::group(scanned_files);
        if let Some(reverse) = series_reverse_order {
            media_groups.sort_by(|left, right| match (left, right) {
                (MediaGroup::Series { show_key: a, .. }, MediaGroup::Series { show_key: b, .. }) => {
                    let ord = a.to_string().cmp(&b.to_string());
                    if reverse {
                        ord.reverse()
                    } else {
                        ord
                    }
                }
                _ => std::cmp::Ordering::Equal,
            });
        }
        info!("Scanned {} file groups", media_groups.len());

        let mut result = LibraryScanResult {
            files_scanned: scanned_files_count,
            groups_scanned: media_groups.len(),
            files_added: 0,
            files_updated: 0,
            files_removed: 0,
            errors: 0,
            files_skipped,
        };

        // A root with any failed listing below it is frozen for this
        // scan: no removals, merges, rekeys or series rewrites below
        // it. The failure counts as a scan error and is logged once
        // per failed path below. Only a failure of an ordinary root
        // freezes ordinary rows: a failed Recording root reports an
        // error but leaves an ordinary root on a shared path unfrozen.
        let failed_root_indexes: HashSet<usize> = failed_paths.iter().map(|(index, _)| *index).collect();
        let frozen_roots: Vec<RootReach> = self
            .config
            .scan_directories
            .iter()
            .enumerate()
            .filter(|(index, directory)| {
                directory.content_type != LibraryContentType::Recording && failed_root_indexes.contains(index)
            })
            .map(|(_, directory)| RootReach::from_directory(directory))
            .collect();
        let mut seen_failed: std::collections::HashSet<&Path> = std::collections::HashSet::new();
        for (_, failed) in &failed_paths {
            if seen_failed.insert(failed.as_path()) {
                warn!("Library discovery failed for {}; catalog entries below it are kept", failed.display());
            }
        }
        result.errors += failed_root_indexes.len();

        // Classification fingerprints track completion per named
        // directory. A changed fingerprint marks that directory for
        // reclassification in this scan: files it reaches for its
        // media kinds skip the unchanged shortcut and go through
        // normal classification and processing, so their rows are
        // re-derived under the current lists. No row drops up front.
        // A stale row of the old kind leaves through the reconcile
        // step or the orphan cleanup, only after its replacement row
        // was written; a row whose re-derivation fails stays. A
        // directory with a failed listing is not reclassified in
        // this scan and keeps its applied fingerprint, so the
        // reclassification happens on the next clean scan. A disabled
        // directory reclassifies nothing and keeps its pending
        // fingerprint, so re-enabling it still runs the work while
        // its enabled siblings stay incremental. A directory without
        // a stored fingerprint (first scan of an existing catalog)
        // only stores it, without a reclassification. Recording
        // roots stay out: they feed the DVR projection, not the
        // ordinary catalog, so their consumption never completes or
        // blocks an ordinary root that shares their path.
        let fingerprint_groups = ordinary_directories_by_path(&self.config);
        let directories = &self.config.scan_directories;
        let current_by_index: Vec<String> =
            directories.iter().map(|directory| classification_fingerprint(&self.config, directory)).collect();
        let current_video_by_index: Vec<String> =
            directories.iter().map(|directory| video_classification_fingerprint(&self.config, directory)).collect();
        // Applied fingerprint per directory index. A path that held
        // one directory stores its fingerprint under the path key; a
        // shared path stores one key per directory name. A legacy
        // combined value that still matches the current directories
        // decomposes into their current fingerprints; any other
        // legacy value stays as a pending marker that no current
        // fingerprint equals.
        let mut applied_by_index: Vec<Option<String>> = vec![None; directories.len()];
        for (path, indexes) in &fingerprint_groups {
            let legacy = stored_fingerprints.get(path);
            let combined_current = combined_fingerprint(
                &indexes.iter().map(|index| current_by_index[*index].clone()).collect::<Vec<String>>(),
            );
            for index in indexes {
                let directory = &directories[*index];
                let per_directory = stored_fingerprints.get(&fingerprint_key(path, &directory.name)).cloned();
                applied_by_index[*index] = match (per_directory, legacy) {
                    (Some(applied), _) => Some(applied),
                    (None, Some(stored)) if *stored == combined_current => Some(current_by_index[*index].clone()),
                    (None, Some(stored)) => Some(stored.clone()),
                    (None, None) => None,
                };
            }
        }
        // Only kinds this scan actually consumes below a directory
        // reclassify through it: a pending sibling that no enabled
        // input selects keeps its fingerprint for a later scan, but
        // must not send the completed sibling's files through
        // metadata resolution again on every scan.
        // Applied video fingerprints live under their own keys. A
        // directory without one (first scan after they were introduced)
        // stores it without a video reclassification.
        let mut applied_video_by_index: Vec<Option<String>> = vec![None; directories.len()];
        for (path, indexes) in &fingerprint_groups {
            for index in indexes {
                let directory = &directories[*index];
                applied_video_by_index[*index] =
                    stored_fingerprints.get(&fingerprint_video_key(path, &directory.name)).cloned();
            }
        }
        let reclassify_paths: Vec<RootReach> = directories
            .iter()
            .enumerate()
            .filter(|(index, directory)| {
                directory.enabled
                    && !failed_root_indexes.contains(index)
                    && (applied_by_index[*index].as_ref().is_some_and(|applied| applied != &current_by_index[*index])
                        || applied_video_by_index[*index]
                            .as_ref()
                            .is_some_and(|applied| applied != &current_video_by_index[*index]))
            })
            .filter_map(|(index, directory)| {
                let base = RootReach::from_directory(directory);
                let consumption = self.scanner.consumption_for(index);
                let music_changed =
                    applied_by_index[index].as_ref().is_some_and(|applied| applied != &current_by_index[index]);
                let video_changed = match &applied_video_by_index[index] {
                    Some(applied) => applied != &current_video_by_index[index],
                    None => music_changed,
                };
                let reach = RootReach {
                    path: base.path,
                    recursive: base.recursive,
                    video: base.video && consumption.video && video_changed,
                    music: base.music && consumption.music && music_changed,
                };
                (reach.video || reach.music).then_some(reach)
            })
            .collect();
        for root in &reclassify_paths {
            info!("Classification changed below {}; reclassifying its entries in this scan", root.path.display());
        }
        let mut incomplete_roots: HashSet<usize> = HashSet::new();
        let mut existing_map: HashMap<String, Vec<MetadataCacheEntry>> = HashMap::new();
        for entry in &existing_entries {
            existing_map.entry(entry.file_path.clone()).or_default().push(entry.clone());
        }
        let path_owners = PathOwnerIndex::build(&existing_entries);

        // Check global ffprobe config
        let ffprobe_enabled = self.is_local_ffprobe_enabled().await;

        let ffmpeg_available = self.thumbnail_extractor.is_some()
            && if let Some(probes) = &self.tool_probes {
                (probes.ffmpeg_available)().await
            } else {
                FfmpegExecutor::new().check_ffmpeg_availability().await
            };

        if self.thumbnail_extractor.is_some() && !ffmpeg_available {
            warn!("Thumbnail extraction disabled because ffmpeg is unavailable");
        }

        // Music tags come from ffprobe even when the metadata-update
        // probe gate is off, as long as the binary is present. The
        // availability check runs once and only for scans with tracks.
        let has_tracks = media_groups.iter().any(|group| matches!(group, MediaGroup::Track { .. }));
        let music_can_probe =
            ffprobe_enabled || (has_tracks && FfmpegExecutor::new().check_ffprobe_availability().await);
        let mut music_state = MusicScanState {
            can_probe: music_can_probe,
            cover_hashes: HashMap::new(),
            cover_attempts: HashMap::new(),
            folder_covers: HashMap::new(),
            folder_listings: HashMap::new(),
            ffmpeg_available: None,
            cover_extracted: false,
        };

        // Process each scanned file. A group that writes or confirms
        // its row marks its file paths as processed: the orphan
        // cleanup may then drop a stale series row whose episodes
        // all became tracks. A group that fails, or that returns
        // unchanged without confirming any row (a series below a
        // frozen root), leaves its roots incomplete, so they keep
        // their stored fingerprint for the next scan.
        // The series component pre-pass runs before any series
        // write, so a protected component defers in every group
        // order instead of depending on which group writes first.
        let mut uuid_claims = ScanUuidClaims {
            deferred: self.deferred_series_component_owners(&media_groups, &path_owners, &frozen_roots, force_rescan),
            ..Default::default()
        };
        let mut processed_paths: HashSet<String> = HashSet::new();
        let shared_series_owners = shared_series_owner_uuids(&media_groups, &path_owners);
        // Series discoveries only: an episode now discovered as a
        // track or movie is absent from every series group, so a
        // deferred row that keeps it reads incomplete. Episodes of
        // every series group belong to the set, so an episode that
        // only moved to another series group stays exempt.
        let series_discovery_paths: HashSet<String> = media_groups
            .iter()
            .filter(|group| matches!(group, MediaGroup::Series { .. }))
            .flat_map(|group| group_file_paths(group))
            .map(std::borrow::ToOwned::to_owned)
            .collect();
        for group in &media_groups {
            let paths = group_file_paths(group);
            let confirmed_before = uuid_claims.confirmed.len();
            match self
                .process_group(
                    group,
                    &existing_map,
                    force_rescan,
                    ffprobe_enabled,
                    ffmpeg_available,
                    &mut music_state,
                    &frozen_roots,
                    &mut uuid_claims,
                    &path_owners,
                    &shared_series_owners,
                    &reclassify_paths,
                    &series_discovery_paths,
                )
                .await
            {
                Ok(action) => {
                    match action {
                        ProcessAction::Added => result.files_added += 1,
                        ProcessAction::Updated => result.files_updated += 1,
                        ProcessAction::Unchanged => {}
                    }
                    if action != ProcessAction::Unchanged || uuid_claims.confirmed.len() > confirmed_before {
                        processed_paths.extend(paths.iter().map(|path| (*path).to_string()));
                    } else {
                        mark_failed_group_roots(
                            &mut incomplete_roots,
                            &self.config.scan_directories,
                            &paths,
                            group_kind(group),
                            &path_owners,
                        );
                    }
                }
                Err(e) => {
                    error!("Error processing {group}: {e}");
                    result.errors += 1;
                    mark_failed_group_roots(
                        &mut incomplete_roots,
                        &self.config.scan_directories,
                        &paths,
                        group_kind(group),
                        &path_owners,
                    );
                }
            }
            for failed_uuid in uuid_claims.superseded_delete_failures.drain(..) {
                result.errors += 1;
                if let Some(entry) = existing_entries.iter().find(|entry| entry.uuid == failed_uuid) {
                    // The old row stays unresolved; the replacement
                    // row itself was already written or confirmed.
                    let music = group_kind(group) == MediaKind::Music;
                    mark_entry_roots_incomplete(
                        &mut incomplete_roots,
                        &self.config.scan_directories,
                        entry,
                        Some(music),
                    );
                }
            }
            result.errors += std::mem::take(&mut uuid_claims.deferred_incomplete_groups);
        }

        // Cleanup orphaned entries (files that no longer exist).
        // Entries of frozen roots stay as stored; the next clean scan
        // applies their removals. Files a successful listing shows
        // as absent still prune.
        let scanned_paths: std::collections::HashSet<_> = media_groups
            .iter()
            .flat_map(|group| match group {
                MediaGroup::Movie { file, .. } | MediaGroup::Track { file, .. } => vec![file.file_path.as_str()],
                MediaGroup::Series { episodes, .. } => episodes.iter().map(|ep| ep.file.file_path.as_str()).collect(),
            })
            .collect();

        for entry in &existing_entries {
            // Rows written or confirmed unchanged in this scan stay,
            // as do rows a deferred series merge kept, rows a reconcile
            // already deleted, and every row of a frozen root.
            if uuid_claims.confirmed.contains(&entry.uuid)
                || uuid_claims.deferred.contains(&entry.uuid)
                || uuid_claims.deleted.contains(&entry.uuid)
            {
                continue;
            }
            if entry_under_any_root(entry, &frozen_roots) {
                continue;
            }
            // A series row whose file-backed episodes all ran through
            // processing into other rows in this scan (as tracks or
            // movies), or are absent from discovery because the file
            // left the disk, is superseded: every replacement row
            // stands written or confirmed, so the stale series row
            // leaves now. A row the reconcile step already tried to
            // delete in this scan keeps its failure for the next scan
            // instead of a second attempt here. An episode that was
            // discovered but failed processing is neither processed
            // nor absent, so its series row stays.
            let series_replaced = match &entry.metadata {
                MediaMetadata::Series(series) => {
                    !uuid_claims.superseded_attempted.contains(&entry.uuid)
                        && series.episodes.as_ref().is_some_and(|episodes| {
                            let backed: Vec<&str> = episodes
                                .iter()
                                .map(|episode| episode.file_path.as_str())
                                .filter(|path| !path.is_empty())
                                .collect();
                            !backed.is_empty()
                                && backed
                                    .iter()
                                    .all(|path| processed_paths.contains(*path) || !scanned_paths.contains(*path))
                        })
                }
                MediaMetadata::Movie(_) | MediaMetadata::Music(_) => false,
            };
            // A series row prunes only when every file-backed episode
            // is confirmed absent by a successful listing.
            let series_absent = match &entry.metadata {
                MediaMetadata::Series(series) => {
                    let episodes: Vec<&EpisodeMetadata> = series
                        .episodes
                        .as_ref()
                        .map(|episodes| episodes.iter().filter(|episode| !episode.file_path.is_empty()).collect())
                        .unwrap_or_default();
                    if episodes.is_empty() {
                        None
                    } else {
                        Some(episodes.iter().all(|episode| {
                            !scanned_paths.contains(episode.file_path.as_str())
                                && (force_rescan || !self.path_unconsumed(Path::new(&episode.file_path), false))
                        }))
                    }
                }
                MediaMetadata::Movie(_) | MediaMetadata::Music(_) => None,
            };
            // A replaced series row leaves only when video is
            // consumed for its paths in this scan, or excluded by
            // their directory `content_type` (or on a force
            // rescan): while video stays allowed but unconsumed,
            // the row keeps its stored state like every other
            // unconsumed row.
            let series_replaced_prune = series_replaced && (force_rescan || self.video_not_protected_for_entry(entry));
            // A per-file row whose path this scan processed into a
            // row of the other kind leaves once the old kind is
            // consumed again; while it stays unconsumed the row
            // keeps its stored state beside its replacement.
            let per_file_replaced = matches!(entry.metadata, MediaMetadata::Movie(_) | MediaMetadata::Music(_))
                && !uuid_claims.superseded_attempted.contains(&entry.uuid)
                && processed_paths.contains(entry.file_path.as_str())
                && (force_rescan
                    || !self.path_unconsumed(
                        Path::new(&entry.file_path),
                        matches!(entry.metadata, MediaMetadata::Music(_)),
                    ));
            let prune = series_replaced_prune
                || per_file_replaced
                || (series_absent.unwrap_or_else(|| !scanned_paths.contains(entry.file_path.as_str()))
                    && !self.keep_unscanned_entry(entry, force_rescan));
            if prune {
                debug!("Removing orphaned entry for: {}", entry.file_path);
                if let Err(e) = self.storage.delete_by_uuid(&entry.uuid).await {
                    error!("Failed to delete orphaned entry: {e}");
                    // The failed row itself waits at its paths.
                    mark_entry_roots_incomplete(&mut incomplete_roots, &self.config.scan_directories, entry, None);
                    // Counted in every mode: the standalone scan
                    // task runs best-effort and must see the failure.
                    result.errors += 1;
                } else {
                    result.files_removed += 1;
                }
            }
        }

        if orphan_thumbnail_sweep_needed(ffmpeg_available, music_state.cover_extracted) {
            self.storage.cleanup_orphaned_thumbnails().await;
        }

        // Persist the fingerprints of this scan, per named
        // directory. A directory advances to its current fingerprint
        // only when this scan covered it completely: every media
        // kind its rows and content type involve was consumed, its
        // listing did not fail, and no processing or storage error
        // touched its path. Every other directory keeps its applied
        // fingerprint (or none), so the next scan retries its
        // reclassification while completed siblings stay applied.
        // The path key keeps the combined fingerprint of the applied
        // values, ready once every directory on the path has one.
        // Paths no longer configured drop out of the map. Recording
        // roots store no fingerprint: only ordinary roots count
        // here, as in row retention.
        if self.config.enabled {
            let mut fingerprints_to_store: HashMap<String, String> = HashMap::new();
            for (path, indexes) in &fingerprint_groups {
                let shared_path = indexes.len() > 1;
                let mut applied_fingerprints: Vec<String> = Vec::with_capacity(indexes.len());
                let mut all_applied = true;
                for index in indexes {
                    let directory = &self.config.scan_directories[*index];
                    let listing_complete = !incomplete_roots.contains(index) && !failed_root_indexes.contains(index);
                    let (video_kind_complete, music_kind_complete, video_involved) =
                        self.fingerprint_root_kinds_complete(*index, &existing_entries);
                    let complete = listing_complete && video_kind_complete && music_kind_complete;
                    let applied = if complete {
                        Some(current_by_index[*index].clone())
                    } else {
                        applied_by_index[*index].clone()
                    };
                    // The video fingerprint advances on video-side
                    // completion alone: a directory no music input
                    // consumes must not hold it back on every scan.
                    // A directory whose type never involves video
                    // keeps its stored value untouched.
                    let applied_video = if listing_complete && video_kind_complete && video_involved {
                        Some(current_video_by_index[*index].clone())
                    } else {
                        applied_video_by_index[*index].clone()
                    };
                    if let Some(applied_video) = applied_video {
                        fingerprints_to_store.insert(fingerprint_video_key(path, &directory.name), applied_video);
                    }
                    match applied {
                        Some(applied) => {
                            if shared_path {
                                fingerprints_to_store.insert(fingerprint_key(path, &directory.name), applied.clone());
                            }
                            applied_fingerprints.push(applied);
                        }
                        None => all_applied = false,
                    }
                }
                if all_applied {
                    fingerprints_to_store.insert(path.clone(), combined_fingerprint(&applied_fingerprints));
                }
            }
            if fingerprints_to_store != stored_fingerprints {
                if let Err(err) = self.storage.store_scan_fingerprints(&fingerprints_to_store).await {
                    error!("Failed to store scan fingerprints: {err}");
                    result.errors += 1;
                }
            }
        }

        info!("Library scan completed: {result:?}");
        Ok(result)
    }

    /// Whether an entry the scan did not reach keeps its catalog row.
    /// Gating only skips work: without a force rescan, an entry under
    /// a configured directory whose kind no enabled input consumes (or
    /// a disabled directory) stays untouched, so a later consumer gets
    /// the normal incremental scan. Entries outside every configured
    /// directory prune as before, as does everything on a force rescan.
    fn keep_unscanned_entry(&self, entry: &MetadataCacheEntry, force_rescan: bool) -> bool {
        if force_rescan {
            return false;
        }
        let music = matches!(&entry.metadata, MediaMetadata::Music(_));
        self.path_unconsumed(Path::new(&entry.file_path), music)
    }

    /// Whether a deferred series group holds a stored file-backed
    /// episode that no series group in this scan discovered, below a
    /// root this scan consumes and did not freeze. A track or movie
    /// discovery of the same path does not count: the deferred row
    /// keeps the episode as stored, so the scan reads incomplete.
    fn deferred_group_has_missing_episode(
        &self,
        owner_rows: &[&MetadataCacheEntry],
        series_discovery_paths: &HashSet<String>,
        frozen_roots: &[RootReach],
        force_rescan: bool,
    ) -> bool {
        owner_rows
            .iter()
            .filter_map(|owner| match &owner.metadata {
                MediaMetadata::Series(series) => series.episodes.as_ref(),
                MediaMetadata::Movie(_) | MediaMetadata::Music(_) => None,
            })
            .flatten()
            .filter(|episode| !episode.file_path.is_empty())
            .any(|episode| {
                !series_discovery_paths.contains(&episode.file_path)
                    && !path_reaches_any_root(&episode.file_path, frozen_roots)
                    && (force_rescan || !self.path_unconsumed(Path::new(&episode.file_path), false))
            })
    }

    /// Whether a stored row's kind is consumed for its path in
    /// this scan. A protected row of an unconsumed kind stays
    /// untouched beside its replacement, like every other
    /// unscanned entry; a force rescan consumes every kind.
    fn row_kind_consumed(&self, entry: &MetadataCacheEntry, force_rescan: bool) -> bool {
        !self.keep_unscanned_entry(entry, force_rescan)
    }

    /// Whether the video kind of every path of the entry is either
    /// consumed in this scan or excluded by every directory that
    /// reaches it, so a replaced series row may leave. An enabled
    /// directory that allows video but no input consumes stays
    /// protected, as with every other unconsumed row.
    fn video_not_protected_for_entry(&self, entry: &MetadataCacheEntry) -> bool {
        let paths = entry_file_paths(entry);
        !paths.is_empty() && paths.iter().all(|path| !self.path_unconsumed(Path::new(path), false))
    }

    /// Whether a configured directory that reaches the path protects
    /// this kind in this scan: the directory is disabled, or its
    /// `content_type` allows the kind but no enabled input consumes
    /// it. A kind the `content_type` excludes is never consumable
    /// below that directory, so it does not protect: its rows are
    /// replaced or retired like rows of a consumed kind. Coverage
    /// follows reachability, not the path prefix: a non-recursive
    /// root does not cover files in subdirectories. Any enabled
    /// directory that consumes the kind wins over protection.
    /// Recording roots never count here: ordinary row retention
    /// follows only ordinary roots, while Recording discoveries
    /// stay available to the DVR projection on their own.
    fn path_unconsumed(&self, path: &Path, music: bool) -> bool {
        let mut protected = false;
        for (index, dir) in self.config.scan_directories.iter().enumerate() {
            if dir.content_type == LibraryContentType::Recording {
                continue;
            }
            if !root_reaches_path(dir, path) {
                continue;
            }
            if dir.enabled && self.scanner.consumption_for(index).allows(music) {
                return false;
            }
            if !dir.enabled || accepts_extension(dir.content_type, music) {
                protected = true;
            }
        }
        protected
    }

    /// Whether a stored row of the other kind may continue in place
    /// under its uuid when this scan reclassifies its file: never
    /// below a frozen root (every stored row there stays untouched),
    /// and otherwise only when neither kind stays protected for the
    /// path in this scan (both consumed, or the old kind excluded by
    /// the directory `content_type`, or on a force rescan, which
    /// prunes unconsumed rows anyway). Otherwise the replacement
    /// writes under a fresh uuid and the old row stays intact beside
    /// it.
    fn kind_change_reuses_uuid(
        &self,
        path: &Path,
        old_music: bool,
        force_rescan: bool,
        frozen_roots: &[RootReach],
    ) -> bool {
        !reaches_any_root(path, frozen_roots)
            && (force_rescan || (!self.path_unconsumed(path, old_music) && !self.path_unconsumed(path, !old_music)))
    }

    /// Whether this scan consumed every media kind the root at
    /// `index` involves: the kinds its `content_type` routes and the
    /// kinds of its stored rows the `content_type` allows. A stored
    /// row of an excluded kind never blocks completion. A disabled
    /// directory consumes nothing. Frozen roots and roots with a
    /// processing or storage error stay incomplete through the
    /// caller's own checks.
    /// Per-kind completion of one root: `(video complete, music
    /// complete, video involved)`. A kind is complete when this
    /// scan consumed it or the directory type and stored rows
    /// never involve it.
    fn fingerprint_root_kinds_complete(
        &self,
        index: usize,
        existing_entries: &[MetadataCacheEntry],
    ) -> (bool, bool, bool) {
        let directory = &self.config.scan_directories[index];
        if !directory.enabled {
            return (false, false, false);
        }
        let (mut video, mut music) = match directory.content_type {
            LibraryContentType::Auto => (true, true),
            LibraryContentType::Music => (false, true),
            LibraryContentType::Movie | LibraryContentType::Series | LibraryContentType::Recording => (true, false),
        };
        for entry in existing_entries {
            if !entry_file_paths(entry).iter().any(|path| root_reaches_path(directory, Path::new(path))) {
                continue;
            }
            match &entry.metadata {
                MediaMetadata::Music(_) if accepts_extension(directory.content_type, true) => music = true,
                MediaMetadata::Movie(_) | MediaMetadata::Series(_)
                    if accepts_extension(directory.content_type, false) =>
                {
                    video = true;
                }
                _ => {}
            }
        }
        let consumption = self.scanner.consumption_for(index);
        (!video || consumption.video, !music || consumption.music, video)
    }

    /// The owner uuids of every protected series component in this
    /// scan, computed before any series group writes. Scanned series
    /// groups and their stored owner rows form connected components
    /// (groups linked when they touch a common owner row). A
    /// component defers as a whole when any of its owners is
    /// protected: the owner lies below a frozen root, a group of the
    /// component scans an episode below a frozen root, or - when the
    /// component would write a new row over its owners (several
    /// groups, or one group with several owners) - an owner kind
    /// stays unconsumed. A single group with a single owner keeps
    /// the retained-episode reconcile, protected episodes included.
    /// Seeding these uuids into the deferred set makes the result
    /// independent of group order: no group of a protected component
    /// overwrites a shared owner before another group defers.
    fn deferred_series_component_owners(
        &self,
        media_groups: &[MediaGroup],
        path_owners: &PathOwnerIndex<'_>,
        frozen_roots: &[RootReach],
        force_rescan: bool,
    ) -> HashSet<String> {
        let mut group_owners: Vec<Vec<String>> = Vec::new();
        let mut group_frozen: Vec<bool> = Vec::new();
        let mut owner_groups: HashMap<String, Vec<usize>> = HashMap::new();
        let mut owner_entry: HashMap<String, &MetadataCacheEntry> = HashMap::new();
        for group in media_groups {
            let MediaGroup::Series { episodes, .. } = group else { continue };
            let group_index = group_owners.len();
            let owners = series_owner_rows(group, path_owners);
            let mut uuids: Vec<String> = Vec::new();
            for owner in owners {
                if !uuids.contains(&owner.uuid) {
                    uuids.push(owner.uuid.clone());
                }
                owner_groups.entry(owner.uuid.clone()).or_default().push(group_index);
                owner_entry.entry(owner.uuid.clone()).or_insert(owner);
            }
            group_frozen
                .push(episodes.iter().any(|episode| path_reaches_any_root(&episode.file.file_path, frozen_roots)));
            group_owners.push(uuids);
        }

        let mut deferred: HashSet<String> = HashSet::new();
        let mut visited = vec![false; group_owners.len()];
        for start in 0..group_owners.len() {
            if visited[start] {
                continue;
            }
            let mut component_groups: Vec<usize> = Vec::new();
            let mut component_owners: HashSet<String> = HashSet::new();
            let mut stack = vec![start];
            visited[start] = true;
            while let Some(group_index) = stack.pop() {
                component_groups.push(group_index);
                for uuid in &group_owners[group_index] {
                    component_owners.insert(uuid.clone());
                    if let Some(others) = owner_groups.get(uuid) {
                        for other in others {
                            if !visited[*other] {
                                visited[*other] = true;
                                stack.push(*other);
                            }
                        }
                    }
                }
            }
            let merge_like = component_groups.len() > 1
                || component_groups.iter().any(|group_index| group_owners[*group_index].len() > 1);
            let component_frozen = component_groups.iter().any(|group_index| group_frozen[*group_index]);
            let protected = component_frozen
                || component_owners.iter().any(|uuid| {
                    owner_entry.get(uuid).is_some_and(|owner| {
                        entry_under_any_root(owner, frozen_roots)
                            || (merge_like && !force_rescan && !self.video_not_protected_for_entry(owner))
                    })
                });
            if protected {
                deferred.extend(component_owners);
            }
        }
        deferred
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_group(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, Vec<MetadataCacheEntry>>,
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        music_state: &mut MusicScanState,
        frozen_roots: &[RootReach],
        claims: &mut ScanUuidClaims,
        path_owners: &PathOwnerIndex<'_>,
        shared_series_owners: &HashSet<String>,
        reclassify_roots: &[RootReach],
        series_discovery_paths: &HashSet<String>,
    ) -> Result<ProcessAction, LibraryProcessError> {
        match group {
            MediaGroup::Movie { .. } => {
                self.process_movie(
                    group,
                    existing_map,
                    force_rescan,
                    can_probe,
                    can_extract_thumbnails,
                    frozen_roots,
                    claims,
                    reclassify_roots,
                )
                .await
            }
            MediaGroup::Series { episodes, .. } => {
                // A series below a frozen root stays as stored: no
                // rebuild, merge or rekey in this scan. Single movie
                // and track files below the root still add or update.
                if episodes.iter().any(|episode| path_reaches_any_root(&episode.file.file_path, frozen_roots)) {
                    return Ok(ProcessAction::Unchanged);
                }
                self.process_series_group(
                    group,
                    path_owners,
                    shared_series_owners,
                    force_rescan,
                    can_probe,
                    can_extract_thumbnails,
                    frozen_roots,
                    claims,
                    reclassify_roots,
                    series_discovery_paths,
                )
                .await
            }
            MediaGroup::Track { .. } => {
                self.process_track(
                    group,
                    existing_map,
                    force_rescan,
                    music_state,
                    frozen_roots,
                    claims,
                    reclassify_roots,
                )
                .await
            }
        }
    }

    /// Processes one music track: embedded tags win over folder and file
    /// name derivation. No network service takes part.
    #[allow(clippy::too_many_arguments)]
    async fn process_track(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, Vec<MetadataCacheEntry>>,
        force_rescan: bool,
        music_state: &mut MusicScanState,
        frozen_roots: &[RootReach],
        claims: &mut ScanUuidClaims,
        reclassify_roots: &[RootReach],
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Track { file, .. } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected track to resolve but got {group}")));
        };

        let (entry, status) = if let Some(existing_entry) = existing_for_path(existing_map, &file.file_path, true) {
            // A uuid another group already claimed in this scan (for
            // example a series row that reused it) is not reused: the
            // track writes under a fresh uuid instead. A series row is
            // never reused for a single track either; it stays stored
            // until its own group rewrites it or the orphan cleanup
            // drops it after every replacement row stands written.
            let (uuid, reused) = if matches!(existing_entry.metadata, MediaMetadata::Series(_)) {
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else if matches!(existing_entry.metadata, MediaMetadata::Movie(_))
                && !self.kind_change_reuses_uuid(Path::new(&file.file_path), false, force_rescan, frozen_roots)
            {
                // The movie row stays untouched in this scan (frozen
                // root or unconsumed video kind) beside the track row.
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else {
                claim_scan_uuid(claims, &existing_entry.uuid, &file.file_path)
            };
            // The sidecar shortcut only serves music entries whose probe completed.
            // A reclassify root for music skips it: the file goes
            // through normal processing and its row is re-derived.
            let derivation_current = matches!(&existing_entry.metadata, MediaMetadata::Music(music) if music.derivation_root == self.derivation_context(&file.file_path));
            let sidecar_shortcut = reused
                && derivation_current
                && matches!(&existing_entry.metadata, MediaMetadata::Music(music) if !music.probe_incomplete || !music_state.can_probe);
            let reclassify = reaches_any_root_for_kind(Path::new(&file.file_path), reclassify_roots, true);
            if !force_rescan && !reclassify && sidecar_shortcut && !existing_entry.is_file_modified(file, 0, 0) {
                let action = self.refresh_track_sidecars(file, existing_entry, music_state).await?;
                claims.confirmed.insert(uuid);
                return Ok(action);
            }
            let existing_created = match &existing_entry.metadata {
                MediaMetadata::Music(music) => Some(music.created),
                _ => None,
            };
            let stored_sidecars = match &existing_entry.metadata {
                MediaMetadata::Music(music) => {
                    Some((music.cover_path.clone(), existing_entry.thumbnail_hash.clone(), music.lyrics_path.clone()))
                }
                _ => None,
            };
            let (metadata, thumbnail_hash) =
                self.build_music_metadata(group, music_state, existing_created, stored_sidecars).await;
            let entry = MetadataCacheEntry {
                uuid,
                file_path: file.file_path.clone(),
                file_size: file.size_bytes,
                file_modified: file.modified_timestamp,
                metadata,
                thumbnail_hash,
                thumbnail_mtime: None,
            };
            (entry, ProcessAction::Updated)
        } else {
            let (metadata, thumbnail_hash) = self.build_music_metadata(group, music_state, None, None).await;
            let mut entry =
                MetadataCacheEntry::new(file.file_path.clone(), file.size_bytes, file.modified_timestamp, metadata);
            entry.uuid = allocate_scan_uuid(claims, &file.file_path);
            entry.thumbnail_hash = thumbnail_hash;
            (entry, ProcessAction::Added)
        };

        self.storage.store(&entry).await?;
        claims.confirmed.insert(entry.uuid.clone());
        self.write_metadata_files(&entry).await?;
        Ok(status)
    }

    /// Re-resolves folder cover and lyrics sidecar for an unchanged
    /// track from the per-scan cached listings. No probe runs here.
    /// A changed sidecar stores the updated entry.
    async fn refresh_track_sidecars(
        &self,
        file: &ScannedMediaFile,
        existing_entry: &MetadataCacheEntry,
        music_state: &mut MusicScanState,
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaMetadata::Music(stored) = &existing_entry.metadata else {
            return Ok(ProcessAction::Unchanged);
        };
        // A failed listing reads as unknown, not as empty: stored
        // covers stay until a completed lookup replaces them. With
        // no cover stored, embedded art still gets its attempt. The
        // cover and lyrics lookups fail independently: each one
        // keeps its stored value on error and never blocks the
        // other one's successful result.
        let mut cover_lookup_failed = false;
        let folder_cover =
            match find_folder_cover(file, &self.config.scan_directories, &mut music_state.folder_covers).await {
                Ok(found) => found,
                Err(err) => {
                    error!("Failed to read folder cover for {}: {err}", file.file_path);
                    cover_lookup_failed = true;
                    None
                }
            };
        let lyrics_path = match find_track_lyrics_path(file, &self.config.scan_directories, music_state).await {
            Ok(path) => path,
            Err(err) => {
                error!("Failed to read lyrics sidecars for {}: {err}", file.file_path);
                stored.lyrics_path.clone()
            }
        };
        let cover_keeps_stored =
            cover_lookup_failed && (stored.cover_path.is_some() || existing_entry.thumbnail_hash.is_some());
        let (cover_path, thumbnail_hash) = if cover_keeps_stored {
            (stored.cover_path.clone(), existing_entry.thumbnail_hash.clone())
        } else if let Some(found) = &folder_cover {
            (Some(found.to_string_lossy().into_owned()), None)
        } else {
            // Stored folder covers carry no thumbnail hash; embedded
            // covers pair their stored path with the hash of the
            // extracted thumbnail. A clean lookup that finds no
            // folder cover retires a stored folder cover wherever it
            // pointed, and the embedded art gets its attempt instead.
            let folder_stored = stored.cover_path.is_some() && existing_entry.thumbnail_hash.is_none();
            let nothing_stored = stored.cover_path.is_none() && existing_entry.thumbnail_hash.is_none();
            if folder_stored || nothing_stored {
                self.embedded_cover_fallback(file, music_state).await
            } else {
                (stored.cover_path.clone(), existing_entry.thumbnail_hash.clone())
            }
        };
        if cover_path == stored.cover_path && lyrics_path == stored.lyrics_path {
            return Ok(ProcessAction::Unchanged);
        }
        let mut updated = stored.clone();
        updated.cover_path = cover_path;
        updated.lyrics_path = lyrics_path;
        updated.last_updated = chrono::Utc::now().timestamp();
        let entry = MetadataCacheEntry {
            uuid: existing_entry.uuid.clone(),
            file_path: existing_entry.file_path.clone(),
            file_size: existing_entry.file_size,
            file_modified: existing_entry.file_modified,
            metadata: MediaMetadata::Music(updated),
            thumbnail_hash,
            thumbnail_mtime: existing_entry.thumbnail_mtime,
        };
        self.storage.store(&entry).await?;
        self.write_metadata_files(&entry).await?;
        Ok(ProcessAction::Updated)
    }

    /// Embedded art fallback for a track whose folder cover went away.
    /// A cached album hash needs no probe; otherwise the file is
    /// probed and extracted like a fresh build. No art means no cover.
    async fn embedded_cover_fallback(
        &self,
        file: &ScannedMediaFile,
        music_state: &mut MusicScanState,
    ) -> (Option<String>, Option<String>) {
        let album_dir = album_directory(&file.path, &file.relative_folders);
        if let Some(cached) = music_state.cover_hashes.get(&album_dir).cloned() {
            return match cached {
                Some(hash) => {
                    let cover_path = self.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
                    (Some(cover_path), Some(hash))
                }
                None => (None, None),
            };
        }
        // The attempt cap decides before this track pays for a probe
        // whose result no extraction attempt may use.
        if music_state.cover_attempts.get(&album_dir).copied().unwrap_or(0) >= 3 {
            music_state.cover_hashes.insert(album_dir, None);
            return (None, None);
        }
        let probe = if music_state.can_probe { self.probe_music_file(&file.file_path).await } else { None };
        self.resolve_music_cover(file, probe.as_ref(), music_state, None).await
    }

    async fn build_music_metadata(
        &self,
        group: &MediaGroup,
        music_state: &mut MusicScanState,
        created: Option<i64>,
        stored_sidecars: Option<(Option<String>, Option<String>, Option<String>)>,
    ) -> (MediaMetadata, Option<String>) {
        let MediaGroup::Track { file, .. } = group else {
            return (MediaMetadata::Music(MusicMetadata::default()), None);
        };
        let probe = if music_state.can_probe { self.probe_music_file(&file.file_path).await } else { None };
        self.build_music_metadata_with_probe(group, music_state, created, stored_sidecars, probe.as_ref()).await
    }

    /// Identity of the scan root that wins discovery for one track
    /// file: deepest enabled music-consuming root covering the path,
    /// lowest index on ties, with its naming-relevant settings.
    fn derivation_context(&self, file_path: &str) -> String {
        let path = Path::new(file_path);
        let mut best: Option<usize> = None;
        for (index, directory) in self.config.scan_directories.iter().enumerate() {
            if !directory.enabled || !self.scanner.consumption_for(index).allows(true) {
                continue;
            }
            if !super::scanner::root_covers_path(Path::new(&directory.path), directory.recursive, path) {
                continue;
            }
            let deeper = best.is_none_or(|current| {
                Path::new(&directory.path).components().count()
                    > Path::new(&self.config.scan_directories[current].path).components().count()
            });
            if deeper {
                best = Some(index);
            }
        }
        best.map_or_else(String::new, |index| {
            let directory = &self.config.scan_directories[index];
            format!(
                "{}|{:?}|{}|{}",
                directory.path, directory.content_type, directory.recursive, directory.name_pattern
            )
        })
    }

    async fn build_music_metadata_with_probe(
        &self,
        group: &MediaGroup,
        music_state: &mut MusicScanState,
        created: Option<i64>,
        stored_sidecars: Option<(Option<String>, Option<String>, Option<String>)>,
        probe: Option<&ParsedMusicProbe>,
    ) -> (MediaMetadata, Option<String>) {
        let MediaGroup::Track { file, artist, album_artist, album, title, track, disc, year } = group else {
            return (MediaMetadata::Music(MusicMetadata::default()), None);
        };

        let tags = probe.map(|parsed| &parsed.tags);
        let tag_title = tags.and_then(|tags| tags.title.clone());
        let tag_album = tags.and_then(|tags| tags.album.clone());
        let has_tags = tags.is_some_and(MusicTags::has_any_tag);

        let derived = DerivedMusicNames {
            artist: artist.clone(),
            album_artist: album_artist.clone(),
            album: album.clone(),
            title: title.clone(),
            track: *track,
            disc: *disc,
            year: *year,
        };
        let (
            display_artist,
            album_artist,
            artists,
            album_artists,
            used_derived_album_artist,
            artist_tagged,
            album_artist_tagged,
        ) = Self::resolve_music_artists(tags, &derived);

        let stored_cover = stored_sidecars.as_ref().map(|stored| (stored.0.clone(), stored.1.clone()));
        let cover = self.resolve_music_cover(file, probe, music_state, stored_cover).await;
        let lyrics_path = match find_track_lyrics_path(file, &self.config.scan_directories, music_state).await {
            Ok(path) => path,
            Err(err) => {
                warn!("Failed to read lyrics sidecars for {}: {err}", file.file_path);
                stored_sidecars.as_ref().and_then(|stored| stored.2.clone())
            }
        };
        let now = chrono::Utc::now().timestamp();

        let title_tagged = tag_title.is_some();
        let album_tagged = tag_album.is_some();
        let metadata = MusicMetadata {
            title: tag_title.unwrap_or(derived.title),
            artist: display_artist,
            album_artist: Some(album_artist),
            album: tag_album.unwrap_or(derived.album),
            track: tags.and_then(|tags| tags.track).or(derived.track),
            disc: tags.and_then(|tags| tags.disc).or(derived.disc),
            year: tags.and_then(|tags| tags.year).or(derived.year),
            genre: tags.and_then(|tags| tags.genre.clone()),
            duration_secs: probe.and_then(|parsed| parsed.duration_secs),
            bit_rate_kbps: probe.and_then(|parsed| parsed.bit_rate_kbps),
            sample_rate: probe.and_then(|parsed| parsed.sample_rate),
            bit_depth: probe.and_then(|parsed| parsed.bit_depth),
            channels: probe.and_then(|parsed| parsed.channels),
            size_bytes: file.size_bytes,
            suffix: file.extension.clone(),
            content_type: content_type_from_ext(&file.extension).to_string(),
            cover_path: cover.0,
            source: if has_tags { MetadataSource::EmbeddedTags } else { MetadataSource::FilenameParsed },
            last_updated: now,
            artists,
            album_artists,
            genres: tags.map_or_else(Vec::new, |tags| tags.genres.clone()),
            compilation: tags.is_some_and(|tags| tags.compilation),
            title_sort: tags.and_then(|tags| tags.title_sort.clone()),
            artist_sort: tags.and_then(|tags| tags.artist_sort.clone()),
            album_sort: tags.and_then(|tags| tags.album_sort.clone()),
            album_artist_sort: if used_derived_album_artist {
                None
            } else {
                tags.and_then(|tags| tags.album_artist_sort.clone())
            },
            mb_track_id: tags.and_then(|tags| tags.mb_track_id.clone()),
            mb_recording_id: tags.and_then(|tags| tags.mb_recording_id.clone()),
            mb_album_id: tags.and_then(|tags| tags.mb_album_id.clone()),
            mb_artist_id: tags.and_then(|tags| tags.mb_artist_id.clone()),
            mb_album_artist_id: tags.and_then(|tags| tags.mb_album_artist_id.clone()),
            mb_release_group_id: tags.and_then(|tags| tags.mb_release_group_id.clone()),
            replay_gain: tags.and_then(|tags| tags.replay_gain.clone()),
            disc_subtitle: tags.and_then(|tags| tags.disc_subtitle.clone()),
            bpm: tags.and_then(|tags| tags.bpm),
            isrc: tags.map_or_else(Vec::new, |tags| tags.isrc.clone()),
            comment: tags.and_then(|tags| tags.comment.clone()),
            lyrics: tags.and_then(|tags| tags.lyrics.clone()),
            lyrics_path,
            created: created.filter(|value| *value > 0).unwrap_or(now),
            probe_incomplete: probe.is_none(),
            title_tagged,
            artist_tagged,
            album_artist_tagged,
            album_tagged,
            year_tagged: tags.is_some_and(|tags| tags.year.is_some()),
            track_tagged: tags.is_some_and(|tags| tags.track.is_some()),
            disc_tagged: tags.is_some_and(|tags| tags.disc.is_some()),
            derivation_root: self.derivation_context(&file.file_path),
        };
        (MediaMetadata::Music(metadata), cover.1)
    }

    fn resolve_music_artists(
        tags: Option<&MusicTags>,
        derived: &DerivedMusicNames,
    ) -> (String, String, Vec<String>, Vec<String>, bool, bool, bool) {
        let tag_artist = tags.and_then(|tags| tags.artist.clone());
        let tag_album_artist = tags.and_then(|tags| tags.album_artist.clone());
        let tag_artists = tags.map_or_else(Vec::new, |tags| tags.artists.clone());
        let tag_album_artists = tags.map_or_else(Vec::new, |tags| tags.album_artists.clone());

        // When no album-artist tag exists (or no mb_album_artist_id
        // distinguishes an album-artist tag matching the track artist),
        // a pattern {albumartist} overrides the parser's artist fallback
        // for both scalar and list fields.
        let has_mb_album_artist =
            tags.and_then(|tags| tags.mb_album_artist_id.as_deref()).is_some_and(|id| !id.trim().is_empty());
        let album_scalar_explicit = tags.is_some_and(|tags| tags.album_artist_explicit);
        let album_list_explicit = tags.is_some_and(|tags| tags.album_artists_explicit);
        let album_credit_explicit = album_scalar_explicit || album_list_explicit;
        let tag_album_artist_inferred = !has_mb_album_artist
            && !album_credit_explicit
            && match (tag_artist.as_deref().map(str::trim), tag_album_artist.as_deref().map(str::trim)) {
                (Some(artist), album_artist) if !artist.is_empty() => {
                    album_artist
                        .filter(|value| !value.is_empty())
                        .is_none_or(|value| value.eq_ignore_ascii_case(artist))
                        && tag_album_artists
                            .iter()
                            .map(|value| value.trim())
                            .filter(|value| !value.is_empty())
                            .all(|value| value.eq_ignore_ascii_case(artist))
                }
                _ => false,
            };
        let derived_album_artist = derived.album_artist.clone().filter(|value| !value.trim().is_empty());
        let album_artists_missing =
            tag_album_artists.iter().all(|value| value.trim().is_empty()) && !has_mb_album_artist;
        let use_derived_album_artist = derived_album_artist.as_ref().filter(|_| {
            tag_album_artist_inferred || (!album_scalar_explicit && tag_album_artist.is_none() && album_artists_missing)
        });

        let display_artist = tag_artist
            .clone()
            .or_else(|| tag_artists.first().cloned())
            .or_else(|| tag_album_artist.clone())
            .unwrap_or_else(|| derived.artist.clone());
        let album_artist = use_derived_album_artist
            .cloned()
            .or_else(|| album_list_explicit.then(|| tag_album_artists.first().cloned()).flatten())
            .or_else(|| album_scalar_explicit.then(|| tag_album_artist.clone()).flatten())
            .or_else(|| tag_artist.clone())
            .unwrap_or_else(|| display_artist.clone());
        let artist_tagged = tag_artist.is_some()
            || tags.is_some_and(|tags| tags.artists_explicit && !tag_artists.is_empty())
            || (tag_artist.is_none() && tag_artists.is_empty() && album_scalar_explicit);
        let artists = if tag_artists.is_empty() { vec![display_artist.clone()] } else { tag_artists };
        let album_artists = if use_derived_album_artist.is_some() || tag_album_artists.is_empty() {
            vec![album_artist.clone()]
        } else {
            tag_album_artists
        };
        let album_artist_tagged = use_derived_album_artist.is_none()
            && (album_credit_explicit || tag_artist.is_some() || tags.is_some_and(|tags| tags.artists_explicit));
        (
            display_artist,
            album_artist,
            artists,
            album_artists,
            use_derived_album_artist.is_some(),
            artist_tagged,
            album_artist_tagged,
        )
    }

    async fn probe_music_file(&self, file_path: &str) -> Option<ParsedMusicProbe> {
        let ffprobe = self
            .metadata_update_config
            .as_ref()
            .map_or_else(|| MetadataUpdateConfig::default().ffprobe, |config| config.ffprobe.clone());
        let json = FfmpegExecutor::new()
            .probe_format(
                &tuliprox_core::utils::ffmpeg::ProbeParams {
                    url: file_path,
                    user_agent: None,
                    analyze_duration: ffprobe.analyze_duration_micros,
                    probe_size: ffprobe.probe_size_bytes.get(),
                    timeout_secs: ffprobe.timeout.unwrap_or(60),
                },
                tuliprox_core::model::ResolvedProxy::Default,
            )
            .await?;
        Some(parse_music_probe(&json))
    }

    async fn resolve_music_cover(
        &self,
        file: &ScannedMediaFile,
        probe: Option<&ParsedMusicProbe>,
        music_state: &mut MusicScanState,
        stored_cover: Option<(Option<String>, Option<String>)>,
    ) -> (Option<String>, Option<String>) {
        match find_folder_cover(file, &self.config.scan_directories, &mut music_state.folder_covers).await {
            Ok(Some(folder_cover)) => return (Some(folder_cover.to_string_lossy().into_owned()), None),
            Ok(None) => {}
            Err(err) => {
                warn!("Failed to read folder cover for {}: {err}", file.file_path);
                // A stored cover survives the failed lookup. With none
                // stored, embedded art still gets its attempt below.
                if let Some(stored) = stored_cover {
                    if stored.0.is_some() || stored.1.is_some() {
                        return stored;
                    }
                }
            }
        }
        let album_dir = album_directory(&file.path, &file.relative_folders);
        if !probe.is_some_and(|parsed| parsed.has_cover_art) {
            // No embedded art on this track is a per-track result.
            // Only exhausted extraction attempts cache a negative
            // album result, so a later track still gets extracted.
            return (None, None);
        }

        if let Some(cached) = music_state.cover_hashes.get(&album_dir).cloned() {
            return match cached {
                Some(hash) => {
                    let cover_path = self.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
                    (Some(cover_path), Some(hash))
                }
                None => (None, None),
            };
        }
        if music_state.cover_attempts.get(&album_dir).copied().unwrap_or(0) >= 3 {
            music_state.cover_hashes.insert(album_dir, None);
            return (None, None);
        }
        // A failure leaves the next track of this folder free to
        // retry, capped at three attempts. Exhausted attempts cache
        // negatively so later tracks skip probing and extraction.
        if let Some(hash) = self.extract_album_cover(&file.file_path, &album_dir, music_state).await {
            let cover_path = self.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
            music_state.cover_extracted = true;
            music_state.cover_hashes.insert(album_dir, Some(hash.clone()));
            (Some(cover_path), Some(hash))
        } else {
            let attempts = {
                let entry = music_state.cover_attempts.entry(album_dir.clone()).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            };
            if attempts >= 3 {
                music_state.cover_hashes.insert(album_dir, None);
            }
            (None, None)
        }
    }

    async fn extract_album_cover(
        &self,
        file_path: &str,
        album_dir: &Path,
        music_state: &mut MusicScanState,
    ) -> Option<String> {
        if music_state.ffmpeg_available.is_none() {
            music_state.ffmpeg_available = Some(FfmpegExecutor::new().check_ffmpeg_availability().await);
        }
        if music_state.ffmpeg_available != Some(true) {
            return None;
        }
        let data = FfmpegExecutor::new().extract_cover_art(file_path).await.ok()?;
        if !cover_output_acceptable(data.len()) {
            warn!("Extracted cover for {file_path} exceeds the size limit; treating it as a failed attempt");
            return None;
        }
        let hash = thumbnail::file_hash(&album_dir.to_string_lossy());
        self.storage.store_thumbnail(&hash, &data).await.ok()?;
        Some(hash)
    }

    // TODO: Implement enrich_metadata_with_ffprobe to add technical info (resolution, codecs) from local files
    //fn enrich_metadata_with_ffprobe(&self, _metadata: &mut MediaMetadata, _file_path: &str, _can_probe: bool) {
    //if !can_probe { return; }

    // let _url = format!("file://{file_path}"); // Simple file URL for ffmpeg
    //
    // // TODO: Logic for series episodes iteration
    //  match metadata {
    //      MediaMetadata::Movie(_movie) => {
    //          // Currently we don't have fields in MovieMetadata to store tech info
    //          // But we could add them. For now, let's just log.
    //          // In the future this should update the metadata struct.
    //          debug!("Probe logic for local movie {} not yet fully integrated into Metadata struct", file_path);
    //      }
    //      MediaMetadata::Series(_) => {
    //          // Series handle episodes separately
    //      }
    //  }
    //}

    // Processes a single video file
    #[allow(clippy::too_many_arguments)]
    async fn process_movie(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, Vec<MetadataCacheEntry>>,
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        frozen_roots: &[RootReach],
        claims: &mut ScanUuidClaims,
        reclassify_roots: &[RootReach],
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Movie { file, .. } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected movie to resolve but got {group}")));
        };
        // Check if file already exists in cache
        let (mut cache_entry, status) = if let Some(existing_entry) =
            existing_for_path(existing_map, &file.file_path, false)
        {
            // The unchanged shortcut only serves the kind this path
            // builds: an entry cached under another kind must rebuild
            // even when unchanged, and a reclassify root skips the
            // shortcut for every file below it. This check still
            // covers a catalog that predates stored fingerprints. A
            // series row is never reused for a single movie.
            let kind_matches = matches!(existing_entry.metadata, MediaMetadata::Movie(_));
            let (uuid, reused) = if matches!(existing_entry.metadata, MediaMetadata::Series(_)) && !kind_matches {
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else if matches!(existing_entry.metadata, MediaMetadata::Music(_))
                && !self.kind_change_reuses_uuid(Path::new(&file.file_path), true, force_rescan, frozen_roots)
            {
                // The music row stays untouched in this scan (frozen
                // root or unconsumed music kind) beside the movie row.
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else {
                claim_scan_uuid(claims, &existing_entry.uuid, &file.file_path)
            };
            let reclassify = reaches_any_root_for_kind(Path::new(&file.file_path), reclassify_roots, false);
            if !force_rescan && !reclassify && kind_matches && reused && !existing_entry.is_file_modified(file, 0, 0) {
                debug!("File unchanged, skipping: {}", file.file_path);
                claims.confirmed.insert(uuid);
                return Ok(ProcessAction::Unchanged);
            }

            debug!("File modified, updating metadata: {}", file.file_path);
            let mut metadata = self.resolve_metadata(group).await?;
            self.enrich_movie_metadata_with_ffprobe(&mut metadata, &file.file_path, can_probe).await;

            // A row of another kind (music cover, series poster)
            // never carries its thumbnail into the movie row.
            let (thumbnail_hash, thumbnail_mtime) = if kind_matches {
                (existing_entry.thumbnail_hash.clone(), existing_entry.thumbnail_mtime)
            } else {
                (None, None)
            };
            let entry = MetadataCacheEntry {
                uuid,
                file_path: file.file_path.clone(),
                file_size: file.size_bytes,
                file_modified: file.modified_timestamp,
                metadata,
                thumbnail_hash,
                thumbnail_mtime,
            };

            (entry, ProcessAction::Updated)
        } else {
            debug!("New file, resolving metadata: {}", file.file_path);
            let mut metadata = self.resolve_metadata(group).await?;
            self.enrich_movie_metadata_with_ffprobe(&mut metadata, &file.file_path, can_probe).await;

            let mut entry =
                MetadataCacheEntry::new(file.file_path.clone(), file.size_bytes, file.modified_timestamp, metadata);
            entry.uuid = allocate_scan_uuid(claims, &file.file_path);

            (entry, ProcessAction::Added)
        };

        self.extract_thumbnail_if_needed(
            &mut cache_entry,
            &file.file_path,
            file.modified_timestamp,
            can_extract_thumbnails,
        )
        .await;
        self.storage.store(&cache_entry).await?;
        claims.confirmed.insert(cache_entry.uuid.clone());
        self.write_metadata_files(&cache_entry).await?;
        Ok(status)
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    async fn process_series_group(
        &self,
        group: &MediaGroup,
        path_owners: &PathOwnerIndex<'_>,
        shared_series_owners: &HashSet<String>,
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        frozen_roots: &[RootReach],
        claims: &mut ScanUuidClaims,
        reclassify_roots: &[RootReach],
        series_discovery_paths: &HashSet<String>,
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Series { show_key, episodes } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected series to resolve but got {group}")));
        };
        let series_file_path = primary_series_file_path(show_key, episodes);

        // One reconcile step per scanned series group. Owners are
        // the stored series rows whose episode paths intersect the
        // scanned paths (the row keyed by the first scanned path
        // included), plus per-file rows for the scanned paths. The
        // per-scan owner index registers every owner per path, so a
        // series row and a per-file row that share the first episode
        // path both come back from one lookup.
        let scanned_paths: HashSet<&str> = episodes.iter().map(|episode| episode.file.file_path.as_str()).collect();
        let scanned_keys: Vec<&str> = scanned_paths.iter().copied().collect();
        let mut owner_keys = scanned_keys.clone();
        owner_keys.push(series_file_path.as_str());
        let mut owner_rows: Vec<&MetadataCacheEntry> = path_owners
            .entries_for(&owner_keys)
            .into_iter()
            .filter(|entry| matches!(entry.metadata, MediaMetadata::Series(_)))
            .collect();
        owner_rows.sort_by(|left, right| left.uuid.cmp(&right.uuid));
        let per_file_rows: Vec<&MetadataCacheEntry> = path_owners
            .entries_for(&scanned_keys)
            .into_iter()
            .filter(|entry| !matches!(entry.metadata, MediaMetadata::Series(_)))
            .collect();

        // An owner row with episodes below a frozen root, or an owner
        // row already kept by a deferred merge in this scan (the
        // component pre-pass seeds the deferred set before any
        // write), stays as stored. A merge (or split across several
        // scanned groups) that touches any protected owner row also
        // defers: writing a
        // new series row while keeping the protected owner would leave
        // two series rows for the same consumed episode. The next scan
        // that consumes all involved kinds merges them and retires
        // obsolete rows after the replacement commits.
        let frozen_or_deferred = owner_rows
            .iter()
            .any(|owner| entry_under_any_root(owner, frozen_roots) || claims.deferred.contains(&owner.uuid));
        let writes_new_row_over_owners = owner_rows.len() > 1
            || owner_rows
                .iter()
                .any(|owner| claims.claimed.contains(&owner.uuid) || shared_series_owners.contains(&owner.uuid));
        let protected_merge = writes_new_row_over_owners
            && !force_rescan
            && owner_rows.iter().any(|owner| !self.video_not_protected_for_entry(owner));
        if frozen_or_deferred || protected_merge {
            for owner in &owner_rows {
                claims.deferred.insert(owner.uuid.clone());
            }
            if deferred_group_has_new_or_changed_episode(episodes, &owner_rows)
                || self.deferred_group_has_missing_episode(
                    &owner_rows,
                    series_discovery_paths,
                    frozen_roots,
                    force_rescan,
                )
            {
                claims.deferred_incomplete_groups += 1;
            }
            return Ok(ProcessAction::Unchanged);
        }

        // Stored episodes the scan did not see stay only in a
        // directory no input consumes this scan. A successful listing
        // that shows them absent drops them. Episodes below a frozen
        // root never reach this rebuild: the checks above keep the
        // stored row untouched instead.
        let mut retained_episodes: Vec<EpisodeMetadata> = Vec::new();
        for owner in &owner_rows {
            if let MediaMetadata::Series(series) = &owner.metadata {
                if let Some(stored_episodes) = &series.episodes {
                    for stored in stored_episodes {
                        if !stored.file_path.is_empty()
                            && !scanned_paths.contains(stored.file_path.as_str())
                            && !retained_episodes.iter().any(|retained| retained.file_path == stored.file_path)
                            && !force_rescan
                            && self.path_unconsumed(Path::new(&stored.file_path), false)
                        {
                            retained_episodes.push(stored.clone());
                        }
                    }
                }
            }
        }
        let retained_paths: HashSet<String> =
            retained_episodes.iter().map(|episode| episode.file_path.clone()).collect();

        // The canonical uuid is the single owner's uuid when no
        // other group claimed it in this scan; otherwise a fresh one
        // is allocated. Claiming happens before any write, so no two
        // groups write one uuid.
        let (canonical_uuid, canonical_row): (String, Option<&MetadataCacheEntry>) = if owner_rows.len() == 1 {
            let owner = owner_rows[0];
            let (uuid, reused) = claim_scan_uuid(claims, &owner.uuid, &series_file_path);
            (uuid, reused.then_some(owner))
        } else {
            (allocate_scan_uuid(claims, &series_file_path), None)
        };

        // Per-episode thumbnail and technical state carries forward
        // from every owner row when the series metadata rebuilds.
        let mut existing_ep_thumbs: HashMap<(u32, u32), (Option<String>, i64)> = HashMap::new();
        let mut existing_ep_technical: HashMap<String, (i64, Option<TechnicalMetadata>)> = HashMap::new();
        for owner in &owner_rows {
            if let MediaMetadata::Series(existing_series) = &owner.metadata {
                if let Some(stored_episodes) = &existing_series.episodes {
                    for ep in stored_episodes {
                        existing_ep_thumbs.insert((ep.season, ep.episode), (ep.thumbnail_id.clone(), ep.file_modified));
                        if !ep.file_path.is_empty() {
                            existing_ep_technical
                                .insert(ep.file_path.clone(), (ep.file_modified, ep.technical.clone()));
                        }
                    }
                }
            }
        }

        // The unchanged shortcut needs the canonical row to already
        // hold exactly the scanned episodes plus the retained ones
        // (paths and file identities), and no other owner row. A
        // protected per-file row of an unconsumed kind stays beside
        // the series and does not block the shortcut. A reclassify
        // root below any scanned episode skips it, so the series
        // re-derives under the current classification; the stored
        // rows stay until the rewritten series row stands.
        let reclassify = episodes
            .iter()
            .any(|episode| reaches_any_root_for_kind(Path::new(&episode.file.file_path), reclassify_roots, false));
        if !force_rescan && !reclassify {
            if let Some(canonical) = canonical_row {
                if owner_rows.len() == 1
                    && per_file_rows.iter().all(|row| !self.row_kind_consumed(row, force_rescan))
                    && series_row_matches_scan(canonical, episodes, &retained_episodes)
                {
                    debug!("File unchanged, skipping: {show_key}");
                    claims.confirmed.insert(canonical_uuid);
                    return Ok(ProcessAction::Unchanged);
                }
            }
        }

        let status = if canonical_row.is_some()
            || !owner_rows.is_empty()
            || per_file_rows.iter().any(|row| self.row_kind_consumed(row, force_rescan))
        {
            debug!("File modified, updating metadata: {show_key}");
            ProcessAction::Updated
        } else {
            debug!("New series, resolving metadata: {show_key}");
            ProcessAction::Added
        };
        let metadata = self.resolve_metadata(group).await?;
        let thumbnail_source = canonical_row.or_else(|| owner_rows.first().copied());
        let mut chache_entry = MetadataCacheEntry {
            uuid: canonical_uuid.clone(),
            file_path: series_file_path.clone(),
            file_size: 0,
            file_modified: 0,
            metadata,
            thumbnail_hash: thumbnail_source.and_then(|entry| entry.thumbnail_hash.clone()),
            thumbnail_mtime: thumbnail_source.and_then(|entry| entry.thumbnail_mtime),
        };

        if let (MediaMetadata::Series(ref mut series_metadata), MediaGroup::Series { episodes, .. }) =
            (&mut chache_entry.metadata, group)
        {
            {
                let series_episodes = series_metadata.episodes.get_or_insert_with(|| {
                    // No episode list from TMDB/NFO — synthesize stubs from scanned files
                    // so that file paths, sizes and timestamps get populated below.
                    episodes
                        .iter()
                        .map(|ep| EpisodeMetadata {
                            title: ep.metadata.title.clone(),
                            season: ep.season,
                            episode: ep.episode,
                            file_path: String::new(),
                            file_size: 0,
                            file_modified: 0,
                            ..EpisodeMetadata::default()
                        })
                        .collect()
                });

                // maybe we have the same episode as 2 different files
                let mut double_episodes = vec![];
                for episode in episodes {
                    let mut matched_existing_episode = false;
                    for series_episode in &mut *series_episodes {
                        if episode.episode == series_episode.episode && episode.season == series_episode.season {
                            matched_existing_episode = true;
                            let previous_file_modified = series_episode.file_modified;
                            if series_episode.file_path.is_empty() {
                                // Carry forward existing thumbnail state so we don't
                                // re-extract thumbnails that are already cached.
                                let prev_mtime = if let Some((ref existing_thumb_id, existing_mtime)) =
                                    existing_ep_thumbs.get(&(episode.season, episode.episode))
                                {
                                    series_episode.thumbnail_id.clone_from(existing_thumb_id);
                                    Some(*existing_mtime)
                                } else {
                                    None
                                };
                                series_episode.file_path.clone_from(&episode.file.file_path);
                                series_episode.file_modified = episode.file.modified_timestamp;
                                series_episode.file_size = episode.file.size_bytes;
                                self.update_episode_thumbnail(
                                    series_episode,
                                    &episode.file.file_path,
                                    episode.file.modified_timestamp,
                                    prev_mtime,
                                    can_extract_thumbnails,
                                )
                                .await;
                            } else {
                                let mut new_episode = series_episode.clone();
                                new_episode.file_path.clone_from(&episode.file.file_path);
                                new_episode.file_modified = episode.file.modified_timestamp;
                                new_episode.file_size = episode.file.size_bytes;
                                self.update_episode_thumbnail(
                                    &mut new_episode,
                                    &episode.file.file_path,
                                    episode.file.modified_timestamp,
                                    Some(previous_file_modified),
                                    can_extract_thumbnails,
                                )
                                .await;
                                double_episodes.push(new_episode);
                            }
                        }
                    }

                    if !matched_existing_episode {
                        let (thumbnail_id, previous_file_modified) = existing_ep_thumbs
                            .get(&(episode.season, episode.episode))
                            .map_or((None, None), |(existing_thumb_id, existing_mtime)| {
                                (existing_thumb_id.clone(), Some(*existing_mtime))
                            });
                        let mut new_episode = EpisodeMetadata {
                            title: episode.metadata.title.clone(),
                            season: episode.season,
                            episode: episode.episode,
                            file_path: episode.file.file_path.clone(),
                            file_modified: episode.file.modified_timestamp,
                            file_size: episode.file.size_bytes,
                            thumbnail_id,
                            ..EpisodeMetadata::default()
                        };
                        self.update_episode_thumbnail(
                            &mut new_episode,
                            &episode.file.file_path,
                            episode.file.modified_timestamp,
                            previous_file_modified,
                            can_extract_thumbnails,
                        )
                        .await;
                        double_episodes.push(new_episode);
                    }
                }
                if !double_episodes.is_empty() {
                    series_episodes.append(&mut double_episodes);
                    series_episodes.sort_by_key(|episode| (episode.season, episode.episode));
                }
                if !retained_episodes.is_empty() {
                    for retained in retained_episodes {
                        if !series_episodes.iter().any(|episode| episode.file_path == retained.file_path) {
                            series_episodes.push(retained);
                        }
                    }
                    series_episodes.sort_by_key(|episode| (episode.season, episode.episode));
                }
                // File-backed episodes the scan did not see and no
                // unconsumed directory retains are absent: drop them.
                // Fileless resolver episodes stay.
                series_episodes.retain(|episode| {
                    episode.file_path.is_empty()
                        || scanned_paths.contains(episode.file_path.as_str())
                        || retained_paths.contains(&episode.file_path)
                });
            }
            self.enrich_series_episode_metadata_with_ffprobe(series_metadata, &existing_ep_technical, can_probe).await;
            let episode_count = series_metadata.episodes.as_ref().map_or(0, Vec::len);
            series_metadata.number_of_episodes = u32::try_from(episode_count).unwrap_or(0);
            if series_metadata.number_of_seasons == 0 {
                let season_count =
                    series_metadata.episodes.as_ref().map_or(0, |series_episodes| unique_season_count(series_episodes));
                series_metadata.number_of_seasons = season_count;
            }
        }

        if let MediaGroup::Series { episodes, .. } = group {
            if let Some(first_ep) = episodes.first() {
                self.extract_thumbnail_if_needed(
                    &mut chache_entry,
                    &first_ep.file.file_path,
                    first_ep.file.modified_timestamp,
                    can_extract_thumbnails,
                )
                .await;
            }
        }

        self.storage.store(&chache_entry).await?;
        self.write_metadata_files(&chache_entry).await?;

        // The written row carries every episode, retained ones
        // included. Only now delete the other owner rows and the
        // per-file rows for the scanned paths, so a failed write
        // deletes nothing and no row goes while its retained
        // episodes are unaccounted for. A row another group already
        // confirmed in this scan stays, as does a row whose kind
        // this scan does not consume: it keeps its stored state
        // beside the series until a scan consumes its kind. A
        // failed delete leaves the row in place and counts as a
        // scan error, so the scan does not look complete; the next
        // scan sees the same owners (the unchanged shortcut needs
        // no deletable other owner) and retries.
        let mut superseded: Vec<String> = owner_rows
            .iter()
            .filter(|owner| {
                owner.uuid != canonical_uuid
                    && !claims.confirmed.contains(&owner.uuid)
                    && (force_rescan || self.video_not_protected_for_entry(owner))
            })
            .map(|owner| owner.uuid.clone())
            .collect();
        superseded.extend(
            per_file_rows
                .iter()
                .filter(|row| {
                    row.uuid != canonical_uuid
                        && !claims.confirmed.contains(&row.uuid)
                        && self.row_kind_consumed(row, force_rescan)
                })
                .map(|row| row.uuid.clone()),
        );
        superseded.sort();
        superseded.dedup();
        claims.confirmed.insert(canonical_uuid);
        for uuid in superseded {
            claims.superseded_attempted.insert(uuid.clone());
            match self.storage.delete_by_uuid(&uuid).await {
                Ok(()) => {
                    claims.deleted.insert(uuid);
                }
                Err(err) => {
                    error!("Failed to delete superseded catalog entry {uuid}: {err}");
                    claims.superseded_delete_failures.push(uuid);
                }
            }
        }
        Ok(status)
    }

    // Resolves metadata for a video file
    async fn resolve_metadata(&self, file: &MediaGroup) -> Result<MediaMetadata, LibraryProcessError> {
        self.resolver
            .resolve(file)
            .await
            .ok_or_else(|| LibraryProcessError::Resolve(format!("Could not resolve metadata for {file}")))
    }

    /// Extracts and caches a thumbnail if no TMDB poster is available.
    /// Uses mtime-based cache invalidation: re-extracts if source file
    /// has been modified since last extraction.
    async fn extract_thumbnail_if_needed(
        &self,
        cache_entry: &mut MetadataCacheEntry,
        file_path: &str,
        file_mtime: i64,
        can_extract_thumbnails: bool,
    ) {
        if !can_extract_thumbnails {
            return;
        }

        // Skip if already has a poster from TMDB/NFO
        if cache_entry.metadata.poster().is_some() {
            // Clear stale generated-thumbnail references so they can be reclaimed
            cache_entry.thumbnail_hash = None;
            cache_entry.thumbnail_mtime = None;
            return;
        }

        let Some(ref extractor) = self.thumbnail_extractor else { return };

        let hash = thumbnail::file_hash(file_path);

        // Check if we already have a valid cached thumbnail
        if self.storage.has_thumbnail(&hash).await {
            // Re-extract if source file was modified since last extraction
            if cache_entry.thumbnail_mtime == Some(file_mtime) {
                cache_entry.thumbnail_hash = Some(hash);
                return;
            }
            debug!("Source file modified, re-extracting thumbnail: {file_path}");
        }

        match extractor.extract_from_file(file_path).await {
            Ok(data) => {
                if let Err(err) = self.storage.store_thumbnail(&hash, &data).await {
                    error!("Failed to store thumbnail for {file_path}: {err}");
                    return;
                }
                debug!("Extracted thumbnail for: {file_path}");
                cache_entry.thumbnail_hash = Some(hash);
                cache_entry.thumbnail_mtime = Some(file_mtime);
            }
            Err(err) => {
                warn!("Thumbnail extraction failed for {file_path}: {err}");
            }
        }
    }

    async fn update_episode_thumbnail(
        &self,
        episode: &mut EpisodeMetadata,
        file_path: &str,
        file_mtime: i64,
        previous_file_mtime: Option<i64>,
        can_extract_thumbnails: bool,
    ) {
        if !episode.thumb.as_deref().unwrap_or_default().is_empty()
            && episode.thumbnail_id.as_deref().unwrap_or_default().is_empty()
        {
            return;
        }

        if let Some(thumbnail_id) =
            self.extract_thumbnail_id_for_file(file_path, file_mtime, previous_file_mtime, can_extract_thumbnails).await
        {
            episode.thumbnail_id = Some(thumbnail_id);
        }
    }

    async fn extract_thumbnail_id_for_file(
        &self,
        file_path: &str,
        file_mtime: i64,
        previous_file_mtime: Option<i64>,
        can_extract_thumbnails: bool,
    ) -> Option<String> {
        if !can_extract_thumbnails {
            return None;
        }

        let extractor = self.thumbnail_extractor.as_ref()?;
        let hash = thumbnail::file_hash(file_path);

        if self.storage.has_thumbnail(&hash).await && previous_file_mtime == Some(file_mtime) {
            return Some(hash);
        }

        match extractor.extract_from_file(file_path).await {
            Ok(data) => {
                if let Err(err) = self.storage.store_thumbnail(&hash, &data).await {
                    error!("Failed to store episode thumbnail for {file_path}: {err}");
                    return None;
                }
                Some(hash)
            }
            Err(err) => {
                warn!("Episode thumbnail extraction failed for {file_path}: {err}");
                None
            }
        }
    }

    // Writes metadata files (JSON, NFO) based on configuration
    async fn write_metadata_files(&self, entry: &MetadataCacheEntry) -> Result<(), std::io::Error> {
        // JSON is always written by storage.store()

        // TODO enrich nfo with all information, we are currently storing a subset, and rebuilding json from nfo ends in information loss!
        // Write NFO if enabled
        if self.config.metadata.formats.contains(&LibraryMetadataFormat::Nfo) {
            if let Err(e) = self.storage.write_nfo(entry).await {
                warn!("Failed to write NFO for {}: {e}", entry.file_path);
            }
        }

        Ok(())
    }

    // Gets all cached metadata entries. A failed catalog listing
    // is an error instead of an empty catalog.
    pub async fn get_all_entries(&self) -> io::Result<Vec<MetadataCacheEntry>> { self.storage.load_all().await }

    /// Current catalog counts, independent of any scan's file/group counters.
    pub async fn catalog_status(&self) -> io::Result<LibraryStatus> {
        self.storage.initialize().await?;
        let entries = self.storage.load_all_complete().await?;
        let mut status =
            LibraryStatus { enabled: self.config.enabled, total_items: entries.len(), ..LibraryStatus::default() };
        for entry in entries {
            match entry.metadata {
                MediaMetadata::Movie(_) => status.movies += 1,
                MediaMetadata::Series(series) => {
                    status.series += 1;
                    status.episodes += series.episodes.as_ref().map_or(0, Vec::len);
                }
                // Music tracks count toward total_items only.
                MediaMetadata::Music(_) => {}
            }
        }
        Ok(status)
    }

    async fn is_local_ffprobe_enabled(&self) -> bool {
        if let Some(probes) = &self.tool_probes {
            return (probes.ffprobe_enabled)().await;
        }

        let ffprobe_enabled_in_config =
            self.metadata_update_config.as_ref().is_some_and(|config| config.ffprobe.enabled);
        if !ffprobe_enabled_in_config {
            return false;
        }

        (self.ffprobe_availability_checker)().await
    }

    async fn enrich_movie_metadata_with_ffprobe(&self, metadata: &mut MediaMetadata, file_path: &str, can_probe: bool) {
        if !can_probe {
            return;
        }

        let MediaMetadata::Movie(movie) = metadata else {
            return;
        };
        movie.technical = self.probe_local_file(file_path).await;
    }

    async fn enrich_series_episode_metadata_with_ffprobe(
        &self,
        series: &mut SeriesMetadata,
        existing_technical: &HashMap<String, (i64, Option<TechnicalMetadata>)>,
        can_probe: bool,
    ) {
        let Some(episodes) = series.episodes.as_mut() else {
            return;
        };

        for episode in episodes {
            if episode.file_path.is_empty() {
                continue;
            }

            if let Some((previous_mtime, previous_technical)) = existing_technical.get(&episode.file_path) {
                if *previous_mtime == episode.file_modified {
                    episode.technical.clone_from(previous_technical);
                    continue;
                }
            }

            if can_probe {
                episode.technical = self.probe_local_file(&episode.file_path).await;
            }
        }
    }

    async fn probe_local_file(&self, file_path: &str) -> Option<TechnicalMetadata> {
        let ffprobe = self.metadata_update_config.as_ref().map(|config| &config.ffprobe)?;
        if !ffprobe.enabled {
            return None;
        }

        match FfmpegExecutor::new()
            .probe_url(
                &tuliprox_core::utils::ffmpeg::ProbeParams {
                    url: file_path,
                    user_agent: None,
                    analyze_duration: ffprobe.analyze_duration_micros,
                    probe_size: ffprobe.probe_size_bytes.get(),
                    timeout_secs: ffprobe.timeout.unwrap_or(60),
                },
                // Local file probing does not traverse the network, so no proxy config is applied.
                tuliprox_core::model::ResolvedProxy::Default,
            )
            .await
        {
            ProbeUrlOutcome::Success(_quality, raw_video, raw_audio, stats) => Some(TechnicalMetadata {
                video: raw_video.map(|value| value.to_string()),
                audio: raw_audio.map(|value| value.to_string()),
                duration_secs: stats.duration_secs,
                bitrate: stats.bitrate,
            }),
            ProbeUrlOutcome::Failed(_) => None,
        }
    }
}

/// Whether a directory entry counts as a regular file for sidecar
/// lookups: symlinks only when the deciding root follows them and
/// the target is a file. Directories and other kinds never count.
/// A missing symlink target is a plain non-match; any other error
/// propagates, so the caller can tell an unreadable candidate from
/// an absent one instead of dropping stored sidecar metadata.
async fn entry_is_regular_file(entry: &tokio::fs::DirEntry, follow_symlinks: bool) -> Result<bool, io::Error> {
    let file_type = entry.file_type().await?;
    if file_type.is_symlink() {
        if !follow_symlinks {
            return Ok(false);
        }
        return match tokio::fs::metadata(entry.path()).await {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        };
    }
    Ok(file_type.is_file())
}

/// The symlink rule of the enabled scan directory that decides for
/// `dir`: the deepest directory whose path prefixes `dir`. Equal
/// depths keep the last directory, matching the serving path check,
/// so discovery and serving read one root alike. No deciding
/// directory reads as no follow, so sidecar lookups fail closed.
fn follow_symlinks_for_directory(directories: &[LibraryScanDirectory], dir: &Path) -> bool {
    let mut best: Option<(usize, usize, bool)> = None;
    for (index, directory) in directories.iter().enumerate() {
        if !directory.enabled {
            continue;
        }
        let root = Path::new(&directory.path);
        if !dir.starts_with(root) {
            continue;
        }
        let depth = root.components().count();
        let better = best.is_none_or(|(known_depth, known_index, _)| {
            depth > known_depth || (depth == known_depth && index > known_index)
        });
        if better {
            best = Some((depth, index, directory.follow_symlinks));
        }
    }
    best.is_some_and(|(_, _, follow)| follow)
}

/// One cached folder listing for sidecar lookups: the readable
/// regular file names, plus the names whose entry could not be
/// classified. An unreadable name stays usable as "unknown" for
/// the tracks it could belong to instead of silently counting as
/// absent.
#[derive(Debug, Clone, Default)]
struct DirListing {
    names: Vec<String>,
    unreadable: Vec<String>,
}

/// Finds the sidecar `.lrc` lyrics file for a track, by matching the
/// file stem in the track folder. Folder listings cache per directory,
/// so each directory reads once per scan. Unreadable names classify
/// against each track here, not against the track that read the
/// folder first.
async fn find_track_lyrics_path(
    file: &ScannedMediaFile,
    directories: &[LibraryScanDirectory],
    music_state: &mut MusicScanState,
) -> Result<Option<String>, io::Error> {
    let Some(dir) = file.path.parent() else {
        return Ok(None);
    };
    let Some(file_name) = file.path.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let key = (dir.to_path_buf(), follow_symlinks_for_directory(directories, dir));
    if !music_state.folder_listings.contains_key(&key) {
        match read_dir_listing(dir, key.1).await {
            Ok(listing) => {
                music_state.folder_listings.insert(key.clone(), Some(listing));
            }
            Err(err) => {
                // A failed listing reads as unknown for the rest of
                // the scan, so later tracks skip the retry.
                music_state.folder_listings.insert(key.clone(), None);
                return Err(err);
            }
        }
    }
    let Some(Some(listing)) = music_state.folder_listings.get(&key) else {
        return Err(io::Error::other("cached folder listing failure"));
    };
    if listing.unreadable.iter().any(|name| find_lyrics_file_name(std::slice::from_ref(name), file_name).is_some()) {
        return Err(io::Error::other("unreadable lyrics candidate in folder listing"));
    }
    let Some(found) = find_lyrics_file_name(&listing.names, file_name) else {
        return Ok(None);
    };
    Ok(Some(dir.join(found).to_string_lossy().into_owned()))
}

/// Reads one folder listing for sidecar lookups. An entry whose
/// kind cannot be decided lands in `unreadable` with a warning;
/// the caller decides per lookup whether that unknown matters.
async fn read_dir_listing(dir: &Path, follow_symlinks: bool) -> Result<DirListing, io::Error> {
    let mut read_dir = tokio::fs::read_dir(dir).await?;
    let mut listing = DirListing::default();
    while let Some(entry) = read_dir.next_entry().await? {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        match entry_is_regular_file(&entry, follow_symlinks).await {
            Ok(true) => listing.names.push(name),
            Ok(false) => {}
            Err(err) => {
                warn!("Skipping unreadable entry {} during sidecar lookup: {err}", entry.path().display());
                listing.unreadable.push(name);
            }
        }
    }
    Ok(listing)
}

/// Reads the regular file names of one directory. An unreadable
/// candidate entry fails the listing, so stored sidecar metadata
/// survives the scan; an unreadable other entry is skipped with a
/// warning instead of failing the whole lookup.
async fn read_dir_names(
    dir: &Path,
    follow_symlinks: bool,
    is_candidate: &(dyn Fn(&str) -> bool + Send + Sync),
) -> Result<Vec<String>, io::Error> {
    let listing = read_dir_listing(dir, follow_symlinks).await?;
    if listing.unreadable.iter().any(|name| is_candidate(name)) {
        return Err(io::Error::other("unreadable sidecar candidate in folder listing"));
    }
    Ok(listing.names)
}

/// Finds a folder cover image for a track: the track folder first, then
/// the album folder above a disc folder. Lookup results cache per
/// directory, so each directory reads once per scan.
async fn find_folder_cover(
    file: &ScannedMediaFile,
    directories: &[LibraryScanDirectory],
    cache: &mut FolderCoverCache,
) -> Result<Option<PathBuf>, io::Error> {
    let Some(track_dir) = file.path.parent() else {
        return Ok(None);
    };
    let track_follow = follow_symlinks_for_directory(directories, track_dir);
    if let Some(found) = find_cover_in_dir_cached(track_dir, track_follow, cache).await? {
        return Ok(Some(found));
    }
    let album_dir = album_directory(&file.path, &file.relative_folders);
    if album_dir == track_dir {
        return Ok(None);
    }
    let album_follow = follow_symlinks_for_directory(directories, &album_dir);
    find_cover_in_dir_cached(&album_dir, album_follow, cache).await
}

async fn find_cover_in_dir_cached(
    dir: &Path,
    follow_symlinks: bool,
    cache: &mut FolderCoverCache,
) -> Result<Option<PathBuf>, io::Error> {
    let key = (dir.to_path_buf(), follow_symlinks);
    if let Some(cached) = cache.get(&key) {
        return match cached {
            Some(found) => Ok(found.clone()),
            None => Err(io::Error::other("cached folder listing failure")),
        };
    }
    match find_cover_in_dir(dir, follow_symlinks).await {
        Ok(found) => {
            cache.insert(key, Some(found.clone()));
            Ok(found)
        }
        Err(err) => {
            // A failed listing reads as unknown for the rest of the
            // scan, so later tracks skip the retry.
            cache.insert(key, None);
            Err(err)
        }
    }
}

async fn find_cover_in_dir(dir: &Path, follow_symlinks: bool) -> Result<Option<PathBuf>, io::Error> {
    let is_candidate = |name: &str| find_cover_image_name(&[name.to_string()]).is_some();
    let names = read_dir_names(dir, follow_symlinks, &is_candidate).await?;
    Ok(find_cover_image_name(&names).map(|name| dir.join(name)))
}

/// Whether a stored series row already holds exactly the scanned
/// episodes plus the retained ones, by path and file identity
/// (size and modified time). Fileless stored episodes do not count.
fn series_row_matches_scan(
    stored: &MetadataCacheEntry,
    episodes: &[SeriesEpisodeFile],
    retained: &[EpisodeMetadata],
) -> bool {
    let MediaMetadata::Series(series) = &stored.metadata else {
        return false;
    };
    let Some(stored_episodes) = series.episodes.as_ref() else {
        return false;
    };
    let mut stored_ids: Vec<(&str, u64, i64)> = stored_episodes
        .iter()
        .filter(|episode| !episode.file_path.is_empty())
        .map(|episode| (episode.file_path.as_str(), episode.file_size, episode.file_modified))
        .collect();
    let mut target_ids: Vec<(&str, u64, i64)> = episodes
        .iter()
        .map(|episode| (episode.file.file_path.as_str(), episode.file.size_bytes, episode.file.modified_timestamp))
        .chain(retained.iter().map(|episode| (episode.file_path.as_str(), episode.file_size, episode.file_modified)))
        .collect();
    stored_ids.sort_unstable();
    target_ids.sort_unstable();
    stored_ids == target_ids
}

fn unique_season_count(episodes: &[EpisodeMetadata]) -> u32 {
    let mut seasons: Vec<u32> = episodes.iter().map(|episode| episode.season).collect();
    seasons.sort_unstable();
    seasons.dedup();
    u32::try_from(seasons.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{FfprobeConfigDto, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};
    use tuliprox_core::model::MetadataUpdateConfig;

    #[tokio::test]
    async fn library_catalog_status_counts_canonical_episodes_and_preserves_total_items_on_reload() {
        let temp = tempfile::tempdir().unwrap();
        let config = LibraryConfig::from(&LibraryConfigDto { enabled: true, ..LibraryConfigDto::default() });
        let processor =
            LibraryProcessor::new(config.clone(), None, reqwest::Client::new(), temp.path().to_str().unwrap());
        let catalog_path = resolve_metadata_storage_path(None, temp.path().to_str().unwrap()).join("library");
        assert!(!catalog_path.exists(), "status must also work before the first scan");
        let empty = processor.catalog_status().await.unwrap();
        assert_eq!((empty.movies, empty.series, empty.episodes, empty.total_items), (0, 0, 0, 0));
        assert!(catalog_path.is_dir());
        for metadata in [
            MediaMetadata::Movie(super::super::MovieMetadata::default()),
            MediaMetadata::Series(SeriesMetadata {
                // Deliberately not the catalog's actual episode count.
                number_of_episodes: 999,
                episodes: Some(vec![EpisodeMetadata::default(); 3]),
                ..SeriesMetadata::default()
            }),
            MediaMetadata::Series(SeriesMetadata::default()),
            MediaMetadata::Music(MusicMetadata::default()),
        ] {
            // No media files exist; the status is derived exclusively from stored metadata.
            processor
                .storage
                .store(&MetadataCacheEntry::new("/not-a-real-media-file".into(), 0, 0, metadata))
                .await
                .unwrap();
        }
        let reloaded = LibraryProcessor::new(config, None, reqwest::Client::new(), temp.path().to_str().unwrap());
        let status = reloaded.catalog_status().await.unwrap();
        assert_eq!((status.movies, status.series, status.episodes, status.total_items), (1, 2, 3, 4));
        assert_eq!(status, processor.catalog_status().await.unwrap());
    }

    #[tokio::test]
    async fn library_catalog_status_and_complete_scan_reject_corrupt_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let processor = LibraryProcessor::new(
            LibraryConfig::from(&LibraryConfigDto::default()),
            None,
            reqwest::Client::new(),
            temp.path().to_str().unwrap(),
        );
        processor.storage.initialize().await.unwrap();
        let path = resolve_metadata_storage_path(None, temp.path().to_str().unwrap()).join("library/broken.json");
        tokio::fs::write(path, "not json").await.unwrap();
        assert_eq!(processor.catalog_status().await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(processor.scan_for_target_rebuild().await.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn library_catalog_status_reports_storage_initialization_failure() {
        let temp = tempfile::tempdir().unwrap();
        let metadata_path = temp.path().join("not-a-directory");
        tokio::fs::write(&metadata_path, "occupied").await.unwrap();
        let metadata = MetadataUpdateConfig {
            cache_path: metadata_path.to_string_lossy().into_owned(),
            ..MetadataUpdateConfig::default()
        };
        let processor = LibraryProcessor::new(
            LibraryConfig::from(&LibraryConfigDto::default()),
            Some(&metadata),
            reqwest::Client::new(),
            temp.path().to_str().unwrap(),
        );

        assert!(processor.catalog_status().await.is_err(), "unreadable storage is not a zero-count catalog");
        assert_eq!(tokio::fs::read(metadata_path).await.unwrap(), b"occupied");
    }

    #[test]
    fn test_scan_result_creation() {
        let result = LibraryScanResult {
            files_scanned: 100,
            groups_scanned: 0,
            files_added: 50,
            files_updated: 20,
            files_removed: 5,
            files_skipped: 0,
            errors: 2,
        };

        assert_eq!(result.files_scanned, 100);
        assert_eq!(result.files_added, 50);
    }

    #[test]
    fn test_unique_season_count_handles_unsorted_duplicates() {
        let episodes = vec![
            EpisodeMetadata { season: 2, ..EpisodeMetadata::default() },
            EpisodeMetadata { season: 1, ..EpisodeMetadata::default() },
            EpisodeMetadata { season: 2, ..EpisodeMetadata::default() },
            EpisodeMetadata { season: 3, ..EpisodeMetadata::default() },
        ];

        assert_eq!(unique_season_count(&episodes), 3);
    }

    #[tokio::test]
    async fn local_ffprobe_enablement_falls_back_to_metadata_update_config_without_probes() {
        let mut processor = LibraryProcessor::new_with_ffprobe_availability_checker(
            LibraryConfig::from(&LibraryConfigDto::default()),
            Some(&MetadataUpdateConfig::default()),
            reqwest::Client::new(),
            "/tmp",
            Arc::new(|| Box::pin(async { false })),
        );
        processor.tool_probes = None;

        let metadata_update = MetadataUpdateConfig {
            ffprobe: tuliprox_core::model::FfprobeConfig::from(&FfprobeConfigDto {
                enabled: true,
                ..FfprobeConfigDto::default()
            }),
            ..MetadataUpdateConfig::default()
        };
        processor.metadata_update_config = Some(metadata_update);

        assert!(!processor.is_local_ffprobe_enabled().await);
    }

    fn music_scan_processor(storage_dir: &Path, music_root: &Path) -> LibraryProcessor {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![LibraryScanDirectoryDto {
                path: music_root.to_string_lossy().into_owned(),
                content_type: LibraryContentType::Music,
                ..LibraryScanDirectoryDto::default()
            }],
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage_dir.to_str().unwrap())
    }

    async fn scanned_music(storage_dir: &Path, music_root: &Path) -> Vec<crate::library::MusicMetadata> {
        let processor = music_scan_processor(storage_dir, music_root);
        processor.scan(false).await.expect("music scan");
        processor
            .get_all_entries()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.metadata {
                MediaMetadata::Music(music) => Some(music),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn scan_gating_keeps_unconsumed_entries_until_force_rescan_or_removed_directory() {
        use super::super::scanner::DirectoryConsumption;
        use shared::model::InputType;
        use std::sync::Arc;
        use tuliprox_core::model::ConfigInput;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Some Movie.mkv"), b"fake video").await.unwrap();
        tokio::fs::write(media_root.path().join("Some Song.mp3"), b"fake audio").await.unwrap();

        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![LibraryScanDirectoryDto {
                path: media_root.path().to_string_lossy().into_owned(),
                name: "media".to_string(),
                content_type: LibraryContentType::Auto,
                ..LibraryScanDirectoryDto::default()
            }],
            // Filename fallback lets the fake movie resolve offline.
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        let catalog_kinds = |entries: &[MetadataCacheEntry]| -> Vec<&'static str> {
            let mut kinds: Vec<&'static str> = entries
                .iter()
                .map(|entry| match entry.metadata {
                    MediaMetadata::Movie(_) => "movie",
                    MediaMetadata::Music(_) => "music",
                    MediaMetadata::Series(_) => "series",
                })
                .collect();
            kinds.sort_unstable();
            kinds
        };
        let processor = |inputs: Vec<Arc<ConfigInput>>| {
            LibraryProcessor::new(config.clone(), None, reqwest::Client::new(), storage.path().to_str().unwrap())
                .with_scan_inputs(&inputs)
        };
        let library_input = |enabled: bool| {
            Arc::new(ConfigInput {
                name: Arc::from("video"),
                input_type: InputType::Library,
                enabled,
                ..ConfigInput::default()
            })
        };
        let music_input = Arc::new(ConfigInput {
            name: Arc::from("music"),
            input_type: InputType::MusicLibrary,
            enabled: true,
            ..ConfigInput::default()
        });

        // Video only: the mp3 never enters the catalog (and is never probed).
        let video_only = processor(vec![library_input(true)]);
        let result = video_only.scan(false).await.expect("video-only scan");
        assert_eq!((result.files_scanned, result.files_added), (1, 1));
        assert_eq!(catalog_kinds(&video_only.get_all_entries().await.unwrap()), vec!["movie"]);

        // Both kinds: the mp3 joins the catalog.
        let both = processor(vec![library_input(true), music_input.clone()]);
        let result = both.scan(false).await.expect("both-kinds scan");
        assert_eq!((result.files_scanned, result.files_added), (2, 1));
        assert_eq!(catalog_kinds(&both.get_all_entries().await.unwrap()), vec!["movie", "music"]);
        let snapshot = |entries: &[MetadataCacheEntry]| {
            let mut pairs: Vec<(String, String)> =
                entries.iter().map(|entry| (entry.file_path.clone(), entry.uuid.clone())).collect();
            pairs.sort();
            pairs
        };
        let catalogued = snapshot(&both.get_all_entries().await.unwrap());
        assert_eq!(catalogued.len(), 2);

        // No consuming input: nothing scans and nothing is probed, and
        // the catalogued entries stay untouched.
        let none = processor(vec![]);
        let result = none.scan(false).await.expect("no-consumer scan");
        assert_eq!(
            (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
            (0, 0, 0, 0)
        );
        assert_eq!(snapshot(&none.get_all_entries().await.unwrap()), catalogued);

        // A disabled input consumes nothing either, so the entries stay.
        let disabled = processor(vec![library_input(false), {
            let mut music = (*music_input).clone();
            music.enabled = false;
            Arc::new(music)
        }]);
        let result = disabled.scan(false).await.expect("disabled-inputs scan");
        assert_eq!((result.files_scanned, result.files_removed), (0, 0));
        assert_eq!(snapshot(&disabled.get_all_entries().await.unwrap()), catalogued);

        // A consumer again: the normal incremental scan finds both
        // files unchanged. The fake mp3 fails its probe while ffprobe
        // is present, so its entry stays incomplete and rebuilds once;
        // without ffprobe the sidecar shortcut leaves it untouched.
        // Either way nothing is added and no entry is recreated.
        let can_probe = FfmpegExecutor::new().check_ffprobe_availability().await;
        let both_again = processor(vec![library_input(true), music_input.clone()]);
        let result = both_again.scan(false).await.expect("consumer-again scan");
        assert_eq!(
            (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
            (2, 0, usize::from(can_probe), 0)
        );
        assert_eq!(snapshot(&both_again.get_all_entries().await.unwrap()), catalogued);

        // One kind unconsumed: only that kind scans, the other kind
        // stays in the catalog.
        let video_only = processor(vec![library_input(true)]);
        let result = video_only.scan(false).await.expect("video-only rescan");
        assert_eq!(
            (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
            (1, 0, 0, 0)
        );
        assert_eq!(catalog_kinds(&video_only.get_all_entries().await.unwrap()), vec!["movie", "music"]);

        // Direct consumption: music only over the same directory.
        let music_only =
            LibraryProcessor::new(config.clone(), None, reqwest::Client::new(), storage.path().to_str().unwrap())
                .with_directory_consumption(vec![DirectoryConsumption { video: false, music: true }]);
        let result = music_only.scan(false).await.expect("music-only scan");
        assert_eq!(
            (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
            (1, 0, usize::from(can_probe), 0)
        );
        assert_eq!(catalog_kinds(&music_only.get_all_entries().await.unwrap()), vec!["movie", "music"]);

        // A force rescan keeps the pruning behavior: with no consumer
        // it removes the unscanned entries.
        let forced = processor(vec![]);
        let result = forced.scan(true).await.expect("forced no-consumer scan");
        assert_eq!((result.files_scanned, result.files_removed), (0, 2));
        assert!(forced.get_all_entries().await.unwrap().is_empty());

        // A directory removed from the config prunes its entries too.
        let both = processor(vec![library_input(true), music_input.clone()]);
        let result = both.scan(false).await.expect("recatalog scan");
        assert_eq!(result.files_added, 2);
        let removed_config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        let removed =
            LibraryProcessor::new(removed_config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
        let result = removed.scan(false).await.expect("removed-directory scan");
        assert_eq!((result.files_scanned, result.files_removed), (0, 2));
        assert!(removed.get_all_entries().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn find_folder_cover_caches_directory_lookups() {
        let temp = tempfile::tempdir().unwrap();
        tokio::fs::write(temp.path().join("cover.jpg"), b"cover").await.unwrap();
        let mut cache = HashMap::new();
        let first =
            find_folder_cover(&track_file(temp.path().join("01 - One.mp3"), 1, 1), &[], &mut cache).await.unwrap();
        let second =
            find_folder_cover(&track_file(temp.path().join("02 - Two.mp3"), 1, 1), &[], &mut cache).await.unwrap();
        assert_eq!(first, second);
        let cover_name =
            first.as_ref().and_then(|path| path.file_name()).map(|name| name.to_string_lossy().into_owned());
        assert_eq!(cover_name.as_deref(), Some("cover.jpg"));
        assert_eq!(cache.len(), 1);
    }

    #[tokio::test]
    async fn disc_named_scan_root_does_not_pick_up_cover_above_the_root() {
        let storage = tempfile::tempdir().unwrap();
        let media = tempfile::tempdir().unwrap();
        let root = media.path().join("disk1");
        tokio::fs::create_dir_all(&root).await.unwrap();
        tokio::fs::write(media.path().join("cover.jpg"), b"cover outside the root").await.unwrap();
        tokio::fs::write(root.join("01 - Song.mp3"), b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), &root);
        let result = processor.scan(false).await.unwrap();
        assert_eq!(result.errors, 0);
        let music = scanned_music(storage.path(), &root).await;
        assert_eq!(music.len(), 1);
        assert_eq!(music[0].cover_path, None);
    }

    #[tokio::test]
    async fn folder_cover_skips_directory_with_cover_name() {
        let temp = tempfile::tempdir().unwrap();
        let album = temp.path().join("Album");
        tokio::fs::create_dir_all(album.join("cover.jpg")).await.unwrap();
        tokio::fs::write(album.join("folder.jpg"), b"real cover").await.unwrap();
        assert_eq!(find_cover_in_dir(&album, false).await.unwrap(), Some(album.join("folder.jpg")));
        assert_eq!(find_cover_in_dir(&album, true).await.unwrap(), Some(album.join("folder.jpg")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn folder_cover_symlink_counts_only_when_following() {
        let temp = tempfile::tempdir().unwrap();
        let album = temp.path().join("Album");
        tokio::fs::create_dir_all(&album).await.unwrap();
        tokio::fs::write(album.join("folder.jpg"), b"real cover").await.unwrap();
        std::os::unix::fs::symlink("folder.jpg", album.join("cover.jpg")).unwrap();
        assert_eq!(find_cover_in_dir(&album, false).await.unwrap(), Some(album.join("folder.jpg")));
        assert_eq!(find_cover_in_dir(&album, true).await.unwrap(), Some(album.join("cover.jpg")));
    }

    #[tokio::test]
    async fn lyrics_lookup_skips_directory_named_like_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let album = temp.path().join("Album");
        tokio::fs::create_dir_all(album.join("01 - Song.lrc")).await.unwrap();
        let file = track_file(album.join("01 - Song.mp3"), 10, 42);
        let mut state = music_state(false);
        assert_eq!(find_track_lyrics_path(&file, &[], &mut state).await.unwrap(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_folder_cover_is_skipped_when_root_does_not_follow_symlinks() {
        let storage = tempfile::tempdir().unwrap();
        let media = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("real.jpg");
        tokio::fs::write(&target, b"outside cover").await.unwrap();
        let album_dir = media.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        tokio::fs::write(album_dir.join("01 - Song.mp3"), b"fake audio").await.unwrap();
        std::os::unix::fs::symlink(&target, album_dir.join("cover.jpg")).unwrap();
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![LibraryScanDirectoryDto {
                path: media.path().to_string_lossy().into_owned(),
                content_type: LibraryContentType::Music,
                follow_symlinks: false,
                name_pattern: String::new(),
                ..LibraryScanDirectoryDto::default()
            }],
            ..LibraryConfigDto::default()
        });
        let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
        let result = processor.scan(false).await.unwrap();
        assert_eq!(result.errors, 0);
        let entries = processor.get_all_entries().await.unwrap();
        assert_eq!(entries.len(), 1);
        let MediaMetadata::Music(music) = &entries[0].metadata else { panic!("expected music entry") };
        assert_eq!(music.cover_path, None);
    }

    #[tokio::test]
    async fn scan_music_folder_layout_derives_names_and_finds_folder_cover() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album (2001)");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        tokio::fs::write(album_dir.join("03 - Song Name.mp3"), b"fake audio").await.unwrap();
        tokio::fs::write(album_dir.join("cover.jpg"), b"cover bytes").await.unwrap();

        let music = scanned_music(storage.path(), music_root.path()).await;
        assert_eq!(music.len(), 1);
        let track = &music[0];
        assert_eq!(track.artist, "Artist");
        assert_eq!(track.album, "Album");
        assert_eq!(track.title, "Song Name");
        assert_eq!(track.track, Some(3));
        assert_eq!(track.disc, None);
        assert_eq!(track.year, Some(2001));
        assert_eq!(track.suffix, "mp3");
        assert_eq!(track.content_type, "audio/mpeg");
        assert_eq!(track.album_artist.as_deref(), Some("Artist"));
        assert_eq!(track.artists, vec!["Artist".to_string()]);
        assert_eq!(track.album_artists, vec!["Artist".to_string()]);
        assert_eq!(track.size_bytes, 10);
        assert_eq!(
            track.cover_path.as_deref().map(|path| path.ends_with("cover.jpg")),
            Some(true),
            "cover_path: {:?}",
            track.cover_path
        );
    }

    #[tokio::test]
    async fn scan_music_file_in_scan_root_uses_unknown_artist_and_album() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        tokio::fs::write(music_root.path().join("Plain Song.mp3"), b"fake audio").await.unwrap();

        let music = scanned_music(storage.path(), music_root.path()).await;
        assert_eq!(music.len(), 1);
        assert_eq!(music[0].artist, "Unknown Artist");
        assert_eq!(music[0].album, "Unknown Album");
        assert_eq!(music[0].title, "Plain Song");
        assert_eq!(music[0].track, None);
        assert_eq!(music[0].cover_path, None);
    }

    #[tokio::test]
    async fn scan_music_disc_folder_uses_parent_album() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let disc_dir = music_root.path().join("Artist").join("Album").join("CD2");
        tokio::fs::create_dir_all(&disc_dir).await.unwrap();
        tokio::fs::write(disc_dir.join("01 - Song.flac"), b"fake audio").await.unwrap();
        tokio::fs::write(music_root.path().join("Artist").join("Album").join("front.png"), b"cover").await.unwrap();

        let music = scanned_music(storage.path(), music_root.path()).await;
        assert_eq!(music.len(), 1);
        assert_eq!(music[0].artist, "Artist");
        assert_eq!(music[0].album, "Album");
        assert_eq!(music[0].disc, Some(2));
        assert_eq!(music[0].title, "Song");
        assert_eq!(music[0].suffix, "flac");
        assert_eq!(music[0].content_type, "audio/flac");
        assert_eq!(music[0].cover_path.as_deref().map(|path| path.ends_with("front.png")), Some(true));
    }

    #[tokio::test]
    async fn scan_music_finds_lyrics_sidecar_case_insensitively() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        tokio::fs::write(album_dir.join("01 - Song.mp3"), b"fake audio").await.unwrap();
        tokio::fs::write(album_dir.join("01 - Song.LRC"), b"[00:01.00] words").await.unwrap();
        tokio::fs::write(album_dir.join("02 - Other.lrc"), b"[00:01.00] other").await.unwrap();

        let music = scanned_music(storage.path(), music_root.path()).await;
        assert_eq!(music.len(), 1);
        assert_eq!(
            music[0].lyrics_path.as_deref().map(|path| path.ends_with("01 - Song.LRC")),
            Some(true),
            "lyrics_path: {:?}",
            music[0].lyrics_path
        );
        assert_eq!(music[0].lyrics, None);
    }

    #[tokio::test]
    async fn scan_music_keeps_created_on_update() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();

        let first = scanned_music(storage.path(), music_root.path()).await;
        assert_eq!(first.len(), 1);
        let created = first[0].created;
        assert!(created > 0);

        tokio::fs::write(&track_path, b"changed fake audio bytes").await.unwrap();
        let second = scanned_music(storage.path(), music_root.path()).await;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].created, created);
    }

    #[tokio::test]
    async fn scan_music_pattern_albumartist_populates_album_artist_when_artist_also_captured() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        tokio::fs::write(album_dir.join("Track Artist - Song.mp3"), b"fake audio").await.unwrap();

        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![LibraryScanDirectoryDto {
                path: music_root.path().to_string_lossy().into_owned(),
                content_type: LibraryContentType::Music,
                name_pattern: "{albumartist}/{album}/{artist} - {title}".to_string(),
                ..LibraryScanDirectoryDto::default()
            }],
            ..LibraryConfigDto::default()
        });
        let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
        let result = processor.scan(false).await.unwrap();
        assert_eq!(result.errors, 0);
        let entries = processor.get_all_entries().await.unwrap();
        let music: Vec<MusicMetadata> = entries
            .into_iter()
            .filter_map(|entry| match entry.metadata {
                MediaMetadata::Music(music) => Some(music),
                _ => None,
            })
            .collect();
        assert_eq!(music.len(), 1);
        assert_eq!(music[0].artist, "Track Artist");
        assert_eq!(music[0].album_artist.as_deref(), Some("Various Artists"));
        assert_eq!(music[0].album_artists, vec!["Various Artists".to_string()]);
        assert_eq!(music[0].album, "Soundtrack");
        assert_eq!(music[0].title, "Song");
    }

    #[tokio::test]
    async fn build_music_metadata_uses_pattern_albumartist_when_tag_album_artist_is_inferred() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("Track Artist - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        let file = ScannedMediaFile {
            relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
            name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
            ..track_file(track_path, 10, 42)
        };
        let group = MediaGroup::Track {
            file,
            artist: "Track Artist".to_string(),
            album_artist: Some("Various Artists".to_string()),
            album: "Soundtrack".to_string(),
            title: "Song".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let mut state = music_state(false);

        // Tagged file with artist only (parse_music_probe sets album_artist = artist).
        let inferred_probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {"title": "Song", "artist": "Track Artist", "album": "Soundtrack"}},
            "streams": []
        }));
        let (MediaMetadata::Music(built), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&inferred_probe)).await
        else {
            panic!("expected music metadata");
        };
        assert_eq!(built.artist, "Track Artist");
        assert_eq!(built.album_artist.as_deref(), Some("Various Artists"));
        assert_eq!(built.album_artists, vec!["Various Artists".to_string()]);

        // Explicit album_artist tag (or mb_album_artist_id) must still win over pattern.
        let explicit_probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {
                "title": "Song",
                "artist": "Track Artist",
                "album_artist": "Explicit Album Artist",
                "album": "Soundtrack"
            }},
            "streams": []
        }));
        let (MediaMetadata::Music(explicit), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&explicit_probe)).await
        else {
            panic!("expected music metadata");
        };
        assert_eq!(explicit.album_artist.as_deref(), Some("Explicit Album Artist"));
        assert_eq!(explicit.album_artists, vec!["Explicit Album Artist".to_string()]);

        // Same-name album_artist backed by mb_album_artist_id is explicit, not inferred.
        let mb_probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {
                "title": "Song",
                "artist": "Track Artist",
                "album_artist": "Track Artist",
                "musicbrainz_albumartistid": "mb-aa-1",
                "album": "Soundtrack"
            }},
            "streams": []
        }));
        let (MediaMetadata::Music(with_mb), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&mb_probe)).await
        else {
            panic!("expected music metadata");
        };
        assert_eq!(with_mb.album_artist.as_deref(), Some("Track Artist"));
        assert_eq!(with_mb.album_artists, vec!["Track Artist".to_string()]);
    }

    #[tokio::test]
    async fn pattern_albumartist_does_not_override_explicit_multi_value_albumartists_tag() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("Track Artist - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        let file = ScannedMediaFile {
            relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
            name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
            ..track_file(track_path, 10, 42)
        };
        let group = MediaGroup::Track {
            file,
            artist: "Track Artist".to_string(),
            album_artist: Some("Various Artists".to_string()),
            album: "Soundtrack".to_string(),
            title: "Song".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let mut state = music_state(false);

        // Only a multi-valued ALBUMARTISTS tag: no singular album
        // artist tag and no artist tag. The pattern must not replace
        // the explicit list.
        let probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {"title": "Song", "albumartists": "Album Artist One; Album Artist Two"}},
            "streams": []
        }));
        let (MediaMetadata::Music(built), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
        else {
            panic!("expected music metadata");
        };
        assert_eq!(built.album_artists, vec!["Album Artist One".to_string(), "Album Artist Two".to_string()]);
        assert_eq!(built.album_artist.as_deref(), Some("Album Artist One"));

        // A MusicBrainz album artist id with no album artist tags
        // also blocks the pattern shortcut.
        let mb_probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {"title": "Song", "musicbrainz_albumartistid": "mb-aa-1"}},
            "streams": []
        }));
        let (MediaMetadata::Music(with_mb), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&mb_probe)).await
        else {
            panic!("expected music metadata");
        };
        assert_eq!(with_mb.album_artist.as_deref(), Some("Track Artist"));
        assert_eq!(with_mb.album_artists, vec!["Track Artist".to_string()]);
        assert_eq!(with_mb.mb_album_artist_id.as_deref(), Some("mb-aa-1"));
    }

    #[tokio::test]
    async fn explicit_same_name_album_artist_tag_wins_over_the_pattern() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("Track Artist - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        let file = ScannedMediaFile {
            relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
            name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
            ..track_file(track_path, 10, 42)
        };
        let group = MediaGroup::Track {
            file,
            artist: "Track Artist".to_string(),
            album_artist: Some("Various Artists".to_string()),
            album: "Soundtrack".to_string(),
            title: "Song".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let mut state = music_state(false);
        let probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {
                "title": "Song",
                "artist": "Track Artist",
                "album_artist": "Track Artist",
                "album": "Soundtrack"
            }},
            "streams": []
        }));
        let (MediaMetadata::Music(built), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
        else {
            panic!("expected music metadata");
        };
        assert_eq!(
            built.album_artist.as_deref(),
            Some("Track Artist"),
            "an explicit same-name album artist tag must win over the pattern"
        );
        assert_eq!(built.album_artists, vec!["Track Artist".to_string()]);
    }

    #[tokio::test]
    async fn list_only_album_artists_supply_the_primary_scalar() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("Track Artist - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        let file = ScannedMediaFile {
            relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
            name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
            ..track_file(track_path, 10, 42)
        };
        let group = MediaGroup::Track {
            file,
            artist: "Track Artist".to_string(),
            album_artist: Some("Various Artists".to_string()),
            album: "Soundtrack".to_string(),
            title: "Song".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let mut state = music_state(false);
        let probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {"title": "Song", "albumartists": "Album Artist One; Album Artist Two"}},
            "streams": []
        }));
        let (MediaMetadata::Music(built), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
        else {
            panic!("expected music metadata");
        };
        assert_eq!(built.album_artists, vec!["Album Artist One".to_string(), "Album Artist Two".to_string()]);
        assert_eq!(
            built.album_artist.as_deref(),
            Some("Album Artist One"),
            "the list primary is the scalar album artist"
        );
    }

    #[tokio::test]
    async fn tagged_values_equal_to_derived_report_the_tag_source() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("Track Artist - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        let file = ScannedMediaFile {
            relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
            name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
            ..track_file(track_path, 10, 42)
        };
        let group = MediaGroup::Track {
            file,
            artist: "Track Artist".to_string(),
            album_artist: Some("Various Artists".to_string()),
            album: "Soundtrack".to_string(),
            title: "Song".to_string(),
            track: Some(7),
            disc: None,
            year: None,
        };
        let mut state = music_state(false);
        let probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {"title": "Song", "album": "Soundtrack", "track": "7"}},
            "streams": []
        }));
        let (MediaMetadata::Music(built), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
        else {
            panic!("expected music metadata");
        };
        let derived = DerivedMusicNames {
            artist: "Track Artist".to_string(),
            album_artist: Some("Various Artists".to_string()),
            album: "Soundtrack".to_string(),
            title: "Song".to_string(),
            track: Some(7),
            disc: None,
            year: None,
        };
        let effective = crate::library::effective_metadata(&built, &derived, None);
        assert_eq!(effective.title_source, "tag");
        assert_eq!(effective.album_source, "tag");
        assert_eq!(effective.track_source, "tag");
    }

    #[tokio::test]
    async fn folder_decision_preserves_an_explicit_album_equal_to_the_folder_name() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Soundtrack");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        let file = ScannedMediaFile {
            relative_folders: vec!["Soundtrack".to_string()],
            name_pattern: None,
            ..track_file(track_path, 10, 42)
        };
        let group = MediaGroup::Track {
            file,
            artist: crate::library::UNKNOWN_ARTIST.to_string(),
            album_artist: None,
            album: "Soundtrack".to_string(),
            title: "Song".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let mut state = music_state(false);
        let probe = parse_music_probe(&serde_json::json!({
            "format": {"tags": {"title": "Song", "album": "Soundtrack"}},
            "streams": []
        }));
        let (MediaMetadata::Music(mut built), _) =
            processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
        else {
            panic!("expected music metadata");
        };
        assert_eq!(built.album, "Soundtrack");
        let decision = crate::library::FolderDecision {
            role: crate::library::FolderRole::Artist,
            artist: Some("Dario Moreno".to_string()),
            track_albums: std::collections::BTreeMap::new(),
            fingerprint: "fp".to_string(),
            updated_at: 1,
        };
        crate::library::apply_folder_decision(&mut built, &["Soundtrack".to_string()], "Song.mp3", &decision);
        assert_eq!(
            built.album, "Soundtrack",
            "an explicit album tag must survive a folder decision even when it equals the folder name"
        );
        assert_eq!(built.artist, "Dario Moreno");
    }

    #[tokio::test]
    async fn failed_cover_extraction_retries_up_to_three_attempts_per_folder() {
        let temp = tempfile::tempdir().unwrap();
        let processor = music_scan_processor(temp.path(), temp.path());
        let album_dir = temp.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let file = ScannedMediaFile {
            path: album_dir.join("01 - Song.mp3"),
            file_path: album_dir.join("01 - Song.mp3").to_string_lossy().into_owned(),
            file_name: "01 - Song.mp3".to_string(),
            extension: "mp3".to_string(),
            is_audio: true,
            size_bytes: 10,
            modified_timestamp: 1,
            content_type: shared::model::LibraryContentType::Music,
            relative_folders: Vec::new(),
            name_pattern: None,
        };
        let probe = ParsedMusicProbe { has_cover_art: true, ..ParsedMusicProbe::default() };
        let mut state = MusicScanState {
            can_probe: false,
            cover_hashes: HashMap::new(),
            cover_attempts: HashMap::new(),
            folder_covers: HashMap::new(),
            folder_listings: HashMap::new(),
            ffmpeg_available: Some(false),
            cover_extracted: false,
        };
        for _ in 0..5 {
            let cover = processor.resolve_music_cover(&file, Some(&probe), &mut state, None).await;
            assert_eq!(cover, (None, None));
        }
        assert_eq!(state.cover_attempts.get(&album_dir), Some(&3));
        assert_eq!(
            state.cover_hashes.get(&album_dir),
            Some(&None),
            "exhausted attempts cache a negative result for the rest of the scan"
        );
    }

    #[tokio::test]
    async fn folder_listing_failure_with_no_stored_cover_retries_embedded_art() {
        let temp = tempfile::tempdir().unwrap();
        let processor = music_scan_processor(temp.path(), temp.path());
        let album_dir = temp.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let file = ScannedMediaFile {
            path: album_dir.join("01 - Song.mp3"),
            file_path: album_dir.join("01 - Song.mp3").to_string_lossy().into_owned(),
            file_name: "01 - Song.mp3".to_string(),
            extension: "mp3".to_string(),
            is_audio: true,
            size_bytes: 10,
            modified_timestamp: 1,
            content_type: shared::model::LibraryContentType::Music,
            relative_folders: Vec::new(),
            name_pattern: None,
        };
        let probe = ParsedMusicProbe { has_cover_art: true, ..ParsedMusicProbe::default() };
        let hash = "coverhash123".to_string();
        let mut state = MusicScanState {
            can_probe: false,
            cover_hashes: HashMap::from([(album_dir.clone(), Some(hash.clone()))]),
            cover_attempts: HashMap::new(),
            folder_covers: HashMap::from([((album_dir.clone(), true), None)]),
            folder_listings: HashMap::new(),
            ffmpeg_available: Some(false),
            cover_extracted: false,
        };

        let retried = processor.resolve_music_cover(&file, Some(&probe), &mut state, Some((None, None))).await;
        let expected_path = processor.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
        assert_eq!(retried, (Some(expected_path), Some(hash.clone())));

        let kept = processor
            .resolve_music_cover(&file, Some(&probe), &mut state, Some((Some("kept.jpg".to_string()), None)))
            .await;
        assert_eq!(kept, (Some("kept.jpg".to_string()), None));
    }

    #[tokio::test]
    async fn sidecar_refresh_with_no_stored_cover_retries_embedded_art() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        let file = track_file(album_dir.join("01 - Song.mp3"), 10, 1);
        let existing = MetadataCacheEntry::new(
            file.file_path.clone(),
            file.size_bytes,
            file.modified_timestamp,
            MediaMetadata::Music(crate::library::MusicMetadata::default()),
        );
        let hash = "coverhash123".to_string();

        // The folder listing fails this scan and no cover is stored.
        let mut failed_state = MusicScanState {
            can_probe: false,
            cover_hashes: HashMap::from([(album_dir.clone(), Some(hash.clone()))]),
            cover_attempts: HashMap::new(),
            folder_covers: HashMap::from([((album_dir.clone(), true), None)]),
            folder_listings: HashMap::from([(
                (album_dir.clone(), true),
                Some(DirListing { names: vec!["01 - Song.mp3".to_string()], unreadable: Vec::new() }),
            )]),
            ffmpeg_available: Some(false),
            cover_extracted: false,
        };
        let action = processor.refresh_track_sidecars(&file, &existing, &mut failed_state).await.expect("refresh");
        assert_eq!(action, ProcessAction::Updated);
        let entries = processor.get_all_entries().await.unwrap();
        assert_eq!(entries.len(), 1);
        let MediaMetadata::Music(stored) = &entries[0].metadata else { panic!("music entry") };
        let expected_path = processor.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
        assert_eq!(stored.cover_path.as_deref(), Some(expected_path.as_str()));
        assert_eq!(entries[0].thumbnail_hash.as_deref(), Some(hash.as_str()));

        // The folder listing succeeds without a cover and none is stored.
        let mut empty_state = MusicScanState {
            can_probe: false,
            cover_hashes: HashMap::from([(album_dir.clone(), Some(hash.clone()))]),
            cover_attempts: HashMap::new(),
            folder_covers: HashMap::new(),
            folder_listings: HashMap::new(),
            ffmpeg_available: Some(false),
            cover_extracted: false,
        };
        let action = processor.refresh_track_sidecars(&file, &existing, &mut empty_state).await.expect("refresh");
        assert_eq!(action, ProcessAction::Updated);
    }

    #[tokio::test]
    async fn scan_music_unchanged_track_picks_up_added_and_removed_sidecars() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        tokio::fs::write(album_dir.join("01 - Song.mp3"), b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());

        let first = processor.scan(false).await.unwrap();
        assert_eq!((first.files_added, first.files_updated), (1, 0));

        tokio::fs::write(album_dir.join("cover.jpg"), b"cover bytes").await.unwrap();
        tokio::fs::write(album_dir.join("01 - Song.lrc"), b"[00:01.00] words").await.unwrap();
        let second = processor.scan(false).await.unwrap();
        assert_eq!((second.files_added, second.files_updated), (0, 1));
        let music = scanned_music(storage.path(), music_root.path()).await;
        assert_eq!(music.len(), 1);
        assert_eq!(music[0].cover_path.as_deref().map(|path| path.ends_with("cover.jpg")), Some(true));
        assert_eq!(music[0].lyrics_path.as_deref().map(|path| path.ends_with("01 - Song.lrc")), Some(true));

        let stable = processor.scan(false).await.unwrap();
        // With ffprobe present the fake audio file fails its probe, so
        // the entry stays incomplete and each scan rebuilds it. Without
        // ffprobe no probe can complete, so the sidecar shortcut applies.
        let can_probe = FfmpegExecutor::new().check_ffprobe_availability().await;
        assert_eq!((stable.files_added, stable.files_updated), (0, usize::from(can_probe)));

        tokio::fs::remove_file(album_dir.join("cover.jpg")).await.unwrap();
        tokio::fs::remove_file(album_dir.join("01 - Song.lrc")).await.unwrap();
        let third = processor.scan(false).await.unwrap();
        assert_eq!((third.files_added, third.files_updated), (0, 1));
        let music = scanned_music(storage.path(), music_root.path()).await;
        assert_eq!(music[0].cover_path, None);
        assert_eq!(music[0].lyrics_path, None);
    }

    fn track_file(path: PathBuf, size_bytes: u64, modified_timestamp: i64) -> ScannedMediaFile {
        ScannedMediaFile {
            file_name: path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            file_path: path.to_string_lossy().into_owned(),
            path,
            extension: "mp3".to_string(),
            is_audio: true,
            size_bytes,
            modified_timestamp,
            content_type: LibraryContentType::Music,
            relative_folders: vec!["Artist".to_string(), "Album".to_string()],
            name_pattern: None,
        }
    }

    fn track_group(file: ScannedMediaFile) -> MediaGroup {
        MediaGroup::Track {
            file,
            artist: "Artist".to_string(),
            album_artist: None,
            album: "Album".to_string(),
            title: "Song".to_string(),
            track: None,
            disc: None,
            year: None,
        }
    }

    fn music_state(can_probe: bool) -> MusicScanState {
        MusicScanState {
            can_probe,
            cover_hashes: HashMap::new(),
            cover_attempts: HashMap::new(),
            folder_covers: HashMap::new(),
            folder_listings: HashMap::new(),
            ffmpeg_available: None,
            cover_extracted: false,
        }
    }

    #[tokio::test]
    async fn movie_entry_becomes_track_when_scan_dir_is_music() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path.clone(), 10, 42);
        let existing = MetadataCacheEntry::new(
            file.file_path.clone(),
            10,
            42,
            MediaMetadata::Movie(crate::library::MovieMetadata::default()),
        );
        let uuid = existing.uuid.clone();
        processor.storage.store(&existing).await.unwrap();
        let existing_map: HashMap<String, Vec<MetadataCacheEntry>> =
            HashMap::from([(file.file_path.clone(), vec![existing])]);
        let mut state = music_state(false);
        let action = processor
            .process_track(
                &track_group(file.clone()),
                &existing_map,
                false,
                &mut state,
                &[],
                &mut ScanUuidClaims::default(),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(action, ProcessAction::Updated);
        let stored = processor.get_all_entries().await.unwrap();
        // A music root excludes video, so the movie row is not
        // protected as unconsumed: the track replaces it in place
        // under the same uuid, like a kind change with both kinds
        // consumed.
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].uuid, uuid);
        match &stored[0].metadata {
            MediaMetadata::Music(music) => {
                assert_eq!(music.artist, "Artist");
                assert_eq!(music.album, "Album");
                assert_eq!(music.title, "Song");
            }
            other => panic!("expected music entry, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn folder_cover_loss_falls_back_to_cached_embedded_cover() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path, 10, 42);
        let stored = MusicMetadata {
            cover_path: Some(album_dir.join("cover.jpg").to_string_lossy().into_owned()),
            ..MusicMetadata::default()
        };
        let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
        processor.storage.store(&existing).await.unwrap();
        let mut state = music_state(false);
        state
            .cover_hashes
            .insert(album_directory(&file.path, &file.relative_folders), Some("embeddedhash".to_string()));
        let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
        assert_eq!(action, ProcessAction::Updated);
        let entries = processor.get_all_entries().await.unwrap();
        let music = match &entries[0].metadata {
            MediaMetadata::Music(music) => music,
            other => panic!("expected music entry, got {other:?}"),
        };
        let expected_path = processor.storage.get_thumbnail_path("embeddedhash").to_string_lossy().into_owned();
        assert_eq!(music.cover_path.as_deref(), Some(expected_path.as_str()));
        assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("embeddedhash"));
    }

    #[tokio::test]
    async fn folder_cover_above_new_root_is_retired_for_embedded_art() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let disk1 = media_root.path().join("library");
        tokio::fs::create_dir_all(&disk1).await.unwrap();
        let track_path = disk1.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        // The only scan root is now the library folder; the stored
        // folder cover sits above it and a clean lookup finds none.
        let processor = music_scan_processor(storage.path(), &disk1);
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path, 10, 42);
        let stored = MusicMetadata {
            cover_path: Some(media_root.path().join("cover.jpg").to_string_lossy().into_owned()),
            ..MusicMetadata::default()
        };
        let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
        processor.storage.store(&existing).await.unwrap();
        let mut state = music_state(false);
        state.cover_hashes.insert(disk1.clone(), Some("embeddedhash".to_string()));
        let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
        assert_eq!(action, ProcessAction::Updated);
        let entries = processor.get_all_entries().await.unwrap();
        let music = match &entries[0].metadata {
            MediaMetadata::Music(music) => music,
            other => panic!("expected music entry, got {other:?}"),
        };
        let expected_path = processor.storage.get_thumbnail_path("embeddedhash").to_string_lossy().into_owned();
        assert_eq!(music.cover_path.as_deref(), Some(expected_path.as_str()));
        assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("embeddedhash"));
    }

    #[tokio::test]
    async fn embedded_cover_outside_root_is_kept_when_no_folder_cover_found() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let disk1 = media_root.path().join("library");
        tokio::fs::create_dir_all(&disk1).await.unwrap();
        let track_path = disk1.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), &disk1);
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path, 10, 42);
        let thumbnail_path = processor.storage.get_thumbnail_path("storedhash").to_string_lossy().into_owned();
        let stored = MusicMetadata { cover_path: Some(thumbnail_path.clone()), ..MusicMetadata::default() };
        let mut existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
        existing.thumbnail_hash = Some("storedhash".to_string());
        processor.storage.store(&existing).await.unwrap();
        let mut state = music_state(false);
        let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
        assert_eq!(action, ProcessAction::Unchanged);
        let entries = processor.get_all_entries().await.unwrap();
        let music = match &entries[0].metadata {
            MediaMetadata::Music(music) => music,
            other => panic!("expected music entry, got {other:?}"),
        };
        assert_eq!(music.cover_path.as_deref(), Some(thumbnail_path.as_str()));
        assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("storedhash"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sidecar_candidate_with_unreadable_target_fails_the_listing() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        // Self-referential symlinks fail their stat on every
        // runner, also a privileged one that ignores mode 000.
        let lyrics_candidate = album_dir.join("01 - Song.lrc");
        let cover_candidate = album_dir.join("cover.jpg");
        std::os::unix::fs::symlink(&lyrics_candidate, &lyrics_candidate).unwrap();
        std::os::unix::fs::symlink(&cover_candidate, &cover_candidate).unwrap();
        assert!(
            tokio::fs::metadata(&lyrics_candidate).await.is_err(),
            "the loop symlink must fail its stat before the lookup assertions"
        );
        assert!(
            tokio::fs::metadata(&cover_candidate).await.is_err(),
            "the loop cover symlink must fail its stat before the lookup assertions"
        );
        let processor = music_scan_processor(storage.path(), music_root.path());
        let file = track_file(track_path, 10, 42);
        let mut state = music_state(false);
        let lyrics_result = find_track_lyrics_path(&file, &processor.config.scan_directories, &mut state).await;
        let cover_result = find_folder_cover(&file, &processor.config.scan_directories, &mut state.folder_covers).await;
        assert!(lyrics_result.is_err(), "unreadable lyrics candidate must fail the listing: {lyrics_result:?}");
        assert!(cover_result.is_err(), "unreadable cover candidate must fail the listing: {cover_result:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_lyrics_candidate_of_second_track_keeps_its_stored_path() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let file_a = track_file(album_dir.join("01 - A.mp3"), 10, 42);
        let file_b = track_file(album_dir.join("02 - B.mp3"), 10, 42);
        tokio::fs::write(&file_a.path, b"fake audio a").await.unwrap();
        tokio::fs::write(&file_b.path, b"fake audio b").await.unwrap();
        // The lyrics candidate of track A is a symlink loop: its
        // stat fails on every runner, privileged or not.
        let lyrics_a = album_dir.join("01 - A.lrc");
        std::os::unix::fs::symlink(&lyrics_a, &lyrics_a).unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        processor.storage.initialize().await.unwrap();

        let stored_lyrics = lyrics_a.to_string_lossy().into_owned();
        let existing_a = MetadataCacheEntry::new(
            file_a.file_path.clone(),
            10,
            42,
            MediaMetadata::Music(MusicMetadata {
                lyrics_path: Some(stored_lyrics.clone()),
                ..MusicMetadata::default()
            }),
        );
        let existing_b =
            MetadataCacheEntry::new(file_b.file_path.clone(), 10, 42, MediaMetadata::Music(MusicMetadata::default()));
        processor.storage.store(&existing_a).await.unwrap();
        processor.storage.store(&existing_b).await.unwrap();

        let mut state = music_state(false);
        // Track B reads the folder first: the unreadable A candidate
        // is not B's candidate, so B sees a clean listing and stores
        // its own readable lyrics sidecar.
        let lyrics_b = album_dir.join("02 - B.lrc");
        tokio::fs::write(&lyrics_b, b"lyrics b").await.unwrap();
        let action_b = processor.refresh_track_sidecars(&file_b, &existing_b, &mut state).await.unwrap();
        assert_eq!(
            action_b,
            ProcessAction::Updated,
            "B stores its readable sidecar despite the unreadable A candidate"
        );
        let entries_b = processor.get_all_entries().await.unwrap();
        let entry_b = entries_b.iter().find(|entry| entry.file_path == file_b.file_path).expect("entry B");
        let MediaMetadata::Music(music_b) = &entry_b.metadata else { panic!("expected music entry B") };
        assert_eq!(music_b.lyrics_path.as_deref(), Some(lyrics_b.to_string_lossy().as_ref()));
        // Track A must not read that cached omission as absence: its
        // stored lyrics path stays.
        let action_a = processor.refresh_track_sidecars(&file_a, &existing_a, &mut state).await.unwrap();
        assert_eq!(action_a, ProcessAction::Unchanged, "unreadable A candidate keeps the stored entry");
        let entries = processor.get_all_entries().await.unwrap();
        let entry_a = entries.iter().find(|entry| entry.file_path == file_a.file_path).expect("entry A");
        let MediaMetadata::Music(music_a) = &entry_a.metadata else { panic!("expected music entry A") };
        assert_eq!(music_a.lyrics_path.as_deref(), Some(stored_lyrics.as_str()));

        // A full metadata build with the same cached listing keeps
        // the stored path through the same per-track classification.
        let (metadata, _) = processor
            .build_music_metadata(
                &track_group(file_a),
                &mut state,
                None,
                Some((None, None, Some(stored_lyrics.clone()))),
            )
            .await;
        let MediaMetadata::Music(built) = metadata else { panic!("expected built music metadata") };
        assert_eq!(built.lyrics_path.as_deref(), Some(stored_lyrics.as_str()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_applies_folder_cover_when_lyrics_candidate_is_unreadable() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        tokio::fs::write(album_dir.join("cover.jpg"), b"cover bytes").await.unwrap();
        let lyrics_candidate = album_dir.join("01 - Song.lrc");
        std::os::unix::fs::symlink(&lyrics_candidate, &lyrics_candidate).unwrap();
        assert!(tokio::fs::metadata(&lyrics_candidate).await.is_err(), "the loop symlink must fail its stat");
        let processor = music_scan_processor(storage.path(), music_root.path());
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path, 10, 42);
        let stored_lyrics = lyrics_candidate.to_string_lossy().into_owned();
        let existing = MetadataCacheEntry::new(
            file.file_path.clone(),
            10,
            42,
            MediaMetadata::Music(MusicMetadata {
                lyrics_path: Some(stored_lyrics.clone()),
                ..MusicMetadata::default()
            }),
        );
        processor.storage.store(&existing).await.unwrap();
        let mut state = music_state(false);
        let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
        assert_eq!(
            action,
            ProcessAction::Updated,
            "a valid folder cover applies despite the unreadable lyrics candidate"
        );
        let entries = processor.get_all_entries().await.unwrap();
        let MediaMetadata::Music(music) = &entries[0].metadata else { panic!("expected music entry") };
        assert_eq!(music.cover_path.as_deref(), Some(album_dir.join("cover.jpg").to_string_lossy().as_ref()));
        assert_eq!(music.lyrics_path.as_deref(), Some(stored_lyrics.as_str()), "the stored lyrics path survives");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_applies_lyrics_when_cover_candidate_is_unreadable() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        tokio::fs::write(album_dir.join("01 - Song.lrc"), b"lyrics").await.unwrap();
        let cover_candidate = album_dir.join("cover.jpg");
        std::os::unix::fs::symlink(&cover_candidate, &cover_candidate).unwrap();
        assert!(tokio::fs::metadata(&cover_candidate).await.is_err(), "the loop symlink must fail its stat");
        let processor = music_scan_processor(storage.path(), music_root.path());
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path, 10, 42);
        let stored_cover = album_dir.join("old-cover.jpg").to_string_lossy().into_owned();
        let mut existing = MetadataCacheEntry::new(
            file.file_path.clone(),
            10,
            42,
            MediaMetadata::Music(MusicMetadata {
                cover_path: Some(stored_cover.clone()),
                lyrics_path: Some(album_dir.join("old.lrc").to_string_lossy().into_owned()),
                ..MusicMetadata::default()
            }),
        );
        existing.thumbnail_hash = Some("storedhash".to_string());
        processor.storage.store(&existing).await.unwrap();
        let mut state = music_state(false);
        let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
        assert_eq!(
            action,
            ProcessAction::Updated,
            "a valid lyrics lookup applies despite the unreadable cover candidate"
        );
        let entries = processor.get_all_entries().await.unwrap();
        let MediaMetadata::Music(music) = &entries[0].metadata else { panic!("expected music entry") };
        assert_eq!(music.cover_path.as_deref(), Some(stored_cover.as_str()), "the stored cover survives");
        assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("storedhash"), "the stored thumbnail hash survives");
        assert_eq!(music.lyrics_path.as_deref(), Some(album_dir.join("01 - Song.lrc").to_string_lossy().as_ref()));
    }

    #[test]
    fn follow_symlinks_tie_uses_last_root_like_serving() {
        let make = |follow_symlinks: bool| LibraryScanDirectory {
            enabled: true,
            path: "/media".to_string(),
            name: "media".to_string(),
            content_type: LibraryContentType::Music,
            recursive: true,
            follow_symlinks,
            name_pattern: String::new(),
        };
        let dir = Path::new("/media/album");
        assert!(
            !follow_symlinks_for_directory(&[make(true), make(false)], dir),
            "serving picks the last equally deep root, so discovery must too"
        );
        assert!(follow_symlinks_for_directory(&[make(false), make(true)], dir));
    }

    #[tokio::test]
    async fn refresh_keeps_stored_paths_when_dir_listing_fails() {
        let storage = tempfile::tempdir().unwrap();
        let processor = music_scan_processor(storage.path(), storage.path());
        processor.storage.initialize().await.unwrap();
        let missing_dir = storage.path().join("missing").join("Album");
        let track_path = missing_dir.join("01 - Song.mp3");
        let file = track_file(track_path, 10, 42);
        let stored = MusicMetadata {
            cover_path: Some(missing_dir.join("cover.jpg").to_string_lossy().into_owned()),
            lyrics_path: Some(missing_dir.join("01 - Song.lrc").to_string_lossy().into_owned()),
            ..MusicMetadata::default()
        };
        let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
        processor.storage.store(&existing).await.unwrap();
        let mut state = music_state(false);
        let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
        assert_eq!(action, ProcessAction::Unchanged);
        let entries = processor.get_all_entries().await.unwrap();
        let MediaMetadata::Music(music) = &entries[0].metadata else {
            panic!("expected music entry");
        };
        assert_eq!(music.cover_path.as_deref(), Some(missing_dir.join("cover.jpg").to_string_lossy().as_ref()));
        assert_eq!(music.lyrics_path.as_deref(), Some(missing_dir.join("01 - Song.lrc").to_string_lossy().as_ref()));
    }

    #[tokio::test]
    async fn incomplete_probe_entry_is_rebuilt_when_probing_available() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path, 10, 42);
        let mut state = music_state(false);
        let first = processor
            .process_track(
                &track_group(file.clone()),
                &HashMap::new(),
                false,
                &mut state,
                &[],
                &mut ScanUuidClaims::default(),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(first, ProcessAction::Added);
        let loaded = processor.get_all_entries().await.unwrap();
        assert_eq!(loaded.len(), 1);
        match &loaded[0].metadata {
            MediaMetadata::Music(music) => assert!(music.probe_incomplete),
            _ => panic!("expected music entry"),
        }
        let mut existing_map: HashMap<String, Vec<MetadataCacheEntry>> = HashMap::new();
        for entry in &loaded {
            existing_map.entry(entry.file_path.clone()).or_default().push(entry.clone());
        }
        let mut probing_state = music_state(true);
        let second = processor
            .process_track(
                &track_group(file),
                &existing_map,
                false,
                &mut probing_state,
                &[],
                &mut ScanUuidClaims::default(),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(second, ProcessAction::Updated);
        let reloaded = processor.get_all_entries().await.unwrap();
        match &reloaded[0].metadata {
            // The probe of the fake audio file fails, so the entry
            // stays incomplete and the next scan retries the probe.
            MediaMetadata::Music(music) => assert!(music.probe_incomplete),
            _ => panic!("expected music entry"),
        }
    }

    #[tokio::test]
    async fn probed_entry_without_tags_is_not_reprobed() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path, 10, 42);
        let stored = MusicMetadata {
            source: MetadataSource::FilenameParsed,
            derivation_root: processor.derivation_context(&file.file_path),
            ..MusicMetadata::default()
        };
        let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
        processor.storage.store(&existing).await.unwrap();
        let existing_map: HashMap<String, Vec<MetadataCacheEntry>> =
            HashMap::from([(file.file_path.clone(), vec![existing])]);
        let mut state = music_state(true);
        let action = processor
            .process_track(
                &track_group(file),
                &existing_map,
                false,
                &mut state,
                &[],
                &mut ScanUuidClaims::default(),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(action, ProcessAction::Unchanged);
    }

    #[test]
    fn old_entry_without_probe_field_reads_as_probed() {
        let mut value = serde_json::to_value(MusicMetadata::default()).unwrap();
        if let serde_json::Value::Object(map) = &mut value {
            map.remove("probe_incomplete");
        }
        let parsed: MusicMetadata = serde_json::from_value(value).unwrap();
        assert!(!parsed.probe_incomplete);
        let incomplete = MusicMetadata { probe_incomplete: true, ..MusicMetadata::default() };
        let roundtrip: MusicMetadata = serde_json::from_value(serde_json::to_value(&incomplete).unwrap()).unwrap();
        assert!(roundtrip.probe_incomplete);
    }

    #[tokio::test]
    async fn failed_probe_is_recorded_incomplete_for_retry() {
        let storage = tempfile::tempdir().unwrap();
        let music_root = tempfile::tempdir().unwrap();
        let album_dir = music_root.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let processor = music_scan_processor(storage.path(), music_root.path());
        processor.storage.initialize().await.unwrap();
        let file = track_file(track_path, 10, 42);
        let mut state = music_state(true);
        processor
            .process_track(
                &track_group(file),
                &HashMap::new(),
                false,
                &mut state,
                &[],
                &mut ScanUuidClaims::default(),
                &[],
            )
            .await
            .unwrap();
        let loaded = processor.get_all_entries().await.unwrap();
        assert_eq!(loaded.len(), 1);
        match &loaded[0].metadata {
            MediaMetadata::Music(music) => {
                assert!(music.probe_incomplete, "a failed probe reads as incomplete for the next scan");
            }
            _ => panic!("expected music entry"),
        }
    }

    #[tokio::test]
    async fn no_art_probe_does_not_cache_negative_cover_result() {
        let temp = tempfile::tempdir().unwrap();
        let processor = music_scan_processor(temp.path(), temp.path());
        let album_dir = temp.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let file = track_file(album_dir.join("01 - Song.mp3"), 10, 42);
        let probe = ParsedMusicProbe { has_cover_art: false, ..ParsedMusicProbe::default() };
        let mut state = music_state(false);
        for _ in 0..3 {
            let cover = processor.resolve_music_cover(&file, Some(&probe), &mut state, None).await;
            assert_eq!(cover, (None, None));
        }
        assert_eq!(state.cover_hashes.get(&album_dir), None, "a no-art probe is a per-track result only");
        assert!(!state.cover_attempts.contains_key(&album_dir));
    }

    #[tokio::test]
    async fn track_with_art_after_no_art_track_in_same_album_gets_extracted() {
        let temp = tempfile::tempdir().unwrap();
        let processor = music_scan_processor(temp.path(), temp.path());
        let album_dir = temp.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let first_file = track_file(album_dir.join("01 - Song.mp3"), 10, 42);
        let second_file = track_file(album_dir.join("02 - Song.mp3"), 10, 42);
        let no_art = ParsedMusicProbe { has_cover_art: false, ..ParsedMusicProbe::default() };
        let with_art = ParsedMusicProbe { has_cover_art: true, ..ParsedMusicProbe::default() };
        let mut state = music_state(false);
        state.ffmpeg_available = Some(false);
        let first_cover = processor.resolve_music_cover(&first_file, Some(&no_art), &mut state, None).await;
        assert_eq!(first_cover, (None, None));
        assert_eq!(state.cover_hashes.get(&album_dir), None, "first track without art caches nothing for the album");
        let second_cover = processor.resolve_music_cover(&second_file, Some(&with_art), &mut state, None).await;
        assert_eq!(second_cover, (None, None), "extraction fails without ffmpeg in this fixture");
        assert_eq!(
            state.cover_attempts.get(&album_dir),
            Some(&1),
            "second track with art reaches extraction instead of a cached negative result"
        );
    }

    #[tokio::test]
    async fn incomplete_rebuild_keeps_stored_sidecars_when_listing_fails() {
        let storage = tempfile::tempdir().unwrap();
        let processor = music_scan_processor(storage.path(), storage.path());
        processor.storage.initialize().await.unwrap();
        let missing_dir = storage.path().join("missing").join("Album");
        let track_path = missing_dir.join("01 - Song.mp3");
        let file = track_file(track_path, 10, 42);
        let stored_cover = missing_dir.join("cover.jpg").to_string_lossy().into_owned();
        let stored_lyrics = missing_dir.join("01 - Song.lrc").to_string_lossy().into_owned();
        let stored = MusicMetadata {
            cover_path: Some(stored_cover.clone()),
            lyrics_path: Some(stored_lyrics.clone()),
            probe_incomplete: true,
            ..MusicMetadata::default()
        };
        let mut existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
        existing.thumbnail_hash = Some("storedhash".to_string());
        processor.storage.store(&existing).await.unwrap();
        let existing_map: HashMap<String, Vec<MetadataCacheEntry>> =
            HashMap::from([(file.file_path.clone(), vec![existing])]);
        let mut state = music_state(true);
        let action = processor
            .process_track(
                &track_group(file),
                &existing_map,
                false,
                &mut state,
                &[],
                &mut ScanUuidClaims::default(),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(action, ProcessAction::Updated);
        let entries = processor.get_all_entries().await.unwrap();
        let MediaMetadata::Music(music) = &entries[0].metadata else {
            panic!("expected music entry");
        };
        assert_eq!(music.cover_path.as_deref(), Some(stored_cover.as_str()));
        assert_eq!(music.lyrics_path.as_deref(), Some(stored_lyrics.as_str()));
        assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("storedhash"));
    }

    #[tokio::test]
    async fn embedded_fallback_checks_attempt_cap_before_probing() {
        let temp = tempfile::tempdir().unwrap();
        let processor = music_scan_processor(temp.path(), temp.path());
        processor.storage.initialize().await.unwrap();
        let album_dir = temp.path().join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("01 - Song.mp3");
        tokio::fs::write(&track_path, b"fake audio").await.unwrap();
        let file = track_file(track_path, 10, 42);
        let mut state = music_state(true);
        state.cover_attempts.insert(album_dir.clone(), 3);
        let cover = processor.embedded_cover_fallback(&file, &mut state).await;
        assert_eq!(cover, (None, None));
        assert_eq!(state.cover_hashes.get(&album_dir), Some(&None), "exhausted attempts cache a negative result");
    }

    #[tokio::test]
    async fn failed_dir_listing_is_cached_for_the_scan() {
        let temp = tempfile::tempdir().unwrap();
        let missing_dir = temp.path().join("missing").join("Album");
        let file = track_file(missing_dir.join("01 - Song.mp3"), 10, 42);
        let mut state = music_state(false);
        let first = find_track_lyrics_path(&file, &[], &mut state).await;
        assert!(first.is_err());
        assert!(state.folder_listings.contains_key(&(missing_dir.clone(), false)), "failed listing caches as unknown");
        let second = find_track_lyrics_path(&file, &[], &mut state).await;
        assert!(second.is_err());
    }

    #[tokio::test]
    async fn failed_folder_cover_listing_is_cached_for_the_scan() {
        let temp = tempfile::tempdir().unwrap();
        let missing_dir = temp.path().join("missing").join("Album");
        let mut cache = HashMap::new();
        let first = find_folder_cover(&track_file(missing_dir.join("01 - Song.mp3"), 10, 42), &[], &mut cache).await;
        assert!(first.is_err());
        assert!(!cache.is_empty(), "failed cover listing caches as unknown");
        let second = find_folder_cover(&track_file(missing_dir.join("02 - Two.mp3"), 10, 42), &[], &mut cache).await;
        assert!(second.is_err());
    }

    #[test]
    fn extracted_cover_size_limit_is_ten_mebibytes() {
        assert!(cover_output_acceptable(0));
        assert!(cover_output_acceptable(MAX_EXTRACTED_COVER_BYTES));
        assert!(!cover_output_acceptable(MAX_EXTRACTED_COVER_BYTES + 1));
        assert_eq!(MAX_EXTRACTED_COVER_BYTES, 10 * 1024 * 1024);
    }

    #[test]
    fn orphan_sweep_runs_for_extracted_covers_without_thumbnail_feature() {
        assert!(!orphan_thumbnail_sweep_needed(false, false));
        assert!(orphan_thumbnail_sweep_needed(true, false));
        assert!(orphan_thumbnail_sweep_needed(false, true));
        assert!(orphan_thumbnail_sweep_needed(true, true));
    }

    fn catalog_kinds_of(entries: &[MetadataCacheEntry]) -> Vec<&'static str> {
        let mut kinds: Vec<&'static str> = entries
            .iter()
            .map(|entry| match entry.metadata {
                MediaMetadata::Movie(_) => "movie",
                MediaMetadata::Music(_) => "music",
                MediaMetadata::Series(_) => "series",
            })
            .collect();
        kinds.sort_unstable();
        kinds
    }

    fn extension_config(root: &Path, vod: &[&str], audio: &[&str]) -> LibraryConfig {
        LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: vec![LibraryScanDirectoryDto {
                path: root.to_string_lossy().into_owned(),
                name: "media".to_string(),
                content_type: LibraryContentType::Auto,
                ..LibraryScanDirectoryDto::default()
            }],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        })
    }

    fn typed_config(root: &Path, vod: &[&str], audio: &[&str], content_type: LibraryContentType) -> LibraryConfig {
        LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: vec![LibraryScanDirectoryDto {
                path: root.to_string_lossy().into_owned(),
                name: "media".to_string(),
                content_type,
                ..LibraryScanDirectoryDto::default()
            }],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        })
    }

    #[tokio::test]
    async fn failed_root_discovery_keeps_entries_and_successful_listing_still_prunes() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let subdir = media_root.path().join("sub");
        tokio::fs::create_dir_all(&subdir).await.unwrap();
        tokio::fs::write(subdir.join("Some Movie.mkv"), b"fake video").await.unwrap();
        tokio::fs::write(subdir.join("Some Song.mp3"), b"fake audio").await.unwrap();
        let processor = |root: &Path| {
            LibraryProcessor::new(
                extension_config(root, &["mkv"], &["mp3"]),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let first = processor(media_root.path());
        let result = first.scan(false).await.expect("initial scan");
        assert_eq!((result.files_added, result.files_removed), (2, 0));
        assert_eq!(catalog_kinds_of(&first.get_all_entries().await.unwrap()), vec!["movie", "music"]);

        // The whole scan root is gone: discovery fails, so the root is
        // frozen in this scan and the absence is not read as deleted
        // files. The scan reports the failure as an error.
        tokio::fs::remove_dir_all(media_root.path()).await.unwrap();
        let missing = processor(media_root.path());
        let result = missing.scan(false).await.expect("missing-root scan");
        assert_eq!((result.files_scanned, result.files_removed, result.errors), (0, 0, 1));
        assert_eq!(catalog_kinds_of(&missing.get_all_entries().await.unwrap()), vec!["movie", "music"]);

        // A successful empty listing still prunes the absent files.
        tokio::fs::create_dir_all(media_root.path()).await.unwrap();
        let empty = processor(media_root.path());
        let result = empty.scan(false).await.expect("empty-root scan");
        assert_eq!((result.files_scanned, result.files_removed, result.errors), (0, 2, 0));
        assert!(empty.get_all_entries().await.unwrap().is_empty());
    }

    /// A failed Recording root below an ordinary root reports an error
    /// but does not freeze the ordinary root, so a deleted ordinary
    /// file still prunes in the same scan.
    #[tokio::test]
    async fn failed_recording_root_does_not_freeze_ordinary_root() {
        let storage = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let media = base.path().join("media");
        let dvr = media.join("dvr");
        tokio::fs::create_dir_all(&dvr).await.unwrap();
        let movie = media.join("Some Movie.mkv");
        tokio::fs::write(&movie, b"fake video").await.unwrap();
        let make = || {
            LibraryProcessor::new(
                LibraryConfig::from(&LibraryConfigDto {
                    enabled: true,
                    supported_vod_extensions: vec!["mkv".to_string()],
                    supported_audio_extensions: vec!["mp3".to_string()],
                    scan_directories: vec![
                        LibraryScanDirectoryDto {
                            path: media.to_string_lossy().into_owned(),
                            name: "media".to_string(),
                            content_type: LibraryContentType::Auto,
                            ..LibraryScanDirectoryDto::default()
                        },
                        LibraryScanDirectoryDto {
                            path: dvr.to_string_lossy().into_owned(),
                            name: "dvr".to_string(),
                            content_type: LibraryContentType::Recording,
                            ..LibraryScanDirectoryDto::default()
                        },
                    ],
                    metadata: shared::model::LibraryMetadataConfigDto {
                        fallback_to_filename: true,
                        ..Default::default()
                    },
                    ..LibraryConfigDto::default()
                }),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let first = make();
        assert_eq!(first.scan(false).await.expect("initial scan").files_added, 1);

        tokio::fs::remove_file(&movie).await.unwrap();
        tokio::fs::remove_dir_all(&dvr).await.unwrap();
        let result = make().scan(false).await.expect("scan with failed recording root");
        assert_eq!((result.files_removed, result.errors), (1, 1));
        assert!(make().get_all_entries().await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_listing_freezes_root_removals_until_next_clean_scan() {
        use std::os::unix::fs::PermissionsExt;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let good = media_root.path().join("good");
        let bad = media_root.path().join("bad");
        tokio::fs::create_dir_all(&good).await.unwrap();
        tokio::fs::create_dir_all(&bad).await.unwrap();
        let movie_a = good.join("A Movie.mkv");
        tokio::fs::write(&movie_a, b"fake video").await.unwrap();
        tokio::fs::write(bad.join("Some Song.mp3"), b"fake audio").await.unwrap();
        let make = || {
            LibraryProcessor::new(
                extension_config(media_root.path(), &["mkv"], &["mp3"]),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let first = make();
        assert_eq!(first.scan(false).await.expect("initial scan").files_added, 2);
        let initial = first.get_all_entries().await.unwrap();
        let uuid_a = initial
            .iter()
            .find(|entry| entry.file_path == movie_a.to_string_lossy().into_owned())
            .expect("movie A row")
            .uuid
            .clone();

        // A is deleted in a listable subdirectory and C is new there,
        // while the bad subdirectory cannot be listed. The failed
        // listing freezes the whole root: A stays, C is added, the
        // scan reports an error.
        tokio::fs::remove_file(&movie_a).await.unwrap();
        tokio::fs::write(good.join("C Song.mp3"), b"fake audio c").await.unwrap();
        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).await.unwrap();
        if std::fs::read_dir(&bad).is_ok() {
            // Permitted to read anyway (for example as root): nothing to prove.
            tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
            return;
        }
        let frozen = make();
        let result = frozen.scan(false).await.expect("scan with failed listing");
        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
        assert_eq!((result.files_added, result.files_removed), (1, 0));
        assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
        let entries = frozen.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music", "music"]);
        assert_eq!(
            entries
                .iter()
                .find(|entry| entry.file_path == movie_a.to_string_lossy().into_owned())
                .map(|e| e.uuid.clone()),
            Some(uuid_a.clone()),
            "the deleted file row stays untouched under the freeze"
        );
        assert_eq!(entries.iter().filter(|entry| entry.file_path.contains("C Song")).count(), 1);

        // The next clean scan applies the removal of A.
        let clean = make();
        let result = clean.scan(false).await.expect("clean scan");
        assert_eq!((result.files_added, result.files_removed, result.errors), (0, 1, 0));
        let entries = clean.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"]);
        assert!(entries.iter().all(|entry| entry.uuid != uuid_a));
    }

    #[tokio::test]
    async fn extension_reclassification_rebuilds_an_unchanged_movie_entry() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        // mp4 starts in the audio list: the file catalogs as music.
        let audio_first = make(&["mkv"], &["mp4"]);
        audio_first.scan(false).await.expect("audio-first scan");
        let initial = audio_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let music_uuid = initial[0].uuid.clone();

        // mp4 moves to the VOD list. The fingerprint change marks
        // the root for reclassification: the unchanged file skips
        // the shortcut and its music row re-derives in place as a
        // movie under the same uuid, with no leftover row.
        let video_now = make(&["mp4", "mkv"], &["mp3"]);
        let result = video_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
        let entries = video_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].uuid, music_uuid);
        let MediaMetadata::Movie(movie) = &entries[0].metadata else { panic!("expected movie entry") };
        assert_eq!(movie.title, "Clip");
        let movie_uuid = entries[0].uuid.clone();
        let root_key = media_root.path().to_string_lossy().into_owned();
        assert_eq!(
            video_now.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&video_now.config, &video_now.config.scan_directories[0])),
            "a complete reclassification scan stores the new fingerprint"
        );

        // A second scan with unchanged config takes the fast path: no
        // rebuild, no rewrite, same uuid.
        let again = make(&["mp4", "mkv"], &["mp3"]);
        let result = again.scan(false).await.expect("unchanged-config scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
        let entries = again.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].uuid, movie_uuid);
    }

    #[tokio::test]
    async fn extension_reclassification_rebuilds_an_unchanged_series_entry() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let episode_path = media_root.path().join("Show.S01E01.mkv");
        tokio::fs::write(&episode_path, b"fake episode").await.unwrap();
        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let audio_first = make(&["mp4"], &["mkv"]);
        audio_first.scan(false).await.expect("audio-first scan");
        assert_eq!(catalog_kinds_of(&audio_first.get_all_entries().await.unwrap()), vec!["music"]);

        let video_now = make(&["mkv"], &["mp3"]);
        let result = video_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
        let entries = video_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
        let episodes = series.episodes.as_ref().expect("series episodes");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].file_path, episode_path.to_string_lossy().into_owned());

        // Unchanged config again: the fast path, no rebuild.
        let again = make(&["mkv"], &["mp3"]);
        let result = again.scan(false).await.expect("unchanged-config scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));
        assert_eq!(catalog_kinds_of(&again.get_all_entries().await.unwrap()), vec!["series"]);
    }

    #[tokio::test]
    async fn extension_reclassification_of_two_episodes_removes_both_music_rows() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first_path = media_root.path().join("Show.S01E01.mkv");
        let second_path = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first_path, b"fake episode one").await.unwrap();
        tokio::fs::write(&second_path, b"fake episode two").await.unwrap();
        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        // Both episodes catalog as per-file music rows first.
        let audio_first = make(&["mp4"], &["mkv"]);
        audio_first.scan(false).await.expect("audio-first scan");
        assert_eq!(catalog_kinds_of(&audio_first.get_all_entries().await.unwrap()), vec!["music", "music"]);

        // The reclassification catalogs the episodes as one series
        // row; the reconcile step removes both per-file music rows
        // after the series row stands written.
        let video_now = make(&["mkv"], &["mp3"]);
        let result = video_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
        let entries = video_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
        let episodes = series.episodes.as_ref().expect("series episodes");
        assert_eq!(episodes.len(), 2);
        let mut episode_paths: Vec<String> = episodes.iter().map(|episode| episode.file_path.clone()).collect();
        episode_paths.sort();
        let mut expected = vec![first_path.to_string_lossy().into_owned(), second_path.to_string_lossy().into_owned()];
        expected.sort();
        assert_eq!(episode_paths, expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_listing_freezes_series_row_until_clean_scan() {
        use std::os::unix::fs::PermissionsExt;
        let storage = tempfile::tempdir().unwrap();
        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();
        let episode_a = root_a.path().join("Show.S01E01.mkv");
        let episode_b = root_b.path().join("Show.S01E02.mkv");
        tokio::fs::write(&episode_a, b"fake episode one").await.unwrap();
        tokio::fs::write(&episode_b, b"fake episode two").await.unwrap();
        let make = || {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: [root_a.path(), root_b.path()]
                    .iter()
                    .map(|root| LibraryScanDirectoryDto {
                        path: root.to_string_lossy().into_owned(),
                        name: root.to_string_lossy().into_owned(),
                        content_type: LibraryContentType::Auto,
                        ..LibraryScanDirectoryDto::default()
                    })
                    .collect(),
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let first = make();
        assert_eq!(first.scan(false).await.expect("initial scan").files_added, 1);
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();
        let MediaMetadata::Series(initial_series) = &initial[0].metadata else { panic!("expected series") };
        let initial_episodes = initial_series.episodes.as_ref().expect("initial episodes");
        assert_eq!(initial_episodes.len(), 2);
        let initial_size_a = initial_episodes
            .iter()
            .find(|episode| episode.file_path == episode_a.to_string_lossy().into_owned())
            .expect("episode A row")
            .file_size;
        assert_eq!(initial_size_a, 16);

        // A changes while B cannot be listed. Root B is frozen, so
        // the series row stays exactly as stored: no rebuild with the
        // new A size, no retained-episode merge.
        tokio::fs::write(&episode_a, b"fake episode one, changed and longer").await.unwrap();
        tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o000)).await.unwrap();
        if std::fs::read_dir(root_b.path()).is_ok() {
            // Permitted to read anyway (for example as root): nothing to prove.
            tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o755)).await.unwrap();
            return;
        }
        let frozen = make();
        let result = frozen.scan(false).await.expect("scan with failed B listing");
        tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o755)).await.unwrap();
        assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
        assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));

        let entries = frozen.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(entries[0].uuid, series_uuid);
        let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
        let episodes = series.episodes.as_ref().expect("series episodes");
        assert_eq!(episodes.len(), 2, "both episodes stay as stored under the freeze");
        assert_eq!(
            episodes
                .iter()
                .find(|episode| episode.file_path == episode_a.to_string_lossy().into_owned())
                .map(|e| e.file_size),
            Some(initial_size_a),
            "the changed episode is not written while the series is frozen"
        );

        // The next clean scan applies the change to A.
        let clean = make();
        let result = clean.scan(false).await.expect("clean scan");
        assert_eq!((result.files_updated, result.errors), (1, 0));
        let entries = clean.get_all_entries().await.unwrap();
        assert_eq!(entries[0].uuid, series_uuid);
        let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
        let episodes = series.episodes.as_ref().expect("series episodes");
        assert_eq!(episodes.len(), 2);
        assert_eq!(
            episodes
                .iter()
                .find(|episode| episode.file_path == episode_a.to_string_lossy().into_owned())
                .map(|e| e.file_size),
            Some(36)
        );
    }

    #[tokio::test]
    async fn extension_reclassification_rebuilds_an_unchanged_music_entry() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Song.mkv"), b"fake song").await.unwrap();
        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let video_first = make(&["mkv"], &["mp3"]);
        video_first.scan(false).await.expect("video-first scan");
        assert_eq!(catalog_kinds_of(&video_first.get_all_entries().await.unwrap()), vec!["movie"]);

        let audio_now = make(&["mp4"], &["mkv"]);
        let result = audio_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
        assert_eq!(catalog_kinds_of(&audio_now.get_all_entries().await.unwrap()), vec!["music"]);

        // Unchanged config again: no rebuild. The fake track only
        // rebuilds when its probe stays incomplete (ffprobe present).
        let can_probe = FfmpegExecutor::new().check_ffprobe_availability().await;
        let again = make(&["mp4"], &["mkv"]);
        let result = again.scan(false).await.expect("unchanged-config scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, usize::from(can_probe), 0));
        assert_eq!(catalog_kinds_of(&again.get_all_entries().await.unwrap()), vec!["music"]);
    }

    #[tokio::test]
    async fn music_naming_pattern_edit_does_not_reclassify_video_on_a_video_only_scan() {
        use shared::model::InputType;
        use std::sync::Arc;
        use tuliprox_core::model::ConfigInput;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
        let root_path = media_root.path().to_string_lossy().into_owned();
        let make = |pattern: &str, video_only: bool| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: vec![LibraryScanDirectoryDto {
                    path: root_path.clone(),
                    name: "media".to_string(),
                    content_type: LibraryContentType::Auto,
                    name_pattern: pattern.to_string(),
                    ..LibraryScanDirectoryDto::default()
                }],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            let mut processor =
                LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
            if video_only {
                let input = Arc::new(ConfigInput {
                    name: Arc::from("video"),
                    input_type: InputType::Library,
                    enabled: true,
                    ..ConfigInput::default()
                });
                processor = processor.with_scan_inputs(&[input]);
            }
            processor
        };

        // A both-kinds scan stores the classification fingerprint.
        let first = make("", false);
        let result = first.scan(false).await.expect("first scan");
        assert_eq!((result.files_added, result.files_updated, result.errors), (1, 0, 0));

        // A music naming pattern edit must not reprocess the movie on
        // video-only scans, however often they repeat while the music
        // side stays unconsumed and the fingerprint cannot advance.
        for _ in 0..2 {
            let renamed = make("{artist}/{title}", true);
            let result = renamed.scan(false).await.expect("pattern-only edit video-only scan");
            assert_eq!(
                (result.files_added, result.files_updated, result.files_removed, result.errors),
                (0, 0, 0, 0),
                "a music naming pattern edit must not reprocess unchanged movies on a video-only scan"
            );
        }
        assert_eq!(catalog_kinds_of(&make("{artist}/{title}", true).get_all_entries().await.unwrap()), vec!["movie"]);
    }

    #[tokio::test]
    async fn disabling_the_winning_root_rederives_unchanged_tracks() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let album_dir = media_root.path().join("Album");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        let track_path = album_dir.join("Song.wav");
        let rendered = std::process::Command::new("ffmpeg")
            .args(["-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=1", "-c:a", "pcm_s16le"])
            .arg(&track_path)
            .output();
        let rendered = match rendered {
            Ok(output) if output.status.success() && track_path.exists() => output,
            _ => return,
        };
        let _ = rendered;
        let root_path = media_root.path().to_string_lossy().into_owned();
        let album_root = album_dir.to_string_lossy().into_owned();
        let make = |deep_enabled: bool| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["wav".to_string()],
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: root_path.clone(),
                        name: "shallow".to_string(),
                        content_type: LibraryContentType::Music,
                        enabled: true,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: album_root.clone(),
                        name: "deep".to_string(),
                        content_type: LibraryContentType::Music,
                        enabled: deep_enabled,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };
        let music_album = |entries: &[MetadataCacheEntry]| -> String {
            entries
                .iter()
                .find_map(|entry| match &entry.metadata {
                    MediaMetadata::Music(music) => Some(music.album.clone()),
                    _ => None,
                })
                .expect("music entry")
        };

        let both = make(true);
        let result = both.scan(false).await.expect("both roots scan");
        assert_eq!((result.files_added, result.errors), (1, 0));
        assert_eq!(music_album(&both.get_all_entries().await.unwrap()), crate::library::UNKNOWN_ALBUM);

        let shallow_only = make(false);
        let result = shallow_only.scan(false).await.expect("deep root disabled scan");
        assert_eq!(result.errors, 0);
        assert_eq!(
            music_album(&shallow_only.get_all_entries().await.unwrap()),
            "Album",
            "the track must re-derive from the root that now wins"
        );
    }

    #[tokio::test]
    async fn movie_failure_keeps_only_the_movie_root_fingerprint() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Song.mp3"), b"fake audio").await.unwrap();
        tokio::fs::write(media_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
        let root_path = media_root.path().to_string_lossy().into_owned();
        let make = |audio: &[&str], fallback: bool| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: root_path.clone(),
                        name: "music".to_string(),
                        content_type: LibraryContentType::Music,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: root_path.clone(),
                        name: "movie".to_string(),
                        content_type: LibraryContentType::Movie,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto {
                    fallback_to_filename: fallback,
                    ..Default::default()
                },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let first = make(&["mp3"], true);
        let initial_result = first.scan(false).await.expect("first scan");
        assert_eq!(initial_result.errors, 0);
        assert_eq!(catalog_kinds_of(&first.get_all_entries().await.unwrap()), vec!["movie", "music"]);
        let before = first.storage.load_scan_fingerprints().await;
        let music_key = fingerprint_key(&root_path, "music");
        let movie_key = fingerprint_key(&root_path, "movie");
        assert!(before.contains_key(&music_key), "music fingerprint stored: {before:?}");
        assert!(before.contains_key(&movie_key), "movie fingerprint stored: {before:?}");

        // The audio list changes, and a new video cannot resolve its
        // metadata without the filename fallback. The scanner never
        // offers the video to the music directory, so only the movie
        // root stays incomplete.
        tokio::fs::write(media_root.path().join("New Clip.mkv"), b"fake new clip").await.unwrap();
        let second = make(&["mp3", "flac"], false);
        let result = second.scan(false).await.expect("second scan");
        assert!(result.errors >= 1, "the new video fails metadata resolution: {result:?}");
        assert_eq!(catalog_kinds_of(&second.get_all_entries().await.unwrap()), vec!["movie", "music"]);
        let after = second.storage.load_scan_fingerprints().await;
        assert_eq!(
            after.get(&music_key),
            Some(&classification_fingerprint(&second.config, &second.config.scan_directories[0])),
            "the music root fingerprint advances despite the movie failure"
        );
        assert_ne!(after.get(&music_key), before.get(&music_key));
        assert_eq!(after.get(&movie_key), before.get(&movie_key), "the movie root fingerprint stays");
    }

    #[tokio::test]
    async fn failed_movie_over_series_keeps_every_series_root_fingerprint() {
        let storage = tempfile::tempdir().unwrap();
        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();
        let episode_a = root_a.path().join("Show.S01E01.mkv");
        let episode_b = root_b.path().join("Show.S01E02.mkv");
        tokio::fs::write(&episode_a, b"fake episode one").await.unwrap();
        tokio::fs::write(&episode_b, b"fake episode two").await.unwrap();
        let key_a = root_a.path().to_string_lossy().into_owned();
        let key_b = root_b.path().to_string_lossy().into_owned();
        let make = |audio: &[&str], a_type: LibraryContentType, fallback: bool| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: key_a.clone(),
                        name: "a".to_string(),
                        content_type: a_type,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: key_b.clone(),
                        name: "b".to_string(),
                        content_type: LibraryContentType::Auto,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto {
                    fallback_to_filename: fallback,
                    ..Default::default()
                },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let first = make(&["mp3"], LibraryContentType::Auto, true);
        assert_eq!(first.scan(false).await.expect("initial scan").errors, 0);
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let mut both = vec![episode_a.to_string_lossy().into_owned(), episode_b.to_string_lossy().into_owned()];
        both.sort();
        assert_eq!(series_episode_paths(&initial[0]), both);
        let before_a = classification_fingerprint(&first.config, &first.config.scan_directories[0]);
        let before_b = classification_fingerprint(&first.config, &first.config.scan_directories[1]);
        let before = first.storage.load_scan_fingerprints().await;
        assert_eq!(before.get(&key_a), Some(&before_a));
        assert_eq!(before.get(&key_b), Some(&before_b));

        // Episode B leaves the disk and root A becomes a movie root.
        // The audio list change moves every fingerprint, and movie
        // resolution fails without the filename fallback, so the
        // series row stays unresolved in both roots.
        tokio::fs::remove_file(&episode_b).await.unwrap();
        let second = make(&["mp3", "flac"], LibraryContentType::Movie, false);
        let result = second.scan(false).await.expect("failed movie scan");
        assert!(result.errors >= 1, "movie resolution fails: {result:?}");
        let entries = second.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(series_episode_paths(&entries[0]), both);
        let after = second.storage.load_scan_fingerprints().await;
        assert_eq!(after.get(&key_a), Some(&before_a), "root A keeps its old fingerprint");
        assert_eq!(after.get(&key_b), Some(&before_b), "root B keeps its old fingerprint");
        assert_ne!(
            after.get(&key_b),
            Some(&classification_fingerprint(&second.config, &second.config.scan_directories[1])),
            "root B does not advance to the new fingerprint"
        );
    }

    #[test]
    fn classification_fingerprint_includes_name_pattern() {
        let make_config = |pattern: &str| {
            LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                scan_directories: vec![LibraryScanDirectoryDto {
                    path: "/music".to_string(),
                    name: "music".to_string(),
                    name_pattern: pattern.to_string(),
                    ..LibraryScanDirectoryDto::default()
                }],
                ..LibraryConfigDto::default()
            })
        };
        let empty_config = make_config("");
        let empty = classification_fingerprint(&empty_config, &empty_config.scan_directories[0]);
        let patterned_config = make_config("{artist}/{title}");
        let patterned = classification_fingerprint(&patterned_config, &patterned_config.scan_directories[0]);
        assert_ne!(patterned, empty, "a name_pattern change must change the classification fingerprint");
        let padded_config = make_config("  {artist}/{title}  ");
        assert_eq!(
            classification_fingerprint(&padded_config, &padded_config.scan_directories[0]),
            patterned,
            "surrounding whitespace in name_pattern does not change the fingerprint"
        );
    }

    #[test]
    fn explicit_album_artist_list_wins_over_scalar_for_the_primary_credit() {
        let tags = MusicTags {
            artist: Some("Track Artist".to_string()),
            album_artist: Some("Scalar Album Artist".to_string()),
            album_artists: vec!["List Album Artist".to_string(), "Second Album Artist".to_string()],
            album_artist_explicit: true,
            album_artists_explicit: true,
            ..MusicTags::default()
        };
        let derived = DerivedMusicNames {
            artist: "Derived Artist".to_string(),
            album_artist: Some("Derived Album Artist".to_string()),
            album: "Derived Album".to_string(),
            title: "Derived Title".to_string(),
            track: None,
            disc: None,
            year: None,
        };
        let (_display_artist, album_artist, _artists, album_artists, _used_derived, _artist_tagged, _album_tagged) =
            LibraryProcessor::resolve_music_artists(Some(&tags), &derived);
        assert_eq!(album_artists, vec!["List Album Artist".to_string(), "Second Album Artist".to_string()]);
        assert_eq!(album_artist, "List Album Artist");
        assert_eq!(album_artist, album_artists[0]);
    }

    #[tokio::test]
    async fn failed_new_movie_lets_unrelated_root_advance() {
        let storage = tempfile::tempdir().unwrap();
        let movie_root = tempfile::tempdir().unwrap();
        let other_root = tempfile::tempdir().unwrap();
        tokio::fs::write(movie_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
        tokio::fs::write(other_root.path().join("Song.mp3"), b"fake audio").await.unwrap();
        let movie_key = movie_root.path().to_string_lossy().into_owned();
        let other_key = other_root.path().to_string_lossy().into_owned();
        let make = |audio: &[&str], fallback: bool| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: movie_key.clone(),
                        name: "movie".to_string(),
                        content_type: LibraryContentType::Movie,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: other_key.clone(),
                        name: "other".to_string(),
                        content_type: LibraryContentType::Auto,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto {
                    fallback_to_filename: fallback,
                    ..Default::default()
                },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let first = make(&["mp3"], true);
        assert_eq!(first.scan(false).await.expect("initial scan").errors, 0);
        assert_eq!(catalog_kinds_of(&first.get_all_entries().await.unwrap()), vec!["movie", "music"]);
        let before_movie = classification_fingerprint(&first.config, &first.config.scan_directories[0]);
        let before_other = classification_fingerprint(&first.config, &first.config.scan_directories[1]);
        let before = first.storage.load_scan_fingerprints().await;
        assert_eq!(before.get(&movie_key), Some(&before_movie));
        assert_eq!(before.get(&other_key), Some(&before_other));

        // The audio list changes and a new video with no stored
        // owner fails resolution. Only the movie root stays
        // incomplete, so the unrelated root advances.
        tokio::fs::write(movie_root.path().join("New Clip.mkv"), b"fake new clip").await.unwrap();
        let second = make(&["mp3", "flac"], false);
        let result = second.scan(false).await.expect("failed movie scan");
        assert!(result.errors >= 1, "movie resolution fails: {result:?}");
        assert_eq!(catalog_kinds_of(&second.get_all_entries().await.unwrap()), vec!["movie", "music"]);
        let after = second.storage.load_scan_fingerprints().await;
        assert_eq!(after.get(&movie_key), Some(&before_movie), "the movie root fingerprint stays");
        assert_eq!(
            after.get(&other_key),
            Some(&classification_fingerprint(&second.config, &second.config.scan_directories[1])),
            "the unrelated root fingerprint advances"
        );
        assert_ne!(after.get(&other_key), Some(&before_other));
    }

    #[tokio::test]
    async fn kind_change_to_music_with_video_unconsumed_keeps_movie_row() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Song.mkv"), b"fake song").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], consumption: Option<DirectoryConsumption>| {
            let processor = LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            );
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };

        // mkv starts in the video list: the file catalogs as a movie.
        let video_first = make(&["mkv"], &["mp3"], None);
        video_first.scan(false).await.expect("video-first scan");
        let initial = video_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
        let movie_uuid = initial[0].uuid.clone();
        let old_fingerprints = video_first.storage.load_scan_fingerprints().await;
        assert!(old_fingerprints.contains_key(&root_key));

        // mkv moves to the audio list, but only music is consumed in
        // this scan: the replacement track writes under a new uuid
        // and the movie row and the old fingerprint stay intact.
        let music_only = make(&["mp4"], &["mkv"], Some(DirectoryConsumption { video: false, music: true }));
        let result = music_only.scan(false).await.expect("music-only scan");
        assert_eq!(result.errors, 0);
        let entries = music_only.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
        let movie = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Movie(_))).expect("movie row");
        assert_eq!(movie.uuid, movie_uuid);
        let track_uuid = entries
            .iter()
            .find(|entry| matches!(entry.metadata, MediaMetadata::Music(_)))
            .expect("track row")
            .uuid
            .clone();
        assert_ne!(track_uuid, movie_uuid);
        assert_eq!(music_only.storage.load_scan_fingerprints().await, old_fingerprints);

        // With both kinds consumed the stale movie row leaves, the
        // track row continues under its uuid, and the new
        // fingerprint is stored.
        let both = make(&["mp4"], &["mkv"], None);
        let result = both.scan(false).await.expect("both-kinds scan");
        assert_eq!(result.errors, 0);
        let entries = both.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
        assert_eq!(entries[0].uuid, track_uuid);
        assert_eq!(
            both.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&both.config, &both.config.scan_directories[0]))
        );
    }

    #[tokio::test]
    async fn kind_change_to_movie_with_music_unconsumed_keeps_music_row() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], consumption: Option<DirectoryConsumption>| {
            let processor = LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            );
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };

        // mp4 starts in the audio list: the file catalogs as music.
        let audio_first = make(&["mkv"], &["mp4"], None);
        audio_first.scan(false).await.expect("audio-first scan");
        let initial = audio_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let music_uuid = initial[0].uuid.clone();
        let old_fingerprints = audio_first.storage.load_scan_fingerprints().await;
        assert!(old_fingerprints.contains_key(&root_key));

        // mp4 moves to the video list, but only video is consumed in
        // this scan: the replacement movie writes under a new uuid
        // and the music row and the old fingerprint stay intact.
        let video_only = make(&["mp4", "mkv"], &["mp3"], Some(DirectoryConsumption { video: true, music: false }));
        let result = video_only.scan(false).await.expect("video-only scan");
        assert_eq!(result.errors, 0);
        let entries = video_only.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
        let music = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("music row");
        assert_eq!(music.uuid, music_uuid);
        let movie_uuid = entries
            .iter()
            .find(|entry| matches!(entry.metadata, MediaMetadata::Movie(_)))
            .expect("movie row")
            .uuid
            .clone();
        assert_ne!(movie_uuid, music_uuid);
        // The combined fingerprint stays pending for the unconsumed
        // music side; the video fingerprint advances with the
        // completed video side.
        let after_video_only = video_only.storage.load_scan_fingerprints().await;
        assert_eq!(after_video_only.get(&root_key), old_fingerprints.get(&root_key));
        assert_eq!(
            after_video_only.get(&fingerprint_video_key(&root_key, "media")),
            Some(&video_classification_fingerprint(&video_only.config, &video_only.config.scan_directories[0]))
        );

        // With both kinds consumed the stale music row leaves, the
        // movie row continues under its uuid, and the new
        // fingerprint is stored.
        let both = make(&["mp4", "mkv"], &["mp3"], None);
        let result = both.scan(false).await.expect("both-kinds scan");
        assert_eq!(result.errors, 0);
        let entries = both.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].uuid, movie_uuid);
        assert_eq!(
            both.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&both.config, &both.config.scan_directories[0]))
        );
    }

    #[tokio::test]
    async fn video_fingerprint_advances_when_only_video_is_consumed() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let video_key = fingerprint_video_key(&root_key, "media");
        let make = |vod: &[&str], consumption: Option<DirectoryConsumption>| {
            let processor = LibraryProcessor::new(
                extension_config(media_root.path(), vod, &["mp3"]),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            );
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };

        let first = make(&["mkv"], None);
        let result = first.scan(false).await.expect("initial scan");
        assert_eq!(result.errors, 0);
        assert_eq!(catalog_kinds_of(&first.get_all_entries().await.unwrap()), vec!["movie"]);
        let old_video = video_classification_fingerprint(&first.config, &first.config.scan_directories[0]);
        assert_eq!(first.storage.load_scan_fingerprints().await.get(&video_key), Some(&old_video));

        // A video-affecting change reclassifies once under video-only
        // consumption. The video fingerprint must advance with that
        // scan even though no music input consumes the directory.
        let video_only = make(&["mkv", "avi"], Some(DirectoryConsumption { video: true, music: false }));
        let new_video = video_classification_fingerprint(&video_only.config, &video_only.config.scan_directories[0]);
        assert_ne!(new_video, old_video);
        let result = video_only.scan(false).await.expect("video-only scan");
        assert_eq!(result.errors, 0);
        assert_eq!(catalog_kinds_of(&video_only.get_all_entries().await.unwrap()), vec!["movie"]);
        assert_eq!(
            video_only.storage.load_scan_fingerprints().await.get(&video_key),
            Some(&new_video),
            "the video fingerprint advances on video completion without music consumption"
        );
    }

    #[tokio::test]
    async fn movie_row_becomes_track_when_root_switches_to_music() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Song.mkv"), b"fake song").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
            LibraryProcessor::new(
                typed_config(media_root.path(), vod, audio, content_type),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let movie_first = make(&["mkv"], &["mp3"], LibraryContentType::Movie);
        movie_first.scan(false).await.expect("movie-first scan");
        let initial = movie_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
        let movie_uuid = initial[0].uuid.clone();
        assert!(movie_first.storage.load_scan_fingerprints().await.contains_key(&root_key));

        // The root switches to music and mkv moves to the audio
        // list: the root excludes video, so the movie row is not
        // protected. The track replaces it under the same uuid and
        // the new fingerprint is stored.
        let music_now = make(&["mp4"], &["mkv"], LibraryContentType::Music);
        let result = music_now.scan(false).await.expect("music-root scan");
        assert_eq!(result.errors, 0);
        let entries = music_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
        assert_eq!(entries[0].uuid, movie_uuid);
        assert_eq!(
            music_now.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&music_now.config, &music_now.config.scan_directories[0]))
        );
        let status = music_now.catalog_status().await.unwrap();
        assert_eq!((status.movies, status.total_items), (0, 1));
    }

    #[tokio::test]
    async fn music_row_becomes_movie_when_root_switches_to_movie() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
            LibraryProcessor::new(
                typed_config(media_root.path(), vod, audio, content_type),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let music_first = make(&["mkv"], &["mp4"], LibraryContentType::Music);
        music_first.scan(false).await.expect("music-first scan");
        let initial = music_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let music_uuid = initial[0].uuid.clone();
        assert!(music_first.storage.load_scan_fingerprints().await.contains_key(&root_key));

        // The root switches to movie and mp4 moves to the video
        // list: the root excludes music, so the music row is not
        // protected. The movie replaces it under the same uuid and
        // the new fingerprint is stored.
        let movie_now = make(&["mp4", "mkv"], &["mp3"], LibraryContentType::Movie);
        let result = movie_now.scan(false).await.expect("movie-root scan");
        assert_eq!(result.errors, 0);
        let entries = movie_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].uuid, music_uuid);
        assert_eq!(
            movie_now.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&movie_now.config, &movie_now.config.scan_directories[0]))
        );
    }

    #[tokio::test]
    async fn music_thumbnail_does_not_carry_to_movie_on_reclassification() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
        let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
            LibraryProcessor::new(
                typed_config(media_root.path(), vod, audio, content_type),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let music_first = make(&["mkv"], &["mp4"], LibraryContentType::Music);
        music_first.scan(false).await.expect("music-first scan");
        let initial = music_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let mut stamped = initial[0].clone();
        stamped.thumbnail_hash = Some("album-cover-hash".to_string());
        stamped.thumbnail_mtime = Some(7);
        music_first.storage.store(&stamped).await.unwrap();

        let movie_now = make(&["mp4", "mkv"], &["mp3"], LibraryContentType::Movie);
        let result = movie_now.scan(false).await.expect("movie-root scan");
        assert_eq!(result.errors, 0);
        let entries = movie_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].thumbnail_hash, None);
        assert_eq!(entries[0].thumbnail_mtime, None);
    }

    #[tokio::test]
    async fn music_rows_become_series_when_root_switches_to_series() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
            LibraryProcessor::new(
                typed_config(media_root.path(), vod, audio, content_type),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let music_first = make(&["mp4"], &["mkv"], LibraryContentType::Music);
        music_first.scan(false).await.expect("music-first scan");
        let initial = music_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music", "music"]);
        let mut music_uuids: Vec<String> = initial.iter().map(|entry| entry.uuid.clone()).collect();
        music_uuids.sort();
        assert!(music_first.storage.load_scan_fingerprints().await.contains_key(&root_key));

        // The root switches to series and mkv moves to the video
        // list: the root excludes music, so no music row stays
        // beside the series row and the new fingerprint is stored.
        let series_now = make(&["mkv"], &["mp3"], LibraryContentType::Series);
        let result = series_now.scan(false).await.expect("series-root scan");
        assert_eq!(result.errors, 0);
        let entries = series_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert!(entries.iter().all(|entry| !music_uuids.contains(&entry.uuid)));
        assert_eq!(
            series_episode_paths(&entries[0]),
            vec![first.to_string_lossy().into_owned(), second.to_string_lossy().into_owned()]
        );
        assert_eq!(
            series_now.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&series_now.config, &series_now.config.scan_directories[0]))
        );
    }

    #[tokio::test]
    async fn series_row_becomes_tracks_when_root_switches_to_music() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
            LibraryProcessor::new(
                typed_config(media_root.path(), vod, audio, content_type),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let series_first = make(&["mkv"], &["mp3"], LibraryContentType::Series);
        series_first.scan(false).await.expect("series-first scan");
        let initial = series_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();
        assert!(series_first.storage.load_scan_fingerprints().await.contains_key(&root_key));

        // The root switches to music and mkv moves to the audio
        // list: the root excludes video, so the replaced series
        // row leaves in this scan and the new fingerprint is stored.
        let music_now = make(&["mp4"], &["mkv"], LibraryContentType::Music);
        let result = music_now.scan(false).await.expect("music-root scan");
        assert_eq!(result.errors, 0);
        let entries = music_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"]);
        assert!(entries.iter().all(|entry| entry.uuid != series_uuid));
        assert_eq!(
            music_now.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&music_now.config, &music_now.config.scan_directories[0]))
        );
        let status = music_now.catalog_status().await.unwrap();
        assert_eq!((status.series, status.episodes, status.total_items), (0, 0, 2));
    }

    #[tokio::test]
    async fn disabled_sibling_does_not_reclassify_enabled_directory_repeatedly() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("MovieOne.mkv"), b"fake movie one").await.unwrap();
        tokio::fs::write(media_root.path().join("MovieTwo.mkv"), b"fake movie two").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |music_enabled: bool, music_type: LibraryContentType| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: root_key.clone(),
                        name: "music".to_string(),
                        content_type: music_type,
                        enabled: music_enabled,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: root_key.clone(),
                        name: "movies".to_string(),
                        content_type: LibraryContentType::Movie,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let baseline = make(true, LibraryContentType::Music);
        baseline.scan(false).await.expect("baseline scan");
        let initial = baseline.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie", "movie"]);

        // Music is disabled and its content type changed. The movie
        // rows did not change, so they stay incremental in this scan
        // and in the next one.
        let changed_while_disabled = make(false, LibraryContentType::Auto);
        let result = changed_while_disabled.scan(false).await.expect("disabled sibling scan");
        assert_eq!((result.files_added, result.files_updated), (0, 0));
        let again = make(false, LibraryContentType::Auto);
        let result = again.scan(false).await.expect("second disabled sibling scan");
        assert_eq!((result.files_added, result.files_updated), (0, 0));

        // Re-enabling music still runs its pending reclassification
        // once; the scan after that is incremental again.
        let reenabled = make(true, LibraryContentType::Auto);
        let result = reenabled.scan(false).await.expect("re-enabled scan");
        assert_eq!((result.files_added, result.files_updated), (0, 2));
        let settled = make(true, LibraryContentType::Auto);
        let result = settled.scan(false).await.expect("settled scan");
        assert_eq!((result.files_added, result.files_updated), (0, 0));
    }

    #[tokio::test]
    async fn unconsumed_sibling_does_not_reprocess_a_completed_root_repeatedly() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("MovieOne.mkv"), b"fake movie one").await.unwrap();
        tokio::fs::write(media_root.path().join("MovieTwo.mkv"), b"fake movie two").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], consumption: Option<Vec<DirectoryConsumption>>| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vod.iter().map(|ext| (*ext).to_string()).collect(),
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: root_key.clone(),
                        name: "movies".to_string(),
                        content_type: LibraryContentType::Movie,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: root_key.clone(),
                        name: "series".to_string(),
                        content_type: LibraryContentType::Series,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            let processor =
                LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
            match consumption {
                Some(plan) => processor.with_directory_consumption(plan),
                None => processor,
            }
        };
        let movie_only =
            || Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]);

        let baseline = make(&["mkv"], None);
        let baseline_result = baseline.scan(false).await.expect("baseline scan");
        assert_eq!(baseline_result.errors, 0);
        let initial = baseline.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie", "movie"]);

        // An unused VOD extension changes both fingerprints. Only
        // the Movie root is selected: it reclassifies once and
        // stores its fingerprint, while the Series root stays
        // pending for a later selection.
        let first = make(&["mkv", "avi"], movie_only());
        let result = first.scan(false).await.expect("movie-only reclassify scan");
        assert_eq!((result.files_added, result.files_updated), (0, 2));
        let second = make(&["mkv", "avi"], movie_only());
        let result = second.scan(false).await.expect("second movie-only scan");
        assert_eq!(
            (result.files_added, result.files_updated),
            (0, 0),
            "pending Series sibling must not reprocess completed Movie root"
        );

        // Selecting both roots runs the pending Series
        // reclassification once, then scans stay incremental.
        let both = make(&["mkv", "avi"], None);
        let result = both.scan(false).await.expect("both roots scan");
        assert_eq!((result.files_added, result.files_updated), (0, 2));
        let settled = make(&["mkv", "avi"], None);
        let result = settled.scan(false).await.expect("settled scan");
        assert_eq!((result.files_added, result.files_updated), (0, 0));
    }

    #[tokio::test]
    async fn failed_subdirectory_file_does_not_block_nonrecursive_sibling_fingerprint() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Top.mp3"), b"fake top track").await.unwrap();
        let sub = media_root.path().join("sub");
        tokio::fs::create_dir_all(&sub).await.unwrap();
        tokio::fs::write(sub.join("Clip.mp4"), b"fake clip").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], fallback: bool| {
            let mut config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vod.iter().map(|ext| (*ext).to_string()).collect(),
                supported_audio_extensions: audio.iter().map(|ext| (*ext).to_string()).collect(),
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: root_key.clone(),
                        name: "top".to_string(),
                        content_type: LibraryContentType::Auto,
                        recursive: false,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: root_key.clone(),
                        name: "all".to_string(),
                        content_type: LibraryContentType::Auto,
                        recursive: true,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto {
                    fallback_to_filename: fallback,
                    ..Default::default()
                },
                ..LibraryConfigDto::default()
            });
            config.metadata.fallback_to_filename = fallback;
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let baseline = make(&["mkv"], &["mp3", "mp4"], true);
        let baseline_result = baseline.scan(false).await.expect("baseline scan");
        assert_eq!(baseline_result.errors, 0);
        let initial = baseline.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music", "music"]);
        let old_fingerprints = baseline.storage.load_scan_fingerprints().await;
        let old_all = old_fingerprints
            .get(&fingerprint_key(&root_key, "all"))
            .cloned()
            .expect("baseline stores the recursive fingerprint");
        assert!(old_fingerprints.contains_key(&fingerprint_key(&root_key, "top")), "baseline stores top fingerprint");

        // mp4 moves to the video list and the resolver fails without
        // the filename fallback. Only the recursive directory
        // reaches sub/Clip.mp4, so only it stays incomplete; the
        // non-recursive sibling still stores its new fingerprint.
        let failing = make(&["mkv", "mp4"], &["mp3"], false);
        let result = failing.scan(false).await.expect("scan with failing subdirectory file");
        assert_eq!(result.errors, 1);
        let entries = failing.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"], "the failed clip keeps its music row");
        let stored = failing.storage.load_scan_fingerprints().await;
        let expected_top = classification_fingerprint(&failing.config, &failing.config.scan_directories[0]);
        assert_eq!(
            stored.get(&fingerprint_key(&root_key, "top")),
            Some(&expected_top),
            "non-recursive sibling completes despite the subdirectory failure"
        );
        assert_eq!(
            stored.get(&fingerprint_key(&root_key, "all")),
            Some(&old_all),
            "recursive directory keeps its old fingerprint"
        );
        assert_eq!(
            stored.get(&root_key),
            Some(&combined_fingerprint(&[expected_top, old_all])),
            "combined fingerprint mixes the completed top value with the pending all value"
        );
    }

    #[tokio::test]
    async fn failed_reclassification_keeps_old_kind_sibling_fingerprint_pending() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
        let root_path = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], fallback: bool| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
                supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: root_path.clone(),
                        name: "music".to_string(),
                        content_type: LibraryContentType::Music,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: root_path.clone(),
                        name: "movie".to_string(),
                        content_type: LibraryContentType::Movie,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto {
                    fallback_to_filename: fallback,
                    ..Default::default()
                },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        // mp4 starts in the audio list: the file catalogs as a track
        // under the music directory.
        let first = make(&["mkv"], &["mp4"], true);
        let initial_result = first.scan(false).await.expect("first scan");
        assert_eq!(initial_result.errors, 0);
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let music_uuid = initial[0].uuid.clone();
        let before = first.storage.load_scan_fingerprints().await;
        let music_key = fingerprint_key(&root_path, "music");
        let movie_key = fingerprint_key(&root_path, "movie");
        assert!(before.contains_key(&music_key), "music fingerprint stored: {before:?}");
        assert!(before.contains_key(&movie_key), "movie fingerprint stored: {before:?}");

        // mp4 moves to the video list and the movie cannot resolve
        // without the filename fallback. The failed replacement
        // leaves the old music row unresolved, so the music
        // directory keeps its fingerprint pending as well.
        let failing = make(&["mkv", "mp4"], &["mp3"], false);
        let result = failing.scan(false).await.expect("scan with failing replacement");
        assert!(result.errors >= 1, "the replacement fails metadata resolution: {result:?}");
        let entries = failing.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"], "the old music row survives the failed replacement");
        assert_eq!(entries[0].uuid, music_uuid);
        let after = failing.storage.load_scan_fingerprints().await;
        assert_eq!(after.get(&music_key), before.get(&music_key), "the music root fingerprint stays pending");
        assert_eq!(after.get(&movie_key), before.get(&movie_key), "the movie root fingerprint stays pending");

        // With the fallback back, the retry replaces the music row
        // under the same uuid and both fingerprints advance.
        let retry = make(&["mkv", "mp4"], &["mp3"], true);
        let result = retry.scan(false).await.expect("retry scan");
        assert_eq!(result.errors, 0);
        let entries = retry.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].uuid, music_uuid);
        let stored = retry.storage.load_scan_fingerprints().await;
        assert_eq!(
            stored.get(&music_key),
            Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[0])),
            "the music root fingerprint advances once the row is replaced"
        );
        assert_eq!(
            stored.get(&movie_key),
            Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[1])),
            "the movie root fingerprint advances once the row is replaced"
        );
    }

    #[tokio::test]
    async fn failed_superseded_delete_after_switch_keeps_fingerprint_pending() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
            LibraryProcessor::new(
                typed_config(media_root.path(), vod, audio, content_type),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        // mkv starts in the audio list under a music directory: both
        // episodes catalog as tracks.
        let music_first = make(&["mp4"], &["mkv"], LibraryContentType::Music);
        music_first.scan(false).await.expect("music-first scan");
        let initial = music_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music", "music"]);
        let blocked_uuid = initial
            .iter()
            .find(|entry| entry.file_path == first.to_string_lossy())
            .expect("first episode track")
            .uuid
            .clone();
        let old_fingerprints = music_first.storage.load_scan_fingerprints().await;
        assert!(old_fingerprints.contains_key(&root_key));

        // The directory switches to series and mkv moves to the
        // video list. The series row writes, but the superseded
        // delete of one music row fails once. The directory no
        // longer accepts music, yet it still covers the unresolved
        // row, so its fingerprint stays pending.
        let failing = make(&["mkv"], &["mp3"], LibraryContentType::Series);
        let attempts = failing.storage.fail_next_delete(&blocked_uuid);
        let result = failing.scan(false).await.expect("scan with a failed superseded delete");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "the superseded delete ran");
        assert_eq!(result.errors, 1, "a failed superseded delete is a scan error");
        let entries = failing.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
        assert_eq!(
            entries.iter().filter(|entry| entry.uuid == blocked_uuid).count(),
            1,
            "the row whose delete failed remains in the catalog"
        );
        assert_eq!(
            failing.storage.load_scan_fingerprints().await,
            old_fingerprints,
            "the fingerprint stays pending while the superseded row is unresolved"
        );

        // The retry scan removes the remaining music row and stores
        // the new fingerprint.
        let retry = make(&["mkv"], &["mp3"], LibraryContentType::Series);
        let result = retry.scan(false).await.expect("retry scan");
        assert_eq!(result.errors, 0);
        let entries = retry.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(
            retry.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[0])),
            "the fingerprint advances once the superseded row is gone"
        );
    }

    #[tokio::test]
    async fn failed_orphan_delete_after_switch_keeps_fingerprint_pending() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let song = media_root.path().join("Song.mp3");
        tokio::fs::write(&song, b"fake audio").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |content_type: LibraryContentType| {
            LibraryProcessor::new(
                typed_config(media_root.path(), &["mkv"], &["mp3"], content_type),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let music_first = make(LibraryContentType::Music);
        music_first.scan(false).await.expect("music-first scan");
        let initial = music_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let music_uuid = initial[0].uuid.clone();
        let old_fingerprints = music_first.storage.load_scan_fingerprints().await;
        assert!(old_fingerprints.contains_key(&root_key));

        // The directory switches to movie and the file leaves the
        // disk. The orphan delete of the music row fails once. The
        // directory no longer accepts music, yet it still covers
        // the unresolved row, so its fingerprint stays pending.
        tokio::fs::remove_file(&song).await.unwrap();
        let failing = make(LibraryContentType::Movie);
        let attempts = failing.storage.fail_next_delete(&music_uuid);
        let result = failing.scan(false).await.expect("scan with a failed orphan delete");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "the orphan delete ran");
        assert_eq!(result.errors, 1, "a failed orphan delete is a scan error");
        let entries = failing.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"], "the row whose delete failed remains");
        assert_eq!(entries[0].uuid, music_uuid);
        assert_eq!(
            failing.storage.load_scan_fingerprints().await,
            old_fingerprints,
            "the fingerprint stays pending while the orphan row is unresolved"
        );

        // The retry scan removes the orphan row and stores the new
        // fingerprint.
        let retry = make(LibraryContentType::Movie);
        let result = retry.scan(false).await.expect("retry scan");
        assert_eq!(result.errors, 0);
        let entries = retry.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), Vec::<&str>::new());
        assert_eq!(
            retry.storage.load_scan_fingerprints().await.get(&root_key),
            Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[0])),
            "the fingerprint advances once the orphan row is gone"
        );
    }

    #[tokio::test]
    async fn same_path_directories_keep_separate_classification_fingerprints() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Show.S01E01.mkv"), b"fake episode one").await.unwrap();
        tokio::fs::write(media_root.path().join("Show.S01E02.mkv"), b"fake episode two").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |first_type: LibraryContentType| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: root_key.clone(),
                        name: "movies".to_string(),
                        content_type: first_type,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: root_key.clone(),
                        name: "music".to_string(),
                        content_type: LibraryContentType::Music,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let movie_first = make(LibraryContentType::Movie);
        movie_first.scan(false).await.expect("movie-first scan");
        let initial = movie_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie", "movie"]);
        let first_fingerprint =
            movie_first.storage.load_scan_fingerprints().await.get(&root_key).cloned().expect("stored fingerprint");

        let series_now = make(LibraryContentType::Series);
        let result = series_now.scan(false).await.expect("series-root scan");
        assert_eq!(result.errors, 0);
        let entries = series_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        let second_fingerprint = series_now.storage.load_scan_fingerprints().await.get(&root_key).cloned();
        assert_ne!(second_fingerprint, Some(first_fingerprint));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn frozen_non_recursive_root_does_not_freeze_nested_series_root() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let series_root = media_root.path().join("series");
        tokio::fs::create_dir_all(&series_root).await.unwrap();
        let episode_one = series_root.join("Show.S01E01.mkv");
        tokio::fs::write(&episode_one, b"one").await.unwrap();
        tokio::fs::write(series_root.join("Show.S01E02.mkv"), b"two").await.unwrap();
        let make = || {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: media_root.path().to_string_lossy().into_owned(),
                        name: "media".to_string(),
                        content_type: LibraryContentType::Auto,
                        recursive: false,
                        follow_symlinks: true,
                        name_pattern: String::new(),
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: series_root.to_string_lossy().into_owned(),
                        name: "series".to_string(),
                        content_type: LibraryContentType::Series,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let first = make();
        first.scan(false).await.expect("first scan");
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);

        let longer = b"one-longer-content";
        tokio::fs::write(&episode_one, longer).await.unwrap();
        std::os::unix::fs::symlink(media_root.path().join("missing-target"), media_root.path().join("broken")).unwrap();

        let frozen = make();
        let result = frozen.scan(false).await.expect("scan with a frozen non-recursive root");
        assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
        let entries = frozen.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
        let episodes = series.episodes.as_ref().expect("series episodes");
        let first_episode =
            episodes.iter().find(|episode| episode.file_path.ends_with("Show.S01E01.mkv")).expect("first episode");
        assert_eq!(first_episode.file_size, u64::try_from(longer.len()).unwrap());
    }

    #[tokio::test]
    async fn non_recursive_root_does_not_cover_subdirectory_for_video_consumption() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let shows_root = media_root.path().join("shows");
        tokio::fs::create_dir_all(&shows_root).await.unwrap();
        tokio::fs::write(shows_root.join("Show.S01E01.mkv"), b"fake episode one").await.unwrap();
        tokio::fs::write(shows_root.join("Show.S01E02.mkv"), b"fake episode two").await.unwrap();
        let shows_key = shows_root.to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], consumption: Option<Vec<DirectoryConsumption>>| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
                supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: media_root.path().to_string_lossy().into_owned(),
                        name: "media".to_string(),
                        recursive: false,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: shows_root.to_string_lossy().into_owned(),
                        name: "shows".to_string(),
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            let processor =
                LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
            match consumption {
                Some(plan) => processor.with_directory_consumption(plan),
                None => processor,
            }
        };

        let video_first = make(&["mkv"], &["mp3"], None);
        video_first.scan(false).await.expect("initial series scan");
        let initial = video_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();
        let old_fingerprints = video_first.storage.load_scan_fingerprints().await;
        assert!(old_fingerprints.contains_key(&shows_key));

        // Both episodes move to the audio list. The parent root is
        // non-recursive, so its video consumption never reaches the
        // episodes: the track rows are written and the series row
        // stays intact, with the old fingerprints.
        let parent_video = make(
            &["mp4"],
            &["mkv"],
            Some(vec![
                DirectoryConsumption { video: true, music: false },
                DirectoryConsumption { video: false, music: true },
            ]),
        );
        let result = parent_video.scan(false).await.expect("parent-video scan");
        assert_eq!(result.errors, 0);
        let entries = parent_video.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
        let series =
            entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
        assert_eq!(series.uuid, series_uuid);
        // The shows fingerprints stay pending for the unconsumed
        // video side there; the parent video fingerprint advances
        // with its own completed video side.
        let after_parent_video = parent_video.storage.load_scan_fingerprints().await;
        assert_eq!(after_parent_video.get(&shows_key), old_fingerprints.get(&shows_key));
        assert_eq!(
            after_parent_video.get(&fingerprint_video_key(&shows_key, "shows")),
            old_fingerprints.get(&fingerprint_video_key(&shows_key, "shows"))
        );
        let media_key = media_root.path().to_string_lossy().into_owned();
        assert_eq!(after_parent_video.get(&media_key), old_fingerprints.get(&media_key));
        assert_eq!(
            after_parent_video.get(&fingerprint_video_key(&media_key, "media")),
            Some(&video_classification_fingerprint(&parent_video.config, &parent_video.config.scan_directories[0]))
        );
    }

    #[tokio::test]
    async fn failed_prune_delete_counts_as_scan_error_in_best_effort_mode() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Song.mkv"), b"fake song").await.unwrap();
        let make = |vod: &[&str], audio: &[&str], consumption: Option<DirectoryConsumption>| {
            let processor = LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            );
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };

        // mkv starts in the video list: the file catalogs as a movie.
        let video_first = make(&["mkv"], &["mp3"], None);
        video_first.scan(false).await.expect("video-first scan");
        let initial = video_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
        let movie_uuid = initial[0].uuid.clone();

        // mkv moves to the audio list with only music consumed: the
        // track writes under a new uuid and the movie row stays.
        let music_only = make(&["mp4"], &["mkv"], Some(DirectoryConsumption { video: false, music: true }));
        let result = music_only.scan(false).await.expect("music-only scan");
        assert_eq!(result.errors, 0);
        let entries = music_only.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
        let track_uuid = entries
            .iter()
            .find(|entry| matches!(entry.metadata, MediaMetadata::Music(_)))
            .expect("track row")
            .uuid
            .clone();
        assert_ne!(track_uuid, movie_uuid);

        // Both kinds consumed in a best-effort scan: the confirmed
        // track retires the movie row, but the unlink fails once.
        // The scan must count the error, keep both rows for the
        // retry, and keep the replacement.
        let failing = make(&["mp4"], &["mkv"], None);
        let attempts = failing.storage.fail_next_delete(&movie_uuid);
        let result = failing.scan(false).await.expect("best-effort scan with a failed prune delete");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "the prune delete ran");
        assert_eq!(result.errors, 1, "a failed prune delete is a scan error in every mode");
        let entries = failing.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
        assert_eq!(
            entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("track row").uuid,
            track_uuid,
            "the replacement track row stays"
        );

        // The next scan retries the prune and removes the movie row.
        let retry = make(&["mp4"], &["mkv"], None);
        let result = retry.scan(false).await.expect("retry scan");
        assert_eq!(result.errors, 0);
        let entries = retry.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
        assert_eq!(entries[0].uuid, track_uuid);
    }

    #[tokio::test]
    async fn music_root_video_consumption_does_not_cover_auto_child() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let shows_root = media_root.path().join("shows");
        tokio::fs::create_dir_all(&shows_root).await.unwrap();
        tokio::fs::write(shows_root.join("Show.S01E01.mkv"), b"fake episode one").await.unwrap();
        tokio::fs::write(shows_root.join("Show.S01E02.mkv"), b"fake episode two").await.unwrap();
        let shows_key = shows_root.to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], consumption: Option<Vec<DirectoryConsumption>>| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
                supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: media_root.path().to_string_lossy().into_owned(),
                        name: "media".to_string(),
                        content_type: LibraryContentType::Music,
                        recursive: true,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: shows_root.to_string_lossy().into_owned(),
                        name: "shows".to_string(),
                        content_type: LibraryContentType::Auto,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            let processor =
                LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
            match consumption {
                Some(plan) => processor.with_directory_consumption(plan),
                None => processor,
            }
        };

        let video_first = make(&["mkv"], &["mp3"], None);
        video_first.scan(false).await.expect("initial series scan");
        let initial = video_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();
        let old_fingerprints = video_first.storage.load_scan_fingerprints().await;
        assert!(old_fingerprints.contains_key(&shows_key));

        // Both episodes move to the audio list. The recursive music
        // parent covers the episodes by path, but a music root never
        // scans video, so its video consumption must not count as
        // coverage: the track rows are written and the series row
        // stays intact, with the old fingerprints.
        let parent_video = make(
            &["mp4"],
            &["mkv"],
            Some(vec![
                DirectoryConsumption { video: true, music: false },
                DirectoryConsumption { video: false, music: true },
            ]),
        );
        let result = parent_video.scan(false).await.expect("parent-video scan");
        assert_eq!(result.errors, 0);
        let entries = parent_video.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
        let series =
            entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
        assert_eq!(series.uuid, series_uuid);
        assert_eq!(parent_video.storage.load_scan_fingerprints().await, old_fingerprints);
    }

    #[tokio::test]
    async fn video_only_series_scan_keeps_unconsumed_music_rows() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        let make = |vod: &[&str], audio: &[&str], consumption: Option<DirectoryConsumption>| {
            let processor = LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            );
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };
        let video_only = || make(&["mkv"], &["mp3"], Some(DirectoryConsumption { video: true, music: false }));

        // mkv starts in the audio list: both episode files catalog
        // as music tracks.
        let audio_first = make(&["mp4"], &["mkv"], None);
        audio_first.scan(false).await.expect("audio-first scan");
        let initial = audio_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music", "music"]);
        let mut music_uuids: Vec<String> = initial.iter().map(|entry| entry.uuid.clone()).collect();
        music_uuids.sort();

        // mkv moves to the video list, but only video is consumed:
        // the files form a series row, and the unconsumed music
        // rows stay beside it.
        let result = video_only().scan(false).await.expect("video-only series scan");
        assert_eq!(result.errors, 0);
        let entries = video_only().get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
        let mut kept_uuids: Vec<String> = entries
            .iter()
            .filter(|entry| matches!(entry.metadata, MediaMetadata::Music(_)))
            .map(|entry| entry.uuid.clone())
            .collect();
        kept_uuids.sort();
        assert_eq!(kept_uuids, music_uuids, "the music rows keep their uuids");
        let series =
            entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
        assert_eq!(
            series_episode_paths(series),
            vec![first.to_string_lossy().into_owned(), second.to_string_lossy().into_owned()]
        );
        assert_eq!(
            (result.files_added, result.files_updated, result.files_removed),
            (1, 0, 0),
            "the series row is new and the protected rows force no rewrite"
        );

        // A repeat video-only scan: the reclassification stays
        // pending while music is unconsumed (the old fingerprint
        // is kept), so the series rewrites, and the protected
        // music rows survive beside it.
        let result = video_only().scan(false).await.expect("repeat video-only scan");
        assert_eq!(result.errors, 0);
        let entries = video_only().get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
        let mut kept_uuids: Vec<String> = entries
            .iter()
            .filter(|entry| matches!(entry.metadata, MediaMetadata::Music(_)))
            .map(|entry| entry.uuid.clone())
            .collect();
        kept_uuids.sort();
        assert_eq!(kept_uuids, music_uuids, "the music rows keep their uuids");

        // With both kinds consumed the music rows leave after the
        // series rewrite, and only the series row remains.
        let both = make(&["mkv"], &["mp3"], None);
        let result = both.scan(false).await.expect("both-kinds scan");
        assert_eq!(result.errors, 0);
        let entries = both.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert!(entries.iter().all(|entry| !music_uuids.contains(&entry.uuid)));
    }

    #[tokio::test]
    async fn protected_music_row_does_not_force_series_rewrite_on_unchanged_scan() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two is longer").await.unwrap();
        let make = |consumption: Option<DirectoryConsumption>| {
            let processor = LibraryProcessor::new(
                extension_config(media_root.path(), &["mkv"], &["mp3"]),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            );
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };

        // Seed a series row holding both episodes plus a per-file
        // music row for the first episode, with no stored
        // fingerprint, so no reclassification is pending.
        let seed = make(None);
        seed.storage.initialize().await.unwrap();
        assert!(seed.storage.load_scan_fingerprints().await.is_empty());
        let file_stamp = |path: PathBuf| async move {
            let metadata = tokio::fs::metadata(&path).await.unwrap();
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(0));
            (metadata.len(), modified)
        };
        let (first_size, first_modified) = file_stamp(first.clone()).await;
        let (second_size, second_modified) = file_stamp(second.clone()).await;
        let episode_row = |path: &Path, number: u32, size: u64, modified: i64| EpisodeMetadata {
            title: format!("Episode {number}"),
            season: 1,
            episode: number,
            file_path: path.to_string_lossy().into_owned(),
            file_size: size,
            file_modified: modified,
            ..EpisodeMetadata::default()
        };
        let series_row = MetadataCacheEntry::new(
            first.to_string_lossy().into_owned(),
            first_size,
            first_modified,
            MediaMetadata::Series(SeriesMetadata {
                title: "Show".to_string(),
                episodes: Some(vec![
                    episode_row(&first, 1, first_size, first_modified),
                    episode_row(&second, 2, second_size, second_modified),
                ]),
                ..SeriesMetadata::default()
            }),
        );
        let series_uuid = series_row.uuid.clone();
        let music_row = MetadataCacheEntry::new(
            first.to_string_lossy().into_owned(),
            first_size,
            first_modified,
            MediaMetadata::Music(MusicMetadata::default()),
        );
        let music_uuid = music_row.uuid.clone();
        seed.storage.store(&series_row).await.unwrap();
        seed.storage.store(&music_row).await.unwrap();
        assert_eq!(catalog_kinds_of(&seed.get_all_entries().await.unwrap()), vec!["music", "series"]);

        // A video-only scan finds the series unchanged: the
        // protected music row neither forces a rewrite nor leaves.
        let video_only = make(Some(DirectoryConsumption { video: true, music: false }));
        let result = video_only.scan(false).await.expect("video-only unchanged scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
        let entries = video_only.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
        assert!(entries.iter().any(|entry| entry.uuid == series_uuid), "the series row is untouched");
        assert!(entries.iter().any(|entry| entry.uuid == music_uuid), "the music row stays");

        // With both kinds consumed the music row leaves after the
        // series rewrite.
        let both = make(None);
        let result = both.scan(false).await.expect("both-kinds scan");
        assert_eq!(result.errors, 0);
        let entries = both.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(entries[0].uuid, series_uuid);
    }

    #[tokio::test]
    async fn overlapping_roots_catalog_one_row_from_the_deepest_root() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let artist_root = media_root.path().join("Artist");
        let album_dir = artist_root.join("Album (2001)");
        tokio::fs::create_dir_all(&album_dir).await.unwrap();
        tokio::fs::write(album_dir.join("01 - Song.mp3"), b"fake audio").await.unwrap();
        let make = || {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: media_root.path().to_string_lossy().into_owned(),
                        name: "media".to_string(),
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: artist_root.to_string_lossy().into_owned(),
                        name: "artist".to_string(),
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        // The track lies under both recursive roots: one discovery
        // wins, from the deepest root, on the first and every later
        // scan.
        let first = make();
        let result = first.scan(false).await.expect("first overlapping scan");
        assert_eq!((result.files_scanned, result.files_added, result.errors), (1, 1, 0));
        let entries = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
        let MediaMetadata::Music(music) = &entries[0].metadata else { panic!("expected music entry") };
        assert_eq!(music.artist, "Unknown Artist");
        assert_eq!(music.album, "Album");
        assert_eq!(music.title, "Song");

        let second = make();
        let result = second.scan(false).await.expect("second overlapping scan");
        assert_eq!(result.files_scanned, 1);
        let entries = second.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
    }

    #[tokio::test]
    async fn content_type_change_rebuilds_the_root_once() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let episode_path = media_root.path().join("Show.S01E01.mkv");
        tokio::fs::write(&episode_path, b"fake episode").await.unwrap();
        let make = |content_type: LibraryContentType| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: vec![LibraryScanDirectoryDto {
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "media".to_string(),
                    content_type,
                    ..LibraryScanDirectoryDto::default()
                }],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        // A movie directory forces the episode-named file to a movie.
        let movie_first = make(LibraryContentType::Movie);
        movie_first.scan(false).await.expect("movie-first scan");
        let initial = movie_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
        let movie_uuid = initial[0].uuid.clone();

        // The content_type change alters the fingerprint: the root
        // reclassifies once and the file catalogs as a series
        // episode; the reconcile step removes the movie row after
        // the series row stands written.
        let auto_now = make(LibraryContentType::Auto);
        let result = auto_now.scan(false).await.expect("content-type scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
        let entries = auto_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_ne!(entries[0].uuid, movie_uuid);
        let series_uuid = entries[0].uuid.clone();

        // Unchanged config again: the fast path, no rebuild.
        let again = make(LibraryContentType::Auto);
        let result = again.scan(false).await.expect("unchanged-config scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));
        let entries = again.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(entries[0].uuid, series_uuid);
    }

    #[tokio::test]
    async fn first_fingerprint_on_existing_catalog_stores_without_rebuild() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let clip_path = media_root.path().join("Clip.mkv");
        tokio::fs::write(&clip_path, b"fake clip!").await.unwrap();
        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        // Seed a catalog row directly, as a catalog from before
        // stored fingerprints looks: no fingerprint file exists.
        let processor = make(&["mkv"], &["mp3"]);
        processor.storage.initialize().await.unwrap();
        assert!(processor.storage.load_scan_fingerprints().await.is_empty());
        let metadata = tokio::fs::metadata(&clip_path).await.unwrap();
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(0));
        let seeded = MetadataCacheEntry::new(
            clip_path.to_string_lossy().into_owned(),
            metadata.len(),
            modified,
            MediaMetadata::Movie(crate::library::MovieMetadata::default()),
        );
        let seeded_uuid = seeded.uuid.clone();
        processor.storage.store(&seeded).await.unwrap();

        // The first scan only stores the fingerprint: the row stays
        // untouched (no rebuild, same uuid, no rewrite).
        let result = processor.scan(false).await.expect("first fingerprint scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
        let entries = processor.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].uuid, seeded_uuid);
        let stored = processor.storage.load_scan_fingerprints().await;
        assert_eq!(stored.len(), 2, "the path key plus its video fingerprint key: {stored:?}");
        assert!(stored.contains_key(&media_root.path().to_string_lossy().into_owned()));

        // From now on a list change reclassifies the root in place.
        let audio_now = make(&["mp4"], &["mkv"]);
        let result = audio_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
        let entries = audio_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
        assert_eq!(entries[0].uuid, seeded_uuid);
    }

    fn series_episode_paths(entry: &MetadataCacheEntry) -> Vec<String> {
        let MediaMetadata::Series(series) = &entry.metadata else {
            return Vec::new();
        };
        let mut paths: Vec<String> = series
            .episodes
            .as_ref()
            .map(|episodes| {
                episodes
                    .iter()
                    .filter(|episode| !episode.file_path.is_empty())
                    .map(|episode| episode.file_path.clone())
                    .collect()
            })
            .unwrap_or_default();
        paths.sort();
        paths
    }

    #[tokio::test]
    async fn series_reconcile_first_episode_moving_to_audio_does_not_share_uuid_with_track() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mp4");
        let second = media_root.path().join("Show.S01E02.mkv");
        let third = media_root.path().join("Show.S01E03.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        tokio::fs::write(&third, b"fake episode three").await.unwrap();
        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let video_first = make(&["mp4", "mkv"], &["mp3"]);
        video_first.scan(false).await.expect("initial series scan");
        let initial = video_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();
        assert_eq!(
            series_episode_paths(&initial[0]),
            vec![
                first.to_string_lossy().into_owned(),
                second.to_string_lossy().into_owned(),
                third.to_string_lossy().into_owned()
            ]
        );

        // Only the first episode file changes kind (mp4 moves to the
        // audio list). The fingerprint change marks the root for
        // reclassification: the series group rewrites the series row
        // in place with the remaining episodes under the same uuid,
        // and the moved file catalogs as its own track row with a
        // distinct uuid.
        let split = make(&["mkv"], &["mp3", "mp4"]);
        let result = split.scan(false).await.expect("split scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 2, 0, 0));
        let entries = split.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
        let series =
            entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
        let track = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("music row");
        assert_eq!(series.uuid, series_uuid, "the series row keeps its uuid through the rewrite");
        assert_eq!(
            series_episode_paths(series),
            vec![second.to_string_lossy().into_owned(), third.to_string_lossy().into_owned()]
        );
        assert_eq!(track.file_path, first.to_string_lossy().into_owned());
        assert_ne!(track.uuid, series.uuid);
    }

    #[tokio::test]
    async fn reclassify_of_all_episodes_to_tracks_removes_the_stale_series_row() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let video_first = make(&["mkv"], &["mp3"]);
        video_first.scan(false).await.expect("initial series scan");
        let initial = video_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();

        // Both episodes move to the audio list. No series group runs
        // in this scan, so the stale series row leaves through the
        // orphan cleanup after both track rows stand written.
        let audio_now = make(&["mp4"], &["mkv"]);
        let result = audio_now.scan(false).await.expect("all-tracks scan");
        assert_eq!(result.errors, 0);
        let entries = audio_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"]);
        assert!(
            entries.iter().all(|entry| entry.uuid != series_uuid),
            "no stale series row remains beside the track rows"
        );
        let mut track_paths: Vec<String> = entries.iter().map(|entry| entry.file_path.clone()).collect();
        track_paths.sort();
        let mut expected = vec![first.to_string_lossy().into_owned(), second.to_string_lossy().into_owned()];
        expected.sort();
        assert_eq!(track_paths, expected);
        assert_ne!(entries[0].uuid, entries[1].uuid);
    }

    #[tokio::test]
    async fn reclassify_remaining_episode_with_deleted_sibling_removes_stale_series_row() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let video_first = make(&["mkv"], &["mp3"]);
        video_first.scan(false).await.expect("initial series scan");
        let initial = video_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();

        // Episode 1 is deleted and episode 2 moves to the audio list.
        // No series group runs, one episode is processed as a track
        // and the other is absent: the stale series row must leave.
        tokio::fs::remove_file(&first).await.unwrap();
        let audio_now = make(&["mp4"], &["mkv"]);
        let result = audio_now.scan(false).await.expect("reclassified scan");
        assert_eq!(result.errors, 0);
        let entries = audio_now.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
        assert!(entries.iter().all(|entry| entry.uuid != series_uuid), "no zombie series row remains");
        assert_eq!(entries[0].file_path, second.to_string_lossy().into_owned());
    }

    #[tokio::test]
    async fn reclassify_all_episodes_to_tracks_with_music_only_consumption_keeps_series_row() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        let root_key = media_root.path().to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], consumption: Option<DirectoryConsumption>| {
            let processor = LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            );
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };

        let video_first = make(&["mkv"], &["mp3"], None);
        video_first.scan(false).await.expect("initial series scan");
        let initial = video_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();
        let old_fingerprints = video_first.storage.load_scan_fingerprints().await;
        assert!(old_fingerprints.contains_key(&root_key));

        // Both episodes move to the audio list, but only music is
        // consumed in this scan. The track rows are written and the
        // series row stays intact, with the old fingerprint.
        let music_only = make(&["mp4"], &["mkv"], Some(DirectoryConsumption { video: false, music: true }));
        let result = music_only.scan(false).await.expect("music-only scan");
        assert_eq!(result.errors, 0);
        let entries = music_only.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
        let series =
            entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
        assert_eq!(series.uuid, series_uuid);
        assert_eq!(
            music_only.storage.load_scan_fingerprints().await,
            old_fingerprints,
            "the root stays incomplete while video is unconsumed"
        );

        // With both kinds consumed the stale series row leaves and
        // the new fingerprint is stored.
        let both = make(&["mp4"], &["mkv"], None);
        let result = both.scan(false).await.expect("both-kinds scan");
        assert_eq!(result.errors, 0);
        let entries = both.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"]);
        assert!(entries.iter().all(|entry| entry.uuid != series_uuid));
        let stored = both.storage.load_scan_fingerprints().await;
        assert_eq!(
            stored.get(&root_key),
            Some(&classification_fingerprint(&both.config, &both.config.scan_directories[0]))
        );
    }

    #[tokio::test]
    async fn music_only_rescan_after_first_episode_reclassifies_keeps_one_track_row() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mp4");
        let second = media_root.path().join("Show.S01E02.mkv");
        let third = media_root.path().join("Show.S01E03.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        tokio::fs::write(&third, b"fake episode three").await.unwrap();
        let first_path = first.to_string_lossy().into_owned();
        let make = |vod: &[&str], audio: &[&str], consumption: Option<DirectoryConsumption>| {
            let processor = LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            );
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };

        let video_first = make(&["mp4", "mkv"], &["mp3"], None);
        video_first.scan(false).await.expect("initial series scan");
        assert_eq!(catalog_kinds_of(&video_first.get_all_entries().await.unwrap()), vec!["series"]);

        // Only the first episode moves to the audio list and only
        // music is consumed: the series row stays as stored, so its
        // file path and the new track row share the first episode
        // path.
        let music_only = DirectoryConsumption { video: false, music: true };
        let split = make(&["mkv"], &["mp3", "mp4"], Some(music_only));
        split.scan(false).await.expect("split scan");
        let entries = split.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
        let track_uuid = entries
            .iter()
            .find(|entry| matches!(entry.metadata, MediaMetadata::Music(_)))
            .expect("track row")
            .uuid
            .clone();

        // The next identical scan continues the track row instead
        // of writing a second one beside it.
        let again = make(&["mkv"], &["mp3", "mp4"], Some(music_only));
        let result = again.scan(false).await.expect("second music-only scan");
        assert_eq!(result.errors, 0);
        let entries = again.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
        let tracks: Vec<&MetadataCacheEntry> = entries
            .iter()
            .filter(|entry| entry.file_path == first_path && matches!(entry.metadata, MediaMetadata::Music(_)))
            .collect();
        assert_eq!(tracks.len(), 1, "one row continues the scanned track path");
        assert!(matches!(tracks[0].metadata, MediaMetadata::Music(_)));
        assert_eq!(tracks[0].uuid, track_uuid);
    }

    #[tokio::test]
    async fn series_reconcile_first_episode_deleted_keeps_series_with_remaining_episodes() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two").await.unwrap();
        let make = || {
            LibraryProcessor::new(
                extension_config(media_root.path(), &["mkv"], &["mp3"]),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let initial_processor = make();
        initial_processor.scan(false).await.expect("initial series scan");
        let initial = initial_processor.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();

        tokio::fs::remove_file(&first).await.unwrap();
        let rescanned = make();
        rescanned.scan(false).await.expect("scan without first episode");
        let entries = rescanned.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(entries[0].uuid, series_uuid);
        assert_eq!(entries[0].file_path, second.to_string_lossy().into_owned());
        assert_eq!(series_episode_paths(&entries[0]), vec![second.to_string_lossy().into_owned()]);
        let status = rescanned.catalog_status().await.unwrap();
        assert_eq!((status.series, status.episodes, status.total_items), (1, 1, 1));
    }

    #[tokio::test]
    async fn frozen_series_row_drops_absent_episode_once_listing_succeeds() {
        let storage = tempfile::tempdir().unwrap();
        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();
        let episode_a = root_a.path().join("Show.S01E01.mkv");
        let episode_b = root_b.path().join("Show.S01E02.mkv");
        tokio::fs::write(&episode_a, b"fake episode one").await.unwrap();
        tokio::fs::write(&episode_b, b"fake episode two").await.unwrap();
        let make = || {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: [root_a.path(), root_b.path()]
                    .iter()
                    .map(|root| LibraryScanDirectoryDto {
                        path: root.to_string_lossy().into_owned(),
                        name: root.to_string_lossy().into_owned(),
                        content_type: LibraryContentType::Auto,
                        ..LibraryScanDirectoryDto::default()
                    })
                    .collect(),
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let first = make();
        first.scan(false).await.expect("initial scan");
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();
        let mut both = vec![episode_a.to_string_lossy().into_owned(), episode_b.to_string_lossy().into_owned()];
        both.sort();
        assert_eq!(series_episode_paths(&initial[0]), both);

        // A change in A while root B is missing (failed discovery):
        // root B is frozen and the series row stays exactly as stored.
        tokio::fs::write(&episode_a, b"fake episode one, changed and longer").await.unwrap();
        tokio::fs::remove_dir_all(root_b.path()).await.unwrap();
        let degraded = make();
        let result = degraded.scan(false).await.expect("scan with missing root B");
        assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
        assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));
        let kept = degraded.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&kept), vec!["series"]);
        assert_eq!(kept[0].uuid, series_uuid);
        assert_eq!(series_episode_paths(&kept[0]), both);

        // The listing of B succeeds again and B is gone. The clean
        // scan drops B, applies the A change and the counts follow.
        tokio::fs::create_dir_all(root_b.path()).await.unwrap();
        let recovered = make();
        let result = recovered.scan(false).await.expect("scan with empty root B");
        assert_eq!((result.files_updated, result.errors), (1, 0));
        let entries = recovered.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(series_episode_paths(&entries[0]), vec![episode_a.to_string_lossy().into_owned()]);
        let status = recovered.catalog_status().await.unwrap();
        assert_eq!((status.series, status.episodes, status.total_items), (1, 1, 1));
    }

    #[tokio::test]
    async fn series_reconcile_merges_two_rows_on_a_clean_scan() {
        let storage = tempfile::tempdir().unwrap();
        let main_root = tempfile::tempdir().unwrap();
        let failed_root_a = tempfile::tempdir().unwrap();
        let failed_root_b = tempfile::tempdir().unwrap();
        let first_scanned = main_root.path().join("Show.S01E01.mkv");
        let second_scanned = main_root.path().join("Show.S01E02.mkv");
        let first_failed = failed_root_a.path().join("Show.S01E03.mkv");
        let second_failed = failed_root_b.path().join("Show.S01E04.mkv");
        tokio::fs::write(&first_scanned, b"fake episode one").await.unwrap();
        tokio::fs::write(&second_scanned, b"fake episode two").await.unwrap();
        tokio::fs::write(&first_failed, b"fake episode three").await.unwrap();
        tokio::fs::write(&second_failed, b"fake episode four").await.unwrap();

        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: [main_root.path(), failed_root_a.path(), failed_root_b.path()]
                .iter()
                .map(|root| LibraryScanDirectoryDto {
                    path: root.to_string_lossy().into_owned(),
                    name: root.to_string_lossy().into_owned(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                })
                .collect(),
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
        processor.storage.initialize().await.unwrap();
        let seed_row = |first: &Path, second: &Path, second_episode: u32| {
            MetadataCacheEntry::new(
                first.to_string_lossy().into_owned(),
                0,
                0,
                MediaMetadata::Series(SeriesMetadata {
                    title: "Show".to_string(),
                    episodes: Some(vec![
                        EpisodeMetadata {
                            title: "One".to_string(),
                            season: 1,
                            episode: second_episode - 2,
                            file_path: first.to_string_lossy().into_owned(),
                            file_size: 1,
                            file_modified: 1,
                            ..EpisodeMetadata::default()
                        },
                        EpisodeMetadata {
                            title: "Two".to_string(),
                            season: 1,
                            episode: second_episode,
                            file_path: second.to_string_lossy().into_owned(),
                            file_size: 1,
                            file_modified: 1,
                            ..EpisodeMetadata::default()
                        },
                    ]),
                    ..SeriesMetadata::default()
                }),
            )
        };
        let row_a = seed_row(&first_scanned, &first_failed, 3);
        let row_b = seed_row(&second_scanned, &second_failed, 4);
        let uuid_a = row_a.uuid.clone();
        let uuid_b = row_b.uuid.clone();
        processor.storage.store(&row_a).await.unwrap();
        processor.storage.store(&row_b).await.unwrap();

        let result = processor.scan(false).await.expect("merging scan");
        assert_eq!(result.errors, 0);
        let entries = processor.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_ne!(entries[0].uuid, uuid_a);
        assert_ne!(entries[0].uuid, uuid_b);
        let mut expected = vec![
            first_scanned.to_string_lossy().into_owned(),
            first_failed.to_string_lossy().into_owned(),
            second_scanned.to_string_lossy().into_owned(),
            second_failed.to_string_lossy().into_owned(),
        ];
        expected.sort();
        assert_eq!(series_episode_paths(&entries[0]), expected);
        let status = processor.catalog_status().await.unwrap();
        assert_eq!((status.series, status.episodes, status.total_items), (1, 4, 1));
    }

    #[tokio::test]
    async fn series_reconcile_retries_failed_superseded_delete_on_next_unchanged_scan() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two is longer").await.unwrap();
        let make = || {
            LibraryProcessor::new(
                extension_config(media_root.path(), &["mkv"], &["mp3"]),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        // Seed a readable superseded row: a series row holding both
        // episodes plus a per-file music row for the first episode,
        // with no fingerprint file. No scan here changes the
        // classification fingerprint.
        let seed = make();
        seed.storage.initialize().await.unwrap();
        assert!(seed.storage.load_scan_fingerprints().await.is_empty());
        let file_stamp = |path: PathBuf| async move {
            let metadata = tokio::fs::metadata(&path).await.unwrap();
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(0));
            (metadata.len(), modified)
        };
        let (first_size, first_modified) = file_stamp(first.clone()).await;
        let (second_size, second_modified) = file_stamp(second.clone()).await;
        let episode_row = |path: &Path, number: u32, size: u64, modified: i64| EpisodeMetadata {
            title: format!("Episode {number}"),
            season: 1,
            episode: number,
            file_path: path.to_string_lossy().into_owned(),
            file_size: size,
            file_modified: modified,
            ..EpisodeMetadata::default()
        };
        let series_row = MetadataCacheEntry::new(
            first.to_string_lossy().into_owned(),
            first_size,
            first_modified,
            MediaMetadata::Series(SeriesMetadata {
                title: "Show".to_string(),
                episodes: Some(vec![
                    episode_row(&first, 1, first_size, first_modified),
                    episode_row(&second, 2, second_size, second_modified),
                ]),
                ..SeriesMetadata::default()
            }),
        );
        let superseded_row = MetadataCacheEntry::new(
            first.to_string_lossy().into_owned(),
            first_size,
            first_modified,
            MediaMetadata::Music(MusicMetadata::default()),
        );
        let blocked_uuid = superseded_row.uuid.clone();
        seed.storage.store(&series_row).await.unwrap();
        seed.storage.store(&superseded_row).await.unwrap();
        assert_eq!(catalog_kinds_of(&seed.get_all_entries().await.unwrap()), vec!["music", "series"]);

        // The reconcile delete of the superseded row runs after the
        // series rewrite and fails once through the injected hook:
        // the scan counts one error and the row stays.
        let failing = make();
        let attempts = failing.storage.fail_next_delete(&blocked_uuid);
        let result = failing.scan(false).await.expect("scan with a failed superseded delete");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "the superseded delete ran");
        assert_eq!(result.errors, 1, "a failed superseded delete is a scan error");
        let entries = failing.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
        assert_eq!(
            entries.iter().filter(|entry| entry.uuid == blocked_uuid).count(),
            1,
            "the row whose delete failed remains in the catalog"
        );

        // The unchanged retry scan sees the same superseded row,
        // rewrites the series and removes it.
        let retry = make();
        let result = retry.scan(false).await.expect("retry scan");
        assert_eq!(result.errors, 0);
        let entries = retry.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(entries.iter().filter(|entry| entry.uuid == blocked_uuid).count(), 0);
        assert_eq!(series_episode_paths(&entries[0]).len(), 2);
    }

    #[test]
    fn classification_fingerprint_distinguishes_list_boundaries() {
        let root = Path::new("/media");
        let merged = extension_config(root, &["avi", "mkv,mp4"], &["mp3"]);
        let split = extension_config(root, &["avi", "mkv", "mp4"], &["mp3"]);
        assert_ne!(
            classification_fingerprint(&merged, &merged.scan_directories[0]),
            classification_fingerprint(&split, &split.scan_directories[0]),
            "one extension holding a comma must not fingerprint like two extensions"
        );
        let reordered = extension_config(root, &["MP4", "mkv", "avi"], &["mp3"]);
        assert_eq!(
            classification_fingerprint(&reordered, &reordered.scan_directories[0]),
            classification_fingerprint(&split, &split.scan_directories[0]),
            "order, case and dots do not change the fingerprint"
        );
    }

    #[tokio::test]
    async fn reclassify_with_failing_resolver_keeps_the_old_row_and_fingerprint() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
        let make = |vod: &[&str], audio: &[&str], fallback: bool| {
            let mut config = extension_config(media_root.path(), vod, audio);
            config.metadata.fallback_to_filename = fallback;
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };
        let root_key = media_root.path().to_string_lossy().into_owned();

        let audio_first = make(&["mkv"], &["mp4"], true);
        audio_first.scan(false).await.expect("audio-first scan");
        let initial = audio_first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let music_uuid = initial[0].uuid.clone();
        let old_fingerprints = audio_first.storage.load_scan_fingerprints().await;
        let old_fingerprint = old_fingerprints.get(&root_key).cloned().expect("first scan stores a fingerprint");

        // mp4 moves to the VOD list, but the resolver cannot resolve
        // the fake file without the filename fallback. The old music
        // row and the old fingerprint stay, so the next scan retries.
        let failing = make(&["mp4", "mkv"], &["mp3"], false);
        let result = failing.scan(false).await.expect("scan with failing resolver");
        assert_eq!(result.errors, 1);
        let entries = failing.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"], "the old row survives a failed re-derivation");
        assert_eq!(entries[0].uuid, music_uuid);
        assert_eq!(failing.storage.load_scan_fingerprints().await, old_fingerprints);

        // With the fallback back, the retry reclassifies the row in
        // place under the same uuid and stores the new fingerprint.
        let retry = make(&["mp4", "mkv"], &["mp3"], true);
        let result = retry.scan(false).await.expect("retry scan");
        assert_eq!(result.errors, 0);
        let entries = retry.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].uuid, music_uuid);
        let stored = retry.storage.load_scan_fingerprints().await;
        assert_eq!(
            stored.get(&root_key),
            Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[0]))
        );
        assert_ne!(stored.get(&root_key), Some(&old_fingerprint));
    }

    #[tokio::test]
    async fn reclassify_with_no_music_consumer_keeps_the_songs_and_the_old_fingerprint() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        tokio::fs::write(media_root.path().join("Song.mp3"), b"fake audio").await.unwrap();
        let make = |audio: &[&str]| {
            LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
                scan_directories: vec![LibraryScanDirectoryDto {
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "music".to_string(),
                    content_type: LibraryContentType::Music,
                    ..LibraryScanDirectoryDto::default()
                }],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            })
        };
        let processor = |audio: &[&str], consumption: Option<DirectoryConsumption>| {
            let processor =
                LibraryProcessor::new(make(audio), None, reqwest::Client::new(), storage.path().to_str().unwrap());
            match consumption {
                Some(plan) => processor.with_directory_consumption(vec![plan]),
                None => processor,
            }
        };
        let root_key = media_root.path().to_string_lossy().into_owned();

        let first = processor(&["mp3"], None);
        first.scan(false).await.expect("first music scan");
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let song_uuid = initial[0].uuid.clone();
        let old_fingerprints = first.storage.load_scan_fingerprints().await;
        assert!(old_fingerprints.contains_key(&root_key));

        // The audio list changes (fingerprint change), but no input
        // in this scan consumes music. The song row and the old
        // fingerprint stay untouched.
        let unconsumed = processor(&["mp3", "flac"], Some(DirectoryConsumption::default()));
        let result = unconsumed.scan(false).await.expect("scan without a music consumer");
        assert_eq!(result.files_removed, 0);
        let entries = unconsumed.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
        assert_eq!(entries[0].uuid, song_uuid);
        assert_eq!(unconsumed.storage.load_scan_fingerprints().await, old_fingerprints);

        // A music consumer again: the pending reclassify runs and
        // the new fingerprint is stored.
        let consumed = processor(&["mp3", "flac"], Some(DirectoryConsumption { video: false, music: true }));
        let result = consumed.scan(false).await.expect("scan with a music consumer");
        assert_eq!(result.errors, 0);
        assert_eq!(catalog_kinds_of(&consumed.get_all_entries().await.unwrap()), vec!["music"]);
        let stored = consumed.storage.load_scan_fingerprints().await;
        assert_eq!(
            stored.get(&root_key),
            Some(&classification_fingerprint(&consumed.config, &consumed.config.scan_directories[0]))
        );
        assert_ne!(stored.get(&root_key), old_fingerprints.get(&root_key));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reclassify_below_a_frozen_root_keeps_everything_and_the_old_fingerprint() {
        use std::os::unix::fs::PermissionsExt;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let bad = media_root.path().join("bad");
        tokio::fs::create_dir_all(&bad).await.unwrap();
        tokio::fs::write(bad.join("Song.mp3"), b"fake audio").await.unwrap();
        tokio::fs::write(media_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
        let make = |audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), &["mkv"], audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };
        let root_key = media_root.path().to_string_lossy().into_owned();

        let first = make(&["mp3"]);
        first.scan(false).await.expect("first scan");
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie", "music"]);
        let mut initial_uuids: Vec<(String, String)> =
            initial.iter().map(|entry| (entry.file_path.clone(), entry.uuid.clone())).collect();
        initial_uuids.sort();
        let old_fingerprints = first.storage.load_scan_fingerprints().await;

        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).await.unwrap();
        if std::fs::read_dir(&bad).is_ok() {
            tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
            return;
        }
        let frozen = make(&["mp3", "flac"]);
        let result = frozen.scan(false).await.expect("scan with a frozen root");
        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
        assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
        assert_eq!((result.files_added, result.files_removed), (0, 0));
        let entries = frozen.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
        let mut uuids: Vec<(String, String)> =
            entries.iter().map(|entry| (entry.file_path.clone(), entry.uuid.clone())).collect();
        uuids.sort();
        assert_eq!(uuids, initial_uuids, "a frozen root keeps every row as stored");
        assert_eq!(frozen.storage.load_scan_fingerprints().await, old_fingerprints);
        assert!(old_fingerprints.contains_key(&root_key));

        // The next clean scan runs the pending reclassify and stores
        // the new fingerprint.
        let clean = make(&["mp3", "flac"]);
        let result = clean.scan(false).await.expect("clean scan");
        assert_eq!(result.errors, 0);
        assert_eq!(catalog_kinds_of(&clean.get_all_entries().await.unwrap()), vec!["movie", "music"]);
        let stored = clean.storage.load_scan_fingerprints().await;
        assert_ne!(stored.get(&root_key), old_fingerprints.get(&root_key));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reclassify_of_a_cross_root_series_with_one_frozen_root_keeps_the_series_row() {
        use std::os::unix::fs::PermissionsExt;

        let storage = tempfile::tempdir().unwrap();
        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();
        let episode_a = root_a.path().join("Show.S01E01.mkv");
        let episode_b = root_b.path().join("Show.S01E02.mkv");
        tokio::fs::write(&episode_a, b"fake episode one").await.unwrap();
        tokio::fs::write(&episode_b, b"fake episode two").await.unwrap();
        let make = |audio: &[&str]| {
            let config = LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
                scan_directories: [root_a.path(), root_b.path()]
                    .iter()
                    .map(|root| LibraryScanDirectoryDto {
                        path: root.to_string_lossy().into_owned(),
                        name: root.to_string_lossy().into_owned(),
                        content_type: LibraryContentType::Auto,
                        ..LibraryScanDirectoryDto::default()
                    })
                    .collect(),
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            });
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
        };

        let first = make(&["mp3"]);
        first.scan(false).await.expect("first scan");
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();
        assert_eq!(series_episode_paths(&initial[0]).len(), 2);
        let old_fingerprints = first.storage.load_scan_fingerprints().await;
        assert_eq!(old_fingerprints.len(), 4, "one path key and one video key per root: {old_fingerprints:?}");

        tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o000)).await.unwrap();
        if std::fs::read_dir(root_b.path()).is_ok() {
            tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o755)).await.unwrap();
            return;
        }
        let frozen = make(&["mp3", "flac"]);
        let result = frozen.scan(false).await.expect("scan with frozen root B");
        tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o755)).await.unwrap();
        assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
        let entries = frozen.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(entries[0].uuid, series_uuid, "the series row stays as stored");
        assert_eq!(series_episode_paths(&entries[0]).len(), 2, "both episodes stay in the row");
        assert_eq!(
            frozen.storage.load_scan_fingerprints().await,
            old_fingerprints,
            "neither root stores its new fingerprint from an incomplete scan"
        );
    }

    #[test]
    fn path_owner_index_registers_every_owner_per_path_once() {
        let episode = |season: u32, number: u32, path: &str| EpisodeMetadata {
            season,
            episode: number,
            file_path: path.to_string(),
            ..EpisodeMetadata::default()
        };
        let series_row = MetadataCacheEntry::new(
            "show/ep1.mkv".to_string(),
            0,
            0,
            MediaMetadata::Series(SeriesMetadata {
                episodes: Some(vec![episode(1, 1, "show/ep1.mkv"), episode(1, 2, "show/ep2.mkv")]),
                ..SeriesMetadata::default()
            }),
        );
        let music_row =
            MetadataCacheEntry::new("show/ep1.mkv".to_string(), 0, 0, MediaMetadata::Music(MusicMetadata::default()));
        let movie_row = MetadataCacheEntry::new(
            "other/movie.mkv".to_string(),
            0,
            0,
            MediaMetadata::Movie(crate::library::metadata::MovieMetadata::default()),
        );
        let second_series_row = MetadataCacheEntry::new(
            "show/ep1.mkv".to_string(),
            0,
            0,
            MediaMetadata::Series(SeriesMetadata { episodes: Some(Vec::new()), ..SeriesMetadata::default() }),
        );
        let entries = vec![series_row, music_row, movie_row, second_series_row];
        let index = PathOwnerIndex::build(&entries);
        let uuids_for =
            |keys: &[&str]| index.entries_for(keys).iter().map(|entry| entry.uuid.clone()).collect::<Vec<String>>();

        // The first episode path has three owners: the series row
        // keyed by it, a per-file row, and a second series row.
        assert_eq!(
            uuids_for(&["show/ep1.mkv"]),
            vec![entries[0].uuid.clone(), entries[1].uuid.clone(), entries[3].uuid.clone()]
        );
        // The second episode path reaches only the series row, via
        // its stored episode path.
        assert_eq!(uuids_for(&["show/ep2.mkv"]), vec![entries[0].uuid.clone()]);
        // Repeated and overlapping keys return each owner once, in
        // snapshot order.
        assert_eq!(
            uuids_for(&["show/ep2.mkv", "show/ep1.mkv", "show/ep2.mkv"]),
            vec![entries[0].uuid.clone(), entries[1].uuid.clone(), entries[3].uuid.clone()]
        );
        assert_eq!(uuids_for(&["other/movie.mkv"]), vec![entries[2].uuid.clone()]);
        assert!(index.entries_for(&["missing.mkv"]).is_empty());
        assert!(index.entries_for(&[]).is_empty());
    }

    #[test]
    fn series_uuid_claim_allocates_distinct_uuid_on_collision() {
        let mut claims = ScanUuidClaims::default();
        let preferred = "11111111-1111-4111-8111-111111111111".to_string();
        let (first, reused) = claim_scan_uuid(&mut claims, &preferred, "/media/Show.S01E01.mkv");
        assert!(reused);
        assert_eq!(first, preferred);
        let (second, reused) = claim_scan_uuid(&mut claims, &preferred, "/media/Show.S01E01.mkv");
        assert!(!reused);
        assert_ne!(second, preferred);
        assert!(claims.claimed.contains(&second));
        let allocated = allocate_scan_uuid(&mut claims, "/media/Show.S01E01.mkv");
        assert_ne!(allocated, first);
        assert_ne!(allocated, second);
        assert!(claims.claimed.contains(&allocated));
        assert_eq!(stable_scan_uuid("/media/Show.S01E01.mkv"), stable_scan_uuid("/media/Show.S01E01.mkv"));
        assert_ne!(stable_scan_uuid("/media/a.mkv"), stable_scan_uuid("/media/b.mkv"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kind_change_below_frozen_root_writes_fresh_uuid_and_retires_old_row_on_clean_scan() {
        use std::os::unix::fs::PermissionsExt;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let bad = media_root.path().join("bad");
        tokio::fs::create_dir_all(&bad).await.unwrap();
        let hidden = bad.join("Hidden.mp3");
        let to_movie = media_root.path().join("ToMovie.mp4");
        let to_music = media_root.path().join("ToMusic.mkv");
        let same_movie = media_root.path().join("SameMovie.avi");
        tokio::fs::write(&hidden, b"hidden audio").await.unwrap();
        tokio::fs::write(&to_movie, b"clip changing to movie").await.unwrap();
        tokio::fs::write(&to_music, b"clip changing to music").await.unwrap();
        tokio::fs::write(&same_movie, b"movie v1").await.unwrap();

        let make = |vod: &[&str], audio: &[&str]| {
            LibraryProcessor::new(
                extension_config(media_root.path(), vod, audio),
                None,
                reqwest::Client::new(),
                storage.path().to_str().unwrap(),
            )
        };

        let first = make(&["mkv", "avi"], &["mp3", "mp4"]);
        first.scan(false).await.expect("initial clean scan");
        let initial = first.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&initial), vec!["movie", "movie", "music", "music"]);
        let uuid_for = |entries: &[MetadataCacheEntry], path: &Path| {
            let target = path.to_string_lossy();
            entries.iter().find(|entry| entry.file_path == target).expect("entry for path").uuid.clone()
        };
        let hidden_uuid = uuid_for(&initial, &hidden);
        let to_movie_old_uuid = uuid_for(&initial, &to_movie);
        let to_music_old_uuid = uuid_for(&initial, &to_music);
        let same_movie_uuid = uuid_for(&initial, &same_movie);

        // Freeze the root through a sibling listing failure while mp4
        // and mkv swap kinds and SameMovie.avi updates in place.
        tokio::fs::write(&same_movie, b"movie v2 updated content").await.unwrap();
        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).await.unwrap();
        if std::fs::read_dir(&bad).is_ok() {
            tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
            return;
        }
        let frozen = make(&["mp4", "avi"], &["mp3", "mkv"]);
        let frozen_result = frozen.scan(false).await.expect("frozen scan");
        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
        assert_eq!(frozen_result.errors, 1);
        assert_eq!(frozen_result.files_removed, 0);

        let after_frozen = frozen.get_all_entries().await.unwrap();
        assert_eq!(after_frozen.len(), 6, "both old rows stay beside the two fresh replacement rows");
        let rows_at = |entries: &[MetadataCacheEntry], path: &Path| -> Vec<MetadataCacheEntry> {
            let target = path.to_string_lossy();
            entries.iter().filter(|entry| entry.file_path == target).cloned().collect()
        };
        let same_rows = rows_at(&after_frozen, &same_movie);
        assert_eq!(same_rows.len(), 1);
        assert_eq!(same_rows[0].uuid, same_movie_uuid, "same-kind updates keep reusing the stored uuid");
        assert_eq!(same_rows[0].file_size, 24);

        let to_movie_rows = rows_at(&after_frozen, &to_movie);
        assert_eq!(catalog_kinds_of(&to_movie_rows), vec!["movie", "music"]);
        let kept_music = to_movie_rows.iter().find(|row| matches!(row.metadata, MediaMetadata::Music(_))).unwrap();
        let fresh_movie = to_movie_rows.iter().find(|row| matches!(row.metadata, MediaMetadata::Movie(_))).unwrap();
        assert_eq!(kept_music.uuid, to_movie_old_uuid);
        assert_ne!(fresh_movie.uuid, to_movie_old_uuid);
        let fresh_movie_uuid = fresh_movie.uuid.clone();

        let to_music_rows = rows_at(&after_frozen, &to_music);
        assert_eq!(catalog_kinds_of(&to_music_rows), vec!["movie", "music"]);
        let kept_movie = to_music_rows.iter().find(|row| matches!(row.metadata, MediaMetadata::Movie(_))).unwrap();
        let fresh_music = to_music_rows.iter().find(|row| matches!(row.metadata, MediaMetadata::Music(_))).unwrap();
        assert_eq!(kept_movie.uuid, to_music_old_uuid);
        assert_ne!(fresh_music.uuid, to_music_old_uuid);
        let fresh_music_uuid = fresh_music.uuid.clone();

        // Next clean scan: the two old rows retire and the new rows stay.
        let clean = make(&["mp4", "avi"], &["mp3", "mkv"]);
        let clean_result = clean.scan(false).await.expect("clean recovery scan");
        assert_eq!(clean_result.errors, 0);
        assert_eq!(clean_result.files_removed, 2);
        let final_entries = clean.get_all_entries().await.unwrap();
        assert_eq!(final_entries.len(), 4);
        assert_eq!(uuid_for(&final_entries, &hidden), hidden_uuid);
        assert_eq!(uuid_for(&final_entries, &same_movie), same_movie_uuid);
        assert_eq!(uuid_for(&final_entries, &to_movie), fresh_movie_uuid);
        assert_eq!(uuid_for(&final_entries, &to_music), fresh_music_uuid);
    }

    fn two_dir_series_processor(
        storage: &Path,
        dir_a: &Path,
        dir_b: &Path,
        consumption: Option<Vec<super::super::scanner::DirectoryConsumption>>,
    ) -> LibraryProcessor {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string(), "mp4".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: dir_a.to_string_lossy().into_owned(),
                    name: "a".to_string(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: dir_b.to_string_lossy().into_owned(),
                    name: "b".to_string(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.to_str().unwrap());
        match consumption {
            Some(plan) => processor.with_directory_consumption(plan),
            None => processor,
        }
    }

    fn seeded_series_owner(primary: &Path, episodes: &[(&Path, u32)]) -> MetadataCacheEntry {
        let items: Vec<EpisodeMetadata> = episodes
            .iter()
            .map(|(path, number)| {
                let (file_size, file_modified) = std::fs::metadata(path).map_or((0, 0), |meta| {
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
                        .unwrap_or(0);
                    (meta.len(), modified)
                });
                EpisodeMetadata {
                    title: format!("Episode {number}"),
                    season: 1,
                    episode: *number,
                    file_path: path.to_string_lossy().into_owned(),
                    file_size,
                    file_modified,
                    ..EpisodeMetadata::default()
                }
            })
            .collect();
        MetadataCacheEntry::new(
            primary.to_string_lossy().into_owned(),
            0,
            0,
            MediaMetadata::Series(SeriesMetadata {
                title: "Show".to_string(),
                episodes: Some(items),
                ..SeriesMetadata::default()
            }),
        )
    }

    #[tokio::test]
    async fn series_reconcile_defers_merge_while_owner_is_protected_and_merges_on_full_scan() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let ep1 = dir_b.path().join("Show.S01E01.mkv");
        let ep2 = dir_a.path().join("Show.S01E02.mkv");
        let ep3 = dir_a.path().join("Show.S01E03.mkv");
        tokio::fs::write(&ep1, b"episode 1").await.unwrap();
        tokio::fs::write(&ep2, b"episode 2").await.unwrap();
        tokio::fs::write(&ep3, b"episode 3").await.unwrap();

        let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
        seed.storage.initialize().await.unwrap();
        let protected_owner = seeded_series_owner(&ep1, &[(&ep1, 1), (&ep2, 2)]);
        let consumed_owner = seeded_series_owner(&ep3, &[(&ep3, 3)]);
        let uuid_protected = protected_owner.uuid.clone();
        let uuid_consumed = consumed_owner.uuid.clone();
        seed.storage.store(&protected_owner).await.unwrap();
        seed.storage.store(&consumed_owner).await.unwrap();

        // Only dir_a is consumed: protected_owner has ep1 in unconsumed
        // dir_b, so the merge defers and both owners stay as stored
        // without creating a second series row for ep2.
        let partial = two_dir_series_processor(
            storage.path(),
            dir_a.path(),
            dir_b.path(),
            Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]),
        );
        let partial_result = partial.scan(false).await.expect("partial scan");
        assert_eq!(
            (
                partial_result.files_added,
                partial_result.files_updated,
                partial_result.files_removed,
                partial_result.errors
            ),
            (0, 0, 0, 0)
        );
        let after_partial = partial.get_all_entries().await.unwrap();
        let mut stored_uuids: Vec<String> = after_partial.iter().map(|entry| entry.uuid.clone()).collect();
        stored_uuids.sort();
        let mut expected_uuids = vec![uuid_protected.clone(), uuid_consumed.clone()];
        expected_uuids.sort();
        assert_eq!(stored_uuids, expected_uuids, "owners stay untouched while an owner is protected");
        let ep2_str = ep2.to_string_lossy().into_owned();
        let rows_owning_ep2 =
            after_partial.iter().filter(|entry| series_episode_paths(entry).contains(&ep2_str)).count();
        assert_eq!(rows_owning_ep2, 1, "consumed episode ep2 must not appear in two series rows");

        // Next full scan consumes both directories: the merge runs and
        // retires both old owners after the merged row commits.
        let full = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
        let full_result = full.scan(false).await.expect("full scan");
        assert_eq!(full_result.errors, 0);
        let after_full = full.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&after_full), vec!["series"]);
        assert_ne!(after_full[0].uuid, uuid_protected);
        assert_ne!(after_full[0].uuid, uuid_consumed);
        let mut all_three = vec![
            ep1.to_string_lossy().into_owned(),
            ep2.to_string_lossy().into_owned(),
            ep3.to_string_lossy().into_owned(),
        ];
        all_three.sort();
        assert_eq!(series_episode_paths(&after_full[0]), all_three);
        let status = full.catalog_status().await.unwrap();
        assert_eq!((status.series, status.episodes, status.total_items), (1, 3, 1));
    }

    #[tokio::test]
    async fn series_reconcile_defers_merge_when_non_primary_episode_is_protected() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let ep1 = dir_b.path().join("Show.S01E01.mkv");
        let ep2 = dir_a.path().join("Show.S01E02.mkv");
        let ep3 = dir_a.path().join("Show.S01E03.mkv");
        tokio::fs::write(&ep1, b"episode 1").await.unwrap();
        tokio::fs::write(&ep2, b"episode 2").await.unwrap();
        tokio::fs::write(&ep3, b"episode 3").await.unwrap();

        let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
        seed.storage.initialize().await.unwrap();
        // Primary file_path sits in consumed dir_a (ep2) while stored
        // episode ep1 sits in unconsumed dir_b: whole-entry protection
        // still defers the merge.
        let non_primary_protected = seeded_series_owner(&ep2, &[(&ep2, 2), (&ep1, 1)]);
        let second_consumed = seeded_series_owner(&ep3, &[(&ep3, 3)]);
        let uuid_non_primary = non_primary_protected.uuid.clone();
        let uuid_second = second_consumed.uuid.clone();
        seed.storage.store(&non_primary_protected).await.unwrap();
        seed.storage.store(&second_consumed).await.unwrap();

        let partial = two_dir_series_processor(
            storage.path(),
            dir_a.path(),
            dir_b.path(),
            Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]),
        );
        let result = partial.scan(false).await.expect("partial scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
        let kept_entries = partial.get_all_entries().await.unwrap();
        let mut kept_uuids: Vec<String> = kept_entries.iter().map(|entry| entry.uuid.clone()).collect();
        kept_uuids.sort();
        let mut expected_kept = vec![uuid_non_primary, uuid_second];
        expected_kept.sort();
        assert_eq!(kept_uuids, expected_kept);
    }

    #[tokio::test]
    async fn overlapping_recording_root_does_not_drop_movie_from_catalog() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let movie = media_root.path().join("Feature.Film.2024.mkv");
        tokio::fs::write(&movie, b"fake movie").await.unwrap();

        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "dvr".to_string(),
                    content_type: LibraryContentType::Recording,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "movies".to_string(),
                    content_type: LibraryContentType::Movie,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
        let result = processor.scan(false).await.expect("scan with overlapping recording root");
        assert_eq!(result.errors, 0);
        let entries = processor.get_all_entries().await.unwrap();
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].file_path, movie.to_string_lossy().into_owned());
        let status = processor.catalog_status().await.unwrap();
        assert_eq!((status.movies, status.total_items), (1, 1));
    }

    #[tokio::test]
    async fn recording_root_video_consumption_keeps_disabled_movie_row_and_exposes_dvr_discovery() {
        use shared::model::InputType;
        use tuliprox_core::model::ConfigInput;

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let movie = media_root.path().join("Feature.Film.2024.mkv");
        tokio::fs::write(&movie, b"fake movie").await.unwrap();

        let make_config = |movie_enabled: bool| {
            LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        enabled: movie_enabled,
                        path: media_root.path().to_string_lossy().into_owned(),
                        name: "movies".to_string(),
                        content_type: LibraryContentType::Movie,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        enabled: true,
                        path: media_root.path().to_string_lossy().into_owned(),
                        name: "dvr".to_string(),
                        content_type: LibraryContentType::Recording,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            })
        };
        let dvr_video_input = vec![Arc::new(ConfigInput {
            name: Arc::from("dvr_video"),
            input_type: InputType::Library,
            enabled: true,
            directories: vec![Arc::from("dvr")],
            radio: None,
            ..ConfigInput::default()
        })];
        let all_video_input = vec![Arc::new(ConfigInput {
            name: Arc::from("all_video"),
            input_type: InputType::Library,
            enabled: true,
            ..ConfigInput::default()
        })];

        let initial_processor =
            LibraryProcessor::new(make_config(true), None, reqwest::Client::new(), storage.path().to_str().unwrap())
                .with_scan_inputs(&all_video_input);
        let initial_scan = initial_processor.scan(false).await.expect("initial movie scan");
        assert_eq!((initial_scan.files_added, initial_scan.errors), (1, 0));
        let initial_entries = initial_processor.get_all_entries().await.unwrap();
        assert_eq!(initial_entries.len(), 1);
        let movie_uuid = initial_entries[0].uuid.clone();

        // Disable the Movie root while the Recording root stays enabled and selected by a video input.
        let disabled_cfg = make_config(false);
        let dvr_scanner = LibraryScanner::new(disabled_cfg.clone())
            .with_consumption(consumption_from_inputs(&dvr_video_input, &disabled_cfg.scan_directories));
        let dvr_files = dvr_scanner.scan_all().await.expect("dvr discovery");
        assert_eq!(dvr_files.len(), 1, "Recording discoveries stay available to the DVR projection");
        assert_eq!(dvr_files[0].content_type, LibraryContentType::Recording);

        let disabled_processor =
            LibraryProcessor::new(disabled_cfg, None, reqwest::Client::new(), storage.path().to_str().unwrap())
                .with_scan_inputs(&dvr_video_input);
        let disabled_scan = disabled_processor.scan(false).await.expect("scan with disabled movie root");
        assert_eq!((disabled_scan.files_removed, disabled_scan.errors), (0, 0));
        let kept_entries = disabled_processor.get_all_entries().await.unwrap();
        assert_eq!(kept_entries.len(), 1, "cached Movie row must stay for re-enable");
        assert_eq!(kept_entries[0].uuid, movie_uuid);

        // Also when Movie root is enabled, selecting only the Recording root keeps the unconsumed Movie row.
        let unconsumed_movie_cfg = make_config(true);
        let unconsumed_processor =
            LibraryProcessor::new(unconsumed_movie_cfg, None, reqwest::Client::new(), storage.path().to_str().unwrap())
                .with_scan_inputs(&dvr_video_input);
        let unconsumed_scan = unconsumed_processor.scan(false).await.expect("scan with only dvr selected");
        assert_eq!((unconsumed_scan.files_removed, unconsumed_scan.errors), (0, 0));
        let still_kept = unconsumed_processor.get_all_entries().await.unwrap();
        assert_eq!(still_kept.len(), 1);
        assert_eq!(still_kept[0].uuid, movie_uuid);
    }

    #[tokio::test]
    async fn series_reconcile_defers_whole_connected_component_in_both_group_orders() {
        for reverse in [false, true] {
            let storage = tempfile::tempdir().unwrap();
            let dir_a = tempfile::tempdir().unwrap();
            let dir_b = tempfile::tempdir().unwrap();
            let alpha_episode = dir_a.path().join("ShowA.S01E01.mkv");
            let bravo_first = dir_a.path().join("ShowB.S01E01.mkv");
            let bravo_second = dir_a.path().join("ShowB.S01E02.mkv");
            let bravo_protected = dir_b.path().join("ShowB.S01E03.mkv");
            tokio::fs::write(&alpha_episode, b"episode 1").await.unwrap();
            tokio::fs::write(&bravo_first, b"episode 1").await.unwrap();
            tokio::fs::write(&bravo_second, b"episode 2").await.unwrap();
            tokio::fs::write(&bravo_protected, b"episode 3").await.unwrap();

            let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
            seed.storage.initialize().await.unwrap();
            // Shared owner is entirely in consumed dir_a (not protected on its own),
            // while ShowB also touches protected_owner (which has bravo_protected in unconsumed dir_b).
            let shared_owner = seeded_series_owner(&alpha_episode, &[(&alpha_episode, 1), (&bravo_first, 1)]);
            let protected_owner = seeded_series_owner(&bravo_protected, &[(&bravo_protected, 3), (&bravo_second, 2)]);
            let shared_uuid = shared_owner.uuid.clone();
            let protected_uuid = protected_owner.uuid.clone();
            let expected_shared_paths = series_episode_paths(&shared_owner);
            let expected_protected_paths = series_episode_paths(&protected_owner);
            seed.storage.store(&shared_owner).await.unwrap();
            seed.storage.store(&protected_owner).await.unwrap();

            let partial = two_dir_series_processor(
                storage.path(),
                dir_a.path(),
                dir_b.path(),
                Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]),
            );
            let result = partial.scan_with_series_order(reverse).await.expect("ordered partial scan");
            assert_eq!(
                (result.files_added, result.files_updated, result.files_removed, result.errors),
                (0, 0, 0, 0),
                "reverse={reverse}: component deferral must write nothing when all scanned episodes already exist"
            );
            let entries = partial.get_all_entries().await.unwrap();
            assert_eq!(entries.len(), 2, "reverse={reverse}: both owners must stay untouched");
            let kept_shared = entries.iter().find(|entry| entry.uuid == shared_uuid).expect("shared owner kept");
            let kept_protected =
                entries.iter().find(|entry| entry.uuid == protected_uuid).expect("protected owner kept");
            assert_eq!(series_episode_paths(kept_shared), expected_shared_paths, "reverse={reverse}");
            assert_eq!(series_episode_paths(kept_protected), expected_protected_paths, "reverse={reverse}");
        }
    }

    #[tokio::test]
    async fn deferred_series_group_with_new_or_changed_episode_reports_incomplete_scan() {
        let storage = tempfile::tempdir().unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let ep1 = dir_b.path().join("Show.S01E01.mkv");
        let ep2 = dir_a.path().join("Show.S01E02.mkv");
        let ep3 = dir_a.path().join("Show.S01E03.mkv");
        tokio::fs::write(&ep1, b"episode 1").await.unwrap();
        tokio::fs::write(&ep2, b"episode 2").await.unwrap();
        tokio::fs::write(&ep3, b"episode 3").await.unwrap();

        let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
        seed.storage.initialize().await.unwrap();
        let protected_owner = seeded_series_owner(&ep1, &[(&ep1, 1), (&ep2, 2)]);
        let consumed_owner = seeded_series_owner(&ep3, &[(&ep3, 3)]);
        seed.storage.store(&protected_owner).await.unwrap();
        seed.storage.store(&consumed_owner).await.unwrap();

        // Add a brand-new episode in consumed dir_a while protected_owner blocks the merge.
        let ep4 = dir_a.path().join("Show.S01E04.mkv");
        tokio::fs::write(&ep4, b"episode 4").await.unwrap();

        let partial = two_dir_series_processor(
            storage.path(),
            dir_a.path(),
            dir_b.path(),
            Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]),
        );
        let result = partial.scan_for_target_rebuild().await.expect("scan_for_target_rebuild");
        assert_eq!(
            (result.files_added, result.files_updated, result.files_removed, result.errors),
            (0, 0, 0, 1),
            "deferred series group with an unsaved new episode must report an error so callers see an incomplete scan"
        );
        let entries = partial.get_all_entries().await.unwrap();
        let ep4_str = ep4.to_string_lossy().into_owned();
        assert!(entries.iter().all(|entry| !series_episode_paths(entry).contains(&ep4_str)));
    }

    #[tokio::test]
    async fn deferred_series_with_episode_now_discovered_as_track_reports_incomplete_scan() {
        use super::super::scanner::DirectoryConsumption;

        let storage = tempfile::tempdir().unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let ep1 = dir_b.path().join("Show.S01E01.mkv");
        let ep2 = dir_a.path().join("Show.S01E02.mkv");
        let ep3 = dir_a.path().join("Show.S01E03.mkv");
        // The stored S01E04 episode uses an extension the audio list now
        // claims, so this scan discovers it as a music track, not as a
        // series episode of any series group.
        let stale = dir_a.path().join("Show.S01E04.mp4");
        tokio::fs::write(&ep1, b"episode 1").await.unwrap();
        tokio::fs::write(&ep2, b"episode 2").await.unwrap();
        tokio::fs::write(&ep3, b"episode 3").await.unwrap();
        tokio::fs::write(&stale, b"episode 4").await.unwrap();

        let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
        seed.storage.initialize().await.unwrap();
        let protected_owner = seeded_series_owner(&ep1, &[(&ep1, 1), (&ep2, 2), (&stale, 4)]);
        let consumed_owner = seeded_series_owner(&ep3, &[(&ep3, 3)]);
        let protected_uuid = protected_owner.uuid.clone();
        seed.storage.store(&protected_owner).await.unwrap();
        seed.storage.store(&consumed_owner).await.unwrap();

        // dir_b stays unconsumed, so the merge of the two owners defers.
        // The stale episode lies in consumed dir_a and no series group
        // discovers it in this scan, so the deferred group is incomplete
        // even though a track group discovers the same file path.
        let partial = two_dir_series_processor(
            storage.path(),
            dir_a.path(),
            dir_b.path(),
            Some(vec![DirectoryConsumption { video: true, music: true }, DirectoryConsumption::default()]),
        );
        let result = partial.scan(false).await.expect("partial scan");
        assert_eq!(
            (result.files_added, result.files_updated, result.files_removed, result.errors),
            (1, 0, 0, 1),
            "track row is written, and the deferred series group holding the stale episode must report an error"
        );
        let entries = partial.get_all_entries().await.unwrap();
        assert_eq!(entries.len(), 3, "both series owners stay, plus the new track row");
        let stale_str = stale.to_string_lossy().into_owned();
        let kept_protected = entries.iter().find(|entry| entry.uuid == protected_uuid).expect("protected owner kept");
        assert!(
            series_episode_paths(kept_protected).contains(&stale_str),
            "deferred series row keeps the stale episode as stored"
        );
        let track_rows: Vec<&MetadataCacheEntry> = entries
            .iter()
            .filter(|entry| entry.file_path == stale_str && matches!(entry.metadata, MediaMetadata::Music(_)))
            .collect();
        assert_eq!(track_rows.len(), 1, "the stale episode file is cataloged as a track in this scan");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_utf8_media_file_is_counted_as_skipped_without_catalog_row() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let valid_movie = media_root.path().join("Valid.Movie.2024.mkv");
        let bad_name = OsStr::from_bytes(b"Broken.\xff.Movie.2024.mkv");
        let bad_movie = media_root.path().join(bad_name);
        tokio::fs::write(&valid_movie, b"valid video").await.unwrap();
        tokio::fs::write(&bad_movie, b"non-utf8 video").await.unwrap();

        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![LibraryScanDirectoryDto {
                path: media_root.path().to_string_lossy().into_owned(),
                name: "movies".to_string(),
                content_type: LibraryContentType::Movie,
                ..LibraryScanDirectoryDto::default()
            }],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
        let result = processor.scan(false).await.expect("scan with non-utf8 file");
        assert_eq!(
            result,
            LibraryScanResult {
                files_scanned: 1,
                groups_scanned: 1,
                files_added: 1,
                files_updated: 0,
                files_removed: 0,
                files_skipped: 1,
                errors: 0,
            }
        );
        let entries = processor.get_all_entries().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_path, valid_movie.to_string_lossy().into_owned());
    }
}
