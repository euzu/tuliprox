//! Saved channel order files, one per target below the override directory.
//!
//! A save is one critical section under the per-path lock: read the file, compare the base
//! revision, merge the requested group order with the stored one and write the file atomically.
//! Stored entries the request does not contain stay behind the entry they followed before, so a
//! channel that only misses one playlist update keeps its place. An unreadable file is never
//! overwritten silently; a save over it answers with an error.

use super::override_repository::{
    encode_override_file_name, read_current_file_bytes, sync_dir, OverrideNameError, OverrideRevision,
};
use shared::model::{
    merge_channel_order, ChannelOrderEntryDto, ChannelOrderFileDto, TargetGroupCluster, CHANNEL_ORDER_SCHEMA_VERSION,
};
use std::path::{Path, PathBuf};
use tuliprox_core::utils::{write_text_file_atomic, KeyedLocks};

#[derive(Debug, Clone, PartialEq)]
pub enum ChannelOrderParseResult {
    Valid(ChannelOrderFileDto),
    Malformed { error: String },
    UnsupportedSchema { version: u32 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedChannelOrder {
    pub revision: OverrideRevision,
    pub parsed: ChannelOrderParseResult,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SavedChannelOrder {
    pub revision: OverrideRevision,
    /// The merged stored order of the saved group after the save.
    pub channels: Vec<ChannelOrderEntryDto>,
}

#[derive(Debug, thiserror::Error)]
pub enum ChannelOrderWriteError {
    #[error("revision conflict: current revision is {current:?}")]
    Conflict { current: OverrideRevision },
    #[error("cannot save channel order over malformed file: {error}")]
    Malformed { error: String, current: OverrideRevision },
    #[error("cannot save channel order over unsupported schema version: {version}")]
    UnsupportedSchema { version: u32, current: OverrideRevision },
    #[error("invalid channel order file name: {0}")]
    InvalidName(#[from] OverrideNameError),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serialization(String),
}

pub struct ChannelOrderRepository {
    dir: PathBuf,
    locks: KeyedLocks<PathBuf>,
}

impl ChannelOrderRepository {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Self { dir: dir.into(), locks: KeyedLocks::new() } }

    #[must_use]
    pub fn dir(&self) -> &Path { &self.dir }

    /// Resolves the channel order file of `target` within this repository.
    ///
    /// # Errors
    /// Returns [`OverrideNameError`] if the target name cannot be encoded.
    pub fn file_path(&self, target: &str) -> Result<PathBuf, OverrideNameError> {
        let enc = encode_override_file_name(target)?;
        Ok(self.dir.join("channel_order").join(format!("{enc}.yml")))
    }

    /// Loads the channel order file of `target` with its content revision.
    /// A missing file answers with the empty revision and an empty valid file.
    ///
    /// # Errors
    /// Returns `std::io::Error` on filesystem read failures other than `NotFound`.
    pub async fn load(&self, target: &str) -> std::io::Result<LoadedChannelOrder> {
        let path = self.file_path(target).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
        let (bytes, revision) = read_current_file_bytes(&path).await?;
        Ok(LoadedChannelOrder { revision, parsed: parse_channel_order(bytes.as_deref()) })
    }

    /// Loads the valid channel order file of `target` for a playlist update.
    /// A missing, unreadable or invalid file answers with `None` and is logged, so the target
    /// is built without a saved order instead of failing the update.
    pub async fn load_validated(&self, target: &str) -> Option<ChannelOrderFileDto> {
        let path = match self.file_path(target) {
            Ok(path) => path,
            Err(err) => {
                log::warn!("Invalid channel order file path for target '{target}': {err}");
                return None;
            }
        };
        match self.load(target).await {
            Ok(loaded) => match loaded.parsed {
                ChannelOrderParseResult::Valid(file) if file.groups.iter().any(|g| !g.channels.is_empty()) => {
                    Some(file)
                }
                ChannelOrderParseResult::Valid(_) => None,
                ChannelOrderParseResult::Malformed { error } => {
                    log::warn!(
                        "Ignoring unreadable channel order file {} for target '{target}': {error}",
                        path.display()
                    );
                    None
                }
                ChannelOrderParseResult::UnsupportedSchema { version } => {
                    log::warn!(
                        "Ignoring channel order file {} for target '{target}': unsupported schema version {version}",
                        path.display()
                    );
                    None
                }
            },
            Err(err) => {
                log::warn!("Failed to read channel order file {} for target '{target}': {err}", path.display());
                None
            }
        }
    }

    /// Saves the order of one group, merging stored entries the request does not contain.
    /// An empty request removes the group; a file without groups is deleted.
    ///
    /// # Errors
    /// Returns [`ChannelOrderWriteError::Conflict`] when the file changed since `base`, and a
    /// malformed or unsupported-schema error when the stored file cannot be parsed.
    pub async fn save_group(
        &self,
        target: &str,
        cluster: TargetGroupCluster,
        group: &str,
        requested: &[ChannelOrderEntryDto],
        base: &OverrideRevision,
    ) -> Result<SavedChannelOrder, ChannelOrderWriteError> {
        let path = self.file_path(target)?;
        let lock = self.locks.lock_for(&path);
        let _guard = lock.lock().await;

        let (current_bytes, current_revision) = read_current_file_bytes(&path).await?;
        if base != &current_revision {
            return Err(ChannelOrderWriteError::Conflict { current: current_revision });
        }

        let mut file = match parse_channel_order(current_bytes.as_deref()) {
            ChannelOrderParseResult::Valid(file) => file,
            ChannelOrderParseResult::Malformed { error } => {
                return Err(ChannelOrderWriteError::Malformed { error, current: current_revision });
            }
            ChannelOrderParseResult::UnsupportedSchema { version } => {
                return Err(ChannelOrderWriteError::UnsupportedSchema { version, current: current_revision });
            }
        };

        let merged = if requested.is_empty() {
            Vec::new()
        } else {
            let stored = file.group_channels(cluster, group);
            merge_channel_order(&stored, requested)
        };
        file.set_group(cluster, group, merged.clone());

        if file.groups.is_empty() {
            delete_file(&path).await?;
            return Ok(SavedChannelOrder { revision: OverrideRevision::empty(), channels: merged });
        }

        let serialized =
            serde_saphyr::to_string(&file).map_err(|err| ChannelOrderWriteError::Serialization(err.to_string()))?;
        let new_revision = OverrideRevision::from_bytes(serialized.as_bytes());
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        write_text_file_atomic(&path, &serialized).await?;
        Ok(SavedChannelOrder { revision: new_revision, channels: merged })
    }

    /// Deletes the channel order file of `target`. A missing file is not an error.
    ///
    /// # Errors
    /// Returns [`ChannelOrderWriteError`] on an invalid name or I/O failure.
    pub async fn delete_file(&self, target: &str) -> Result<(), ChannelOrderWriteError> {
        let path = self.file_path(target)?;
        let lock = self.locks.lock_for(&path);
        let _guard = lock.lock().await;
        delete_file(&path).await
    }
}

fn parse_channel_order(bytes: Option<&[u8]>) -> ChannelOrderParseResult {
    let Some(bytes) = bytes else {
        return ChannelOrderParseResult::Valid(ChannelOrderFileDto::default());
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return ChannelOrderParseResult::Malformed { error: "file is not valid UTF-8".to_string() };
    };
    match shared::utils::yaml_from_str::<ChannelOrderFileDto>(text) {
        Ok(file) if file.schema_version == CHANNEL_ORDER_SCHEMA_VERSION => ChannelOrderParseResult::Valid(file),
        Ok(file) => ChannelOrderParseResult::UnsupportedSchema { version: file.schema_version },
        Err(err) => ChannelOrderParseResult::Malformed { error: err.to_string() },
    }
}

async fn delete_file(path: &Path) -> Result<(), ChannelOrderWriteError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(ChannelOrderWriteError::Io(err)),
    }
    if let Some(parent) = path.parent() {
        if parent.exists() {
            if let Err(err) = sync_dir(parent).await {
                log::warn!("Failed to sync parent directory {}: {err}", parent.display());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::OverrideItemKind;

    fn entry(id: &str) -> ChannelOrderEntryDto {
        ChannelOrderEntryDto { input: "provider-a".to_string(), kind: OverrideItemKind::Live, id: id.to_string() }
    }

    fn entries(ids: &[&str]) -> Vec<ChannelOrderEntryDto> { ids.iter().map(|id| entry(id)).collect() }

    fn ids_of(entries: &[ChannelOrderEntryDto]) -> Vec<&str> { entries.iter().map(|entry| entry.id.as_str()).collect() }

    async fn save(
        repo: &ChannelOrderRepository,
        target: &str,
        requested: &[&str],
        base: &OverrideRevision,
    ) -> Result<SavedChannelOrder, ChannelOrderWriteError> {
        repo.save_group(target, TargetGroupCluster::Live, "News", &entries(requested), base).await
    }

    #[tokio::test]
    async fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let empty = OverrideRevision::empty();

        let saved = save(&repo, "main", &["c", "a"], &empty).await.expect("save");
        assert_ne!(saved.revision, empty);
        assert_eq!(ids_of(&saved.channels), ["c", "a"]);

        let path = repo.file_path("main").expect("path");
        assert_eq!(path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()), Some("channel_order"));
        assert!(path.exists(), "channel order file written");

        let loaded = repo.load("main").await.expect("load");
        assert_eq!(loaded.revision, saved.revision);
        let ChannelOrderParseResult::Valid(file) = loaded.parsed else {
            panic!("expected valid file, got {:?}", loaded.parsed);
        };
        assert_eq!(file.schema_version, 1);
        assert_eq!(ids_of(&file.group_channels(TargetGroupCluster::Live, "News")), ["c", "a"]);
        assert_eq!(repo.load_validated("main").await.expect("validated").groups.len(), 1);
    }

    #[tokio::test]
    async fn missing_channel_keeps_its_place_over_a_save() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let first = save(&repo, "main", &["a", "b", "c"], &OverrideRevision::empty()).await.expect("first save");

        let second = save(&repo, "main", &["a", "c"], &first.revision).await.expect("second save");
        assert_eq!(ids_of(&second.channels), ["a", "b", "c"]);

        let loaded = repo.load("main").await.expect("load");
        let ChannelOrderParseResult::Valid(file) = loaded.parsed else {
            panic!("expected valid file");
        };
        assert_eq!(ids_of(&file.group_channels(TargetGroupCluster::Live, "News")), ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn unseen_chain_stays_behind_its_predecessor() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let first = save(&repo, "main", &["a", "b", "c", "d"], &OverrideRevision::empty()).await.expect("first save");
        let second = save(&repo, "main", &["d", "a"], &first.revision).await.expect("second save");
        assert_eq!(ids_of(&second.channels), ["d", "a", "b", "c"]);
    }

    #[tokio::test]
    async fn empty_save_deletes_the_group_and_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let first = save(&repo, "main", &["a"], &OverrideRevision::empty()).await.expect("save");
        let cleared = save(&repo, "main", &[], &first.revision).await.expect("clear");
        assert_eq!(cleared.revision, OverrideRevision::empty());
        assert_eq!(cleared.channels, []);
        assert!(!repo.file_path("main").expect("path").exists(), "empty file must be deleted");
        assert_eq!(repo.load_validated("main").await, None);
    }

    #[tokio::test]
    async fn stale_revision_answers_conflict_with_the_current_revision() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let saved = save(&repo, "main", &["a"], &OverrideRevision::empty()).await.expect("save");

        let err = save(&repo, "main", &["b"], &OverrideRevision::empty()).await.expect_err("stale save fails");
        match err {
            ChannelOrderWriteError::Conflict { current } => assert_eq!(current, saved.revision),
            other => panic!("expected conflict, got {other:?}"),
        }
        let loaded = repo.load("main").await.expect("load");
        assert_eq!(loaded.revision, saved.revision, "a refused save must not change the file");
    }

    #[tokio::test]
    async fn two_concurrent_saves_give_one_success_and_one_conflict() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = std::sync::Arc::new(ChannelOrderRepository::new(dir.path()));
        let base = OverrideRevision::empty();
        let repo_a = std::sync::Arc::clone(&repo);
        let repo_b = std::sync::Arc::clone(&repo);
        let (result_a, result_b) =
            tokio::join!(save(&repo_a, "main", &["a", "b"], &base), save(&repo_b, "main", &["b", "a"], &base),);
        let outcomes = [&result_a, &result_b];
        assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1, "exactly one save succeeds: {outcomes:?}");
        assert_eq!(outcomes.iter().filter(|r| matches!(r, Err(ChannelOrderWriteError::Conflict { .. }))).count(), 1);

        let winner = if result_a.is_ok() { &result_a } else { &result_b };
        let saved = winner.as_ref().expect("winner");
        let loaded = repo.load("main").await.expect("load");
        assert_eq!(loaded.revision, saved.revision);
        let expected: Vec<&str> = if result_a.is_ok() { vec!["a", "b"] } else { vec!["b", "a"] };
        let ChannelOrderParseResult::Valid(file) = loaded.parsed else {
            panic!("expected valid file");
        };
        assert_eq!(ids_of(&file.group_channels(TargetGroupCluster::Live, "News")), expected);
    }

    #[tokio::test]
    async fn unreadable_file_is_not_overwritten_by_a_save() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let path = repo.file_path("main").expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let garbage = b"groups: [unclosed\n";
        std::fs::write(&path, garbage).expect("garbage file");
        let garbage_revision = OverrideRevision::from_bytes(garbage);

        let loaded = repo.load("main").await.expect("load");
        assert_eq!(loaded.revision, garbage_revision);
        assert!(matches!(loaded.parsed, ChannelOrderParseResult::Malformed { .. }), "got {:?}", loaded.parsed);
        assert_eq!(repo.load_validated("main").await, None, "an invalid file yields no saved order");

        let err = save(&repo, "main", &["a"], &garbage_revision).await.expect_err("save over garbage fails");
        assert!(matches!(err, ChannelOrderWriteError::Malformed { .. }), "got {err:?}");
        assert_eq!(std::fs::read(&path).expect("file"), garbage, "the unreadable file stays untouched");
    }

    #[tokio::test]
    async fn invalid_utf8_answers_malformed_and_no_saved_order() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let path = repo.file_path("main").expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(&path, [0xff, 0xfe, 0x00]).expect("binary file");

        let loaded = repo.load("main").await.expect("load");
        assert!(matches!(loaded.parsed, ChannelOrderParseResult::Malformed { .. }), "got {:?}", loaded.parsed);
        assert_eq!(repo.load_validated("main").await, None);
    }

    #[tokio::test]
    async fn unsupported_schema_is_refused_and_kept() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let path = repo.file_path("main").expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let text = "schema_version: 99\ngroups: []\n";
        std::fs::write(&path, text).expect("file");
        let revision = OverrideRevision::from_bytes(text.as_bytes());

        let loaded = repo.load("main").await.expect("load");
        assert_eq!(loaded.parsed, ChannelOrderParseResult::UnsupportedSchema { version: 99 });
        let err = save(&repo, "main", &["a"], &revision).await.expect_err("save fails");
        assert!(matches!(err, ChannelOrderWriteError::UnsupportedSchema { version: 99, .. }), "got {err:?}");
        assert_eq!(std::fs::read_to_string(&path).expect("file"), text);
    }

    #[tokio::test]
    async fn duplicate_entries_in_the_file_first_wins() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        let mut file = ChannelOrderFileDto::default();
        file.groups.push(shared::model::ChannelOrderGroupDto {
            cluster: TargetGroupCluster::Live,
            group: "News".to_string(),
            channels: entries(&["a", "a", "b"]),
        });
        let path = repo.file_path("main").expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let yaml = serde_saphyr::to_string(&file).expect("yaml");
        std::fs::write(&path, &yaml).expect("file");
        let revision = OverrideRevision::from_bytes(yaml.as_bytes());

        let saved = save(&repo, "main", &["b"], &revision).await.expect("save");
        assert_eq!(ids_of(&saved.channels), ["a", "b"]);
    }

    #[tokio::test]
    async fn delete_of_a_target() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = ChannelOrderRepository::new(dir.path());
        save(&repo, "old name", &["a", "b"], &OverrideRevision::empty()).await.expect("save");
        let old_path = repo.file_path("old name").expect("path");
        assert!(old_path.exists());
        repo.delete_file("old name").await.expect("delete");
        assert!(!old_path.exists(), "the deleted file is gone");
        repo.delete_file("old name").await.expect("deleting twice is a no-op");
    }
}
