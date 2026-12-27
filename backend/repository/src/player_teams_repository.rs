use crate::watch_progress_repository::{
    mutate_user_json_entries, read_user_json_entries, remove_user_json_file_unlocked, user_api_json_filename,
    user_api_json_path, user_json_error, UserJsonStoreError,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tuliprox_core::utils::FileLockManager;

pub const MAX_TEAMS_PER_USER: usize = 100;

user_json_error!(TeamsError, TooManyTeams, "too many teams");

/// Stored favourite team entry per playlist user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavouriteTeamEntry {
    pub id: String,
    pub name: String,
    pub league: String,
    pub added_at: u64,
}

fn sort_newest_first(entries: &mut [FavouriteTeamEntry]) {
    entries.sort_by(|a, b| b.added_at.cmp(&a.added_at).then_with(|| b.id.cmp(&a.id)));
}

/// Computes the portable favourite teams filename for an API username.
pub fn teams_filename(username: &str) -> Result<String, TeamsError> {
    user_api_json_filename(username).ok_or(TeamsError::InvalidUsername)
}

/// Computes the filesystem path for an API user's favourite teams storage file.
pub fn teams_path(config_path: &Path, username: &str) -> Result<PathBuf, TeamsError> {
    user_api_json_path(config_path, "api_favourite_teams", username).ok_or(TeamsError::InvalidUsername)
}

/// Reads the favourite teams of one user under the read lock, newest first.
pub async fn list_teams(path: &Path, locks: &FileLockManager) -> Result<Vec<FavouriteTeamEntry>, TeamsError> {
    let entries =
        read_user_json_entries::<FavouriteTeamEntry, _, _>(path, locks, "favourite teams", move |mut entries| {
            sort_newest_first(&mut entries);
            entries
        })
        .await?;
    Ok(entries)
}

/// Adds one team under the write lock. A known id keeps its `added_at` and is
/// not rewritten unless name or league changed.
pub async fn add_team<F>(
    path: &Path,
    locks: &FileLockManager,
    id: String,
    name: String,
    league: String,
    server_now_secs: u64,
    check_user_exists: F,
) -> Result<(), TeamsError>
where
    F: FnOnce() -> bool + Send + 'static,
{
    mutate_user_json_entries(
        path,
        locks,
        "favourite teams",
        check_user_exists,
        move |entries: &mut Vec<FavouriteTeamEntry>| {
            if let Some(existing) = entries.iter_mut().find(|e| e.id == id) {
                if existing.name == name && existing.league == league {
                    return Ok((false, ()));
                }
                existing.name.clone_from(&name);
                existing.league.clone_from(&league);
                return Ok((true, ()));
            }
            if entries.len() >= MAX_TEAMS_PER_USER {
                return Err(TeamsError::TooManyTeams);
            }
            entries.push(FavouriteTeamEntry { id, name, league, added_at: server_now_secs });
            Ok((true, ()))
        },
    )
    .await
    .map_err(TeamsError::from)
}

/// Removes one team by id under the write lock. Skips the disk write when absent.
pub async fn remove_team<F>(
    path: &Path,
    locks: &FileLockManager,
    id: String,
    check_user_exists: F,
) -> Result<(), TeamsError>
where
    F: FnOnce() -> bool + Send + 'static,
{
    mutate_user_json_entries(
        path,
        locks,
        "favourite teams",
        check_user_exists,
        move |entries: &mut Vec<FavouriteTeamEntry>| {
            let prev_len = entries.len();
            entries.retain(|e| e.id != id);
            Ok::<_, TeamsError>((entries.len() != prev_len, ()))
        },
    )
    .await
    .map_err(TeamsError::from)
}

/// Removes the favourite teams file without acquiring locks, used during user deletion.
pub async fn remove_teams_unlocked(path: &Path) -> Result<(), TeamsError> {
    Ok(remove_user_json_file_unlocked(path).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn entry(id: &str, name: &str, league: &str, added_at: u64) -> FavouriteTeamEntry {
        FavouriteTeamEntry { id: id.to_string(), name: name.to_string(), league: league.to_string(), added_at }
    }

    #[tokio::test]
    async fn add_is_idempotent_and_changed_name_or_league_keeps_added_at() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("alice.json");
        let locks = FileLockManager::new();

        add_team(
            &file_path,
            &locks,
            "espn:football:12".to_string(),
            "Kansas City Chiefs".to_string(),
            "nfl".to_string(),
            1000,
            || true,
        )
        .await
        .unwrap();
        #[cfg(unix)]
        let inode_before = std::fs::metadata(&file_path).unwrap().ino();

        // Same name and league: no rewrite, `added_at` stays.
        add_team(
            &file_path,
            &locks,
            "espn:football:12".to_string(),
            "Kansas City Chiefs".to_string(),
            "nfl".to_string(),
            2000,
            || true,
        )
        .await
        .unwrap();
        #[cfg(unix)]
        assert_eq!(inode_before, std::fs::metadata(&file_path).unwrap().ino());
        assert_eq!(
            list_teams(&file_path, &locks).await.unwrap(),
            vec![entry("espn:football:12", "Kansas City Chiefs", "nfl", 1000)]
        );

        // Changed name: written, `added_at` still stays.
        add_team(
            &file_path,
            &locks,
            "espn:football:12".to_string(),
            "KC Chiefs".to_string(),
            "nfl".to_string(),
            3000,
            || true,
        )
        .await
        .unwrap();
        #[cfg(unix)]
        assert_ne!(inode_before, std::fs::metadata(&file_path).unwrap().ino());
        assert_eq!(
            list_teams(&file_path, &locks).await.unwrap(),
            vec![entry("espn:football:12", "KC Chiefs", "nfl", 1000)]
        );

        // Changed league only: also written, `added_at` stays.
        add_team(
            &file_path,
            &locks,
            "espn:football:12".to_string(),
            "KC Chiefs".to_string(),
            "nfl-playoffs".to_string(),
            4000,
            || true,
        )
        .await
        .unwrap();
        assert_eq!(
            list_teams(&file_path, &locks).await.unwrap(),
            vec![entry("espn:football:12", "KC Chiefs", "nfl-playoffs", 1000)]
        );
    }

    #[tokio::test]
    async fn enforces_max_100_entries_but_allows_update_of_a_known_id() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("alice.json");
        let locks = FileLockManager::new();

        let initial: Vec<FavouriteTeamEntry> = (1..=MAX_TEAMS_PER_USER)
            .map(|i| entry(&format!("team-{i}"), &format!("Team {i}"), "nfl", u64::try_from(i).unwrap()))
            .collect();
        std::fs::write(&file_path, serde_json::to_vec(&initial).unwrap()).unwrap();

        let err = add_team(
            &file_path,
            &locks,
            "team-101".to_string(),
            "Team 101".to_string(),
            "nfl".to_string(),
            5000,
            || true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, TeamsError::TooManyTeams));

        // Re-adding a known id at the limit succeeds without rewriting.
        add_team(&file_path, &locks, "team-50".to_string(), "Team 50".to_string(), "nfl".to_string(), 5000, || true)
            .await
            .unwrap();
        // Updating a known id at the limit also succeeds and keeps `added_at`.
        add_team(&file_path, &locks, "team-50".to_string(), "Team Fifty".to_string(), "nfl".to_string(), 5000, || true)
            .await
            .unwrap();
        let list = list_teams(&file_path, &locks).await.unwrap();
        assert_eq!(list.len(), MAX_TEAMS_PER_USER);
        assert_eq!(list.iter().find(|e| e.id == "team-50"), Some(&entry("team-50", "Team Fifty", "nfl", 50)));
    }

    #[tokio::test]
    async fn list_is_newest_first_and_remove_skips_write_when_absent() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("alice.json");
        let locks = FileLockManager::new();

        remove_team(&file_path, &locks, "espn:football:12".to_string(), || true).await.unwrap();
        assert!(!file_path.exists(), "removing from a missing file creates none");

        add_team(
            &file_path,
            &locks,
            "espn:football:8".to_string(),
            "Detroit Lions".to_string(),
            "nfl".to_string(),
            100,
            || true,
        )
        .await
        .unwrap();
        add_team(
            &file_path,
            &locks,
            "espn:football:12".to_string(),
            "Kansas City Chiefs".to_string(),
            "nfl".to_string(),
            300,
            || true,
        )
        .await
        .unwrap();
        add_team(
            &file_path,
            &locks,
            "espn:basketball:1".to_string(),
            "Los Angeles Lakers".to_string(),
            "nba".to_string(),
            200,
            || true,
        )
        .await
        .unwrap();
        assert_eq!(
            list_teams(&file_path, &locks).await.unwrap(),
            vec![
                entry("espn:football:12", "Kansas City Chiefs", "nfl", 300),
                entry("espn:basketball:1", "Los Angeles Lakers", "nba", 200),
                entry("espn:football:8", "Detroit Lions", "nfl", 100),
            ]
        );

        #[cfg(unix)]
        let inode_before = std::fs::metadata(&file_path).unwrap().ino();
        remove_team(&file_path, &locks, "espn:football:99".to_string(), || true).await.unwrap();
        #[cfg(unix)]
        assert_eq!(inode_before, std::fs::metadata(&file_path).unwrap().ino(), "an absent remove writes nothing");

        remove_team(&file_path, &locks, "espn:basketball:1".to_string(), || true).await.unwrap();
        assert_eq!(
            list_teams(&file_path, &locks).await.unwrap(),
            vec![
                entry("espn:football:12", "Kansas City Chiefs", "nfl", 300),
                entry("espn:football:8", "Detroit Lions", "nfl", 100)
            ]
        );
    }

    #[tokio::test]
    async fn corrupt_file_reads_empty_and_concurrent_adds_and_deleted_user() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("alice.json");
        std::fs::write(&file_path, b"{corrupt").unwrap();
        let locks = Arc::new(FileLockManager::new());

        assert_eq!(list_teams(&file_path, &locks).await.unwrap(), Vec::new());

        let mut handles = Vec::new();
        for i in 1..=10u32 {
            let p = file_path.clone();
            let l = Arc::clone(&locks);
            handles.push(tokio::spawn(async move {
                add_team(
                    &p,
                    &l,
                    format!("team-{i}"),
                    format!("Team {i}"),
                    "nfl".to_string(),
                    1000 + u64::from(i),
                    || true,
                )
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let list = list_teams(&file_path, &locks).await.unwrap();
        assert_eq!(list.len(), 10);
        assert_eq!(list[0].id, "team-10");
        assert_eq!(list[9].id, "team-1");

        let missing_user_path = dir.path().join("gone.json");
        let err = add_team(
            &missing_user_path,
            &locks,
            "team-1".to_string(),
            "Team 1".to_string(),
            "nfl".to_string(),
            1000,
            || false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, TeamsError::UserNotFound));
        assert!(!missing_user_path.exists());
        let err = remove_team(&missing_user_path, &locks, "team-1".to_string(), || false).await.unwrap_err();
        assert!(matches!(err, TeamsError::UserNotFound));
    }
}
