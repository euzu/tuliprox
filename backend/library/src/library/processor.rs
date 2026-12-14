use crate::library::{
    metadata::{
        EpisodeMetadata, MediaMetadata, MetadataCacheEntry, MetadataSource, MusicMetadata, SeriesMetadata,
        TechnicalMetadata,
    },
    metadata_resolver::MetadataResolver,
    metadata_storage::MetadataStorage,
    music::{
        album_directory, find_cover_image_name, find_lyrics_file_name, parse_music_probe, DerivedMusicNames,
        ParsedMusicProbe,
    },
    scanner::{consumption_from_inputs, DirectoryConsumption, LibraryScanner, ScannedMediaFile, SeriesEpisodeFile},
    thumbnail::{self, ThumbnailExtractor},
    MediaGroup, MediaGrouper,
};
use log::{debug, error, info, warn};
use path_clean::PathClean;
use shared::model::{LibraryMetadataFormat, LibraryScanResult, LibraryStatus};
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

/// Uuids claimed, confirmed and deleted in one scan. A uuid enters
/// `claimed` when a group takes it for its row, `confirmed` once the
/// row is stored or found unchanged, and `deleted` after a reconcile
/// delete succeeds. No two groups in one scan claim the same uuid.
/// A failed superseded delete adds to `superseded_delete_errors`,
/// which the scan drains into its error count per group.
#[derive(Debug, Default)]
struct ScanUuidClaims {
    claimed: HashSet<String>,
    confirmed: HashSet<String>,
    deleted: HashSet<String>,
    superseded_delete_errors: usize,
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

/// The classification fingerprint of one scan root: everything that
/// decides a file's kind below the root. The scanner routes files by
/// the two extension lists and the root `content_type`; the classifier
/// routes by the resulting audio flag and the same `content_type`.
fn classification_fingerprint(config: &LibraryConfig, directory: &LibraryScanDirectory) -> String {
    let vod = normalized_extensions(&config.supported_vod_extensions).join(",");
    let audio = normalized_extensions(&config.supported_audio_extensions).join(",");
    let input = format!("vod={vod}\naudio={audio}\ncontent_type={:?}", directory.content_type);
    blake3::hash(input.as_bytes()).to_hex().to_string()
}

/// Whether `path` lies at or below any of `roots`.
fn path_under_any_root(path: &str, roots: &[PathBuf]) -> bool {
    let path = Path::new(path);
    roots.iter().any(|root| path.starts_with(root))
}

/// Whether a stored entry belongs to a frozen root: its own path, or
/// for a series row any stored episode path, lies below the root.
fn entry_under_any_root(entry: &MetadataCacheEntry, roots: &[PathBuf]) -> bool {
    if path_under_any_root(&entry.file_path, roots) {
        return true;
    }
    match &entry.metadata {
        MediaMetadata::Series(series) => series
            .episodes
            .as_ref()
            .is_some_and(|episodes| episodes.iter().any(|episode| path_under_any_root(&episode.file_path, roots))),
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

/// Folder cover cache: `Some(Some(path))` found, `Some(None)` no
/// cover in a readable folder, `None` the listing failed this scan.
type FolderCoverCache = HashMap<PathBuf, Option<Option<PathBuf>>>;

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
    folder_listings: HashMap<PathBuf, Option<Vec<String>>>,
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
        self.scan_with_completeness(force_rescan, super::scanner::ScanCompleteness::BestEffort).await
    }

    /// Uses the same scanner and writer, but refuses incomplete discovery before a target rebuild.
    pub async fn scan_for_target_rebuild(&self) -> Result<LibraryScanResult, std::io::Error> {
        self.scan_with_completeness(false, super::scanner::ScanCompleteness::Complete).await
    }

    #[allow(clippy::too_many_lines)]
    async fn scan_with_completeness(
        &self,
        force_rescan: bool,
        completeness: super::scanner::ScanCompleteness,
    ) -> Result<LibraryScanResult, std::io::Error> {
        info!("Starting Library scan (force_rescan: {force_rescan})");

        // Initialize storage
        self.storage.initialize().await?;

        // Load existing metadata cache
        let mut existing_entries = match completeness {
            super::scanner::ScanCompleteness::Complete => self.storage.load_all_complete().await?,
            super::scanner::ScanCompleteness::BestEffort => self.storage.load_all().await,
        };
        let stored_fingerprints = self.storage.load_scan_fingerprints().await;

        // Scan for media files
        let outcome = self.scanner.scan_all_with_completeness(completeness).await?;
        let scanned_files = outcome.files;
        let failed_paths = outcome.failed_paths;
        let scanned_files_count = scanned_files.len();
        info!("Scanned {scanned_files_count} media files");
        let media_groups = MediaGrouper::group(scanned_files);
        info!("Scanned {} file groups", media_groups.len());

        let mut result = LibraryScanResult {
            files_scanned: scanned_files_count,
            groups_scanned: media_groups.len(),
            files_added: 0,
            files_updated: 0,
            files_removed: 0,
            errors: 0,
        };

        // A root with any failed listing below it is frozen for this
        // scan: no removals, merges, rekeys or series rewrites below
        // it. The failure counts as a scan error and is logged once
        // per failed path below.
        let frozen_roots: Vec<PathBuf> = self
            .config
            .scan_directories
            .iter()
            .map(|directory| PathBuf::from(&directory.path))
            .filter(|root| failed_paths.iter().any(|failed| failed == root || failed.starts_with(root)))
            .collect();
        let mut seen_failed: std::collections::HashSet<&Path> = std::collections::HashSet::new();
        for failed in &failed_paths {
            if seen_failed.insert(failed.as_path()) {
                warn!("Library discovery failed for {}; catalog entries below it are kept", failed.display());
            }
        }
        result.errors += frozen_roots.len();

        // Classification fingerprints per root. A changed fingerprint
        // rebuilds the root once: its stored entries drop and the scan
        // catalogs the root fresh. A frozen root keeps its entries and
        // its old fingerprint, so the rebuild happens on the next
        // clean scan. A root without a stored fingerprint (first scan
        // of an existing catalog) only stores it, without a rebuild.
        let current_fingerprints: HashMap<String, String> = self
            .config
            .scan_directories
            .iter()
            .map(|directory| (directory.path.clone(), classification_fingerprint(&self.config, directory)))
            .collect();
        let root_is_frozen = |path: &str| frozen_roots.iter().any(|root| root.as_os_str() == path);
        let mut held_fingerprints: HashSet<String> = current_fingerprints
            .iter()
            .filter(|(path, fingerprint)| {
                root_is_frozen(path) && stored_fingerprints.get(*path).is_some_and(|stored| stored != *fingerprint)
            })
            .map(|(path, _)| path.clone())
            .collect();
        let rebuild_roots: Vec<PathBuf> = current_fingerprints
            .iter()
            .filter(|(path, fingerprint)| {
                !root_is_frozen(path) && stored_fingerprints.get(*path).is_some_and(|stored| stored != *fingerprint)
            })
            .map(|(path, _)| PathBuf::from(path))
            .collect();
        if !rebuild_roots.is_empty() {
            for root in &rebuild_roots {
                info!("Classification changed below {}; rebuilding the directory", root.display());
            }
            let mut retained_entries = Vec::with_capacity(existing_entries.len());
            for entry in existing_entries {
                if path_under_any_root(&entry.file_path, &rebuild_roots) {
                    match self.storage.delete_by_uuid(&entry.uuid).await {
                        Ok(()) => result.files_removed += 1,
                        Err(err) => {
                            error!("Failed to drop catalog entry {} for classification rebuild: {err}", entry.uuid);
                            result.errors += 1;
                            if let Some(root) =
                                rebuild_roots.iter().find(|root| Path::new(&entry.file_path).starts_with(root))
                            {
                                held_fingerprints.insert(root.to_string_lossy().into_owned());
                            }
                        }
                    }
                } else {
                    retained_entries.push(entry);
                }
            }
            existing_entries = retained_entries;
        }
        let existing_map: HashMap<_, _> = existing_entries.iter().map(|e| (e.file_path.clone(), e.clone())).collect();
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

        // Process each scanned file
        let mut uuid_claims = ScanUuidClaims::default();
        for group in &media_groups {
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
                )
                .await
            {
                Ok(action) => match action {
                    ProcessAction::Added => result.files_added += 1,
                    ProcessAction::Updated => result.files_updated += 1,
                    ProcessAction::Unchanged => {}
                },
                Err(e) => {
                    error!("Error processing {group}: {e}");
                    result.errors += 1;
                }
            }
            result.errors += uuid_claims.superseded_delete_errors;
            uuid_claims.superseded_delete_errors = 0;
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

        for entry in existing_entries {
            // Rows written or confirmed unchanged in this scan stay,
            // as do rows a reconcile already deleted, as does every
            // row of a frozen root.
            if uuid_claims.confirmed.contains(&entry.uuid) || uuid_claims.deleted.contains(&entry.uuid) {
                continue;
            }
            if entry_under_any_root(&entry, &frozen_roots) {
                continue;
            }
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
            let prune = series_absent.unwrap_or_else(|| !scanned_paths.contains(entry.file_path.as_str()))
                && !self.keep_unscanned_entry(&entry, force_rescan);
            if prune {
                debug!("Removing orphaned entry for: {}", entry.file_path);
                if let Err(e) = self.storage.delete_by_uuid(&entry.uuid).await {
                    error!("Failed to delete orphaned entry: {e}");
                    if completeness == super::scanner::ScanCompleteness::Complete {
                        result.errors += 1;
                    }
                } else {
                    result.files_removed += 1;
                }
            }
        }

        if orphan_thumbnail_sweep_needed(ffmpeg_available, music_state.cover_extracted) {
            self.storage.cleanup_orphaned_thumbnails().await;
        }

        // Persist the fingerprints of this scan. Held roots (a deferred
        // rebuild below a frozen root, or a failed rebuild drop) keep
        // their stored fingerprint so the next scan retries. Roots no
        // longer configured drop out of the map.
        if self.config.enabled {
            let mut fingerprints_to_store: HashMap<String, String> = HashMap::new();
            for (path, fingerprint) in &current_fingerprints {
                if held_fingerprints.contains(path) {
                    if let Some(stored) = stored_fingerprints.get(path) {
                        fingerprints_to_store.insert(path.clone(), stored.clone());
                    }
                } else {
                    fingerprints_to_store.insert(path.clone(), fingerprint.clone());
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

    /// Whether a path sits under a configured directory that no
    /// enabled input consumes for this kind in this scan.
    fn path_unconsumed(&self, path: &Path, music: bool) -> bool {
        let mut contained = false;
        for (index, dir) in self.config.scan_directories.iter().enumerate() {
            if !path.starts_with(Path::new(&dir.path)) {
                continue;
            }
            contained = true;
            if dir.enabled && self.scanner.consumption_for(index).allows(music) {
                return false;
            }
        }
        contained
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_group(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, MetadataCacheEntry>,
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        music_state: &mut MusicScanState,
        frozen_roots: &[PathBuf],
        claims: &mut ScanUuidClaims,
        path_owners: &PathOwnerIndex<'_>,
    ) -> Result<ProcessAction, LibraryProcessError> {
        match group {
            MediaGroup::Movie { .. } => {
                self.process_movie(group, existing_map, force_rescan, can_probe, can_extract_thumbnails, claims).await
            }
            MediaGroup::Series { episodes, .. } => {
                // A series below a frozen root stays as stored: no
                // rebuild, merge or rekey in this scan. Single movie
                // and track files below the root still add or update.
                if episodes.iter().any(|episode| path_under_any_root(&episode.file.file_path, frozen_roots)) {
                    return Ok(ProcessAction::Unchanged);
                }
                self.process_series_group(
                    group,
                    path_owners,
                    force_rescan,
                    can_probe,
                    can_extract_thumbnails,
                    frozen_roots,
                    claims,
                )
                .await
            }
            MediaGroup::Track { .. } => {
                self.process_track(group, existing_map, force_rescan, music_state, claims).await
            }
        }
    }

    /// Processes one music track: embedded tags win over folder and file
    /// name derivation. No network service takes part.
    async fn process_track(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, MetadataCacheEntry>,
        force_rescan: bool,
        music_state: &mut MusicScanState,
        claims: &mut ScanUuidClaims,
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Track { file, .. } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected track to resolve but got {group}")));
        };

        let (entry, status) = if let Some(existing_entry) = existing_map.get(&file.file_path) {
            // A uuid another group already claimed in this scan (for
            // example a series row that reused it) is not reused: the
            // track writes under a fresh uuid instead. A series row is
            // never reused for a single track either; it stays stored
            // until its own group or the next clean rebuild handles it.
            let (uuid, reused) = if matches!(existing_entry.metadata, MediaMetadata::Series(_)) {
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else {
                claim_scan_uuid(claims, &existing_entry.uuid, &file.file_path)
            };
            // The sidecar shortcut only serves music entries whose probe completed.
            let sidecar_shortcut = reused
                && matches!(&existing_entry.metadata, MediaMetadata::Music(music) if !music.probe_incomplete || !music_state.can_probe);
            if !force_rescan && sidecar_shortcut && !existing_entry.is_file_modified(file, 0, 0) {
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
        // no cover stored, embedded art still gets its attempt.
        let folder_cover = match find_folder_cover(&file.path, &mut music_state.folder_covers).await {
            Ok(found) => found,
            Err(err) => {
                error!("Failed to read folder cover for {}: {err}", file.file_path);
                if stored.cover_path.is_some() || existing_entry.thumbnail_hash.is_some() {
                    return Ok(ProcessAction::Unchanged);
                }
                None
            }
        };
        let lyrics_path = match find_track_lyrics_path(file, music_state).await {
            Ok(path) => path,
            Err(err) => {
                error!("Failed to read lyrics sidecars for {}: {err}", file.file_path);
                return Ok(ProcessAction::Unchanged);
            }
        };
        let (cover_path, thumbnail_hash) = if let Some(found) = &folder_cover {
            (Some(found.to_string_lossy().into_owned()), None)
        } else {
            let album_dir = album_directory(&file.path);
            let folder_stored = stored.cover_path.as_deref().is_some_and(|stored_path| {
                let parent = Path::new(stored_path).parent();
                parent == file.path.parent() || parent == Some(album_dir.as_path())
            });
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
        let album_dir = album_directory(&file.path);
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
        let MediaGroup::Track { file, artist, album, title, track, disc, year } = group else {
            return (MediaMetadata::Music(MusicMetadata::default()), None);
        };

        let probe = if music_state.can_probe { self.probe_music_file(&file.file_path).await } else { None };
        let tags = probe.as_ref().map(|parsed| &parsed.tags);
        let tag_title = tags.and_then(|tags| tags.title.clone());
        let tag_artist = tags.and_then(|tags| tags.artist.clone());
        let tag_album_artist = tags.and_then(|tags| tags.album_artist.clone());
        let tag_album = tags.and_then(|tags| tags.album.clone());
        let tag_artists = tags.map_or_else(Vec::new, |tags| tags.artists.clone());
        let tag_album_artists = tags.map_or_else(Vec::new, |tags| tags.album_artists.clone());
        let has_tags = tags.is_some_and(crate::library::music::MusicTags::has_any_tag);

        let derived = DerivedMusicNames {
            artist: artist.clone(),
            album: album.clone(),
            title: title.clone(),
            track: *track,
            disc: *disc,
            year: *year,
        };

        // The album artist falls back to the display artist, so a track
        // without an album artist tag still groups under its artist.
        let display_artist = tag_artist
            .clone()
            .or_else(|| tag_artists.first().cloned())
            .or_else(|| tag_album_artist.clone())
            .unwrap_or_else(|| derived.artist.clone());
        let album_artist =
            tag_album_artist.clone().or_else(|| tag_artist.clone()).unwrap_or_else(|| display_artist.clone());
        let artists = if tag_artists.is_empty() { vec![display_artist.clone()] } else { tag_artists };
        let album_artists = if tag_album_artists.is_empty() { vec![album_artist.clone()] } else { tag_album_artists };

        let stored_cover = stored_sidecars.as_ref().map(|stored| (stored.0.clone(), stored.1.clone()));
        let cover = self.resolve_music_cover(file, probe.as_ref(), music_state, stored_cover).await;
        let lyrics_path = match find_track_lyrics_path(file, music_state).await {
            Ok(path) => path,
            Err(err) => {
                warn!("Failed to read lyrics sidecars for {}: {err}", file.file_path);
                stored_sidecars.as_ref().and_then(|stored| stored.2.clone())
            }
        };
        let now = chrono::Utc::now().timestamp();

        let metadata = MusicMetadata {
            title: tag_title.unwrap_or(derived.title),
            artist: display_artist,
            album_artist: Some(album_artist),
            album: tag_album.unwrap_or(derived.album),
            track: tags.and_then(|tags| tags.track).or(derived.track),
            disc: tags.and_then(|tags| tags.disc).or(derived.disc),
            year: tags.and_then(|tags| tags.year).or(derived.year),
            genre: tags.and_then(|tags| tags.genre.clone()),
            duration_secs: probe.as_ref().and_then(|parsed| parsed.duration_secs),
            bit_rate_kbps: probe.as_ref().and_then(|parsed| parsed.bit_rate_kbps),
            sample_rate: probe.as_ref().and_then(|parsed| parsed.sample_rate),
            bit_depth: probe.as_ref().and_then(|parsed| parsed.bit_depth),
            channels: probe.as_ref().and_then(|parsed| parsed.channels),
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
            album_artist_sort: tags.and_then(|tags| tags.album_artist_sort.clone()),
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
        };
        (MediaMetadata::Music(metadata), cover.1)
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
        match find_folder_cover(&file.path, &mut music_state.folder_covers).await {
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
        let album_dir = album_directory(&file.path);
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
    async fn process_movie(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, MetadataCacheEntry>,
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        claims: &mut ScanUuidClaims,
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Movie { file, .. } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected movie to resolve but got {group}")));
        };
        // Check if file already exists in cache
        let (mut cache_entry, status) = if let Some(existing_entry) = existing_map.get(&file.file_path) {
            // The unchanged shortcut only serves the kind this path
            // builds: an entry cached under another kind must rebuild
            // even when unchanged. The fingerprint rebuild normally
            // drops such a row first; this check still covers a root
            // whose rebuild is deferred below a failed listing and a
            // catalog that predates stored fingerprints. A series row
            // is never reused for a single movie.
            let kind_matches = matches!(existing_entry.metadata, MediaMetadata::Movie(_));
            let (uuid, reused) = if matches!(existing_entry.metadata, MediaMetadata::Series(_)) && !kind_matches {
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else {
                claim_scan_uuid(claims, &existing_entry.uuid, &file.file_path)
            };
            if !force_rescan && kind_matches && reused && !existing_entry.is_file_modified(file, 0, 0) {
                debug!("File unchanged, skipping: {}", file.file_path);
                claims.confirmed.insert(uuid);
                return Ok(ProcessAction::Unchanged);
            }

            debug!("File modified, updating metadata: {}", file.file_path);
            let mut metadata = self.resolve_metadata(group).await?;
            self.enrich_movie_metadata_with_ffprobe(&mut metadata, &file.file_path, can_probe).await;

            let entry = MetadataCacheEntry {
                uuid,
                file_path: file.file_path.clone(),
                file_size: file.size_bytes,
                file_modified: file.modified_timestamp,
                metadata,
                thumbnail_hash: existing_entry.thumbnail_hash.clone(),
                thumbnail_mtime: existing_entry.thumbnail_mtime,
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
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        frozen_roots: &[PathBuf],
        claims: &mut ScanUuidClaims,
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Series { show_key, episodes } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected series to resolve but got {group}")));
        };
        let series_file_path = episodes
            .iter()
            .find_map(
                |episode| {
                    if episode.file.file_path.is_empty() {
                        None
                    } else {
                        Some(episode.file.file_path.clone())
                    }
                },
            )
            .unwrap_or_else(|| show_key.to_string());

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

        // An owner row with episodes below a frozen root stays as
        // stored, so this group does not rebuild, merge or rekey it.
        if owner_rows.iter().any(|owner| entry_under_any_root(owner, frozen_roots)) {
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
        // (paths and file identities), and no other owner row.
        if !force_rescan {
            if let Some(canonical) = canonical_row {
                if owner_rows.len() == 1
                    && per_file_rows.is_empty()
                    && series_row_matches_scan(canonical, episodes, &retained_episodes)
                {
                    debug!("File unchanged, skipping: {show_key}");
                    claims.confirmed.insert(canonical_uuid);
                    return Ok(ProcessAction::Unchanged);
                }
            }
        }

        let status = if canonical_row.is_some() || !owner_rows.is_empty() || !per_file_rows.is_empty() {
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
        // confirmed in this scan stays. A failed delete leaves the
        // row in place and counts as a scan error, so the scan does
        // not look complete; the next scan sees the same owners (the
        // unchanged shortcut needs no other owner) and retries.
        let mut superseded: Vec<String> = owner_rows
            .iter()
            .filter(|owner| owner.uuid != canonical_uuid && !claims.confirmed.contains(&owner.uuid))
            .map(|owner| owner.uuid.clone())
            .collect();
        superseded.extend(
            per_file_rows
                .iter()
                .filter(|row| row.uuid != canonical_uuid && !claims.confirmed.contains(&row.uuid))
                .map(|row| row.uuid.clone()),
        );
        superseded.sort();
        superseded.dedup();
        claims.confirmed.insert(canonical_uuid);
        for uuid in superseded {
            match self.storage.delete_by_uuid(&uuid).await {
                Ok(()) => {
                    claims.deleted.insert(uuid);
                }
                Err(err) => {
                    error!("Failed to delete superseded catalog entry {uuid}: {err}");
                    claims.superseded_delete_errors += 1;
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

    // Gets all cached metadata entries
    pub async fn get_all_entries(&self) -> Vec<MetadataCacheEntry> { self.storage.load_all().await }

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

/// Finds the sidecar `.lrc` lyrics file for a track, by matching the
/// file stem in the track folder. Folder listings cache per directory,
/// so each directory reads once per scan.
async fn find_track_lyrics_path(
    file: &ScannedMediaFile,
    music_state: &mut MusicScanState,
) -> Result<Option<String>, io::Error> {
    let Some(dir) = file.path.parent() else {
        return Ok(None);
    };
    if !music_state.folder_listings.contains_key(dir) {
        match read_dir_names(dir).await {
            Ok(names) => {
                music_state.folder_listings.insert(dir.to_path_buf(), Some(names));
            }
            Err(err) => {
                // A failed listing reads as unknown for the rest of
                // the scan, so later tracks skip the retry.
                music_state.folder_listings.insert(dir.to_path_buf(), None);
                return Err(err);
            }
        }
    }
    let Some(Some(names)) = music_state.folder_listings.get(dir) else {
        return Err(io::Error::other("cached folder listing failure"));
    };
    let Some(file_name) = file.path.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let Some(found) = find_lyrics_file_name(names, file_name) else {
        return Ok(None);
    };
    Ok(Some(dir.join(found).to_string_lossy().into_owned()))
}

async fn read_dir_names(dir: &Path) -> Result<Vec<String>, io::Error> {
    let mut read_dir = tokio::fs::read_dir(dir).await?;
    let mut names = Vec::new();
    while let Some(entry) = read_dir.next_entry().await? {
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// Finds a folder cover image for a track: the track folder first, then
/// the album folder above a disc folder. Lookup results cache per
/// directory, so each directory reads once per scan.
async fn find_folder_cover(file_path: &Path, cache: &mut FolderCoverCache) -> Result<Option<PathBuf>, io::Error> {
    let Some(track_dir) = file_path.parent() else {
        return Ok(None);
    };
    if let Some(found) = find_cover_in_dir_cached(track_dir, cache).await? {
        return Ok(Some(found));
    }
    let album_dir = album_directory(file_path);
    if album_dir == track_dir {
        return Ok(None);
    }
    find_cover_in_dir_cached(&album_dir, cache).await
}

async fn find_cover_in_dir_cached(dir: &Path, cache: &mut FolderCoverCache) -> Result<Option<PathBuf>, io::Error> {
    if let Some(cached) = cache.get(dir) {
        return match cached {
            Some(found) => Ok(found.clone()),
            None => Err(io::Error::other("cached folder listing failure")),
        };
    }
    match find_cover_in_dir(dir).await {
        Ok(found) => {
            cache.insert(dir.to_path_buf(), Some(found.clone()));
            Ok(found)
        }
        Err(err) => {
            // A failed listing reads as unknown for the rest of the
            // scan, so later tracks skip the retry.
            cache.insert(dir.to_path_buf(), None);
            Err(err)
        }
    }
}

async fn find_cover_in_dir(dir: &Path) -> Result<Option<PathBuf>, io::Error> {
    let mut read_dir = tokio::fs::read_dir(dir).await?;
    let mut names = Vec::new();
    while let Some(entry) = read_dir.next_entry().await? {
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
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
        assert_eq!(catalog_kinds(&video_only.get_all_entries().await), vec!["movie"]);

        // Both kinds: the mp3 joins the catalog.
        let both = processor(vec![library_input(true), music_input.clone()]);
        let result = both.scan(false).await.expect("both-kinds scan");
        assert_eq!((result.files_scanned, result.files_added), (2, 1));
        assert_eq!(catalog_kinds(&both.get_all_entries().await), vec!["movie", "music"]);
        let snapshot = |entries: &[MetadataCacheEntry]| {
            let mut pairs: Vec<(String, String)> =
                entries.iter().map(|entry| (entry.file_path.clone(), entry.uuid.clone())).collect();
            pairs.sort();
            pairs
        };
        let catalogued = snapshot(&both.get_all_entries().await);
        assert_eq!(catalogued.len(), 2);

        // No consuming input: nothing scans and nothing is probed, and
        // the catalogued entries stay untouched.
        let none = processor(vec![]);
        let result = none.scan(false).await.expect("no-consumer scan");
        assert_eq!(
            (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
            (0, 0, 0, 0)
        );
        assert_eq!(snapshot(&none.get_all_entries().await), catalogued);

        // A disabled input consumes nothing either, so the entries stay.
        let disabled = processor(vec![library_input(false), {
            let mut music = (*music_input).clone();
            music.enabled = false;
            Arc::new(music)
        }]);
        let result = disabled.scan(false).await.expect("disabled-inputs scan");
        assert_eq!((result.files_scanned, result.files_removed), (0, 0));
        assert_eq!(snapshot(&disabled.get_all_entries().await), catalogued);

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
        assert_eq!(snapshot(&both_again.get_all_entries().await), catalogued);

        // One kind unconsumed: only that kind scans, the other kind
        // stays in the catalog.
        let video_only = processor(vec![library_input(true)]);
        let result = video_only.scan(false).await.expect("video-only rescan");
        assert_eq!(
            (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
            (1, 0, 0, 0)
        );
        assert_eq!(catalog_kinds(&video_only.get_all_entries().await), vec!["movie", "music"]);

        // Direct consumption: music only over the same directory.
        let music_only =
            LibraryProcessor::new(config.clone(), None, reqwest::Client::new(), storage.path().to_str().unwrap())
                .with_directory_consumption(vec![DirectoryConsumption { video: false, music: true }]);
        let result = music_only.scan(false).await.expect("music-only scan");
        assert_eq!(
            (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
            (1, 0, usize::from(can_probe), 0)
        );
        assert_eq!(catalog_kinds(&music_only.get_all_entries().await), vec!["movie", "music"]);

        // A force rescan keeps the pruning behavior: with no consumer
        // it removes the unscanned entries.
        let forced = processor(vec![]);
        let result = forced.scan(true).await.expect("forced no-consumer scan");
        assert_eq!((result.files_scanned, result.files_removed), (0, 2));
        assert!(forced.get_all_entries().await.is_empty());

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
        assert!(removed.get_all_entries().await.is_empty());
    }

    #[tokio::test]
    async fn find_folder_cover_caches_directory_lookups() {
        let temp = tempfile::tempdir().unwrap();
        tokio::fs::write(temp.path().join("cover.jpg"), b"cover").await.unwrap();
        let mut cache = HashMap::new();
        let first = find_folder_cover(&temp.path().join("01 - One.mp3"), &mut cache).await.unwrap();
        let second = find_folder_cover(&temp.path().join("02 - Two.mp3"), &mut cache).await.unwrap();
        assert_eq!(first, second);
        let cover_name =
            first.as_ref().and_then(|path| path.file_name()).map(|name| name.to_string_lossy().into_owned());
        assert_eq!(cover_name.as_deref(), Some("cover.jpg"));
        assert_eq!(cache.len(), 1);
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
        };
        let probe = ParsedMusicProbe { has_cover_art: true, ..ParsedMusicProbe::default() };
        let hash = "coverhash123".to_string();
        let mut state = MusicScanState {
            can_probe: false,
            cover_hashes: HashMap::from([(album_dir.clone(), Some(hash.clone()))]),
            cover_attempts: HashMap::new(),
            folder_covers: HashMap::from([(album_dir.clone(), None)]),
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
            folder_covers: HashMap::from([(album_dir.clone(), None)]),
            folder_listings: HashMap::from([(album_dir.clone(), Some(vec!["01 - Song.mp3".to_string()]))]),
            ffmpeg_available: Some(false),
            cover_extracted: false,
        };
        let action = processor.refresh_track_sidecars(&file, &existing, &mut failed_state).await.expect("refresh");
        assert_eq!(action, ProcessAction::Updated);
        let entries = processor.get_all_entries().await;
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
        }
    }

    fn track_group(file: ScannedMediaFile) -> MediaGroup {
        MediaGroup::Track {
            file,
            artist: "Artist".to_string(),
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
        let existing_map: HashMap<String, MetadataCacheEntry> =
            [(file.file_path.clone(), existing)].into_iter().collect();
        let mut state = music_state(false);
        let action = processor
            .process_track(&track_group(file.clone()), &existing_map, false, &mut state, &mut ScanUuidClaims::default())
            .await
            .unwrap();
        assert_eq!(action, ProcessAction::Updated);
        let stored = processor.get_all_entries().await;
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
        state.cover_hashes.insert(album_directory(&file.path), Some("embeddedhash".to_string()));
        let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
        assert_eq!(action, ProcessAction::Updated);
        let entries = processor.get_all_entries().await;
        let music = match &entries[0].metadata {
            MediaMetadata::Music(music) => music,
            other => panic!("expected music entry, got {other:?}"),
        };
        let expected_path = processor.storage.get_thumbnail_path("embeddedhash").to_string_lossy().into_owned();
        assert_eq!(music.cover_path.as_deref(), Some(expected_path.as_str()));
        assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("embeddedhash"));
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
        let entries = processor.get_all_entries().await;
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
                &mut ScanUuidClaims::default(),
            )
            .await
            .unwrap();
        assert_eq!(first, ProcessAction::Added);
        let loaded = processor.get_all_entries().await;
        assert_eq!(loaded.len(), 1);
        match &loaded[0].metadata {
            MediaMetadata::Music(music) => assert!(music.probe_incomplete),
            _ => panic!("expected music entry"),
        }
        let existing_map: HashMap<String, MetadataCacheEntry> =
            loaded.iter().map(|entry| (entry.file_path.clone(), entry.clone())).collect();
        let mut probing_state = music_state(true);
        let second = processor
            .process_track(&track_group(file), &existing_map, false, &mut probing_state, &mut ScanUuidClaims::default())
            .await
            .unwrap();
        assert_eq!(second, ProcessAction::Updated);
        let reloaded = processor.get_all_entries().await;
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
        let stored = MusicMetadata { source: MetadataSource::FilenameParsed, ..MusicMetadata::default() };
        let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
        processor.storage.store(&existing).await.unwrap();
        let existing_map: HashMap<String, MetadataCacheEntry> =
            [(file.file_path.clone(), existing)].into_iter().collect();
        let mut state = music_state(true);
        let action = processor
            .process_track(&track_group(file), &existing_map, false, &mut state, &mut ScanUuidClaims::default())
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
            .process_track(&track_group(file), &HashMap::new(), false, &mut state, &mut ScanUuidClaims::default())
            .await
            .unwrap();
        let loaded = processor.get_all_entries().await;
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
        let existing_map: HashMap<String, MetadataCacheEntry> =
            [(file.file_path.clone(), existing)].into_iter().collect();
        let mut state = music_state(true);
        let action = processor
            .process_track(&track_group(file), &existing_map, false, &mut state, &mut ScanUuidClaims::default())
            .await
            .unwrap();
        assert_eq!(action, ProcessAction::Updated);
        let entries = processor.get_all_entries().await;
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
        let first = find_track_lyrics_path(&file, &mut state).await;
        assert!(first.is_err());
        assert!(state.folder_listings.contains_key(&missing_dir), "failed listing caches as unknown");
        let second = find_track_lyrics_path(&file, &mut state).await;
        assert!(second.is_err());
    }

    #[tokio::test]
    async fn failed_folder_cover_listing_is_cached_for_the_scan() {
        let temp = tempfile::tempdir().unwrap();
        let missing_dir = temp.path().join("missing").join("Album");
        let mut cache = HashMap::new();
        let first = find_folder_cover(&missing_dir.join("01 - Song.mp3"), &mut cache).await;
        assert!(first.is_err());
        assert!(!cache.is_empty(), "failed cover listing caches as unknown");
        let second = find_folder_cover(&missing_dir.join("02 - Two.mp3"), &mut cache).await;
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
        assert_eq!(catalog_kinds_of(&first.get_all_entries().await), vec!["movie", "music"]);

        // The whole scan root is gone: discovery fails, so the root is
        // frozen in this scan and the absence is not read as deleted
        // files. The scan reports the failure as an error.
        tokio::fs::remove_dir_all(media_root.path()).await.unwrap();
        let missing = processor(media_root.path());
        let result = missing.scan(false).await.expect("missing-root scan");
        assert_eq!((result.files_scanned, result.files_removed, result.errors), (0, 0, 1));
        assert_eq!(catalog_kinds_of(&missing.get_all_entries().await), vec!["movie", "music"]);

        // A successful empty listing still prunes the absent files.
        tokio::fs::create_dir_all(media_root.path()).await.unwrap();
        let empty = processor(media_root.path());
        let result = empty.scan(false).await.expect("empty-root scan");
        assert_eq!((result.files_scanned, result.files_removed, result.errors), (0, 2, 0));
        assert!(empty.get_all_entries().await.is_empty());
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
        let initial = first.get_all_entries().await;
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
        let entries = frozen.get_all_entries().await;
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
        let entries = clean.get_all_entries().await;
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
        let initial = audio_first.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
        let music_uuid = initial[0].uuid.clone();

        // mp4 moves to the VOD list. The fingerprint change rebuilds
        // the root once: the music row drops and the unchanged file
        // catalogs fresh as a movie.
        let video_now = make(&["mp4", "mkv"], &["mp3"]);
        let result = video_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (1, 0, 1, 0));
        let entries = video_now.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_ne!(entries[0].uuid, music_uuid);
        let MediaMetadata::Movie(movie) = &entries[0].metadata else { panic!("expected movie entry") };
        assert_eq!(movie.title, "Clip");
        let movie_uuid = entries[0].uuid.clone();

        // A second scan with unchanged config takes the fast path: no
        // rebuild, no rewrite, same uuid.
        let again = make(&["mp4", "mkv"], &["mp3"]);
        let result = again.scan(false).await.expect("unchanged-config scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
        let entries = again.get_all_entries().await;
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
        assert_eq!(catalog_kinds_of(&audio_first.get_all_entries().await), vec!["music"]);

        let video_now = make(&["mkv"], &["mp3"]);
        let result = video_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (1, 0, 1, 0));
        let entries = video_now.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
        let episodes = series.episodes.as_ref().expect("series episodes");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].file_path, episode_path.to_string_lossy().into_owned());

        // Unchanged config again: the fast path, no rebuild.
        let again = make(&["mkv"], &["mp3"]);
        let result = again.scan(false).await.expect("unchanged-config scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));
        assert_eq!(catalog_kinds_of(&again.get_all_entries().await), vec!["series"]);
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
        assert_eq!(catalog_kinds_of(&audio_first.get_all_entries().await), vec!["music", "music"]);

        // The fingerprint rebuild drops both per-file music rows and
        // catalogs the episodes fresh as one series row.
        let video_now = make(&["mkv"], &["mp3"]);
        let result = video_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (1, 0, 2, 0));
        let entries = video_now.get_all_entries().await;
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
        let initial = first.get_all_entries().await;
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

        let entries = frozen.get_all_entries().await;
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
        let entries = clean.get_all_entries().await;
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
        assert_eq!(catalog_kinds_of(&video_first.get_all_entries().await), vec!["movie"]);

        let audio_now = make(&["mp4"], &["mkv"]);
        let result = audio_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (1, 0, 1, 0));
        assert_eq!(catalog_kinds_of(&audio_now.get_all_entries().await), vec!["music"]);

        // Unchanged config again: no rebuild. The fake track only
        // rebuilds when its probe stays incomplete (ffprobe present).
        let can_probe = FfmpegExecutor::new().check_ffprobe_availability().await;
        let again = make(&["mp4"], &["mkv"]);
        let result = again.scan(false).await.expect("unchanged-config scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, usize::from(can_probe), 0));
        assert_eq!(catalog_kinds_of(&again.get_all_entries().await), vec!["music"]);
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
        let initial = movie_first.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
        let movie_uuid = initial[0].uuid.clone();

        // The content_type change alters the fingerprint: the root
        // rebuilds once and the file catalogs as a series episode.
        let auto_now = make(LibraryContentType::Auto);
        let result = auto_now.scan(false).await.expect("content-type scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (1, 0, 1, 0));
        let entries = auto_now.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_ne!(entries[0].uuid, movie_uuid);
        let series_uuid = entries[0].uuid.clone();

        // Unchanged config again: the fast path, no rebuild.
        let again = make(LibraryContentType::Auto);
        let result = again.scan(false).await.expect("unchanged-config scan");
        assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));
        let entries = again.get_all_entries().await;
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
        let entries = processor.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
        assert_eq!(entries[0].uuid, seeded_uuid);
        let stored = processor.storage.load_scan_fingerprints().await;
        assert_eq!(stored.len(), 1);
        assert!(stored.contains_key(&media_root.path().to_string_lossy().into_owned()));

        // From now on a list change rebuilds the root as usual.
        let audio_now = make(&["mp4"], &["mkv"]);
        let result = audio_now.scan(false).await.expect("reclassified scan");
        assert_eq!((result.files_added, result.files_removed, result.errors), (1, 1, 0));
        let entries = audio_now.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
        assert_ne!(entries[0].uuid, seeded_uuid);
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
        let initial = video_first.get_all_entries().await;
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
        // audio list). The fingerprint change rebuilds the root: the
        // old series row drops, the remaining episodes catalog fresh
        // as a series and the moved file as its own track, with
        // distinct uuids.
        let split = make(&["mkv"], &["mp3", "mp4"]);
        let result = split.scan(false).await.expect("split scan");
        assert_eq!((result.files_added, result.files_removed, result.errors), (2, 1, 0));
        let entries = split.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
        let series =
            entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
        let track = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("music row");
        assert_ne!(series.uuid, series_uuid, "the rebuild catalogs the series fresh");
        assert_eq!(
            series_episode_paths(series),
            vec![second.to_string_lossy().into_owned(), third.to_string_lossy().into_owned()]
        );
        assert_eq!(track.file_path, first.to_string_lossy().into_owned());
        assert_ne!(track.uuid, series.uuid);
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
        let initial = initial_processor.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
        let series_uuid = initial[0].uuid.clone();

        tokio::fs::remove_file(&first).await.unwrap();
        let rescanned = make();
        rescanned.scan(false).await.expect("scan without first episode");
        let entries = rescanned.get_all_entries().await;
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
        let initial = first.get_all_entries().await;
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
        let kept = degraded.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&kept), vec!["series"]);
        assert_eq!(kept[0].uuid, series_uuid);
        assert_eq!(series_episode_paths(&kept[0]), both);

        // The listing of B succeeds again and B is gone. The clean
        // scan drops B, applies the A change and the counts follow.
        tokio::fs::create_dir_all(root_b.path()).await.unwrap();
        let recovered = make();
        let result = recovered.scan(false).await.expect("scan with empty root B");
        assert_eq!((result.files_updated, result.errors), (1, 0));
        let entries = recovered.get_all_entries().await;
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
        let entries = processor.get_all_entries().await;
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
        let music_rows = audio_first.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&music_rows), vec!["music", "music"]);
        let first_row = music_rows
            .iter()
            .find(|entry| entry.file_path == first.to_string_lossy().into_owned())
            .expect("first music row");
        let blocked_uuid = first_row.uuid.clone();
        let catalog_dir = resolve_metadata_storage_path(None, storage.path().to_str().unwrap()).join("library");
        let blocked_file = catalog_dir.join(format!("{blocked_uuid}.json"));
        let blocked_content = tokio::fs::read_to_string(&blocked_file).await.unwrap();

        // Block the first music row for one scan by replacing its
        // storage file with a directory of the same name. The row is
        // unreadable that scan, so the rebuild cannot drop it; only
        // the retry scan below can see and remove it.
        tokio::fs::remove_file(&blocked_file).await.unwrap();
        tokio::fs::create_dir(&blocked_file).await.unwrap();
        let blocked_result = make(&["mkv"], &["mp3"]).scan(false).await.expect("scan with blocked delete");
        assert_eq!((blocked_result.files_added, blocked_result.files_removed, blocked_result.errors), (1, 1, 0));
        let after_blocked = make(&["mkv"], &["mp3"]);
        let entries = after_blocked.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(series_episode_paths(&entries[0]).len(), 2);

        tokio::fs::remove_dir(&blocked_file).await.unwrap();
        tokio::fs::write(&blocked_file, blocked_content).await.unwrap();
        // The retry scan sees the hidden music row as a per-file row
        // of the series group and removes it as superseded.
        let retry = make(&["mkv"], &["mp3"]);
        let result = retry.scan(false).await.expect("retry scan");
        assert_eq!(result.files_updated, 1);
        let entries = retry.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(entries.iter().filter(|entry| entry.uuid == blocked_uuid).count(), 0);
        assert_eq!(series_episode_paths(&entries[0]).len(), 2);
    }

    #[tokio::test]
    async fn fingerprint_rebuild_failed_drop_counts_as_scan_error_and_retries() {
        let storage = tempfile::tempdir().unwrap();
        let media_root = tempfile::tempdir().unwrap();
        let first = media_root.path().join("Show.S01E01.mkv");
        let second = media_root.path().join("Show.S01E02.mkv");
        tokio::fs::write(&first, b"fake episode one").await.unwrap();
        tokio::fs::write(&second, b"fake episode two is longer").await.unwrap();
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
        let music_rows = audio_first.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&music_rows), vec!["music", "music"]);
        let blocked_uuid = music_rows
            .iter()
            .find(|entry| entry.file_path == first.to_string_lossy().into_owned())
            .expect("first music row")
            .uuid
            .clone();

        // Fail the rebuild drop of one music row once, after the
        // scan loaded it: the delete runs, the row stays, the scan
        // reports the failure instead of looking complete, and the
        // fingerprint stays held so the next scan rebuilds again.
        let processor = make(&["mkv"], &["mp3"]);
        let attempts = processor.storage.fail_next_delete(&blocked_uuid);
        let result = processor.scan(false).await.expect("scan with a failed rebuild drop");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "the rebuild drop was attempted");
        assert_eq!(result.errors, 1, "a failed rebuild drop is a scan error");
        assert_eq!(result.files_removed, 1, "the other music row dropped");
        let entries = processor.get_all_entries().await;
        let mut kinds = catalog_kinds_of(&entries);
        kinds.sort_unstable();
        assert_eq!(kinds, vec!["music", "series"]);
        assert_eq!(
            entries.iter().filter(|entry| entry.uuid == blocked_uuid).count(),
            1,
            "the row whose delete failed remains in the catalog"
        );
        let series_row =
            entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
        assert_eq!(series_episode_paths(series_row).len(), 2);

        // The fingerprint stayed held, so the next scan rebuilds the
        // root again and removes the row.
        let retry = make(&["mkv"], &["mp3"]);
        let result = retry.scan(false).await.expect("retry scan");
        assert_eq!((result.files_added, result.errors), (1, 0));
        let entries = retry.get_all_entries().await;
        assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
        assert_eq!(entries.iter().filter(|entry| entry.uuid == blocked_uuid).count(), 0);
        assert_eq!(series_episode_paths(&entries[0]).len(), 2);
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
}
