use crate::model::AppConfig;
use path_clean::PathClean;
use shared::error::str_to_io_error;
use std::{
    collections::HashMap,
    env, fmt, io,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{Mutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

fn revision_is_missing(result: &io::Result<bool>) -> bool { matches!(result, Ok(false)) }

#[derive(Clone, PartialEq, Eq, Hash)]
enum LockKey {
    Path(PathBuf),
    Str(String),
}

#[derive(Clone)]
pub struct FileLockManager {
    locks: Arc<Mutex<HashMap<LockKey, Weak<RwLock<u64>>>>>,
    internal_write_revisions: Arc<Mutex<HashMap<PathBuf, blake3::Hash>>>,
}

impl FileLockManager {
    pub fn new() -> Self {
        Self {
            locks: Arc::new(Mutex::new(HashMap::new())),
            internal_write_revisions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Removes all entries from the internal locks map whose `RwLock` has been dropped.
    ///
    /// Each entry in the `HashMap` is stored as a `Weak<RwLock<u64>>`. This method iterates
    /// over all keys and removes the ones that cannot be upgraded to a strong `Arc` anymore.
    /// This helps prevent unbounded growth of the locks map for dynamic string keys.
    pub async fn prune_unused_locks(&self) {
        let mut locks = self.locks.lock().await;
        let initial_count = locks.len();
        // Retain only entries that can still be upgraded (i.e., there is at least one active guard)
        locks.retain(|_key, weak_lock| weak_lock.upgrade().is_some());
        let removed = initial_count - locks.len();
        if removed > 0 {
            log::debug!("Pruned {removed} unused file locks ({} remaining)", locks.len());
        }
        drop(locks);

        let tracked_revisions = self
            .internal_write_revisions
            .lock()
            .await
            .iter()
            .map(|(path, revision)| (path.clone(), *revision))
            .collect::<Vec<_>>();
        let mut missing_revisions = Vec::new();
        for (path, revision) in tracked_revisions {
            let exists = tokio::fs::try_exists(&path).await;
            if revision_is_missing(&exists) {
                missing_revisions.push((path, revision));
            } else if let Err(err) = exists {
                log::debug!("Could not check tracked internal-write path {}: {err}", path.display());
            }
        }
        if !missing_revisions.is_empty() {
            let mut revisions = self.internal_write_revisions.lock().await;
            for (path, revision) in missing_revisions {
                if revisions.get(&path) == Some(&revision) {
                    revisions.remove(&path);
                }
            }
        }
    }

    /// Records a loaded snapshot only while the file still contains those bytes.
    pub async fn record_loaded_revision(&self, path: &Path, revision: blake3::Hash) {
        if tokio::fs::read(path).await.is_ok_and(|content| blake3::hash(&content) == revision) {
            self.internal_write_revisions.lock().await.insert(normalize_path(path), revision);
        } else {
            self.internal_write_revisions.lock().await.remove(&normalize_path(path));
        }
    }

    pub async fn mark_internal_write_content(&self, path: &Path, content: &[u8]) {
        self.internal_write_revisions.lock().await.insert(normalize_path(path), blake3::hash(content));
    }

    /// Drops the marker of one path. A removal is not an own write, so nothing is recorded for it.
    pub async fn forget_internal_write_revision(&self, path: &Path) {
        self.internal_write_revisions.lock().await.remove(&normalize_path(path));
    }

    pub async fn is_internal_write_revision(&self, path: &Path) -> bool {
        let Ok(content) = tokio::fs::read(path).await else {
            self.internal_write_revisions.lock().await.remove(&normalize_path(path));
            return false;
        };
        self.is_internal_revision_hash(path, &blake3::hash(&content)).await
    }

    /// Checks bytes the caller already read, avoiding a second read that could see a later edit.
    pub async fn is_internal_revision_hash(&self, path: &Path, revision: &blake3::Hash) -> bool {
        let normalized = normalize_path(path);
        let mut revisions = self.internal_write_revisions.lock().await;
        if revisions.get(&normalized) == Some(revision) {
            true
        } else {
            revisions.remove(&normalized);
            false
        }
    }

    // Acquires a read lock for the specified file and returns a FileReadGuard.
    pub async fn read_lock(&self, path: &Path) -> FileReadGuard {
        let file_lock = self.get_or_create_lock(Self::get_lock_key_for_path(path)).await;
        let guard = Arc::clone(&file_lock).read_owned().await;
        FileReadGuard::new(guard)
    }

    /// Observe a completed write without holding a read lock across subsequent I/O.
    /// Keeping the lock object alive makes its revision comparable for this observation only.
    pub async fn observe_writes(&self, path: &Path) -> FileReadVersion {
        let lock = self.get_or_create_lock(Self::get_lock_key_for_path(path)).await;
        let revision = *lock.read().await;
        FileReadVersion { lock, revision }
    }

    // Acquires a write lock for the specified file and returns a FileWriteGuard.
    pub async fn write_lock(&self, path: &Path) -> FileWriteGuard {
        let file_lock = self.get_or_create_lock(Self::get_lock_key_for_path(path)).await;
        let guard = Arc::clone(&file_lock).write_owned().await;
        FileWriteGuard::new(guard)
    }

    // Tries to acquire a write lock for the specified file and returns a FileWriteGuard.
    pub async fn try_write_lock(&self, path: &Path) -> io::Result<FileWriteGuard> {
        let file_lock = self.get_or_create_lock(Self::get_lock_key_for_path(path)).await;
        match Arc::clone(&file_lock).try_write_owned() {
            Ok(lock_guard) => Ok(FileWriteGuard::new(lock_guard)),
            Err(_) => Err(str_to_io_error("Failed to acquire write lock")),
        }
    }

    /// Acquires a write lock using a raw string key instead of a normalized `Path`.
    ///
    /// Unlike the standard path-based locks, this method does **not** perform any
    /// path normalization or conversion. The string is used directly as the lock key,
    /// which can be useful for non-file-based identifiers or dynamic keys.
    pub async fn write_lock_str(&self, text: &str) -> FileWriteGuard {
        let lock_key = LockKey::Str(text.to_string());
        let file_lock = self.get_or_create_lock(lock_key).await;
        let guard = Arc::clone(&file_lock).write_owned().await;
        FileWriteGuard::new(guard)
    }

    /// Tries to acquire a write lock using a raw string key instead of a normalized `Path`.
    ///
    /// Unlike the standard path-based locks, this method does **not** perform any
    /// path normalization or conversion. The string is used directly as the lock key,
    /// which can be useful for non-file-based identifiers or dynamic keys.
    ///
    /// Returns immediately with an error if the lock is currently held, rather than
    /// waiting for it to become available.
    pub async fn try_write_lock_str(&self, text: &str) -> io::Result<FileWriteGuard> {
        let lock_key = LockKey::Str(text.to_string());
        let file_lock = self.get_or_create_lock(lock_key).await;
        match Arc::clone(&file_lock).try_write_owned() {
            Ok(lock_guard) => Ok(FileWriteGuard::new(lock_guard)),
            Err(_) => Err(str_to_io_error("Failed to acquire write lock")),
        }
    }

    fn get_lock_key_for_path(path: &Path) -> LockKey {
        let normalized_path = normalize_path(path);
        LockKey::Path(normalized_path)
    }

    // Helper function: retrieves or creates a lock for a file.
    async fn get_or_create_lock(&self, lock_key: LockKey) -> Arc<RwLock<u64>> {
        let mut locks = self.locks.lock().await;

        if let Some(weak_lock) = locks.get(&lock_key) {
            if let Some(strong_lock) = weak_lock.upgrade() {
                return strong_lock;
            }
            locks.remove(&lock_key);
        }

        let file_lock = Arc::new(RwLock::new(0));
        locks.insert(lock_key, Arc::downgrade(&file_lock));
        file_lock
    }
}

impl Default for FileLockManager {
    fn default() -> Self { Self::new() }
}

impl fmt::Debug for FileLockManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileLockManager")
            // .field("locks", &self.locks.lock().await.keys().collect::<Vec<_>>())
            .finish()
    }
}

pub struct FileReadVersion {
    lock: Arc<RwLock<u64>>,
    revision: u64,
}

impl FileReadVersion {
    /// Never queue behind a writer: the caller may already hold a guard the writer needs.
    pub fn is_current(&self) -> bool { self.lock.try_read().is_ok_and(|revision| *revision == self.revision) }
}

pub struct FileReadGuard {
    _guard: OwnedRwLockReadGuard<u64>,
}

impl FileReadGuard {
    fn new(guard: OwnedRwLockReadGuard<u64>) -> Self { Self { _guard: guard } }
}

// Define FileWriteGuard to hold both the lock reference and the actual write guard.
pub struct FileWriteGuard {
    _guard: OwnedRwLockWriteGuard<u64>,
}

impl FileWriteGuard {
    fn new(mut guard: OwnedRwLockWriteGuard<u64>) -> Self {
        *guard = guard.wrapping_add(1);
        Self { _guard: guard }
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }

    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().unwrap_or_else(|_| PathBuf::from("./")).join(path)
    };

    let base = base.clean();
    // Use the same lock before and after a writer creates the file, even when a parent is aliased.
    base.ancestors()
        .skip(1)
        .find_map(|parent| Some(parent.canonicalize().ok()?.join(base.strip_prefix(parent).ok()?)))
        .unwrap_or(base)
}

pub fn exec_file_lock_prune(app_config: &Arc<AppConfig>) {
    let app_config = Arc::clone(app_config);
    tokio::spawn({
        async move {
            loop {
                tokio::time::sleep(Duration::from_mins(1)).await;
                app_config.file_locks.prune_unused_locks().await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{revision_is_missing, FileLockManager};
    use std::{io, time::Duration};

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_file_keeps_its_lock_when_opened_through_an_aliased_parent() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let actual = dir.path().join("actual");
        std::fs::create_dir(&actual)?;
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&actual, &alias)?;
        let locks = FileLockManager::new();
        let path = alias.join("new.db");
        let guard = locks.write_lock(&path).await;
        std::fs::write(&path, b"data")?;
        assert!(locks.try_write_lock(&actual.join("new.db")).await.is_err());
        drop(guard);
        assert!(locks.try_write_lock(&path).await.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn changed_file_is_not_recorded_as_loaded_snapshot() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source.yml");
        let locks = FileLockManager::new();
        tokio::fs::write(&path, "loaded").await?;
        locks.record_loaded_revision(&path, blake3::hash(b"loaded")).await;
        assert!(locks.is_internal_write_revision(&path).await);
        tokio::fs::write(&path, "external").await?;
        locks.record_loaded_revision(&path, blake3::hash(b"loaded")).await;
        assert!(!locks.is_internal_write_revision(&path).await);
        Ok(())
    }

    #[tokio::test]
    async fn a_write_observation_detects_pending_and_completed_changes_to_its_path() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("publication");
        let locks = FileLockManager::new();
        let observed = locks.observe_writes(&path).await;
        locks.prune_unused_locks().await;
        let _other = locks.write_lock(&dir.path().join("other")).await;
        assert!(observed.is_current());
        let writer = locks.try_write_lock(&path).await?;
        assert!(!observed.is_current());
        drop(writer);
        assert!(!observed.is_current());
        assert!(locks.observe_writes(&path).await.is_current());
        Ok(())
    }

    #[tokio::test]
    async fn a_queued_writer_invalidates_a_write_observation() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("publication");
        let locks = FileLockManager::new();
        let observed = locks.observe_writes(&path).await;
        let reader = locks.read_lock(&path).await;
        let writer_locks = locks.clone();
        let writer_path = path.clone();
        let writer = tokio::spawn(async move { writer_locks.write_lock(&writer_path).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            while observed.is_current() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the queued writer must invalidate the observation");
        assert!(!observed.is_current());
        drop(reader);
        let write_guard = tokio::time::timeout(Duration::from_secs(1), writer)
            .await
            .expect("the writer must acquire the lock")
            .expect("the writer task must not panic");
        assert!(!observed.is_current());
        drop(write_guard);
        Ok(())
    }

    #[tokio::test]
    async fn a_forgotten_write_marker_does_not_match_the_same_content_again() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source.yml");
        let locks = FileLockManager::new();
        tokio::fs::write(&path, b"same").await?;
        locks.mark_internal_write_content(&path, b"same").await;
        assert!(locks.is_internal_write_revision(&path).await);
        locks.forget_internal_write_revision(&path).await;
        assert!(!locks.is_internal_write_revision(&path).await);
        Ok(())
    }

    #[test]
    fn revision_probe_errors_are_not_treated_as_missing() {
        assert!(!revision_is_missing(&Err(io::Error::other("probe failed"))));
        assert!(revision_is_missing(&Ok(false)));
    }

    #[tokio::test]
    async fn internal_write_revision_matches_only_unchanged_content() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source.yml");
        let locks = FileLockManager::new();
        tokio::fs::write(&path, b"first").await?;

        locks.mark_internal_write_content(&path, &tokio::fs::read(&path).await?).await;
        assert!(locks.is_internal_write_revision(&path).await);

        tokio::fs::write(&path, b"second").await?;
        assert!(!locks.is_internal_write_revision(&path).await);
        assert!(!locks.is_internal_write_revision(&path).await);
        Ok(())
    }
}
