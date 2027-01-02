use super::{ownership::PathOwnerIndex, LibraryProcessor};
use crate::library::{
    metadata::{MediaMetadata, MetadataCacheEntry},
    scanner::accepts_extension,
    MediaGroup,
};
use shared::model::LibraryContentType;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};
use tuliprox_core::model::{LibraryConfig, LibraryScanDirectory};

/// Normalizes an extension list for fingerprinting: trimmed,
/// dot-stripped, lowercased, sorted, deduplicated.
pub(super) fn normalized_extensions(extensions: &[String]) -> Vec<String> {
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
pub(super) fn classification_fingerprint(config: &LibraryConfig, directory: &LibraryScanDirectory) -> String {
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
pub(super) fn video_classification_fingerprint(config: &LibraryConfig, directory: &LibraryScanDirectory) -> String {
    let mut video_only = directory.clone();
    video_only.name_pattern.clear();
    classification_fingerprint(config, &video_only)
}

/// Storage key of the applied video fingerprint of one named directory.
pub(super) fn fingerprint_video_key(path: &str, name: &str) -> String { format!("{path}\u{1f}{name}\u{1f}video") }

/// The fingerprint stored for one path: the single directory's
/// fingerprint, or a hash of every ordinary directory fingerprint on
/// a shared path, so a change to any one of them counts.
pub(super) fn combined_fingerprint(fingerprints: &[String]) -> String {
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
pub(super) fn ordinary_directories_by_path(config: &LibraryConfig) -> Vec<(String, Vec<usize>)> {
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
pub(super) fn fingerprint_key(path: &str, name: &str) -> String { format!("{path}\u{1f}{name}") }

/// One scan root a scan froze or marked for reclassification, with
/// the reach the scanner uses: a non-recursive root covers only the
/// files directly inside it, never a healthy nested root below it.
#[derive(Debug, Clone)]
pub(super) struct RootReach {
    pub(super) path: PathBuf,
    pub(super) recursive: bool,
    pub(super) video: bool,
    pub(super) music: bool,
}

impl RootReach {
    pub(super) fn from_directory(directory: &LibraryScanDirectory) -> Self {
        Self {
            path: PathBuf::from(&directory.path),
            recursive: directory.recursive,
            video: accepts_extension(directory.content_type, false),
            music: accepts_extension(directory.content_type, true),
        }
    }

    pub(super) fn covers(&self, path: &Path) -> bool {
        super::super::scanner::root_covers_path(&self.path, self.recursive, path)
    }
}

/// Whether any of `roots` reaches `path`.
pub(super) fn reaches_any_root(path: &Path, roots: &[RootReach]) -> bool { roots.iter().any(|root| root.covers(path)) }

/// Whether any of `roots` reaches `path` for the given media kind:
/// a pending music-only directory never reclassifies movie rows on
/// a shared path, and the other way round.
pub(super) fn reaches_any_root_for_kind(path: &Path, roots: &[RootReach], music: bool) -> bool {
    roots.iter().any(|root| root.covers(path) && if music { root.music } else { root.video })
}

/// Whether any of `roots` reaches the file at `path`.
pub(super) fn path_reaches_any_root(path: &str, roots: &[RootReach]) -> bool {
    reaches_any_root(Path::new(path), roots)
}

/// Whether a scan of `root` reaches `path`, with the scanner reach
/// rule from [`super::super::scanner::root_covers_path`].
fn root_reaches_path(root: &LibraryScanDirectory, path: &Path) -> bool {
    super::super::scanner::root_covers_path(Path::new(&root.path), root.recursive, path)
}

/// The file paths of one scanned group: the movie or track file, or
/// every series episode file.
pub(super) fn group_file_paths(group: &MediaGroup) -> Vec<&str> {
    match group {
        MediaGroup::Movie { file, .. } | MediaGroup::Track { file, .. } => vec![file.file_path.as_str()],
        MediaGroup::Series { episodes, .. } => episodes.iter().map(|episode| episode.file.file_path.as_str()).collect(),
    }
}

/// The file paths of one stored entry: its own path, plus every
/// file-backed stored episode path of a series row.
pub(super) fn entry_file_paths(entry: &MetadataCacheEntry) -> Vec<&str> {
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
pub(super) enum MediaKind {
    Movie,
    Series,
    Music,
}

pub(super) fn group_kind(group: &MediaGroup) -> MediaKind {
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
pub(super) fn mark_incomplete_roots(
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
pub(super) fn mark_entry_roots_incomplete(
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
pub(super) fn mark_failed_group_roots(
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

/// Whether a stored entry belongs to a frozen root: its own path, or
/// for a series row any stored episode path, is reached by the root.
pub(super) fn entry_under_any_root(entry: &MetadataCacheEntry, roots: &[RootReach]) -> bool {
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

impl LibraryProcessor {
    /// Whether an entry the scan did not reach keeps its catalog row.
    /// Gating only skips work: without a force rescan, an entry under
    /// a configured directory whose kind no enabled input consumes (or
    /// a disabled directory) stays untouched, so a later consumer gets
    /// the normal incremental scan. Entries outside every configured
    /// directory prune as before, as does everything on a force rescan.
    pub(super) fn keep_unscanned_entry(&self, entry: &MetadataCacheEntry, force_rescan: bool) -> bool {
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
    pub(super) fn deferred_group_has_missing_episode(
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
    pub(super) fn row_kind_consumed(&self, entry: &MetadataCacheEntry, force_rescan: bool) -> bool {
        !self.keep_unscanned_entry(entry, force_rescan)
    }

    /// Whether the video kind of every path of the entry is either
    /// consumed in this scan or excluded by every directory that
    /// reaches it, so a replaced series row may leave. An enabled
    /// directory that allows video but no input consumes stays
    /// protected, as with every other unconsumed row.
    pub(super) fn video_not_protected_for_entry(&self, entry: &MetadataCacheEntry) -> bool {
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
    pub(super) fn path_unconsumed(&self, path: &Path, music: bool) -> bool {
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
    pub(super) fn kind_change_reuses_uuid(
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
    pub(super) fn fingerprint_root_kinds_complete(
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
}
