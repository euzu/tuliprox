use crate::{
    library::{MediaClassification, MediaClassifier},
    ptt::PttMetadata,
};
use log::{debug, error, info, trace, warn};
use shared::model::{InputType, LibraryContentType};
use std::{
    collections::{HashMap, HashSet},
    fmt::{Display, Formatter},
    path::{Component, Path, PathBuf},
};
use tokio::{fs, io};
use tuliprox_core::model::{ConfigInput, LibraryConfig, LibraryScanDirectory};

#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub struct SeriesKey {
    pub title: String,
    pub year: Option<u32>,
    pub tmdb_id: Option<u32>,
}

impl Display for SeriesKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.title)?;
        if let Some(year) = self.year {
            write!(f, "-{year}")?;
        }
        if let Some(tmdb_id) = self.tmdb_id {
            write!(f, "-{tmdb_id}")?;
        }
        Ok(())
    }
}

pub enum MediaGroup {
    Movie {
        file: ScannedMediaFile,
        metadata: Box<PttMetadata>,
    },
    Series {
        show_key: SeriesKey,
        episodes: Vec<SeriesEpisodeFile>,
    },
    /// One music track. Names come from the classifier folder and file
    /// name derivation; processing refines them with embedded tags.
    Track {
        file: ScannedMediaFile,
        artist: String,
        album_artist: Option<String>,
        album: String,
        title: String,
        track: Option<u32>,
        disc: Option<u32>,
        year: Option<u32>,
    },
}

impl Display for MediaGroup {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaGroup::Movie { file, .. } | MediaGroup::Track { file, .. } => write!(f, "{}", file.file_path),
            MediaGroup::Series { show_key, .. } => write!(f, "{}", show_key.title),
        }
    }
}

#[derive(Clone)]
pub struct SeriesEpisodeFile {
    pub file: ScannedMediaFile,
    pub season: u32,
    pub episode: u32,
    pub auto_assigned_episode: bool,
    pub metadata: Box<PttMetadata>,
}

pub struct MediaGrouper;

impl MediaGrouper {
    pub fn group(files: Vec<ScannedMediaFile>) -> Vec<MediaGroup> {
        let mut series_map: HashMap<SeriesKey, Vec<SeriesEpisodeFile>> = HashMap::new();
        let mut movies = Vec::new();
        let mut tracks = Vec::new();

        let mut episode_counters = HashMap::new();
        for file in files {
            let classification = MediaClassifier::classify(&file, &mut episode_counters);
            match classification {
                MediaClassification::Movie { metadata } => {
                    movies.push(MediaGroup::Movie { file, metadata: Box::new(metadata) });
                }
                MediaClassification::Music { artist, album_artist, album, title, track, disc, year } => {
                    tracks.push(MediaGroup::Track { file, artist, album_artist, album, title, track, disc, year });
                }
                MediaClassification::Series { key, metadata, season, episode, .. } => {
                    let auto_assigned_episode = metadata.episodes.is_empty() || metadata.seasons.is_empty();
                    series_map.entry(key).or_default().push(SeriesEpisodeFile {
                        file,
                        season,
                        episode,
                        auto_assigned_episode,
                        metadata: Box::new(metadata),
                    });
                }
                // Recordings are routed to a dedicated DVR section
                // by the recording catalog projection. The scanner
                // passes them through
                // unchanged; the frontend reads the dedicated
                // catalog.
                MediaClassification::Recording { .. } => {}
            }
        }

        let mut result = movies;
        result.extend(series_map.into_iter().map(|(key, mut episodes)| {
            assign_fallback_episode_numbers(&mut episodes);
            episodes.sort_by(|a, b| {
                (a.season, a.episode, a.file.modified_timestamp, &a.file.file_path).cmp(&(
                    b.season,
                    b.episode,
                    b.file.modified_timestamp,
                    &b.file.file_path,
                ))
            });
            MediaGroup::Series { show_key: key, episodes }
        }));
        result.extend(tracks);

        // remove empty groups
        result
            .into_iter()
            .filter(|group| match group {
                MediaGroup::Movie { .. } | MediaGroup::Track { .. } => true,
                MediaGroup::Series { episodes, .. } => !episodes.is_empty(),
            })
            .collect()
    }
}

fn assign_fallback_episode_numbers(episodes: &mut [SeriesEpisodeFile]) {
    let next_fallback_episode = episodes
        .iter()
        .filter(|episode| !episode.auto_assigned_episode && episode.season == 1)
        .map(|episode| episode.episode)
        .max()
        .unwrap_or(0)
        .saturating_add(1);

    let mut fallback_indices: Vec<usize> =
        episodes.iter().enumerate().filter_map(|(idx, episode)| episode.auto_assigned_episode.then_some(idx)).collect();

    fallback_indices.sort_by(|left, right| {
        let left_episode = &episodes[*left];
        let right_episode = &episodes[*right];
        (left_episode.file.modified_timestamp, &left_episode.file.file_path)
            .cmp(&(right_episode.file.modified_timestamp, &right_episode.file.file_path))
    });

    for (offset, idx) in fallback_indices.into_iter().enumerate() {
        episodes[idx].season = 1;
        episodes[idx].episode = next_fallback_episode.saturating_add(u32::try_from(offset).unwrap_or(0));
    }
}

/// Represents a discovered video file with its metadata
#[derive(Debug, Clone)]
pub struct ScannedMediaFile {
    pub path: PathBuf,
    pub file_path: String,
    pub file_name: String,
    pub extension: String,
    /// Whether the extension sits in the configured audio list. The
    /// scanner sets it; the classifier routes music tracks by it.
    pub is_audio: bool,
    pub size_bytes: u64,
    pub modified_timestamp: i64,
    pub content_type: LibraryContentType,
    /// Folder names below the scan root, parent folder last. Empty for
    /// files directly in the scan root. The classifier derives music
    /// artist and album names from these folders.
    pub relative_folders: Vec<String>,
    /// The `name_pattern` of the scan directory that found this
    /// file, when the directory sets one. `None` until the scanner
    /// tags the file.
    pub name_pattern: Option<String>,
}

impl ScannedMediaFile {
    /// Creates a new `ScannedMediaFile` from a path and metadata
    pub async fn from_path(
        path: &Path,
        content_type: LibraryContentType,
        scan_root: &Path,
        is_audio: bool,
    ) -> io::Result<Self> {
        let Some(file_path) = path.to_str().map(str::to_string) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Media file path is not valid UTF-8"));
        };
        let metadata = fs::metadata(path).await?;
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();

        let modified_timestamp = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(0);

        Ok(Self {
            file_path,
            path: path.to_path_buf(),
            file_name,
            extension,
            is_audio,
            size_bytes: metadata.len(),
            modified_timestamp,
            content_type,
            relative_folders: relative_folders(path, scan_root),
            name_pattern: None,
        })
    }
}

/// Folder name components of `dir`, ignoring roots and separators.
fn folder_components(dir: &Path) -> Vec<String> {
    dir.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// Folder names of `path` below `scan_root`. An empty result means the
/// file sits directly in the scan root (or outside it, which the walker
/// never produces).
fn relative_folders(path: &Path, scan_root: &Path) -> Vec<String> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let Ok(relative) = parent.strip_prefix(scan_root) else {
        return Vec::new();
    };
    folder_components(relative)
}

/// Whether a scan root reaches `path`: a recursive root covers every
/// descendant, a non-recursive root only the files directly inside it.
/// This is the one reach rule for scan roots; targets and the music
/// index ask it instead of keeping their own copies.
pub fn root_covers_path(root: &Path, recursive: bool, path: &Path) -> bool {
    if recursive {
        path.starts_with(root)
    } else {
        path.parent() == Some(root)
    }
}

/// Overlapping ordinary roots (`auto`, `movie`, `series`, `music`)
/// can find the same file twice under one lexical path. Discoveries
/// group by lexical path, never by canonical path: a symlink and its
/// target are two catalog entries under their link and target paths,
/// each reachable by its own input. Within the ordinary catalog one
/// discovery per lexical path survives: the one from the deepest
/// root, so its content type and folder names decide, matching the
/// longest-root assignment of the music index. Equal depth goes to
/// the lowest configured index, so the winner is deterministic.
/// `Recording` (DVR) discoveries stay out of that selection and pass
/// through unchanged, so an overlapping DVR root never hides an
/// ordinary library entry.
fn deduplicate_discoveries(
    files: Vec<(usize, ScannedMediaFile)>,
    directories: &[LibraryScanDirectory],
) -> Vec<ScannedMediaFile> {
    enum DiscoverySlot {
        Recording(ScannedMediaFile),
        Ordinary(PathBuf),
    }

    let mut slots: Vec<DiscoverySlot> = Vec::new();
    let mut groups: HashMap<PathBuf, Vec<(usize, usize, ScannedMediaFile)>> = HashMap::new();
    for (index, file) in files {
        if file.content_type == LibraryContentType::Recording {
            slots.push(DiscoverySlot::Recording(file));
            continue;
        }
        let key = file.path.clone();
        let depth = directories.get(index).map_or(0, |directory| Path::new(&directory.path).components().count());
        if !groups.contains_key(&key) {
            slots.push(DiscoverySlot::Ordinary(key.clone()));
        }
        groups.entry(key).or_default().push((depth, index, file));
    }
    let mut result = Vec::new();
    for slot in slots {
        match slot {
            DiscoverySlot::Recording(file) => result.push(file),
            DiscoverySlot::Ordinary(key) => {
                let Some(mut group) = groups.remove(&key) else { continue };
                // Deepest root first; equal depth goes to the lowest index.
                group.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
                if let Some((_, _, file)) = group.into_iter().next() {
                    result.push(file);
                }
            }
        }
    }
    result
}

/// Which kinds a scan directory feeds: video files for `library`
/// inputs, audio files for `music_library` inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DirectoryConsumption {
    pub video: bool,
    pub music: bool,
}

impl DirectoryConsumption {
    pub const fn both() -> Self { Self { video: true, music: true } }

    pub const fn is_none(&self) -> bool { !self.video && !self.music }

    pub(super) fn allows(self, audio: bool) -> bool {
        if audio {
            self.music
        } else {
            self.video
        }
    }
}

/// The consumed set of every scan directory, in scan directory order,
/// derived from the enabled inputs: a `library` or `tv_channel` input
/// consumes the video kind, a `music_library` or `music_radio` input the
/// music kind, of every directory it selects (all of them without a `directories` selection).
pub fn consumption_from_inputs(
    inputs: &[std::sync::Arc<ConfigInput>],
    scan_directories: &[LibraryScanDirectory],
) -> Vec<DirectoryConsumption> {
    let mut consumption = vec![DirectoryConsumption::default(); scan_directories.len()];
    for input in inputs {
        if !input.enabled || input.account_disabled {
            continue;
        }
        let video = match input.input_type {
            InputType::Library | InputType::TvChannel => true,
            InputType::MusicLibrary | InputType::MusicRadio => false,
            _ => continue,
        };
        for (index, dir) in scan_directories.iter().enumerate() {
            let selected =
                input.directories.is_empty() || input.directories.iter().any(|name| name.as_ref() == dir.name);
            if selected {
                if video {
                    consumption[index].video = true;
                } else {
                    consumption[index].music = true;
                }
            }
        }
    }
    consumption
}

/// Library file scanner for local VOD directories
pub struct LibraryScanner {
    config: LibraryConfig,
    /// Per-directory consumption in scan directory order. `None` scans
    /// every directory for both kinds (the behavior without inputs).
    consumption: Option<Vec<DirectoryConsumption>>,
}

/// Completeness required by a caller that will publish targets from this discovery.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ScanCompleteness {
    BestEffort,
    Complete,
}

/// Discovery result of one scan. `failed_paths` holds every path whose
/// listing or entry read failed in best-effort mode, tagged with the
/// index of the scan directory that discovered it: absence below such
/// a path is unknown, not deleted files, so the processor keeps the
/// catalog rows below a failed ordinary directory. `files_skipped`
/// counts media files whose path is not valid UTF-8; they get no
/// catalog row.
#[derive(Default)]
pub(super) struct ScanOutcome {
    pub(super) files: Vec<ScannedMediaFile>,
    pub(super) failed_paths: Vec<(usize, PathBuf)>,
    pub(super) files_skipped: usize,
}

impl LibraryScanner {
    pub fn new(config: LibraryConfig) -> Self { Self { config, consumption: None } }

    /// Scans only what the given per-directory consumption uses.
    /// Missing entries count as consumed for both kinds.
    #[must_use]
    pub fn with_consumption(mut self, consumption: Vec<DirectoryConsumption>) -> Self {
        self.consumption = Some(consumption);
        self
    }

    /// The effective consumption of one directory: the configured
    /// plan, gated by the directory content type. A music root
    /// never consumes video and a movie, series, or recording root
    /// never consumes music, whatever the inputs select; an auto
    /// root consumes both kinds the plan names. The scanner walk,
    /// the skipped-directory log, and every processor coverage
    /// check read this one value, so they agree on what a scan of
    /// the directory can reach.
    pub(super) fn consumption_for(&self, index: usize) -> DirectoryConsumption {
        let raw = self
            .consumption
            .as_ref()
            .and_then(|plan| plan.get(index).copied())
            .unwrap_or_else(DirectoryConsumption::both);
        let Some(directory) = self.config.scan_directories.get(index) else { return raw };
        DirectoryConsumption {
            video: raw.video && accepts_extension(directory.content_type, false),
            music: raw.music && accepts_extension(directory.content_type, true),
        }
    }

    pub async fn scan_all(&self) -> Result<Vec<ScannedMediaFile>, io::Error> {
        Ok(self.scan_all_with_completeness(ScanCompleteness::BestEffort).await?.files)
    }

    pub(super) async fn scan_all_with_completeness(
        &self,
        completeness: ScanCompleteness,
    ) -> Result<ScanOutcome, io::Error> {
        if !self.config.enabled {
            info!("Library media scanning is disabled");
            return Ok(ScanOutcome::default());
        }

        let mut tagged_files: Vec<(usize, ScannedMediaFile)> = Vec::new();
        let mut failed_paths: Vec<(usize, PathBuf)> = Vec::new();
        let mut skipped_paths: HashSet<PathBuf> = HashSet::new();
        let mut warned_non_utf8_dirs: HashSet<PathBuf> = HashSet::new();

        // A directory without a consuming input is not scanned; the
        // processor keeps its catalog entries untouched. The skipped
        // names are logged once per scan here.
        if self.consumption.is_some() {
            let skipped: Vec<&str> = self
                .config
                .scan_directories
                .iter()
                .enumerate()
                .filter(|(index, dir)| dir.enabled && self.consumption_for(*index).is_none())
                .map(|(_, dir)| dir.name.as_str())
                .collect();
            if !skipped.is_empty() {
                let names: Vec<&str> =
                    skipped.iter().map(|name| if name.is_empty() { "<unnamed>" } else { name }).collect();
                info!("Skipping scan directories without a consuming input: {}", names.join(", "));
            }
        }
        let any_consumed = self
            .config
            .scan_directories
            .iter()
            .enumerate()
            .any(|(index, dir)| dir.enabled && !self.consumption_for(index).is_none());

        if completeness == ScanCompleteness::Complete && !any_consumed {
            return Err(io::Error::other("Library rescan requires an enabled scan directory"));
        }
        if self.consumption.is_some() && !any_consumed {
            info!("Library scan skipped: no enabled library, music_library, tv_channel or music_radio input uses any scan directory");
            return Ok(ScanOutcome::default());
        }

        for (index, scan_dir) in self.config.scan_directories.iter().enumerate() {
            if !scan_dir.enabled {
                debug!("Skipping disabled scan directory: {}", scan_dir.path);
                continue;
            }
            let consumption = self.consumption_for(index);
            if consumption.is_none() {
                continue;
            }

            info!("Scanning directory: {}", scan_dir.path);
            match self
                .scan_directory(
                    index,
                    scan_dir,
                    completeness,
                    consumption,
                    &mut skipped_paths,
                    &mut warned_non_utf8_dirs,
                )
                .await
            {
                Ok(outcome) => {
                    info!("Found {} media files in {}", outcome.files.len(), scan_dir.path);
                    tagged_files.extend(outcome.files.into_iter().map(|file| (index, file)));
                    failed_paths.extend(outcome.failed_paths);
                }
                Err(err) => {
                    error!("Failed to scan directory {}: {err}", scan_dir.path);
                    if completeness == ScanCompleteness::Complete {
                        return Err(err);
                    }
                    failed_paths.push((index, PathBuf::from(&scan_dir.path)));
                }
            }
        }

        let all_files = deduplicate_discoveries(tagged_files, &self.config.scan_directories);
        info!("Total media files found: {}", all_files.len());
        // The shared skipped set holds the final count, including paths
        // a root counted before its listing failed. Root errors stay
        // separate in failed_paths.
        Ok(ScanOutcome { files: all_files, failed_paths, files_skipped: skipped_paths.len() })
    }

    // Recursively scans a single directory for media files
    async fn scan_directory(
        &self,
        index: usize,
        scan_directory: &LibraryScanDirectory,
        completeness: ScanCompleteness,
        consumption: DirectoryConsumption,
        skipped_paths: &mut HashSet<PathBuf>,
        warned_non_utf8_dirs: &mut HashSet<PathBuf>,
    ) -> io::Result<ScanOutcome> {
        let path = Path::new(&scan_directory.path);
        let mut failed_paths = Vec::new();

        if completeness == ScanCompleteness::BestEffort && !fs::try_exists(path).await.unwrap_or(false) {
            warn!("Directory does not exist or is not readable: {}", scan_directory.path);
            return Ok(ScanOutcome {
                files: Vec::new(),
                failed_paths: vec![(index, path.to_path_buf())],
                files_skipped: 0,
            });
        }

        let dir_metadata = fs::metadata(path).await?;
        if !dir_metadata.is_dir() {
            if completeness == ScanCompleteness::Complete {
                return Err(io::Error::other("Library scan root is not a directory"));
            }
            warn!("Path is not a directory: {}", scan_directory.path);
            return Ok(ScanOutcome {
                files: Vec::new(),
                failed_paths: vec![(index, path.to_path_buf())],
                files_skipped: 0,
            });
        }

        // Directory cycles are only possible through symlinks.
        let mut visited_dirs = HashSet::new();
        if scan_directory.follow_symlinks {
            if let Some(canonical_root) =
                tolerate(fs::canonicalize(path).await, "canonicalize scan root", path, completeness)?
            {
                visited_dirs.insert(canonical_root);
            } else {
                return Ok(ScanOutcome {
                    files: Vec::new(),
                    failed_paths: vec![(index, path.to_path_buf())],
                    files_skipped: 0,
                });
            }
        }

        let mut files = Vec::new();
        let skipped_before = skipped_paths.len();
        self.scan_directory_recursive(
            path,
            scan_directory,
            consumption,
            &mut files,
            &mut visited_dirs,
            &mut failed_paths,
            skipped_paths,
            warned_non_utf8_dirs,
            completeness,
        )
        .await?;
        let failed_paths = failed_paths.into_iter().map(|failed| (index, failed)).collect();
        Ok(ScanOutcome { files, failed_paths, files_skipped: skipped_paths.len() - skipped_before })
    }

    /// Scans `path` and, when `recursive`, its subdirectories; collects supported media files into `files`.
    /// Every failed listing or entry read records its path in `failed_paths`.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn scan_directory_recursive<'a>(
        &'a self,
        path: &'a Path,
        scan_directory: &'a LibraryScanDirectory,
        consumption: DirectoryConsumption,
        files: &'a mut Vec<ScannedMediaFile>,
        visited_dirs: &'a mut HashSet<PathBuf>,
        failed_paths: &'a mut Vec<PathBuf>,
        skipped_paths: &'a mut HashSet<PathBuf>,
        warned_non_utf8_dirs: &'a mut HashSet<PathBuf>,
        completeness: ScanCompleteness,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let mut read_dir = fs::read_dir(path).await?;
            // Entries read before a read error are still scanned; the error is returned afterwards.
            let mut entries = Vec::new();
            let read_error = loop {
                match read_dir.next_entry().await {
                    Ok(Some(entry)) => entries.push(entry),
                    Ok(None) => break None,
                    Err(err) => break Some(err),
                }
            };
            // Name order makes the same alias win when several symlinks share one target directory.
            entries.sort_by_key(fs::DirEntry::file_name);

            for entry in entries {
                let entry_path = entry.path();
                let Some(file_type) =
                    tolerate(entry.file_type().await, "read file type for", &entry_path, completeness)?
                else {
                    failed_paths.push(entry_path.clone());
                    continue;
                };

                let metadata = if file_type.is_symlink() {
                    if !scan_directory.follow_symlinks {
                        debug!("Skipping symlink because follow_symlinks is false: {}", entry_path.display());
                        continue;
                    }
                    // Follows the link; a dangling link (e.g. offline mount) fails here.
                    fs::metadata(&entry_path).await
                } else {
                    entry.metadata().await
                };
                let Some(metadata) = tolerate(metadata, "read metadata for", &entry_path, completeness)? else {
                    failed_paths.push(entry_path.clone());
                    continue;
                };

                if metadata.is_dir() {
                    if scan_directory.recursive {
                        if scan_directory.follow_symlinks {
                            // A non-UTF-8 directory path gets no catalog
                            // rows below it, so it must not claim its
                            // canonical target as visited either: a
                            // representable path to the same directory
                            // still scans. The directory itself counts
                            // no skipped file: `files_skipped` holds
                            // media files only.
                            if entry_path.to_str().is_none() {
                                if warned_non_utf8_dirs.insert(entry_path.clone()) {
                                    warn!("Skipping directory with non-UTF-8 path: {}", entry_path.display());
                                }
                                continue;
                            }
                            let Some(canonical_dir) = tolerate(
                                fs::canonicalize(&entry_path).await,
                                "canonicalize directory",
                                &entry_path,
                                completeness,
                            )?
                            else {
                                failed_paths.push(entry_path.clone());
                                continue;
                            };
                            if !visited_dirs.insert(canonical_dir) {
                                debug!("Skipping already visited directory: {}", entry_path.display());
                                continue;
                            }
                        }

                        // Recursively scan subdirectories
                        if let Err(err) = self
                            .scan_directory_recursive(
                                &entry_path,
                                scan_directory,
                                consumption,
                                files,
                                visited_dirs,
                                failed_paths,
                                skipped_paths,
                                warned_non_utf8_dirs,
                                completeness,
                            )
                            .await
                        {
                            error!("Failed to scan subdirectory {}: {err}", entry_path.display());
                            if completeness == ScanCompleteness::Complete {
                                return Err(err);
                            }
                            failed_paths.push(entry_path.clone());
                        }
                    }
                } else if metadata.is_file() {
                    // Catalog only extensions of the two configured
                    // lists that fit the directory content type and that
                    // a consuming input uses: audio files count as music,
                    // VOD files as video, and unconsumed kinds never reach
                    // grouping (so they are never probed either).
                    if let Some(ext) = entry_path.extension().and_then(|e| e.to_str()) {
                        let ext_lower = ext.to_lowercase();
                        let is_audio = self.config.supported_audio_extensions.contains(&ext_lower);
                        let is_vod = self.config.supported_vod_extensions.contains(&ext_lower);
                        if (is_audio || is_vod)
                            && accepts_extension(scan_directory.content_type, is_audio)
                            && consumption.allows(is_audio)
                        {
                            if entry_path.to_str().is_none() {
                                if skipped_paths.insert(entry_path.clone()) {
                                    warn!("Skipping media file with non-UTF-8 path: {}", entry_path.display());
                                }
                                continue;
                            }
                            match tolerate(
                                ScannedMediaFile::from_path(
                                    &entry_path,
                                    scan_directory.content_type,
                                    Path::new(&scan_directory.path),
                                    is_audio,
                                )
                                .await,
                                "read metadata for",
                                &entry_path,
                                completeness,
                            )? {
                                Some(mut media_file) => {
                                    trace!("Found media file: {}", media_file.file_path);
                                    if !scan_directory.name_pattern.trim().is_empty() {
                                        media_file.name_pattern = Some(scan_directory.name_pattern.clone());
                                    }
                                    files.push(media_file);
                                }
                                None => failed_paths.push(entry_path.clone()),
                            }
                        }
                    }
                }
            }

            read_error.map_or(Ok(()), Err)
        })
    }

    // Checks if a file has been modified since a given timestamp
    pub async fn is_file_modified_since(path: &Path, since_timestamp: i64) -> bool {
        match fs::metadata(path).await {
            Ok(metadata) => {
                if let Ok(modified) = metadata.modified() {
                    if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
                        return i64::try_from(duration.as_secs()).unwrap_or(0) > since_timestamp;
                    }
                }
                false
            }
            Err(_) => false,
        }
    }
}

/// Whether a directory content type catalogs a file of this kind.
/// Music directories take audio files only, movie, series, and
/// recording directories take video files only, and auto takes both.
pub(super) fn accepts_extension(content_type: LibraryContentType, is_audio: bool) -> bool {
    match content_type {
        LibraryContentType::Music => is_audio,
        LibraryContentType::Auto => true,
        LibraryContentType::Movie | LibraryContentType::Series | LibraryContentType::Recording => !is_audio,
    }
}

/// Applies the scan error policy: `Complete` propagates the error, `BestEffort` logs it and yields `None`.
fn tolerate<T>(
    result: io::Result<T>,
    action: &str,
    path: &Path,
    completeness: ScanCompleteness,
) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) => {
            error!("Failed to {action} {}: {err}", path.display());
            if completeness == ScanCompleteness::Complete {
                Err(err)
            } else {
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::utils::Internable;
    use tuliprox_core::model::{LibraryMetadataConfig, LibraryMetadataReadConfig, LibraryPlaylistConfig};

    fn create_test_config() -> LibraryConfig {
        LibraryConfig {
            enabled: true,
            scan_directories: vec![],
            supported_vod_extensions: vec!["mp4".to_string(), "mkv".to_string(), "avi".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            metadata: LibraryMetadataConfig {
                read_existing: LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: true,
                formats: vec![],
            },
            playlist: LibraryPlaylistConfig {
                movie_category: "Local Movies".intern(),
                series_category: "Local Series".intern(),
                music_category: "Music".intern(),
            },
            thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        }
    }

    fn create_group_test_file(
        file_name: &str,
        parent_path: &str,
        modified_timestamp: i64,
        content_type: LibraryContentType,
    ) -> ScannedMediaFile {
        let path = PathBuf::from(parent_path).join(file_name);
        ScannedMediaFile {
            file_path: path.display().to_string(),
            path,
            file_name: file_name.to_string(),
            extension: "mkv".to_string(),
            is_audio: false,
            size_bytes: 1024,
            modified_timestamp,
            content_type,
            relative_folders: folder_components(Path::new(parent_path)),
            name_pattern: None,
        }
    }

    #[tokio::test]
    async fn test_scanner_creation() {
        let config = create_test_config();
        let scanner = LibraryScanner::new(config);
        assert!(scanner.config.enabled);
    }

    #[tokio::test]
    async fn test_disabled_scanner() {
        let mut config = create_test_config();
        config.enabled = false;
        let scanner = LibraryScanner::new(config);
        let result = scanner.scan_all().await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().len(), 0);
    }

    #[test]
    fn test_group_assigns_fallback_episode_numbers_by_modified_time() {
        let files = vec![
            create_group_test_file("MyShow.2020.1080p.mkv", "/tv/MyShow", 200, LibraryContentType::Series),
            create_group_test_file("MyShow.2020.S01E03.mkv", "/tv/MyShow", 300, LibraryContentType::Series),
            create_group_test_file("MyShow.2021.720p.mkv", "/tv/MyShow", 100, LibraryContentType::Series),
        ];

        let groups = MediaGrouper::group(files);
        let MediaGroup::Series { episodes, .. } = &groups[0] else {
            panic!("Expected series group");
        };

        let episode_numbers: HashMap<_, _> =
            episodes.iter().map(|episode| (episode.file.file_name.as_str(), episode.episode)).collect();

        assert_eq!(episode_numbers["MyShow.2020.S01E03.mkv"], 3);
        assert_eq!(episode_numbers["MyShow.2021.720p.mkv"], 4);
        assert_eq!(episode_numbers["MyShow.2020.1080p.mkv"], 5);
    }

    /// A music directory catalogs configured audio files and skips video.
    #[tokio::test]
    async fn test_scan_finds_configured_audio_extension() {
        let temp = tempfile::tempdir().expect("tempdir");
        tokio::fs::write(temp.path().join("Some Song.mp3"), b"content").await.expect("write mp3");
        tokio::fs::write(temp.path().join("Movie.mkv"), b"content").await.expect("write mkv");

        let mut config = create_test_config();
        config.supported_vod_extensions = vec!["mkv".to_string()];
        config.supported_audio_extensions = vec!["mp3".to_string()];
        config.scan_directories = vec![LibraryScanDirectory {
            enabled: true,
            path: temp.path().to_string_lossy().into_owned(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: false,
            follow_symlinks: false,
            name_pattern: String::new(),
        }];

        let files = LibraryScanner::new(config).scan_all().await.expect("scan_all");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name, "Some Song.mp3");
        assert_eq!(files[0].extension, "mp3");
        assert!(files[0].relative_folders.is_empty(), "file sits directly in the scan root");
    }

    /// Movie, series, and recording directories ignore audio files.
    #[tokio::test]
    async fn test_scan_video_directories_ignore_audio_files() {
        for content_type in [LibraryContentType::Movie, LibraryContentType::Series, LibraryContentType::Recording] {
            let temp = tempfile::tempdir().expect("tempdir");
            tokio::fs::write(temp.path().join("Some Song.mp3"), b"content").await.expect("write mp3");
            tokio::fs::write(temp.path().join("Movie.mkv"), b"content").await.expect("write mkv");

            let mut config = create_test_config();
            config.supported_vod_extensions = vec!["mkv".to_string()];
            config.supported_audio_extensions = vec!["mp3".to_string()];
            config.scan_directories = vec![LibraryScanDirectory {
                enabled: true,
                path: temp.path().to_string_lossy().into_owned(),
                name: String::new(),
                content_type,
                recursive: false,
                follow_symlinks: false,
                name_pattern: String::new(),
            }];

            let files = LibraryScanner::new(config).scan_all().await.expect("scan_all");
            assert_eq!(files.len(), 1, "content type {content_type:?} must keep only the video file");
            assert_eq!(files[0].file_name, "Movie.mkv");
        }
    }

    /// An auto directory catalogs both audio and video files.
    #[tokio::test]
    async fn test_scan_auto_directory_finds_audio_and_video() {
        let temp = tempfile::tempdir().expect("tempdir");
        tokio::fs::write(temp.path().join("Some Song.mp3"), b"content").await.expect("write mp3");
        tokio::fs::write(temp.path().join("Movie.mkv"), b"content").await.expect("write mkv");

        let mut config = create_test_config();
        config.supported_vod_extensions = vec!["mkv".to_string()];
        config.supported_audio_extensions = vec!["mp3".to_string()];
        config.scan_directories = vec![LibraryScanDirectory {
            enabled: true,
            path: temp.path().to_string_lossy().into_owned(),
            name: String::new(),
            content_type: LibraryContentType::Auto,
            recursive: false,
            follow_symlinks: false,
            name_pattern: String::new(),
        }];

        let files = LibraryScanner::new(config).scan_all().await.expect("scan_all");
        assert_eq!(files.len(), 2);
    }

    fn named_dir(name: &str) -> LibraryScanDirectory {
        LibraryScanDirectory {
            enabled: true,
            path: format!("/{name}"),
            name: name.to_string(),
            content_type: LibraryContentType::Auto,
            recursive: true,
            follow_symlinks: true,
            name_pattern: String::new(),
        }
    }

    fn input(input_type: InputType, enabled: bool, directories: &[&str]) -> std::sync::Arc<ConfigInput> {
        std::sync::Arc::new(ConfigInput {
            input_type,
            enabled,
            directories: directories.iter().map(|name| std::sync::Arc::from(*name)).collect(),
            radio: None,
            ..ConfigInput::default()
        })
    }

    #[test]
    fn consumption_follows_enabled_inputs_and_their_directory_selection() {
        let dirs = vec![named_dir("movies"), named_dir("music")];
        let video = input(InputType::Library, true, &[]);
        let music = input(InputType::MusicLibrary, true, &["music"]);
        let disabled_music = input(InputType::MusicLibrary, false, &["movies"]);
        let other = input(InputType::M3u, true, &[]);
        assert_eq!(
            consumption_from_inputs(&[video.clone(), music.clone()], &dirs),
            vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption { video: true, music: true },]
        );
        assert_eq!(
            consumption_from_inputs(&[video, disabled_music, other], &dirs),
            vec![
                DirectoryConsumption { video: true, music: false },
                DirectoryConsumption { video: true, music: false }
            ]
        );
        assert_eq!(
            consumption_from_inputs(&[music], &dirs),
            vec![
                DirectoryConsumption { video: false, music: false },
                DirectoryConsumption { video: false, music: true },
            ]
        );
        assert_eq!(consumption_from_inputs(&[], &dirs), vec![DirectoryConsumption::default(); 2]);

        // Channels and stations play from the catalog without a library input next to them.
        let channel = input(InputType::TvChannel, true, &["movies"]);
        let station = input(InputType::MusicRadio, true, &["music"]);
        assert_eq!(
            consumption_from_inputs(&[channel, station], &dirs),
            vec![
                DirectoryConsumption { video: true, music: false },
                DirectoryConsumption { video: false, music: true },
            ]
        );
    }

    /// With consumption gating an auto directory catalogs only the
    /// consumed kind, taken from the configured lists (here a custom
    /// audio extension); files of the other kind never reach grouping,
    /// so no ffprobe-dependent work runs for them.
    #[tokio::test]
    async fn scan_gating_limits_scanned_files_to_the_consumed_kinds() {
        async fn scan_with(consumption: DirectoryConsumption) -> Vec<String> {
            let temp = tempfile::tempdir().expect("tempdir");
            tokio::fs::write(temp.path().join("Some Song.xyz"), b"content").await.expect("write xyz");
            tokio::fs::write(temp.path().join("Movie.mkv"), b"content").await.expect("write mkv");
            tokio::fs::write(temp.path().join("Other.mp3"), b"content").await.expect("write mp3");
            let mut config = create_test_config();
            config.supported_vod_extensions = vec!["mkv".to_string()];
            config.supported_audio_extensions = vec!["xyz".to_string()];
            config.scan_directories = vec![LibraryScanDirectory {
                enabled: true,
                path: temp.path().to_string_lossy().into_owned(),
                name: "media".to_string(),
                content_type: LibraryContentType::Auto,
                recursive: false,
                follow_symlinks: false,
                name_pattern: String::new(),
            }];
            let files =
                LibraryScanner::new(config).with_consumption(vec![consumption]).scan_all().await.expect("scan_all");
            let mut names: Vec<String> = files.iter().map(|file| file.file_name.clone()).collect();
            names.sort();
            names
        }

        assert_eq!(scan_with(DirectoryConsumption { video: true, music: false }).await, vec!["Movie.mkv"]);
        assert_eq!(scan_with(DirectoryConsumption { video: false, music: true }).await, vec!["Some Song.xyz"]);
        assert_eq!(
            scan_with(DirectoryConsumption { video: true, music: true }).await,
            vec!["Movie.mkv", "Some Song.xyz"]
        );
        assert_eq!(scan_with(DirectoryConsumption::default()).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn scan_gating_without_any_consumer_scans_nothing_and_complete_rescan_fails() {
        let temp = tempfile::tempdir().expect("tempdir");
        tokio::fs::write(temp.path().join("Movie.mkv"), b"content").await.expect("write mkv");
        let mut config = create_test_config();
        config.supported_vod_extensions = vec!["mkv".to_string()];
        config.scan_directories = vec![LibraryScanDirectory {
            enabled: true,
            path: temp.path().to_string_lossy().into_owned(),
            name: "media".to_string(),
            content_type: LibraryContentType::Auto,
            recursive: false,
            follow_symlinks: false,
            name_pattern: String::new(),
        }];
        let scanner = LibraryScanner::new(config).with_consumption(vec![DirectoryConsumption::default()]);
        assert!(scanner.scan_all().await.expect("best effort scan").is_empty());
        assert!(scanner.scan_all_with_completeness(ScanCompleteness::Complete).await.is_err());
    }

    /// Two roots over the same path yield one discovery: the deepest
    /// root wins, and equal depth goes to the lowest configured index.
    #[tokio::test]
    async fn test_same_path_from_two_roots_keeps_single_winning_discovery() {
        fn root(path: &Path, content_type: LibraryContentType) -> LibraryScanDirectory {
            LibraryScanDirectory {
                enabled: true,
                path: path.to_string_lossy().into_owned(),
                name: String::new(),
                content_type,
                recursive: false,
                follow_symlinks: false,
                name_pattern: String::new(),
            }
        }

        // Equal depth: the lowest configured index wins.
        let temp = tempfile::tempdir().expect("tempdir");
        let movie = temp.path().join("Movie.mp4");
        tokio::fs::write(&movie, b"content").await.expect("write movie");
        let mut config = create_test_config();
        config.scan_directories =
            vec![root(temp.path(), LibraryContentType::Movie), root(temp.path(), LibraryContentType::Series)];
        let files = LibraryScanner::new(config).scan_all().await.expect("scan_all");
        assert_eq!(files.len(), 1, "one discovery per lexical path");
        assert_eq!(files[0].path, movie);
        assert_eq!(files[0].content_type, LibraryContentType::Movie, "the lowest configured index wins");

        // The deeper root wins over the lower index of its parent.
        let child = temp.path().join("child");
        tokio::fs::create_dir_all(&child).await.expect("create child");
        let nested = child.join("Nested.mp4");
        tokio::fs::write(&nested, b"content").await.expect("write nested");
        let mut config = create_test_config();
        config.scan_directories = vec![
            LibraryScanDirectory { recursive: true, ..root(temp.path(), LibraryContentType::Series) },
            root(&child, LibraryContentType::Movie),
        ];
        let files = LibraryScanner::new(config).scan_all().await.expect("scan_all");
        let nested_files: Vec<&ScannedMediaFile> = files.iter().filter(|file| file.path == nested).collect();
        assert_eq!(nested_files.len(), 1, "one discovery per lexical path");
        assert_eq!(nested_files[0].content_type, LibraryContentType::Movie, "the deepest root wins");
    }

    /// Recording roots stay out of ordinary Movie/Series/Music winner
    /// selection and keep their own discoveries untouched.
    #[tokio::test]
    async fn test_recording_root_does_not_suppress_ordinary_discovery_or_get_deduplicated() {
        fn root(path: &Path, content_type: LibraryContentType, recursive: bool) -> LibraryScanDirectory {
            LibraryScanDirectory {
                enabled: true,
                path: path.to_string_lossy().into_owned(),
                name: String::new(),
                content_type,
                recursive,
                follow_symlinks: false,
                name_pattern: String::new(),
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let dvr = temp.path().join("dvr");
        tokio::fs::create_dir_all(&dvr).await.expect("create dvr");
        let shared_file = dvr.join("Broadcast.mp4");
        tokio::fs::write(&shared_file, b"content").await.expect("write file");

        // Equal depth with Recording first, plus two ordinary roots:
        // Recording is kept and Movie beats Series among ordinary roots.
        let mut equal_config = create_test_config();
        equal_config.scan_directories = vec![
            root(&dvr, LibraryContentType::Recording, false),
            root(&dvr, LibraryContentType::Movie, false),
            root(&dvr, LibraryContentType::Series, false),
        ];
        let equal_files = LibraryScanner::new(equal_config).scan_all().await.expect("scan_all equal");
        let equal_types: Vec<LibraryContentType> = equal_files.iter().map(|file| file.content_type).collect();
        assert_eq!(equal_types, vec![LibraryContentType::Recording, LibraryContentType::Movie]);

        // Deeper Recording roots below a recursive Movie parent: the
        // parent Movie discovery survives and multiple Recording roots
        // keep every recording discovery as before deduplication.
        let mut nested_config = create_test_config();
        nested_config.scan_directories = vec![
            root(temp.path(), LibraryContentType::Movie, true),
            root(&dvr, LibraryContentType::Recording, false),
            root(&dvr, LibraryContentType::Recording, false),
        ];
        let nested_files = LibraryScanner::new(nested_config).scan_all().await.expect("scan_all nested");
        let nested_types: Vec<LibraryContentType> = nested_files.iter().map(|file| file.content_type).collect();
        assert_eq!(
            nested_types,
            vec![LibraryContentType::Movie, LibraryContentType::Recording, LibraryContentType::Recording]
        );
    }

    /// Grouping turns a music file into a track group with derived names.
    #[test]
    fn test_group_creates_track_for_audio_file() {
        let mut file = create_group_test_file("03 - Song.mp3", "/music/Artist/Album", 100, LibraryContentType::Music);
        file.extension = "mp3".to_string();
        file.is_audio = true;
        let groups = MediaGrouper::group(vec![file]);
        assert_eq!(groups.len(), 1);
        let MediaGroup::Track { artist, album, title, track, disc, year, .. } = &groups[0] else {
            panic!("expected track group");
        };
        assert_eq!(artist, "Artist");
        assert_eq!(album, "Album");
        assert_eq!(title, "Song");
        assert_eq!(*track, Some(3));
        assert_eq!(*disc, None);
        assert_eq!(*year, None);
    }

    #[test]
    fn root_covers_path_follows_the_scanner_reach_rule() {
        let root = Path::new("/media");
        assert!(root_covers_path(root, true, Path::new("/media/a/b.mkv")));
        assert!(root_covers_path(root, true, Path::new("/media/a.mkv")));
        assert!(!root_covers_path(root, true, Path::new("/media2/a.mkv")));
        assert!(!root_covers_path(root, false, Path::new("/media/a/b.mkv")));
        assert!(root_covers_path(root, false, Path::new("/media/a.mkv")));
        assert!(!root_covers_path(root, false, Path::new("/media2/a.mkv")));
    }

    #[cfg(unix)]
    mod symlink_tests {
        use super::*;
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        /// Movie scan directory for `path` with the given traversal flags.
        fn scan_dir(path: &Path, recursive: bool, follow_symlinks: bool) -> LibraryScanDirectory {
            LibraryScanDirectory {
                enabled: true,
                path: path.to_string_lossy().into_owned(),
                name: String::new(),
                content_type: LibraryContentType::Movie,
                recursive,
                follow_symlinks,
                name_pattern: String::new(),
            }
        }

        /// Test config that scans exactly `scan_dirs`.
        fn test_library_config(scan_dirs: Vec<LibraryScanDirectory>) -> LibraryConfig {
            let mut config = create_test_config();
            config.scan_directories = scan_dirs;
            config
        }

        /// A symlinked file is cataloged under its link path.
        #[tokio::test]
        async fn test_symlinked_file_found_with_link_path() {
            let temp = tempdir().expect("tempdir");
            let target_file = temp.path().join("real_movie.mp4");
            tokio::fs::write(&target_file, b"content").await.expect("write target");

            let link_file = temp.path().join("link_movie.mp4");
            symlink(&target_file, &link_file).expect("symlink");

            let config = test_library_config(vec![scan_dir(temp.path(), false, true)]);

            let scanner = LibraryScanner::new(config);
            let files = scanner.scan_all().await.expect("scan_all");

            let file_paths: Vec<_> = files.iter().map(|f| f.file_path.as_str()).collect();
            assert_eq!(file_paths.len(), 2);
            assert!(file_paths.contains(&link_file.to_str().unwrap()));
            assert!(file_paths.contains(&target_file.to_str().unwrap()));
        }

        /// A link under one root and its target under a deeper root
        /// are two catalog entries: each input reaches its own path.
        #[tokio::test]
        async fn test_symlink_and_target_under_different_roots_keep_both_entries() {
            let temp = tempdir().expect("tempdir");
            let link_root = temp.path().join("links");
            let target_root = temp.path().join("nested").join("target");
            tokio::fs::create_dir_all(&link_root).await.expect("create link root");
            tokio::fs::create_dir_all(&target_root).await.expect("create target root");

            let target_file = target_root.join("movie.mp4");
            tokio::fs::write(&target_file, b"content").await.expect("write target");
            let link_file = link_root.join("link.mp4");
            symlink(&target_file, &link_file).expect("symlink");

            let config =
                test_library_config(vec![scan_dir(&link_root, false, true), scan_dir(&target_root, false, true)]);
            let files = LibraryScanner::new(config).scan_all().await.expect("scan_all");

            let paths: Vec<PathBuf> = files.iter().map(|file| file.path.clone()).collect();
            assert_eq!(paths, vec![link_file, target_file]);
        }

        /// A symlinked directory outside the root is scanned through the link.
        #[tokio::test]
        async fn test_symlinked_directory_outside_root() {
            let temp = tempdir().expect("tempdir");
            let root_dir = temp.path().join("root");
            let outside_dir = temp.path().join("outside");
            tokio::fs::create_dir_all(&root_dir).await.expect("create root");
            tokio::fs::create_dir_all(&outside_dir).await.expect("create outside");

            let media_file = outside_dir.join("outside_movie.mp4");
            tokio::fs::write(&media_file, b"content").await.expect("write media");

            let link_dir = root_dir.join("linked_dir");
            symlink(&outside_dir, &link_dir).expect("symlink dir");

            let config = test_library_config(vec![scan_dir(&root_dir, true, true)]);

            let scanner = LibraryScanner::new(config);
            let files = scanner.scan_all().await.expect("scan_all");

            assert_eq!(files.len(), 1);
            let expected_link_file = link_dir.join("outside_movie.mp4");
            assert_eq!(files[0].file_path, expected_link_file.to_string_lossy().to_string());
        }

        /// With `follow_symlinks: false`, file and directory links are skipped.
        #[tokio::test]
        async fn test_follow_symlinks_false_skips_both() {
            let temp = tempdir().expect("tempdir");
            let root_dir = temp.path().join("root");
            let outside_dir = temp.path().join("outside");
            tokio::fs::create_dir_all(&root_dir).await.expect("create root");
            tokio::fs::create_dir_all(&outside_dir).await.expect("create outside");

            let outside_file = outside_dir.join("outside.mp4");
            tokio::fs::write(&outside_file, b"content").await.expect("write outside");

            let real_file = root_dir.join("real.mp4");
            tokio::fs::write(&real_file, b"content").await.expect("write real");

            let file_link = root_dir.join("link.mp4");
            symlink(&outside_file, &file_link).expect("symlink file");

            let dir_link = root_dir.join("dir_link");
            symlink(&outside_dir, &dir_link).expect("symlink dir");

            let config = test_library_config(vec![scan_dir(&root_dir, true, false)]);

            let scanner = LibraryScanner::new(config);
            let files = scanner.scan_all().await.expect("scan_all");

            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_path, real_file.to_string_lossy().to_string());
        }

        /// A link back to the root terminates and finds each file once.
        #[tokio::test]
        async fn test_symlink_cycle_terminates_and_finds_files_once() {
            let temp = tempdir().expect("tempdir");
            let root_dir = temp.path().join("root");
            let sub_dir = root_dir.join("sub");
            tokio::fs::create_dir_all(&sub_dir).await.expect("create sub");

            let movie_file = sub_dir.join("movie.mp4");
            tokio::fs::write(&movie_file, b"content").await.expect("write movie");

            // Loop: root/sub/loop -> root
            let loop_link = sub_dir.join("loop");
            symlink(&root_dir, &loop_link).expect("create loop symlink");

            let config = test_library_config(vec![scan_dir(&root_dir, true, true)]);

            let scanner = LibraryScanner::new(config);
            let files = scanner.scan_all().await.expect("scan_all");

            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_path, movie_file.to_string_lossy().to_string());
        }

        /// Two links to one directory always catalog the alias that sorts first.
        #[tokio::test]
        async fn test_shared_symlink_target_uses_first_alias_by_name() {
            let temp = tempdir().expect("tempdir");
            let root_dir = temp.path().join("root");
            let target_dir = temp.path().join("target");
            tokio::fs::create_dir_all(&root_dir).await.expect("create root");
            tokio::fs::create_dir_all(&target_dir).await.expect("create target");
            tokio::fs::write(target_dir.join("movie.mp4"), b"content").await.expect("write movie");

            // Created in reverse name order so creation order cannot decide the winner.
            symlink(&target_dir, root_dir.join("z_alias")).expect("symlink z");
            symlink(&target_dir, root_dir.join("a_alias")).expect("symlink a");

            let scanner = LibraryScanner::new(test_library_config(vec![scan_dir(&root_dir, true, true)]));
            let files = scanner.scan_all().await.expect("scan_all");

            assert_eq!(files.len(), 1);
            assert_eq!(files[0].path, root_dir.join("a_alias").join("movie.mp4"));
        }

        /// A dangling link is skipped in best-effort scans and fails complete scans.
        #[tokio::test]
        async fn test_dangling_symlink_handling() {
            let temp = tempdir().expect("tempdir");
            let root_dir = temp.path().join("root");
            tokio::fs::create_dir_all(&root_dir).await.expect("create root");

            let real_file = root_dir.join("real.mp4");
            tokio::fs::write(&real_file, b"content").await.expect("write real");

            let dangling = root_dir.join("dangling.mp4");
            symlink(temp.path().join("nonexistent.mp4"), &dangling).expect("create dangling symlink");

            let scan_dir = scan_dir(&root_dir, false, true);

            let config = test_library_config(vec![scan_dir.clone()]);
            let scanner = LibraryScanner::new(config);

            // BestEffort continues and finds the real file
            let best_effort =
                scanner.scan_all_with_completeness(ScanCompleteness::BestEffort).await.expect("best effort");
            assert_eq!(best_effort.files.len(), 1);
            assert_eq!(best_effort.files[0].file_path, real_file.to_string_lossy().to_string());
            assert_eq!(best_effort.failed_paths, vec![(0, dangling)]);

            // Complete fails on dangling symlink
            let complete_result = scanner.scan_all_with_completeness(ScanCompleteness::Complete).await;
            assert!(complete_result.is_err(), "Complete completeness must fail on dangling symlink");
        }

        /// A scan root that is a symlink is scanned in both modes.
        #[tokio::test]
        async fn test_scan_root_is_symlink() {
            let temp = tempdir().expect("tempdir");
            let real_root = temp.path().join("real_root");
            tokio::fs::create_dir_all(&real_root).await.expect("create real root");

            let movie_file = real_root.join("movie.mp4");
            tokio::fs::write(&movie_file, b"content").await.expect("write movie");

            let symlink_root = temp.path().join("symlink_root");
            symlink(&real_root, &symlink_root).expect("create symlink root");

            // follow_symlinks: true
            let config_follow = test_library_config(vec![scan_dir(&symlink_root, false, true)]);
            let scanner_follow = LibraryScanner::new(config_follow);
            let files_follow = scanner_follow.scan_all().await.expect("scan_all follow");
            assert_eq!(files_follow.len(), 1);

            // follow_symlinks: false
            let config_no_follow = test_library_config(vec![scan_dir(&symlink_root, false, false)]);
            let scanner_no_follow = LibraryScanner::new(config_no_follow);
            let files_no_follow = scanner_no_follow.scan_all().await.expect("scan_all no follow");
            assert_eq!(files_no_follow.len(), 1);
        }

        #[tokio::test]
        async fn test_non_utf8_file_is_skipped_with_one_lossy_warning() {
            use std::{
                ffi::OsStr,
                os::unix::ffi::OsStrExt,
                sync::{Mutex, Once},
            };

            struct WarnCapture(Mutex<Vec<String>>);
            impl log::Log for WarnCapture {
                fn enabled(&self, metadata: &log::Metadata<'_>) -> bool { metadata.level() <= log::Level::Warn }
                fn log(&self, record: &log::Record<'_>) {
                    if record.level() == log::Level::Warn {
                        self.0.lock().unwrap().push(record.args().to_string());
                    }
                }
                fn flush(&self) {}
            }
            static CAPTURE: WarnCapture = WarnCapture(Mutex::new(Vec::new()));
            static INIT_LOG: Once = Once::new();
            INIT_LOG.call_once(|| {
                if log::set_logger(&CAPTURE).is_ok() {
                    log::set_max_level(log::LevelFilter::Warn);
                }
            });

            let temp = tempdir().expect("tempdir");
            let root_dir = temp.path().join("media");
            tokio::fs::create_dir_all(&root_dir).await.expect("create root");
            let valid_file = root_dir.join("good.mp4");
            let invalid_file = root_dir.join(OsStr::from_bytes(b"bad-\xff-name.mp4"));
            tokio::fs::write(&valid_file, b"good").await.expect("write valid");
            tokio::fs::write(&invalid_file, b"bad").await.expect("write invalid");

            // Two overlapping roots reach the same directory; the non-UTF-8 file still warns once.
            let scanner = LibraryScanner::new(test_library_config(vec![
                scan_dir(temp.path(), true, false),
                scan_dir(&root_dir, false, false),
            ]));
            let files = scanner.scan_all().await.expect("scan_all");
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file_path, valid_file.to_str().unwrap());

            let lossy_path = invalid_file.display().to_string();
            let matching_warnings: Vec<String> =
                CAPTURE.0.lock().unwrap().iter().filter(|msg| msg.contains(&lossy_path)).cloned().collect();
            assert_eq!(
                matching_warnings.len(),
                1,
                "expected one lossy warning for {lossy_path}, got {matching_warnings:?}"
            );
        }

        /// A scan root whose listing fails does not lose the skipped
        /// count from the other roots, and the root error stays
        /// separate from the skipped paths.
        #[tokio::test]
        async fn test_failed_root_listing_keeps_skipped_count() {
            use std::{
                ffi::OsStr,
                os::unix::{ffi::OsStrExt, fs::PermissionsExt},
            };

            let temp = tempdir().expect("tempdir");
            let good_root = temp.path().join("good");
            let bad_root = temp.path().join("bad");
            tokio::fs::create_dir_all(&good_root).await.expect("create good root");
            tokio::fs::create_dir_all(&bad_root).await.expect("create bad root");
            let valid_file = good_root.join("good.mp4");
            tokio::fs::write(&valid_file, b"good").await.expect("write valid");
            tokio::fs::write(good_root.join(OsStr::from_bytes(b"bad-\xff-name.mp4")), b"bad")
                .await
                .expect("write invalid");
            tokio::fs::set_permissions(&bad_root, std::fs::Permissions::from_mode(0o000))
                .await
                .expect("chmod bad root");
            if std::fs::read_dir(&bad_root).is_ok() {
                // Permitted to read anyway (for example as root): nothing to prove.
                tokio::fs::set_permissions(&bad_root, std::fs::Permissions::from_mode(0o755))
                    .await
                    .expect("restore bad root");
                return;
            }

            let scanner = LibraryScanner::new(test_library_config(vec![
                scan_dir(&good_root, false, false),
                scan_dir(&bad_root, false, false),
            ]));
            let outcome =
                scanner.scan_all_with_completeness(ScanCompleteness::BestEffort).await.expect("best effort scan");
            tokio::fs::set_permissions(&bad_root, std::fs::Permissions::from_mode(0o755))
                .await
                .expect("restore bad root");

            assert_eq!(outcome.files_skipped, 1);
            assert_eq!(outcome.failed_paths, vec![(1, bad_root.clone())]);
            assert_eq!(outcome.files.len(), 1);
            assert_eq!(outcome.files[0].file_path, valid_file.to_str().unwrap());
        }

        /// A non-UTF-8 directory alias sorted first does not claim the
        /// canonical directory: the representable path is still scanned.
        /// The alias is a directory, not a media file, so it never
        /// counts in `files_skipped`, whatever the directory holds.
        #[tokio::test]
        async fn test_non_utf8_symlink_alias_does_not_claim_canonical_dir() {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

            let temp = tempdir().expect("tempdir");
            let root_dir = temp.path().join("root");
            let real_dir = root_dir.join("z_real");
            tokio::fs::create_dir_all(&real_dir).await.expect("create real dir");
            let movies: Vec<PathBuf> =
                ["movie1.mp4", "movie2.mp4", "movie3.mp4"].iter().map(|name| real_dir.join(name)).collect();
            for movie in &movies {
                tokio::fs::write(movie, b"content").await.expect("write movie");
            }
            let alias = root_dir.join(OsStr::from_bytes(b"a-\xff"));
            symlink(&real_dir, &alias).expect("create alias");

            let scanner = LibraryScanner::new(test_library_config(vec![scan_dir(&root_dir, true, true)]));
            let outcome =
                scanner.scan_all_with_completeness(ScanCompleteness::BestEffort).await.expect("best effort scan");

            assert_eq!(outcome.files_skipped, 0, "a skipped directory alias is not a skipped media file");
            assert_eq!(outcome.failed_paths.len(), 0);
            let mut found: Vec<PathBuf> = outcome.files.iter().map(|file| file.path.clone()).collect();
            found.sort();
            let mut expected = movies;
            expected.sort();
            assert_eq!(found, expected, "every file below the alias target is found via the representable path");
        }

        /// An empty directory behind a non-UTF-8 alias counts no
        /// skipped media file either.
        #[tokio::test]
        async fn test_non_utf8_empty_dir_alias_is_not_counted_as_skipped_file() {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

            let temp = tempdir().expect("tempdir");
            let root_dir = temp.path().join("root");
            let real_dir = root_dir.join("z_real");
            tokio::fs::create_dir_all(&real_dir).await.expect("create real dir");
            let alias = root_dir.join(OsStr::from_bytes(b"a-\xff"));
            symlink(&real_dir, &alias).expect("create alias");

            let scanner = LibraryScanner::new(test_library_config(vec![scan_dir(&root_dir, true, true)]));
            let outcome =
                scanner.scan_all_with_completeness(ScanCompleteness::BestEffort).await.expect("best effort scan");

            assert_eq!(outcome.files_skipped, 0, "an empty skipped directory holds no skipped media file");
            assert_eq!(outcome.failed_paths.len(), 0);
            assert_eq!(outcome.files.len(), 0);
        }
    }
}
