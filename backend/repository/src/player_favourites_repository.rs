use crate::watch_progress_repository::{
    mutate_user_json_entries, read_user_json_entries, remove_user_json_file_unlocked, user_api_json_filename,
    user_api_json_path, UserJsonStoreError,
};
use serde::{Deserialize, Serialize};
use shared::model::PlayerFavouriteKind;
use std::path::{Path, PathBuf};
use tuliprox_core::utils::FileLockManager;

pub const MAX_FAVOURITES_PER_USER: usize = 1000;

#[derive(Debug, thiserror::Error)]
pub enum FavouritesError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid username")]
    InvalidUsername,
    #[error("unsafe path")]
    UnsafeFile,
    #[error("user not found")]
    UserNotFound,
    #[error("too many favourites")]
    TooManyFavourites,
    #[error("task join: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("serialization: {0}")]
    Serialization(#[from] serde_json::Error),
}

impl From<UserJsonStoreError<Self>> for FavouritesError {
    fn from(err: UserJsonStoreError<Self>) -> Self {
        match err {
            UserJsonStoreError::Io(e) => Self::Io(e),
            UserJsonStoreError::UnsafeFile => Self::UnsafeFile,
            UserJsonStoreError::UserNotFound => Self::UserNotFound,
            UserJsonStoreError::Task(e) => Self::Task(e),
            UserJsonStoreError::Serialization(e) => Self::Serialization(e),
            UserJsonStoreError::Domain(e) => e,
        }
    }
}

impl From<UserJsonStoreError<std::convert::Infallible>> for FavouritesError {
    fn from(err: UserJsonStoreError<std::convert::Infallible>) -> Self {
        match err {
            UserJsonStoreError::Io(e) => Self::Io(e),
            UserJsonStoreError::UnsafeFile => Self::UnsafeFile,
            UserJsonStoreError::UserNotFound => Self::UserNotFound,
            UserJsonStoreError::Task(e) => Self::Task(e),
            UserJsonStoreError::Serialization(e) => Self::Serialization(e),
            UserJsonStoreError::Domain(infallible) => match infallible {},
        }
    }
}

/// Stored favourite entry per playlist user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavouriteEntry {
    pub kind: PlayerFavouriteKind,
    pub virtual_id: u32,
    pub added_at: u64,
}

fn sort_newest_first(entries: &mut [FavouriteEntry]) {
    entries.sort_by(|a, b| {
        b.added_at.cmp(&a.added_at).then_with(|| b.kind.cmp(&a.kind)).then_with(|| b.virtual_id.cmp(&a.virtual_id))
    });
}

/// Computes the portable favourites filename for an API username.
pub fn favourites_filename(username: &str) -> Result<String, FavouritesError> {
    user_api_json_filename(username).ok_or(FavouritesError::InvalidUsername)
}

/// Computes the filesystem path for an API user's favourites storage file.
pub fn favourites_path(config_path: &Path, username: &str) -> Result<PathBuf, FavouritesError> {
    user_api_json_path(config_path, "api_favourites", username).ok_or(FavouritesError::InvalidUsername)
}

/// Reads favourites of one user under the read lock, optionally filtered by `kind`, newest first.
pub async fn list_favourites(
    path: &Path,
    locks: &FileLockManager,
    kind_filter: Option<PlayerFavouriteKind>,
) -> Result<Vec<FavouriteEntry>, FavouritesError> {
    let entries = read_user_json_entries::<FavouriteEntry, _, _>(path, locks, "favourites", move |mut entries| {
        if let Some(kind) = kind_filter {
            entries.retain(|e| e.kind == kind);
        }
        sort_newest_first(&mut entries);
        entries
    })
    .await?;
    Ok(entries)
}

/// Adds `(kind, virtual_id)` under the write lock. Keeps existing `added_at` without rewriting.
pub async fn add_favourite<F>(
    path: &Path,
    locks: &FileLockManager,
    kind: PlayerFavouriteKind,
    virtual_id: u32,
    server_now_secs: u64,
    check_user_exists: F,
) -> Result<(), FavouritesError>
where
    F: FnOnce() -> bool + Send + 'static,
{
    mutate_user_json_entries(path, locks, "favourites", check_user_exists, move |entries: &mut Vec<FavouriteEntry>| {
        if entries.iter().any(|e| e.kind == kind && e.virtual_id == virtual_id) {
            return Ok((false, ()));
        }
        if entries.len() >= MAX_FAVOURITES_PER_USER {
            return Err(FavouritesError::TooManyFavourites);
        }
        entries.push(FavouriteEntry { kind, virtual_id, added_at: server_now_secs });
        Ok((true, ()))
    })
    .await
    .map_err(FavouritesError::from)
}

/// Removes `(kind, virtual_id)` under the write lock. Skips disk write when absent.
pub async fn remove_favourite<F>(
    path: &Path,
    locks: &FileLockManager,
    kind: PlayerFavouriteKind,
    virtual_id: u32,
    check_user_exists: F,
) -> Result<(), FavouritesError>
where
    F: FnOnce() -> bool + Send + 'static,
{
    mutate_user_json_entries(path, locks, "favourites", check_user_exists, move |entries: &mut Vec<FavouriteEntry>| {
        let prev_len = entries.len();
        entries.retain(|e| !(e.kind == kind && e.virtual_id == virtual_id));
        Ok::<_, FavouritesError>((entries.len() != prev_len, ()))
    })
    .await
    .map_err(FavouritesError::from)
}

/// Removes the favourites file without acquiring locks, used during user deletion.
pub async fn remove_favourites_unlocked(path: &Path) -> Result<(), FavouritesError> {
    Ok(remove_user_json_file_unlocked(path).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[tokio::test]
    async fn add_is_idempotent_and_preserves_added_at() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("alice.json");
        let locks = FileLockManager::new();

        add_favourite(&file_path, &locks, PlayerFavouriteKind::Live, 10, 1000, || true).await.unwrap();
        #[cfg(unix)]
        let inode_before = std::fs::metadata(&file_path).unwrap().ino();

        add_favourite(&file_path, &locks, PlayerFavouriteKind::Live, 10, 2000, || true).await.unwrap();
        #[cfg(unix)]
        assert_eq!(inode_before, std::fs::metadata(&file_path).unwrap().ino());

        let list = list_favourites(&file_path, &locks, None).await.unwrap();
        assert_eq!(list, vec![FavouriteEntry { kind: PlayerFavouriteKind::Live, virtual_id: 10, added_at: 1000 }]);
    }

    #[tokio::test]
    async fn enforces_max_1000_entries_but_allows_idempotent_readd() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("alice.json");
        let locks = FileLockManager::new();

        let initial: Vec<FavouriteEntry> = (1..=MAX_FAVOURITES_PER_USER)
            .map(|i| FavouriteEntry {
                kind: PlayerFavouriteKind::Movie,
                virtual_id: u32::try_from(i).unwrap(),
                added_at: u64::try_from(i).unwrap(),
            })
            .collect();
        std::fs::write(&file_path, serde_json::to_vec(&initial).unwrap()).unwrap();

        let err = add_favourite(&file_path, &locks, PlayerFavouriteKind::Movie, 1001, 5000, || true).await.unwrap_err();
        assert!(matches!(err, FavouritesError::TooManyFavourites));

        // Re-adding an already present entry succeeds without rewriting.
        add_favourite(&file_path, &locks, PlayerFavouriteKind::Movie, 500, 5000, || true).await.unwrap();
    }

    #[tokio::test]
    async fn remove_missing_skips_write_and_does_not_create_file() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("alice.json");
        let locks = FileLockManager::new();

        remove_favourite(&file_path, &locks, PlayerFavouriteKind::Series, 42, || true).await.unwrap();
        assert!(!file_path.exists());

        add_favourite(&file_path, &locks, PlayerFavouriteKind::Series, 42, 1000, || true).await.unwrap();
        #[cfg(unix)]
        let inode_before = std::fs::metadata(&file_path).unwrap().ino();

        remove_favourite(&file_path, &locks, PlayerFavouriteKind::Movie, 42, || true).await.unwrap();
        #[cfg(unix)]
        assert_eq!(inode_before, std::fs::metadata(&file_path).unwrap().ino());

        remove_favourite(&file_path, &locks, PlayerFavouriteKind::Series, 42, || true).await.unwrap();
        assert_eq!(list_favourites(&file_path, &locks, None).await.unwrap(), Vec::new());
    }

    #[tokio::test]
    async fn corrupt_file_and_concurrent_writes_and_deleted_user() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("alice.json");
        std::fs::write(&file_path, b"{corrupt").unwrap();
        let locks = Arc::new(FileLockManager::new());

        assert_eq!(list_favourites(&file_path, &locks, None).await.unwrap(), Vec::new());

        let mut handles = Vec::new();
        for i in 1..=10u32 {
            let p = file_path.clone();
            let l = Arc::clone(&locks);
            handles.push(tokio::spawn(async move {
                add_favourite(&p, &l, PlayerFavouriteKind::Live, i, 1000 + u64::from(i), || true).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let list = list_favourites(&file_path, &locks, None).await.unwrap();
        assert_eq!(list.len(), 10);
        assert_eq!(list[0].virtual_id, 10);
        assert_eq!(list[9].virtual_id, 1);

        let missing_user_path = dir.path().join("gone.json");
        let err =
            add_favourite(&missing_user_path, &locks, PlayerFavouriteKind::Live, 1, 1000, || false).await.unwrap_err();
        assert!(matches!(err, FavouritesError::UserNotFound));
        assert!(!missing_user_path.exists());
    }
}
