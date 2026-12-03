//! Fencing between the two writers of a target's published files.
//!
//! A playlist update and a standalone EPG update can both publish a target. Both take the target commit lock
//! (a `FileLockManager` lock on a path inside the target's storage directory, so it survives `source.yml`
//! reloads that renumber targets) before any other target lock: commit lock, then the id-mapping lock, then
//! per-file locks.
//!
//! Every playlist publication also bumps the target's publication generation. An EPG update snapshots the
//! generation before it reads the target's persisted channels and re-checks it under the commit lock; if a
//! playlist publication happened in between, the EPG update's output was built from stale channels and is
//! dropped instead of committed.

use std::{
    io,
    path::{Path, PathBuf},
};
use tuliprox_core::utils::{FileLockManager, FileWriteGuard};

/// Commit lock path inside a target's storage directory.
pub const TARGET_PUBLISH_LOCK: &str = ".publish.lock";
/// Persisted publication generation inside a target's storage directory.
pub const TARGET_PUBLICATION_GEN: &str = ".publication_gen";

fn generation_path(target_dir: &Path) -> PathBuf { target_dir.join(TARGET_PUBLICATION_GEN) }

/// Serialises publications of one target. Acquire it before the target's id-mapping or file locks.
pub async fn acquire_target_commit_lock(file_locks: &FileLockManager, target_dir: &Path) -> FileWriteGuard {
    file_locks.write_lock(&target_dir.join(TARGET_PUBLISH_LOCK)).await
}

/// The target's current publication generation; `0` before its first playlist publication.
pub fn read_target_publication_generation(target_dir: &Path) -> u64 {
    std::fs::read_to_string(generation_path(target_dir)).ok().and_then(|text| text.trim().parse().ok()).unwrap_or(0)
}

/// Reads the generation under the commit lock, so it never sees a playlist publication that is still writing:
/// such a publication holds the lock (and has already advanced the generation) until its files are in place.
pub async fn snapshot_target_publication_generation(file_locks: &FileLockManager, target_dir: &Path) -> u64 {
    let _commit_lock = acquire_target_commit_lock(file_locks, target_dir).await;
    read_target_publication_generation(target_dir)
}

/// Advances the generation. Call only while holding the target commit lock.
pub fn bump_target_publication_generation(target_dir: &Path) -> io::Result<u64> {
    let next = read_target_publication_generation(target_dir).wrapping_add(1);
    std::fs::create_dir_all(target_dir)?;
    let mut temp = tempfile::Builder::new().prefix(".publication_gen-").suffix(".tmp").tempfile_in(target_dir)?;
    io::Write::write_all(&mut temp, next.to_string().as_bytes())?;
    temp.persist(generation_path(target_dir)).map_err(|err| err.error)?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_starts_at_zero_and_advances() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(read_target_publication_generation(dir.path()), 0);
        assert_eq!(bump_target_publication_generation(dir.path()).expect("bump"), 1);
        assert_eq!(bump_target_publication_generation(dir.path()).expect("bump"), 2);
        assert_eq!(read_target_publication_generation(dir.path()), 2);
    }

    #[tokio::test]
    async fn commit_lock_is_exclusive_per_target_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let locks = FileLockManager::new();
        let guard = acquire_target_commit_lock(&locks, dir.path()).await;
        let path = dir.path().join(TARGET_PUBLISH_LOCK);
        assert!(locks.try_write_lock(&path).await.is_err(), "second writer must wait");
        drop(guard);
        assert!(locks.try_write_lock(&path).await.is_ok());
    }
}
