#[cfg(all(not(unix), not(windows)))]
use super::sync_published_file_parent;
#[cfg(unix)]
use super::sync_published_file_parent;
#[cfg(test)]
use super::TargetEmptyReplacementFailure;
use super::{
    cluster_flag, ensure_xtream_storage_path, get_collection_path, get_map_item_as_str, target_category_lock_path,
    xtream_cluster_category_collection, xtream_get_file_path, CategoryEntry, CategoryKey,
};
#[cfg(windows)]
use super::{encode_windows_path, sync_published_file_parent};
#[cfg(not(unix))]
use crate::storage::existing_file_identity;
use crate::{
    bplustree::{get_file_path_for_db_index, BPlusTree, BPlusTreeStagingArtifacts, BPlusTreeUpdate, IndexSnapshot},
    error_macros::cant_write_result,
    playlist_backend::PlaylistKey,
    playlist_repository::OrdinaryPublication,
    playlist_scratch::PlaylistScratch,
    storage::FileIdentity,
    storage_const, FailoverGroupStore,
};
use indexmap::IndexMap;
use log::warn;
use serde_json::Value;
use shared::{
    error::TuliproxError,
    model::{ClusterFlags, PlaylistGroup, XtreamCluster, XtreamPlaylistItem},
    utils::{get_u32_from_serde_value, sanitize_sensitive_info, Internable},
};
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(unix)]
use std::{collections::HashSet, os::unix::fs::MetadataExt};
use tuliprox_core::{
    model::{AppConfig, ConfigTarget},
    utils::{
        file_exists_async, file_reader, json_write_documents_to_file, remove_file_if_exists,
        require_same_parent_directory,
    },
};
use uuid::Uuid;

/// What the Xtream writer will publish for one cluster. Sidecars describing its rows must
/// follow the same decision, including when an output filter leaves no rows to write.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum XtreamClusterPublication {
    Retain,
    Replace,
    Clear,
}

impl XtreamClusterPublication {
    pub(crate) fn decide(cluster: XtreamCluster, has_rows: bool, replace_empty: ClusterFlags) -> Self {
        if has_rows {
            Self::Replace
        } else if replace_empty.contains(cluster_flag(cluster)) {
            Self::Clear
        } else {
            Self::Retain
        }
    }
}

/// Persist `collections`, keyed by whatever `key_of` extracts.
///
/// The key space is a type parameter rather than a runtime tag. These stores are
/// keyed by [`VirtualId`] on the target path and by [`ProviderId`] on the input
/// path -- the same file layout and value type, two different id spaces -- and a
/// `StorageKey` enum matched per item used to be the only thing recording which.
/// Both keys are `#[serde(transparent)]` over `u32`, so the on-disk encoding is
/// unchanged either way (see the codec test in `backend/btree`). When `target_path`
/// is present, the caller holds the target publication lock and writes a sorted index.
pub(super) async fn write_playlists_to_file<K, F>(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    target_path: Option<&Path>,
    key_of: F,
    collections: Vec<(XtreamCluster, Vec<XtreamPlaylistItem>)>,
    replace_empty_clusters: ClusterFlags,
    publication: Option<&OrdinaryPublication>,
) -> Result<(), TuliproxError>
where
    K: PlaylistKey,
    F: Fn(&XtreamPlaylistItem) -> K + Copy + Send + 'static,
{
    for (cluster, playlist) in collections {
        if XtreamClusterPublication::decide(cluster, !playlist.is_empty(), replace_empty_clusters)
            == XtreamClusterPublication::Retain
        {
            continue;
        }
        let xtream_path = xtream_get_file_path(storage_path, cluster);

        // Acquire FileLockManager lock (async, in-process coordination)
        let file_lock = app_config.file_locks.write_lock(&xtream_path).await;
        OrdinaryPublication::begin(publication)?;

        // Move all B+Tree building and I/O to spawn_blocking
        // We take ownership of `playlist` here (no cloning needed)
        let path_clone = xtream_path.clone();
        let target_path = target_path.map(Path::to_path_buf);
        tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            let _guard = file_lock;
            let mut tree = BPlusTree::<K, XtreamPlaylistItem>::new();
            for item in playlist {
                let key = key_of(&item);
                tree.insert(key, item);
            }
            if let Some(target_path) = target_path {
                let mut write = || tree.store_with_index(&path_clone, |pli| pli.source_ordinal).map(drop);
                if cluster == XtreamCluster::Live {
                    publish_indexed_live_database(&target_path, &path_clone, write)?;
                } else {
                    write()?;
                }
            } else {
                tree.store(&path_clone)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| TuliproxError::RepositoryXtream(format!("Blocking task failed: {e}")))?
        .map_err(|err| cant_write_result!(RepositoryXtream, "xtream", &xtream_path, err))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub(crate) enum TargetEmptyReplacementMode {
    #[default]
    Persist,
    #[cfg(test)]
    FailAt(TargetEmptyReplacementFailure),
    #[cfg(test)]
    PauseDuringPublication(TargetEmptyPublicationHook),
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct TargetEmptyPublicationHook(tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>);

#[cfg(test)]
impl TargetEmptyPublicationHook {
    /// A writer that exits before the pause closes the signal; dropping the observer releases a paused writer.
    pub(crate) fn channel() -> (Self, impl std::future::Future<Output = Option<tokio::sync::oneshot::Sender<()>>>) {
        let (entered, mut observer) = tokio::sync::mpsc::unbounded_channel();
        (Self(entered), async move { observer.recv().await })
    }

    fn pause(&self) {
        let (resume, resumed) = tokio::sync::oneshot::channel();
        if self.0.send(resume).is_ok() {
            let _ = resumed.blocking_recv();
        }
    }
}

struct TargetEmptyClusterPaths {
    published_database: PathBuf,
    published_index: PathBuf,
    published_categories: PathBuf,
    staging_database: PathBuf,
    staging_index: PathBuf,
    staging_categories: PathBuf,
}

impl TargetEmptyClusterPaths {
    fn new(storage_path: &Path, cluster: XtreamCluster) -> Self {
        let token = Uuid::new_v4().simple();
        let cluster_name = cluster.as_str().to_lowercase();
        let published_database = xtream_get_file_path(storage_path, cluster);
        let staging_database = storage_path.join(format!(".{cluster_name}.force-empty-{token}.db"));
        Self {
            published_index: get_file_path_for_db_index(&published_database),
            published_categories: get_collection_path(storage_path, xtream_cluster_category_collection(cluster)),
            staging_index: get_file_path_for_db_index(&staging_database),
            staging_categories: storage_path.join(format!(".{cluster_name}.force-empty-{token}.json")),
            published_database,
            staging_database,
        }
    }
}

pub(crate) struct TargetFileReplacement {
    pub(crate) published: PathBuf,
    staging: Option<PathBuf>,
    staging_database: Option<BPlusTreeStagingArtifacts>,
    backup: PathBuf,
    previous: Option<PublishedTargetFile>,
    backup_created: bool,
    published_changed: bool,
    installed: Option<PublishedTargetFile>,
    expected_previous: Option<ExpectedTargetFile>,
    supplies_live_guides: bool,
}

enum ExpectedTargetFile {
    Missing,
    Digest(blake3::Hash),
    Identity(FileIdentity),
}

/// Record the identity and metadata of the file a prepared publication may replace.
#[derive(PartialEq, Eq)]
struct PublishedTargetFile {
    identity: FileIdentity,
    length: u64,
    modified: std::time::SystemTime,
    permissions: fs::Permissions,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl PublishedTargetFile {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let metadata = match path.symlink_metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return Err(io::Error::other(format!("Target artifact is not a file: {}", path.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        #[cfg(unix)]
        let identity = (metadata.dev(), metadata.ino());
        #[cfg(not(unix))]
        let identity = existing_file_identity(path)?.ok_or(io::ErrorKind::NotFound)?;
        Self::from_metadata(&metadata, identity).map(Some)
    }

    fn from_metadata(metadata: &fs::Metadata, identity: FileIdentity) -> io::Result<Self> {
        Ok(Self {
            identity,
            length: metadata.len(),
            modified: metadata.modified()?,
            permissions: metadata.permissions(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    fn matches_open_file(&self, file: &File) -> io::Result<bool> {
        let metadata = file.metadata()?;
        #[cfg(unix)]
        let identity = (metadata.dev(), metadata.ino());
        #[cfg(windows)]
        let identity = crate::storage::windows_file_identity(file)?;
        #[cfg(not(any(unix, windows)))]
        let identity = self.identity.clone();
        Ok(*self == Self::from_metadata(&metadata, identity)?)
    }

    fn same_file_after_rename(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.length == other.length
            && self.modified == other.modified
            && self.permissions == other.permissions
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TargetFileMoveMode {
    PreserveDestination,
    ReplaceDestination,
}

#[cfg(unix)]
pub(super) fn move_target_file_platform(source: &Path, destination: &Path, mode: TargetFileMoveMode) -> io::Result<()> {
    require_same_parent_directory(source, destination)?;
    if mode == TargetFileMoveMode::ReplaceDestination {
        return fs::rename(source, destination);
    }
    let mut source_path = tempfile::TempPath::try_from_path(source)?;
    // The publication or rollback owns the source even if the destination is occupied.
    source_path.disable_cleanup(true);
    source_path.persist_noclobber(destination).map_err(|error| {
        io::Error::new(
            error.error.kind(),
            format!(
                "Cannot publish to {} without overwriting an existing file: {}",
                destination.display(),
                error.error
            ),
        )
    })
}

#[cfg(windows)]
pub(super) fn move_target_file_platform(source: &Path, destination: &Path, mode: TargetFileMoveMode) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};

    require_same_parent_directory(source, destination)?;
    let source_encoded = encode_windows_path(source)?;
    let destination_encoded = encode_windows_path(destination)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if mode == TargetFileMoveMode::ReplaceDestination { MOVEFILE_REPLACE_EXISTING } else { 0 };

    // SAFETY: both buffers are live, immutable, and NUL-terminated for the
    // duration of the call. The same-directory check prevents a cross-volume
    // move from degrading into a copy.
    let result = unsafe { MoveFileExW(source_encoded.as_ptr(), destination_encoded.as_ptr(), flags) };
    if result == 0 {
        let error = io::Error::last_os_error();
        return Err(io::Error::new(
            error.kind(),
            format!(
                "failed to move target transaction file {} to {} with Windows write-through semantics: {error}",
                source.display(),
                destination.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(all(not(unix), not(windows)))]
pub(super) fn move_target_file_platform(
    source: &Path,
    destination: &Path,
    _mode: TargetFileMoveMode,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "durable target transaction moves are unsupported on this platform: {} -> {}",
            source.display(),
            destination.display()
        ),
    ))
}

impl TargetFileReplacement {
    pub(crate) fn new(published: &Path, staging: Option<&Path>, token: uuid::fmt::Simple) -> Self {
        Self {
            published: published.to_path_buf(),
            staging: staging.map(Path::to_path_buf),
            staging_database: None,
            backup: published.with_file_name(format!(".force-empty-backup-{token}-{}", Uuid::new_v4().simple())),
            previous: None,
            backup_created: false,
            published_changed: false,
            installed: None,
            expected_previous: None,
            supplies_live_guides: false,
        }
    }

    /// The Live rows, their virtual IDs and the failover records resolving those IDs must roll back together.
    pub(crate) fn for_live_guides(mut self) -> Self {
        self.supplies_live_guides = true;
        self
    }

    pub(crate) fn staged_file(published: &Path, token: uuid::fmt::Simple) -> Self {
        let path = published.with_file_name(format!(".target-replace-{token}-{}", Uuid::new_v4().simple()));
        Self::new(published, Some(&path), token)
    }

    pub(crate) fn staging_path(&self) -> &Path { self.staging.as_deref().expect("a staged file has a staging path") }

    pub(crate) fn expect_previous_file(&mut self, digest: Option<blake3::Hash>) {
        self.expected_previous = Some(digest.map_or(ExpectedTargetFile::Missing, ExpectedTargetFile::Digest));
    }

    pub(crate) fn expect_previous_identity(&mut self, identity: Option<FileIdentity>) {
        self.expected_previous = Some(identity.map_or(ExpectedTargetFile::Missing, ExpectedTargetFile::Identity));
    }

    pub(crate) fn expects_existing_file(&self) -> bool {
        matches!(self.expected_previous, Some(ExpectedTargetFile::Digest(_) | ExpectedTargetFile::Identity(_)))
    }

    /// Keep staged content private while replacing an existing export. Its permissions are restored before commit.
    pub(crate) fn create_staged_export(&self) -> io::Result<File> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if self.expects_existing_file() {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(self.staging_path())
    }

    fn changed_since(&self, phase: &str) -> io::Error {
        io::Error::other(format!("Target artifact changed after {phase}: {}", self.published.display()))
    }

    fn validate_previous_file(&self) -> io::Result<Option<PublishedTargetFile>> {
        let previous = PublishedTargetFile::read(&self.published)?;
        let unchanged = match &self.expected_previous {
            Some(ExpectedTargetFile::Missing) => previous.is_none(),
            Some(ExpectedTargetFile::Digest(digest)) => {
                previous.is_some() && crate::storage::file_digest(&self.published)? == *digest
            }
            Some(ExpectedTargetFile::Identity(identity)) => {
                previous.as_ref().is_some_and(|file| &file.identity == identity)
            }
            None => true,
        };
        if !unchanged {
            return Err(self.changed_since("staging"));
        }
        Ok(previous)
    }

    fn revalidate_destination(&self) -> io::Result<()> {
        if PublishedTargetFile::read(&self.published)? == self.previous {
            Ok(())
        } else {
            Err(self.changed_since("preparation"))
        }
    }

    pub(crate) fn database(published: &Path, staging: &Path, token: uuid::fmt::Simple) -> io::Result<Self> {
        let mut replacement = Self::new(published, Some(staging), token);
        replacement.staging_database = Some(BPlusTreeStagingArtifacts::new(published, staging)?);
        Ok(replacement)
    }
}

impl Drop for TargetFileReplacement {
    fn drop(&mut self) {
        let cleanup = if let Some(database) = &self.staging_database {
            database.remove_owned_staging_artifacts()
        } else if let Some(staging) = &self.staging {
            remove_file_if_exists(staging)
        } else {
            Ok(())
        };
        if let Err(error) = cleanup {
            warn!("Failed to clean up staging for {}: {error}", self.published.display());
        }
        // Keep the backup if publication changed the live path and rollback failed.
        if self.backup_created && !self.published_changed {
            self.remove_backup();
        }
    }
}

/// Keep the cleanup owner in the blocking task until it can no longer write staging files.
pub(crate) async fn write_target_staging<A: Send + 'static, T: Send + 'static>(
    artifacts: A,
    write: impl FnOnce() -> Result<T, TuliproxError> + Send + 'static,
) -> Result<(A, T), TuliproxError> {
    tokio::task::spawn_blocking(move || {
        let output = write()?;
        Ok((artifacts, output))
    })
    .await
    .map_err(|error| TuliproxError::RepositoryPlaylist(format!("Failed to join target staging: {error}")))?
}

fn cleanup_target_empty_staging(
    staging_artifacts: &BPlusTreeStagingArtifacts,
    staging_categories: &Path,
) -> io::Result<()> {
    let database_result = staging_artifacts.remove_owned_staging_artifacts();
    let category_result = remove_file_if_exists(staging_categories);
    match (database_result, category_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(database_error), Err(category_error)) => Err(io::Error::new(
            database_error.kind(),
            format!("{database_error}; category staging cleanup also failed: {category_error}"),
        )),
    }
}

#[derive(Default)]
struct RollbackReport {
    errors: Vec<String>,
    live_guides_uncertain: bool,
}

impl RollbackReport {
    fn failed(&mut self, affects_live_guides: bool, error: impl std::fmt::Display) {
        self.errors.push(error.to_string());
        self.live_guides_uncertain |= affects_live_guides;
    }
}

fn rollback_target_file_replacements(
    replacements: &mut [TargetFileReplacement],
    move_mode: TargetFileMoveMode,
) -> RollbackReport {
    let mut report = RollbackReport::default();
    for replacement in replacements.iter_mut().rev() {
        if !replacement.published_changed {
            // Another writer may have changed an untouched destination and caused this rollback.
            if move_mode == TargetFileMoveMode::PreserveDestination {
                if let Err(error) = replacement.revalidate_destination() {
                    report.failed(replacement.supplies_live_guides, error);
                }
            }
            continue;
        }
        if move_mode == TargetFileMoveMode::PreserveDestination {
            if let Err(error) = replacement.revalidate_installed_file() {
                report.failed(replacement.supplies_live_guides, error);
                continue;
            }
        }
        if replacement.backup_created {
            let mode = if replacement.staging.is_some() { TargetFileMoveMode::ReplaceDestination } else { move_mode };
            if let Err(error) = move_target_file_platform(&replacement.backup, &replacement.published, mode) {
                report.failed(
                    replacement.supplies_live_guides,
                    format_args!(
                        "failed to restore {} from {}: {error}",
                        replacement.published.display(),
                        replacement.backup.display()
                    ),
                );
            } else {
                replacement.backup_created = false;
            }
        } else if let Err(error) = remove_file_if_exists(&replacement.published) {
            report.failed(
                replacement.supplies_live_guides,
                format_args!(
                    "failed to withdraw replacement {} during rollback: {error}",
                    replacement.published.display()
                ),
            );
        }
    }

    report
}

/// The error describes the entire target. The verdict concerns only the files that vouch for a Live guide.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FilePublicationFailure {
    #[error(transparent)]
    PreviousLiveIntact(io::Error),
    #[error(transparent)]
    LiveUncertain(io::Error),
}

impl FilePublicationFailure {
    pub(crate) fn into_error(self) -> io::Error {
        match self {
            Self::PreviousLiveIntact(error) | Self::LiveUncertain(error) => error,
        }
    }
}

fn with_retired_live_guides(
    target_path: &Path,
    publish: impl FnOnce(bool) -> Result<(), FilePublicationFailure>,
) -> io::Result<()> {
    let previous = FailoverGroupStore::retire_xtream_group_guides(target_path)?;
    match (publish(previous.is_some()), previous) {
        (Err(FilePublicationFailure::PreviousLiveIntact(error)), Some(meta)) => {
            FailoverGroupStore::write_meta(target_path, &meta).map_err(|restore| {
                io::Error::new(
                    error.kind(),
                    format!("{error}; restoring the previous Xtream group guides failed: {restore}"),
                )
            })?;
            Err(error)
        }
        (result, _) => result.map_err(FilePublicationFailure::into_error),
    }
}

fn publish_indexed_live_database(
    target_path: &Path,
    database: &Path,
    write: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let index = get_file_path_for_db_index(database);
    // store_with_index can fail before the database rename or after it, while writing the index.
    let snapshot = || Some((PublishedTargetFile::read(database).ok()?, PublishedTargetFile::read(&index).ok()?));
    with_retired_live_guides(target_path, |_| {
        let before = snapshot();
        write().map_err(|err| {
            if before.is_some() && snapshot() == before {
                FilePublicationFailure::PreviousLiveIntact(err)
            } else {
                FilePublicationFailure::LiveUncertain(err)
            }
        })
    })
}

fn publish_target_file_replacements(
    replacements: &mut [TargetFileReplacement],
    mode: &TargetEmptyReplacementMode,
    live_target: Option<&Path>,
) -> io::Result<()> {
    sync_staged_target_files(replacements)?;
    prepare_target_file_replacements(replacements)?;
    let mut publish = || publish_prepared_target_file_replacements(replacements, mode);
    if let Some(target) = live_target {
        with_retired_live_guides(target, |_| publish())
    } else {
        publish().map_err(FilePublicationFailure::into_error)
    }
}

pub(crate) fn publish_ordinary_m3u_exports(replacements: &mut [TargetFileReplacement]) -> io::Result<()> {
    sync_staged_target_files(replacements)?;
    validate_target_file_replacements(replacements)?;
    // Regular exports have historically renamed over their configured files.
    publish_target_files(
        replacements,
        &TargetEmptyReplacementMode::Persist,
        TargetFileMoveMode::ReplaceDestination,
        || Ok(()),
    )
    .map_err(FilePublicationFailure::into_error)
}

#[cfg(unix)]
pub(crate) fn check_target_replacement_filesystems(replacements: &[TargetFileReplacement]) -> io::Result<()> {
    let mut directories = HashSet::new();
    let mut devices = HashSet::new();
    for replacement in replacements {
        let directory = tuliprox_core::utils::parent_or_dot(&replacement.published);
        if directories.insert(directory) && devices.insert(directory.metadata()?.dev()) {
            check_safe_file_moves(directory, |source, destination| {
                move_target_file_platform(source, destination, TargetFileMoveMode::PreserveDestination)
            })?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn check_safe_file_moves(directory: &Path, move_file: impl Fn(&Path, &Path) -> io::Result<()>) -> io::Result<()> {
    let result = (|| -> io::Result<()> {
        let probe = tempfile::Builder::new().prefix(".target-replace-check-").tempdir_in(directory)?;
        let staging = probe.path().join("staging");
        let destination = probe.path().join("destination");
        File::create_new(&staging)?;
        // Check a free destination as well as a collision. A filesystem can
        // reject a collision without implementing the move for a free path.
        move_file(&staging, &destination)?;
        File::create_new(&staging)?;
        match move_file(&staging, &destination) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
            Ok(()) => Err(io::Error::new(io::ErrorKind::Unsupported, "move overwrote an existing file")),
        }
    })();
    result.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "Cannot replace target contents in {}: the output filesystem must allow moving files without overwriting an existing destination ({error})",
                directory.display(),
            ),
        )
    })
}

#[cfg(all(test, unix))]
mod file_move_checks {
    use super::*;
    use crate::storage::existing_file_identity;
    use std::{io::Write, os::unix::fs::PermissionsExt};

    #[test]
    fn replacement_preserves_export_permissions_before_and_after_publication() {
        let directory = tempfile::tempdir().unwrap();
        let published = directory.path().join("private.strm");
        fs::write(&published, "original").unwrap();
        fs::set_permissions(&published, fs::Permissions::from_mode(0o600)).unwrap();
        let token = Uuid::new_v4().simple();
        let mut file = TargetFileReplacement::staged_file(&published, token);
        file.expect_previous_identity(existing_file_identity(&published).unwrap());
        file.create_staged_export().unwrap().write_all(b"replacement").unwrap();
        assert_eq!(fs::metadata(file.staging_path()).unwrap().permissions().mode() & 0o777, 0o600);

        // Simulate a writer that generated a staged file with the normal umask.
        fs::set_permissions(file.staging_path(), fs::Permissions::from_mode(0o644)).unwrap();
        publish_target_file_replacements(&mut [file], &TargetEmptyReplacementMode::Persist, None).unwrap();
        assert_eq!(fs::read_to_string(&published).unwrap(), "replacement");
        assert_eq!(fs::metadata(published).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn full_replacement_cannot_touch_live_if_it_cannot_retire_the_old_guides() {
        use crate::{FailoverGroupMeta, PublishedXtreamGroupGuide, PublishedXtreamLiveGuide};
        use shared::model::VirtualId;

        let target = tempfile::tempdir().unwrap();
        let xtream = target.path().join("xtream");
        fs::create_dir(&xtream).unwrap();
        let live = xtream.join("live.db");
        fs::write(&live, "previous rows").unwrap();
        let group = VirtualId::new(1);
        let old = FailoverGroupMeta {
            xtream_group_guides: [(
                group,
                PublishedXtreamGroupGuide {
                    guide: PublishedXtreamLiveGuide::Id("old.guide".into()),
                    entries: [group].into(),
                },
            )]
            .into(),
            ..Default::default()
        };
        FailoverGroupStore::write_meta(target.path(), &old).unwrap();
        let token = Uuid::new_v4().simple();
        let rows = TargetFileReplacement::staged_file(&live, token).for_live_guides();
        fs::write(rows.staging_path(), "new rows").unwrap();
        let meta = target.path().join(storage_const::FILE_FAILOVER_GROUPS_META);
        let mut files = [rows, TargetFileReplacement::new(&meta, None, token)];
        prepare_target_file_replacements(&mut files).unwrap();
        let previous_identity = existing_file_identity(&live).unwrap();

        // The Live directory is still writable. Only retirement of the old commit record fails.
        let permissions = target.path().metadata().unwrap().permissions();
        fs::set_permissions(target.path(), fs::Permissions::from_mode(0o555)).unwrap();
        if File::create_new(target.path().join("probe")).is_ok() {
            fs::set_permissions(target.path(), permissions).unwrap();
            return; // root (permission bits not enforced)
        }
        let (metadata, rows) = files.split_last_mut().unwrap();
        let result = publish_complete_target_files(rows, metadata, &TargetEmptyReplacementMode::Persist);
        fs::set_permissions(target.path(), permissions).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            existing_file_identity(&live).unwrap(),
            previous_identity,
            "Live was never replaced, even temporarily"
        );
        assert_eq!(FailoverGroupStore::read_meta(target.path()).unwrap(), old);
    }

    #[test]
    fn an_in_place_edit_cannot_change_a_prepared_backup() {
        let directory = tempfile::tempdir().unwrap();
        let published = directory.path().join("catalog.strm");
        fs::write(&published, "original").unwrap();
        let file = TargetFileReplacement::staged_file(&published, Uuid::new_v4().simple());
        fs::write(file.staging_path(), "replacement").unwrap();
        let mut files = [file];
        prepare_target_file_replacements(&mut files).unwrap();
        fs::write(&published, "updated independently").unwrap();
        assert_eq!(fs::read_to_string(&files[0].backup).unwrap(), "original");
        let error =
            publish_prepared_target_file_replacements(&mut files, &TargetEmptyReplacementMode::Persist).unwrap_err();
        assert!(error.to_string().contains("changed after preparation"));
        drop(files);
        assert_eq!(fs::read_to_string(published).unwrap(), "updated independently");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_concurrent_rename_prevents_replacement_and_removal_and_rolls_back_other_exports() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.m3u");
        let second = directory.path().join("second.strm");
        let foreign = directory.path().join("foreign");
        for remove in [false, true] {
            fs::write(&first, "first original").unwrap();
            fs::write(&second, "second original").unwrap();
            let token = Uuid::new_v4().simple();
            let first_file = TargetFileReplacement::staged_file(&first, token);
            fs::write(first_file.staging_path(), "first replacement").unwrap();
            let second_file = if remove {
                TargetFileReplacement::new(&second, None, token)
            } else {
                let staged = TargetFileReplacement::staged_file(&second, token);
                fs::write(staged.staging_path(), "second replacement").unwrap();
                staged
            };
            let mut files = [first_file, second_file];
            prepare_target_file_replacements(&mut files).unwrap();
            fs::write(&foreign, "foreign replacement").unwrap();
            fs::rename(&foreign, &second).unwrap();
            let error = publish_prepared_target_file_replacements(&mut files, &TargetEmptyReplacementMode::Persist)
                .unwrap_err();
            assert!(error.to_string().contains("changed after preparation"));
            drop(files);
            assert_eq!(fs::read_to_string(&first).unwrap(), "first original");
            assert_eq!(fs::read_to_string(&second).unwrap(), "foreign replacement");
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn unsupported_file_move_reports_export_directory_and_leaves_published_file_alone() {
        let directory = tempfile::tempdir().unwrap();
        let published = directory.path().join("published.strm");
        fs::write(&published, "previous catalog").unwrap();

        let error = check_safe_file_moves(directory.path(), |_, _| Err(io::ErrorKind::Unsupported.into())).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains(&directory.path().display().to_string()));
        assert!(error.to_string().contains("without overwriting an existing destination"));
        assert_eq!(fs::read_to_string(published).unwrap(), "previous catalog");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn file_move_check_rejects_rename_that_overwrites_an_existing_destination() {
        let directory = tempfile::tempdir().unwrap();
        let error =
            check_safe_file_moves(directory.path(), |source, destination| fs::rename(source, destination)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("move overwrote an existing file"));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

pub(crate) fn sync_staged_target_files(replacements: &[TargetFileReplacement]) -> io::Result<()> {
    for staging in replacements.iter().filter_map(|replacement| replacement.staging.as_deref()) {
        crate::storage::open_staged_file_for_sync(staging)?.sync_all()?;
    }
    Ok(())
}

/// Save the previous contents while leaving the published paths available to readers.
pub(crate) fn prepare_target_file_replacements(replacements: &mut [TargetFileReplacement]) -> io::Result<()> {
    validate_target_file_replacements(replacements)?;
    for replacement in replacements {
        if let Some(previous) = &replacement.previous {
            replacement.back_up_published_file(previous)?;
            replacement.backup_created = true;
            replacement.revalidate_destination()?;
        }
    }
    Ok(())
}

impl TargetFileReplacement {
    /// Copy into a separate inode so in-place edits of the live file cannot alter the rollback contents.
    fn back_up_published_file(&self, previous: &PublishedTargetFile) -> io::Result<()> {
        let parent = tuliprox_core::utils::parent_or_dot(&self.backup);
        let mut copy = tempfile::NamedTempFile::new_in(parent)?;
        let mut source = File::open(&self.published)?;
        if !previous.matches_open_file(&source)? {
            return Err(self.changed_since("preparation"));
        }
        io::copy(&mut source, copy.as_file_mut())?;
        copy.as_file().set_permissions(previous.permissions.clone())?;
        copy.as_file().set_times(fs::FileTimes::new().set_modified(previous.modified))?;
        copy.as_file().sync_all()?;
        if let Some(staging) = &self.staging {
            let staged = crate::storage::open_staged_file_for_sync(staging)?;
            if staged.metadata()?.permissions() != previous.permissions {
                staged.set_permissions(previous.permissions.clone())?;
                staged.sync_all()?;
            }
        }
        copy.persist_noclobber(&self.backup).map_err(|error| error.error)?;
        Ok(())
    }

    /// A rollback can only withdraw the file this transaction installed.
    fn revalidate_installed_file(&self) -> io::Result<()> {
        let current = PublishedTargetFile::read(&self.published)?;
        let unchanged = match (&self.installed, current) {
            (Some(installed), Some(current)) => installed.same_file_after_rename(&current),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            Ok(())
        } else {
            Err(self.changed_since("publication"))
        }
    }

    fn remove_backup(&mut self) {
        match remove_file_if_exists(&self.backup) {
            Ok(()) => self.backup_created = false,
            Err(error) => warn!("Target replacement backup cleanup failed for {}: {error}", self.backup.display()),
        }
    }
}

/// Commit the staged replacements by renaming over known files and claiming new paths without clobbering.
pub(crate) fn publish_prepared_target_file_replacements(
    replacements: &mut [TargetFileReplacement],
    mode: &TargetEmptyReplacementMode,
) -> Result<(), FilePublicationFailure> {
    publish_target_files(replacements, mode, TargetFileMoveMode::PreserveDestination, || Ok(()))
}

/// The metadata is the commit record, never a member of the file rollback. Retire its old
/// guide table durably first. Install the new metadata only after the other files are durable.
/// The caller syncs the final rename after switching the cache to the committed data.
pub(crate) fn publish_complete_target_files(
    files: &mut [TargetFileReplacement],
    metadata: &mut TargetFileReplacement,
    mode: &TargetEmptyReplacementMode,
) -> io::Result<()> {
    metadata.revalidate_destination()?;
    let target = tuliprox_core::utils::parent_or_dot(&metadata.published).to_owned();
    with_retired_live_guides(&target, |retired| {
        if retired {
            // Retirement replaced the inode we backed up. Otherwise the prepared destination must still match.
            metadata.previous =
                PublishedTargetFile::read(&metadata.published).map_err(FilePublicationFailure::LiveUncertain)?;
        }
        let commit_metadata = || {
            metadata.revalidate_destination()?;
            if let Some(staged) = &metadata.staging {
                let dest = if metadata.previous.is_some() {
                    TargetFileMoveMode::ReplaceDestination
                } else {
                    TargetFileMoveMode::PreserveDestination
                };
                move_target_file_platform(staged, &metadata.published, dest)
            } else if metadata.previous.is_some() {
                fs::remove_file(&metadata.published)
            } else {
                Ok(())
            }
        };
        publish_target_files(files, mode, TargetFileMoveMode::PreserveDestination, commit_metadata).map_err(|failure| {
            if let Err(error) = metadata.revalidate_destination() {
                let publication = failure.into_error();
                FilePublicationFailure::LiveUncertain(io::Error::new(
                    publication.kind(),
                    format!("{publication}; metadata could not be verified after rollback: {error}"),
                ))
            } else {
                failure
            }
        })
    })
}

fn validate_target_file_replacements(replacements: &mut [TargetFileReplacement]) -> io::Result<()> {
    // Revalidate published paths with the reader locks held before backing up any file.
    let mut published_paths = std::collections::HashSet::with_capacity(replacements.len());
    let mut published_files = std::collections::HashSet::new();
    for replacement in replacements.iter_mut() {
        let parent = replacement
            .published
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let identity = std::fs::canonicalize(parent)?.join(replacement.published.file_name().ok_or_else(|| {
            io::Error::other(format!("Target artifact has no filename: {}", replacement.published.display()))
        })?);
        replacement.previous = replacement.validate_previous_file()?;
        let existing_alias = replacement.previous.as_ref().is_some_and(|file| !published_files.insert(&file.identity));
        if !published_paths.insert(identity) || existing_alias {
            return Err(io::Error::other(format!(
                "Target artifact configured more than once: {}",
                replacement.published.display()
            )));
        }
        if let Some(staging) = &replacement.staging {
            require_same_parent_directory(staging, &replacement.published)?;
        }
    }
    Ok(())
}

fn publish_target_files(
    replacements: &mut [TargetFileReplacement],
    mode: &TargetEmptyReplacementMode,
    move_mode: TargetFileMoveMode,
    commit: impl FnOnce() -> io::Result<()>,
) -> Result<(), FilePublicationFailure> {
    #[cfg(not(test))]
    let _ = &mode;
    // Keep owned paths for directory sync after publication or rollback.
    let mut parents = replacements.iter().map(|entry| entry.published.clone()).collect::<Vec<_>>();
    parents.sort_unstable_by(|left, right| left.parent().cmp(&right.parent()));
    parents.dedup_by(|left, right| left.parent() == right.parent());
    let sync_parents = || parents.iter().try_for_each(|path| sync_published_file_parent(path));

    let publication = (|| -> io::Result<()> {
        // Ordinary M3U exports retain their existing rename behavior on mounts such as s3fs.
        if move_mode == TargetFileMoveMode::ReplaceDestination {
            for replacement in replacements.iter_mut().filter(|entry| entry.previous.is_some()) {
                move_target_file_platform(&replacement.published, &replacement.backup, move_mode)?;
                replacement.backup_created = true;
                replacement.published_changed = true;
            }
        }

        #[cfg(test)]
        if let TargetEmptyReplacementMode::PauseDuringPublication(hook) = mode {
            hook.pause();
        }

        for (index, replacement) in replacements.iter_mut().filter(|entry| entry.staging.is_some()).enumerate() {
            let destination_mode =
                if replacement.backup_created { TargetFileMoveMode::ReplaceDestination } else { move_mode };
            if move_mode == TargetFileMoveMode::PreserveDestination {
                replacement.installed = PublishedTargetFile::read(replacement.staging_path())?;
                if replacement.previous.is_some() {
                    replacement.revalidate_destination()?;
                }
            }
            move_target_file_platform(replacement.staging_path(), &replacement.published, destination_mode)?;
            replacement.published_changed = true;
            #[cfg(test)]
            if matches!(mode, TargetEmptyReplacementMode::FailAt(TargetEmptyReplacementFailure::Rollback))
                && replacement.published.file_name().is_some_and(|name| name == "live.db")
            {
                fs::remove_file(&replacement.backup)?;
                return Err(io::Error::other("injected loss of Live rollback backup"));
            }
            #[cfg(test)]
            if index == 0 {
                if let TargetEmptyReplacementMode::FailAt(TargetEmptyReplacementFailure::Publication) = mode {
                    return Err(io::Error::other("injected target empty-replacement publication failure"));
                }
            }
            #[cfg(not(test))]
            let _ = index;
        }
        // Retire files that have no replacement only after every staged file is in place.
        for replacement in replacements
            .iter_mut()
            .filter(|entry| entry.staging.is_none() && entry.previous.is_some() && !entry.published_changed)
        {
            replacement.revalidate_destination()?;
            fs::remove_file(&replacement.published)?;
            replacement.published_changed = true;
        }
        sync_parents()?;
        commit()
    })();

    if let Err(publication_error) = publication {
        let mut rollback = rollback_target_file_replacements(replacements, move_mode);
        for path in &parents {
            if let Err(error) = sync_published_file_parent(path) {
                let affects_live =
                    replacements.iter().any(|r| r.supplies_live_guides && r.published.parent() == path.parent());
                rollback.failed(affects_live, format_args!("rollback directory sync for {}: {error}", path.display()));
            }
        }
        let error = if rollback.errors.is_empty() {
            publication_error
        } else {
            io::Error::new(
                publication_error.kind(),
                format!("{publication_error}; rollback: {}", rollback.errors.join("; ")),
            )
        };
        return Err(if rollback.live_guides_uncertain {
            FilePublicationFailure::LiveUncertain(error)
        } else {
            FilePublicationFailure::PreviousLiveIntact(error)
        });
    }

    for replacement in replacements {
        if replacement.backup_created {
            replacement.remove_backup();
        }
    }
    Ok(())
}

fn cluster_replacements(paths: &TargetEmptyClusterPaths, token: uuid::fmt::Simple) -> [TargetFileReplacement; 3] {
    [
        TargetFileReplacement::new(&paths.published_database, Some(&paths.staging_database), token),
        TargetFileReplacement::new(&paths.published_index, Some(&paths.staging_index), token),
        TargetFileReplacement::new(&paths.published_categories, Some(&paths.staging_categories), token),
    ]
    .map(TargetFileReplacement::for_live_guides)
}

pub(crate) async fn stage_complete_xtream_playlist(
    storage_path: &Path,
    playlist: &mut [PlaylistGroup],
    use_memory_cache: bool,
    replacements: &mut Vec<TargetFileReplacement>,
    lock_paths: &mut Vec<PathBuf>,
) -> Result<Option<crate::PlaylistXtreamStorage>, TuliproxError> {
    let categories = create_categories(playlist, storage_path).await;
    let mut streams: HashMap<_, Vec<_>> = HashMap::new();
    for item in playlist.iter().flat_map(|group| &group.channels) {
        streams.entry(item.header.xtream_cluster).or_default().push(item);
    }
    let mut cached = Vec::new();
    let token = Uuid::new_v4().simple();
    for cluster in [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series] {
        let paths = TargetEmptyClusterPaths::new(storage_path, cluster);
        let staged_files = [
            TargetFileReplacement::database(&paths.published_database, &paths.staging_database, token).map_err(
                |error| TuliproxError::RepositoryXtream(format!("Failed to reserve {cluster} staging paths: {error}")),
            )?,
            TargetFileReplacement::new(&paths.published_index, Some(&paths.staging_index), token),
            TargetFileReplacement::new(&paths.published_categories, Some(&paths.staging_categories), token),
        ];
        lock_paths.extend([paths.published_database, target_category_lock_path(&paths.published_categories)]);
        let data =
            categories.iter().filter_map(|(kind, category)| (*kind == cluster).then_some(category)).collect::<Vec<_>>();
        let data = serde_json::to_vec(&data).map_err(|error| {
            TuliproxError::RepositoryXtream(format!("Failed to stage {cluster} categories: {error}"))
        })?;
        let items =
            streams.remove(&cluster).unwrap_or_default().into_iter().map(XtreamPlaylistItem::from).collect::<Vec<_>>();
        #[cfg(any(test, feature = "test-support"))]
        let mut probe = super::publication_fixture::TargetStagingProbe::take(storage_path, cluster);
        // The probe's cleanup signal drops after the file owners.
        #[cfg(any(test, feature = "test-support"))]
        let staged_files = (staged_files, probe.as_mut().and_then(|probe| probe.cleanup.take()));
        let (staged_files, prepared) = write_target_staging(staged_files, move || {
            std::fs::write(&paths.staging_categories, data).map_err(|error| {
                TuliproxError::RepositoryXtream(format!("Failed to stage {cluster} categories: {error}"))
            })?;
            #[cfg(any(test, feature = "test-support"))]
            let files = probe
                .as_mut()
                .map(|probe| {
                    probe.before_database(&paths.staging_database, &paths.staging_index, &paths.staging_categories)
                })
                .transpose()?;
            let mut tree = BPlusTree::<u32, XtreamPlaylistItem>::new();
            for item in items {
                tree.insert(item.virtual_id.get(), item);
            }
            tree.store_with_index(&paths.staging_database, |item| item.source_ordinal).map_err(|error| {
                TuliproxError::RepositoryXtream(format!("Failed to stage {cluster} streams: {error}"))
            })?;
            #[cfg(any(test, feature = "test-support"))]
            if let Some((probe, files)) = probe.zip(files) {
                probe.after_database(&files)?;
            }
            let cache = use_memory_cache.then(|| {
                let order = crate::PlaylistXtreamStorage::build_cluster_order(cluster, &tree);
                (tree, order)
            });
            Ok(cache)
        })
        .await?;
        #[cfg(any(test, feature = "test-support"))]
        let (staged_files, _cleanup) = staged_files;
        if cluster == XtreamCluster::Live {
            replacements.extend(staged_files.map(TargetFileReplacement::for_live_guides));
        } else {
            replacements.extend(staged_files);
        }
        cached.extend(prepared);
    }
    Ok(match <[_; 3]>::try_from(cached) {
        Ok([(live, live_order), (vod, vod_order), (series, series_order)]) => {
            Some(crate::PlaylistXtreamStorage { live, live_order, vod, vod_order, series, series_order })
        }
        Err(_) => None,
    })
}

async fn replace_target_xtream_cluster_with_empty(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    target_path: &Path,
    cluster: XtreamCluster,
    mode: TargetEmptyReplacementMode,
    publication: Option<&OrdinaryPublication>,
) -> Result<(), TuliproxError> {
    #[cfg(not(test))]
    let _ = &mode;
    let paths = TargetEmptyClusterPaths::new(storage_path, cluster);
    let category_lock_path = target_category_lock_path(&paths.published_categories);
    let mut lock_paths = [&paths.published_database, &category_lock_path];
    lock_paths.sort_unstable();
    let mut file_locks = Vec::with_capacity(lock_paths.len());
    for path in lock_paths {
        file_locks.push(app_config.file_locks.write_lock(path).await);
    }
    OrdinaryPublication::begin(publication)?;
    let staging_artifacts = BPlusTreeStagingArtifacts::new(&paths.published_database, &paths.staging_database)
        .map_err(|error| {
            TuliproxError::RepositoryXtream(format!("Failed to prepare empty {cluster} target: {error}"))
        })?;

    let operation = async {
        #[cfg(test)]
        if matches!(&mode, TargetEmptyReplacementMode::FailAt(TargetEmptyReplacementFailure::CategoryPersistence)) {
            return Err(TuliproxError::RepositoryXtream("injected target category persistence failure".to_string()));
        }
        json_write_documents_to_file(&paths.staging_categories, &Vec::<CategoryEntry>::new()).await.map_err(
            |error| {
                TuliproxError::RepositoryXtream(format!(
                    "Failed to prepare empty {cluster} target categories {}: {error}",
                    paths.staging_categories.display()
                ))
            },
        )?;
        let staging_category_file = tokio::fs::File::open(&paths.staging_categories).await.map_err(|error| {
            TuliproxError::RepositoryXtream(format!(
                "Failed to reopen empty {cluster} target categories {}: {error}",
                paths.staging_categories.display()
            ))
        })?;
        staging_category_file.sync_all().await.map_err(|error| {
            TuliproxError::RepositoryXtream(format!(
                "Failed to synchronize empty {cluster} target categories {}: {error}",
                paths.staging_categories.display()
            ))
        })?;

        #[cfg(test)]
        if matches!(&mode, TargetEmptyReplacementMode::FailAt(TargetEmptyReplacementFailure::BTreePersistence)) {
            return Err(TuliproxError::RepositoryXtream("injected target BTree/index persistence failure".to_string()));
        }
        let staging_database = paths.staging_database.clone();
        tokio::task::spawn_blocking(move || {
            BPlusTree::<u32, XtreamPlaylistItem>::new().store_with_index(&staging_database, |item| item.source_ordinal)
        })
        .await
        .map_err(|error| TuliproxError::RepositoryXtream(format!("Empty target BTree task failed: {error}")))?
        .map_err(|error| {
            TuliproxError::RepositoryXtream(format!(
                "Failed to prepare empty {cluster} target BTree/index {}: {error}",
                paths.staging_database.display()
            ))
        })?;

        let publication_paths = TargetEmptyClusterPaths {
            published_database: paths.published_database.clone(),
            published_index: paths.published_index.clone(),
            published_categories: paths.published_categories.clone(),
            staging_database: paths.staging_database.clone(),
            staging_index: paths.staging_index.clone(),
            staging_categories: paths.staging_categories.clone(),
        };
        let publication_mode = mode.clone();
        let target_path = target_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let token = Uuid::new_v4().simple();
            let result = publish_target_file_replacements(
                &mut cluster_replacements(&publication_paths, token),
                &publication_mode,
                (cluster == XtreamCluster::Live).then_some(target_path.as_path()),
            );
            drop(file_locks);
            result
        })
        .await
        .map_err(|error| TuliproxError::RepositoryXtream(format!("Empty target publish task failed: {error}")))?
        .map_err(|error| {
            TuliproxError::RepositoryXtream(format!(
                "Failed to publish empty {cluster} target cluster atomically: {error}"
            ))
        })
    }
    .await;

    let cleanup = cleanup_target_empty_staging(&staging_artifacts, &paths.staging_categories);
    match (operation, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(cleanup_error)) => Err(TuliproxError::RepositoryXtream(format!(
            "Empty {cluster} target cluster was published, but staging cleanup failed: {cleanup_error}"
        ))),
        (Err(error), Err(cleanup_error)) => {
            Err(TuliproxError::RepositoryXtream(format!("{error}; staging cleanup also failed: {cleanup_error}")))
        }
    }
}

pub async fn write_playlist_item_update(
    app_config: &Arc<AppConfig>,
    target_name: &str,
    pli: &XtreamPlaylistItem,
) -> Result<(), TuliproxError> {
    write_playlist_batch_item_upsert(app_config, target_name, pli.xtream_cluster, std::slice::from_ref(pli)).await
}

pub async fn write_playlist_batch_item_upsert(
    app_config: &Arc<AppConfig>,
    target_name: &str,
    xtream_cluster: XtreamCluster,
    pli_list: &[XtreamPlaylistItem],
) -> Result<(), TuliproxError> {
    if pli_list.is_empty() {
        return Ok(());
    }

    let storage_path = {
        let config = app_config.config.load();
        ensure_xtream_storage_path(&config, target_name).await?
    };
    let xtream_path = xtream_get_file_path(&storage_path, xtream_cluster);

    if !file_exists_async(&xtream_path).await {
        return Err(TuliproxError::RepositoryXtream(format!(
            "BPlusTree file not found for upsert {}",
            xtream_path.display()
        )));
    }

    // Prepare encoded payload before opening the writer lock.
    let virtual_ids: Vec<u32> = pli_list.iter().map(|pli| pli.virtual_id.get()).collect();
    let batch_refs: Vec<(&u32, &XtreamPlaylistItem)> = virtual_ids.iter().zip(pli_list.iter()).collect();
    let prepared_items = BPlusTreeUpdate::<u32, XtreamPlaylistItem>::prepare_upsert_batch(&batch_refs)
        .map_err(|e| TuliproxError::RepositoryXtream(format!("Failed to serialize value: {e}")))?;

    let items_info: Vec<(u32, u32)> = pli_list.iter().map(|pli| (pli.source_ordinal, pli.virtual_id.get())).collect();

    // Keep FileLockManager lock for cross-operation coordination (e.g. swap + update).
    let file_lock = app_config.file_locks.write_lock(&xtream_path).await;

    let xtream_path_clone = xtream_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
        let _guard = file_lock;
        let mut tree = BPlusTreeUpdate::<u32, XtreamPlaylistItem>::try_new_with_backoff(&xtream_path_clone)?;
        let index_path = get_file_path_for_db_index(&xtream_path_clone);
        let snapshot = IndexSnapshot::<u32, u32>::read(&index_path).ok().flatten();
        // Keys that are new or moved to another `source_ordinal`; only needed when an index is kept.
        let mut changed = Vec::new();
        if snapshot.is_some() {
            for (source_ordinal, virtual_id) in items_info {
                let moved = tree
                    .query(&virtual_id)
                    .map_err(std::io::Error::other)?
                    .is_none_or(|old_item| old_item.source_ordinal != source_ordinal);
                if moved {
                    changed.push((source_ordinal, virtual_id));
                }
            }
        }
        tree.upsert_batch_encoded(prepared_items)?;
        if let Some(snapshot) = snapshot {
            if let Err(err) = snapshot.write_merged(&index_path, &changed) {
                warn!(
                    "Failed to write merged index snapshot for {}: {err}",
                    sanitize_sensitive_info(&index_path.to_string_lossy())
                );
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| TuliproxError::RepositoryXtream(format!("Blocking task failed: {e}")))?
    .map_err(|err| cant_write_result!(RepositoryXtream, "xtream", &xtream_path, err))?;

    Ok(())
}

// Because interner is not thread safe we can't use it currently for interning.
// We leave the argument for later optimizations.
async fn load_old_category_ids(path: &Path) -> (u32, HashMap<CategoryKey, u32>) {
    let old_path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut result: HashMap<CategoryKey, u32> = HashMap::new();
        let mut max_id: u32 = 0;
        for (cluster, cat) in [
            (XtreamCluster::Live, storage_const::COL_CAT_LIVE),
            (XtreamCluster::Video, storage_const::COL_CAT_VOD),
            (XtreamCluster::Series, storage_const::COL_CAT_SERIES),
        ] {
            let col_path = get_collection_path(&old_path, cat);
            if col_path.exists() {
                if let Ok(file) = File::open(&col_path) {
                    let reader = file_reader(file);
                    match serde_json::from_reader(reader) {
                        Ok(value) => {
                            if let Value::Array(list) = value {
                                for entry in list {
                                    if let Some(category_id) = entry
                                        .get(tuliprox_core::model::XC_TAG_CATEGORY_ID)
                                        .and_then(get_u32_from_serde_value)
                                    {
                                        if let Value::Object(item) = entry {
                                            if let Some(category_name) =
                                                get_map_item_as_str(&item, tuliprox_core::model::XC_TAG_CATEGORY_NAME)
                                            {
                                                result.insert(
                                                    (cluster, /*interner.*/ category_name.intern()),
                                                    category_id,
                                                );
                                                max_id = max_id.max(category_id);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            log::warn!("Failed to parse category file {}: {err}", col_path.display());
                        }
                    }
                }
            }
        }
        (max_id, result)
    })
    .await
    .unwrap_or_else(|_| (0, HashMap::new()))
}

pub async fn xtream_write_playlist(
    app_cfg: &Arc<AppConfig>,
    target: &ConfigTarget,
    playlist: &mut [PlaylistGroup],
    replace_empty_clusters: ClusterFlags,
) -> Result<(), TuliproxError> {
    xtream_write_playlist_with_mode(
        app_cfg,
        target,
        playlist,
        replace_empty_clusters,
        TargetEmptyReplacementMode::Persist,
        None,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn xtream_write_playlist_with_injected_empty_replacement_failure(
    app_cfg: &Arc<AppConfig>,
    target: &ConfigTarget,
    playlist: &mut [PlaylistGroup],
    replace_empty_clusters: ClusterFlags,
    failure: TargetEmptyReplacementFailure,
) -> Result<(), TuliproxError> {
    xtream_write_playlist_with_mode(
        app_cfg,
        target,
        playlist,
        replace_empty_clusters,
        TargetEmptyReplacementMode::FailAt(failure),
        None,
    )
    .await
}

pub(crate) async fn xtream_write_playlist_with_mode(
    app_cfg: &Arc<AppConfig>,
    target: &ConfigTarget,
    playlist: &mut [PlaylistGroup],
    replace_empty_clusters: ClusterFlags,
    empty_replacement_mode: TargetEmptyReplacementMode,
    publication: Option<&OrdinaryPublication>,
) -> Result<(), TuliproxError> {
    let path = {
        let config = app_cfg.config.load();
        ensure_xtream_storage_path(&config, target.name.as_str()).await?
    };
    let _category_view = app_cfg.file_locks.write_lock(&super::xtream_category_view_lock_path(&path)).await;
    let mut live_col = Vec::with_capacity(50_000);
    let mut series_col = Vec::with_capacity(50_000);
    let mut vod_col = Vec::with_capacity(50_000);

    let categories = create_categories(playlist, &path).await;
    for plg in playlist.iter_mut() {
        if plg.channels.is_empty() {
            continue;
        }

        for pli in &plg.channels {
            let col = match pli.header.xtream_cluster {
                XtreamCluster::Live => &mut live_col,
                XtreamCluster::Series => &mut series_col,
                XtreamCluster::Video => &mut vod_col,
            };
            col.push(pli);
        }
    }

    let target_path = path
        .parent()
        .ok_or_else(|| TuliproxError::RepositoryXtream(format!("Missing target directory for {}", path.display())))?;
    let mut errors = persist_target_categories(app_cfg, &path, categories, replace_empty_clusters, publication).await?;

    // Process each cluster sequentially to avoid holding multiple fully
    // materialized Xtream collections in memory at the same time.
    for (cluster, col) in
        [(XtreamCluster::Live, &live_col), (XtreamCluster::Video, &vod_col), (XtreamCluster::Series, &series_col)]
    {
        match XtreamClusterPublication::decide(cluster, !col.is_empty(), replace_empty_clusters) {
            XtreamClusterPublication::Retain => continue,
            XtreamClusterPublication::Replace => (),
            XtreamClusterPublication::Clear => {
                if let Err(error) = replace_target_xtream_cluster_with_empty(
                    app_cfg,
                    &path,
                    target_path,
                    cluster,
                    empty_replacement_mode.clone(),
                    publication,
                )
                .await
                {
                    errors.push(format!("Persisting empty {cluster} target cluster failed: {error}"));
                }
                continue;
            }
        }
        let data = col.iter().map(|item| XtreamPlaylistItem::from(&**item)).collect::<Vec<XtreamPlaylistItem>>();
        if let Err(err) = write_playlists_to_file(
            app_cfg,
            &path,
            Some(target_path),
            |item| item.virtual_id,
            vec![(cluster, data)],
            replace_empty_clusters,
            publication,
        )
        .await
        {
            errors.push(format!("Persisting collection failed:{err}"));
        }
    }

    if !errors.is_empty() {
        return Err(TuliproxError::Config(errors.join("\n")));
    }

    Ok(())
}

/// Write ordinary category collections under the caller's category-view lock.
/// Empty clusters being replaced publish their categories with the empty stream tree.
async fn persist_target_categories(
    app: &AppConfig,
    storage: &Path,
    categories: Vec<(XtreamCluster, CategoryEntry)>,
    replace_empty_clusters: ClusterFlags,
    publication: Option<&OrdinaryPublication>,
) -> Result<Vec<String>, TuliproxError> {
    let mut by_cluster = PlaylistScratch::<Vec<_>>::new(1_000);
    for (cluster, category) in categories {
        by_cluster.get_mut(cluster).push(category);
    }

    let mut errors = Vec::new();
    for cluster in [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series] {
        let path = get_collection_path(storage, xtream_cluster_category_collection(cluster));
        let data = by_cluster.get_mut(cluster);
        if data.is_empty() && (replace_empty_clusters.contains(cluster_flag(cluster)) || file_exists_async(&path).await)
        {
            continue;
        }
        let _lock = app.file_locks.write_lock(&target_category_lock_path(&path)).await;
        OrdinaryPublication::begin(publication)?;
        if let Err(err) = json_write_documents_to_file(&path, data).await {
            errors.push(format!("Persisting collection failed: {}: {err}", path.display()));
        }
    }
    Ok(errors)
}

async fn create_categories(playlist: &mut [PlaylistGroup], path: &Path) -> Vec<(XtreamCluster, CategoryEntry)> {
    // preserve category_ids
    let (max_cat_id, existing_cat_ids) = load_old_category_ids(path).await;
    let mut cat_id_counter = max_cat_id;

    let mut new_categories: IndexMap<CategoryKey, CategoryEntry> = IndexMap::new();

    for plg in playlist.iter_mut() {
        if plg.channels.is_empty() {
            continue;
        }

        for channel in &mut plg.channels {
            let cluster = channel.header.xtream_cluster;
            let group = &channel.header.group;

            let entry = new_categories.entry((cluster, group.clone())).or_insert_with(|| {
                let cat_id = existing_cat_ids.get(&(cluster, group.clone())).copied().unwrap_or_else(|| {
                    cat_id_counter += 1;
                    cat_id_counter
                });

                CategoryEntry { category_id: cat_id, category_name: group.clone(), parent_id: 0 }
            });

            channel.header.category_id = entry.category_id;
        }
    }

    new_categories
        .into_iter()
        .map(|((cluster, _group), value)| (cluster, value))
        .collect::<Vec<(XtreamCluster, CategoryEntry)>>()
}
