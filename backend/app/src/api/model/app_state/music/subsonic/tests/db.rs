use super::*;

#[cfg(unix)]
#[tokio::test]
async fn user_state_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_listenbrainz_token(Some("lb-secret".to_string()));
            data.set_lastfm(Some(super::LastFmSessionData {
                session_key: "lf-secret".to_string(),
                username: "lfuser".to_string(),
            }));
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    let mode = std::fs::metadata(user_file(dir.path(), "music:alice")).expect("state file").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[cfg(unix)]
#[tokio::test]
async fn users_dir_and_db_are_owner_only_after_first_flush() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    let users_dir = dir.path().join("subsonic").join("users");
    assert_eq!(
        std::fs::metadata(&users_dir).expect("users dir metadata").permissions().mode() & 0o777,
        0o700,
        "the users directory is owner-only"
    );
    assert_eq!(
        std::fs::metadata(user_file(dir.path(), "music:alice")).expect("db metadata").permissions().mode() & 0o777,
        0o600,
        "the database file is owner-only"
    );
}

#[test]
fn creation_publish_writes_the_complete_state_and_leaves_no_staging() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
    data.set_starred("song-1".to_string(), 100);
    let records = complete_records(&data);
    super::write_user_diff(&path, dir.path(), &records, &[], true, &super::PendingDirSyncs::default())
        .expect("creation write publishes");
    let loaded = read_state_db(&path);
    assert_eq!(loaded.starred.len(), 1);
    assert_eq!(loaded.starred.get("song-1"), Some(&100));
    let names = dir_names(path.parent().expect("users dir"));
    assert!(names.iter().all(|name| !name.contains("staging")), "no staging file survives publication: {names:?}");
    // A second creation write never replaces the published file.
    let mut other = UserStateData { username: "alice".to_string(), ..Default::default() };
    other.set_starred("song-2".to_string(), 200);
    let err = super::write_user_diff(
        &path,
        dir.path(),
        &complete_records(&other),
        &[],
        true,
        &super::PendingDirSyncs::default(),
    )
    .expect_err("creation over an existing database fails");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    let loaded = read_state_db(&path);
    assert_eq!(loaded.starred.len(), 1, "the published state stays exact");
    assert_eq!(loaded.starred.get("song-1"), Some(&100));
    assert!(!loaded.starred.contains_key("song-2"), "no creation record lands in the published tree");
}

#[test]
fn creation_publish_never_writes_into_a_restored_database() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    let mut restored = UserStateData { username: "alice".to_string(), ..Default::default() };
    restored.set_starred("removed-star".to_string(), 100);
    write_state_db(&path, &restored);
    let names_before = dir_names(path.parent().expect("users dir"));
    let mut current = UserStateData { username: "alice".to_string(), ..Default::default() };
    current.set_starred("song-9".to_string(), 900);
    let err = super::write_user_diff(
        &path,
        dir.path(),
        &complete_records(&current),
        &[],
        true,
        &super::PendingDirSyncs::default(),
    )
    .expect_err("creation over a restored database fails");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    let loaded = read_state_db(&path);
    assert_eq!(loaded.starred.len(), 1, "the restored tree keeps its exact records");
    assert_eq!(loaded.starred.get("removed-star"), Some(&100));
    assert!(!loaded.starred.contains_key("song-9"), "the creation batch never lands in the restored tree");
    assert_eq!(dir_names(path.parent().expect("users dir")), names_before, "no staging file remains");
}

#[test]
fn creation_publish_refuses_a_wal_directory_at_the_destination() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("users dir")).expect("users dir");
    // Anything at the destination WAL path blocks publication:
    // a database published beside it would fail its next cold
    // load while recovering that WAL.
    let wal = tuliprox_repository::wal_path(&path);
    std::fs::create_dir(&wal).expect("wal directory");
    let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
    data.set_starred("song-1".to_string(), 100);
    let err = super::write_user_diff(
        &path,
        dir.path(),
        &complete_records(&data),
        &[],
        true,
        &super::PendingDirSyncs::default(),
    )
    .expect_err("creation beside a destination wal fails");
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert_eq!(err.to_string(), format!("destination write-ahead log exists: {}", wal.display()));
    assert!(!path.exists(), "no database is published beside the wal");
    assert!(wal.is_dir(), "the wal stays in place");
    let names = dir_names(path.parent().expect("users dir"));
    assert!(names.iter().all(|name| !name.contains("staging")), "no staging file survives: {names:?}");
}

#[test]
fn creation_publish_refuses_an_existing_destination_wal() {
    for wal_temporary in [false, true] {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("users dir")).expect("users dir");
        let wal = if wal_temporary {
            tuliprox_repository::wal_temporary_path(&path)
        } else {
            tuliprox_repository::wal_path(&path)
        };
        std::fs::write(&wal, b"wal-bytes").expect("wal written");
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        let err = super::write_user_diff(
            &path,
            dir.path(),
            &complete_records(&data),
            &[],
            true,
            &super::PendingDirSyncs::default(),
        )
        .expect_err("creation beside a destination wal fails");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(err.to_string(), format!("destination write-ahead log exists: {}", wal.display()));
        assert!(!path.exists(), "no database is published beside the wal");
        assert_eq!(std::fs::read(&wal).expect("wal still there"), b"wal-bytes", "the wal stays in place");
        let names = dir_names(path.parent().expect("users dir"));
        assert!(names.iter().all(|name| !name.contains("staging")), "no staging file survives: {names:?}");
    }
}

#[test]
fn publication_syncs_the_bounded_chain_once() {
    let dir = TempDir::new().expect("temp dir");
    let staging = dir.path().join("state.db.staging-1-0");
    std::fs::write(&staging, b"staged").expect("staging written");
    let dest = dir.path().join("state.db");
    let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let sync = {
        let synced = Arc::clone(&synced);
        move |path: &std::path::Path| -> std::io::Result<()> {
            synced.lock().expect("sync log").push(path.to_path_buf());
            Ok(())
        }
    };
    super::publish_db_staging(&staging, &dest, dir.path(), &sync, &super::PendingDirSyncs::default())
        .expect("publication publishes");
    assert_eq!(
        *synced.lock().expect("sync log"),
        bounded_sync_chain(&dest, dir.path()),
        "the publication syncs the bounded chain once"
    );
    assert_eq!(std::fs::read(&dest).expect("dest read"), b"staged");
}

#[test]
fn publication_sync_failure_surfaces_and_the_linked_database_stays() {
    let dir = TempDir::new().expect("temp dir");
    let staging = dir.path().join("state.db.staging-1-0");
    std::fs::write(&staging, b"staged").expect("staging written");
    let dest = dir.path().join("state.db");
    let pending = super::PendingDirSyncs::default();
    let err = super::publish_db_staging(
        &staging,
        &dest,
        dir.path(),
        &|_| Err(std::io::Error::other("injected directory sync failure")),
        &pending,
    )
    .expect_err("the sync failure surfaces");
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert_eq!(err.to_string(), "injected directory sync failure");
    assert!(pending.is_pending(&dest), "the failed chain sync stays pending for the database");
    assert_eq!(std::fs::read(&dest).expect("dest read"), b"staged", "the linked database stays published");
}

#[test]
fn fresh_install_creation_syncs_the_bounded_chain() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    let subsonic_dir = dir.path().join("subsonic");
    let users_dir = subsonic_dir.join("users");
    assert!(!subsonic_dir.exists(), "subsonic starts missing");
    assert!(!users_dir.exists(), "users starts missing");
    let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let sync = {
        let synced = Arc::clone(&synced);
        move |path: &std::path::Path| -> std::io::Result<()> {
            synced.lock().expect("sync log").push(path.to_path_buf());
            Ok(())
        }
    };
    let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
    data.set_starred("song-1".to_string(), 100);
    super::write_user_diff_inner(
        &path,
        dir.path(),
        &complete_records(&data),
        &[],
        true,
        &sync,
        &|| Ok(()),
        &super::PendingDirSyncs::default(),
    )
    .expect("fresh creation publishes");
    assert_eq!(
        *synced.lock().expect("sync log"),
        bounded_sync_chain(&path, dir.path()),
        "a fresh creation syncs every containing directory from the storage directory down to the database"
    );
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[test]
fn publication_across_directories_fails_without_creating_the_final_file() {
    let dir = TempDir::new().expect("temp dir");
    let staging_dir = dir.path().join("staging");
    let dest_dir = dir.path().join("dest");
    std::fs::create_dir_all(&staging_dir).expect("staging dir");
    std::fs::create_dir_all(&dest_dir).expect("dest dir");
    let staging = staging_dir.join("state.db.staging-1-0");
    std::fs::write(&staging, b"staged").expect("staging written");
    let dest = dest_dir.join("state.db");
    let err = super::publish_db_staging(&staging, &dest, dir.path(), &|_| Ok(()), &super::PendingDirSyncs::default())
        .expect_err("a cross-directory publication cannot move atomically");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "the move refusal surfaces directly: {err}");
    assert!(!dest.exists(), "no final file is created");
    assert_eq!(std::fs::read(&staging).expect("staging read"), b"staged", "the staging file stays exact");
}

#[test]
fn failed_staging_write_surfaces_the_injected_error_and_removes_the_artifact() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    let mut current = UserStateData { username: "alice".to_string(), ..Default::default() };
    current.set_starred("song-2".to_string(), 200);
    // The hook runs after the staging writer created its
    // artifact and before publication, so the failure is a
    // staging failure, not a publication refusal.
    let err = super::write_user_diff_inner(
        &path,
        dir.path(),
        &complete_records(&current),
        &[],
        true,
        &|path| tuliprox_repository::sync_parent_directory(path),
        &|| Err(std::io::Error::other("injected staging failure")),
        &super::PendingDirSyncs::default(),
    )
    .expect_err("the injected staging error reaches the caller");
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert_eq!(err.to_string(), "injected staging failure");
    assert!(!path.exists(), "nothing is published");
    let names = dir_names(path.parent().expect("users dir"));
    assert!(names.iter().all(|name| !name.contains("staging")), "the staging artifact is removed: {names:?}");
}

#[test]
fn preexisting_hierarchy_creation_syncs_the_bounded_chain() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    let subsonic_dir = dir.path().join("subsonic");
    let users_dir = subsonic_dir.join("users");
    std::fs::create_dir_all(&users_dir).expect("hierarchy exists before creation");
    let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let sync = {
        let synced = Arc::clone(&synced);
        move |target: &std::path::Path| -> std::io::Result<()> {
            synced.lock().expect("sync log").push(target.to_path_buf());
            Ok(())
        }
    };
    let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
    data.set_starred("song-1".to_string(), 100);
    super::write_user_diff_inner(
        &path,
        dir.path(),
        &complete_records(&data),
        &[],
        true,
        &sync,
        &|| Ok(()),
        &super::PendingDirSyncs::default(),
    )
    .expect("creation publishes");
    assert_eq!(
        *synced.lock().expect("sync log"),
        bounded_sync_chain(&path, dir.path()),
        "an existing hierarchy syncs the same bounded chain"
    );
}

#[test]
fn second_account_creation_syncs_the_bounded_chain() {
    let dir = TempDir::new().expect("temp dir");
    let alice_path = user_file(dir.path(), "music:alice");
    let recorder = || {
        let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let logged = Arc::clone(&synced);
        let sync = move |target: &std::path::Path| -> std::io::Result<()> {
            logged.lock().expect("sync log").push(target.to_path_buf());
            Ok(())
        };
        (synced, sync)
    };
    let mut alice = UserStateData { username: "alice".to_string(), ..Default::default() };
    alice.set_starred("song-1".to_string(), 100);
    let (_, alice_sync) = recorder();
    super::write_user_diff_inner(
        &alice_path,
        dir.path(),
        &complete_records(&alice),
        &[],
        true,
        &alice_sync,
        &|| Ok(()),
        &super::PendingDirSyncs::default(),
    )
    .expect("first creation publishes");
    let bob_path = user_file(dir.path(), "music:bob");
    let mut bob = UserStateData { username: "bob".to_string(), ..Default::default() };
    bob.set_starred("song-2".to_string(), 200);
    let (bob_synced, bob_sync) = recorder();
    super::write_user_diff_inner(
        &bob_path,
        dir.path(),
        &complete_records(&bob),
        &[],
        true,
        &bob_sync,
        &|| Ok(()),
        &super::PendingDirSyncs::default(),
    )
    .expect("second creation publishes");
    assert_eq!(
        *bob_synced.lock().expect("sync log"),
        bounded_sync_chain(&bob_path, dir.path()),
        "the second creation syncs the same bounded chain"
    );
}

#[test]
fn creation_syncs_the_bounded_chain_for_a_nested_storage_dir() {
    let dir = TempDir::new().expect("temp dir");
    let storage = dir.path().join("a").join("b").join("storage");
    let path = user_file(&storage, "music:alice");
    assert!(!storage.exists(), "the storage directory starts missing");
    let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let sync = {
        let synced = Arc::clone(&synced);
        move |target: &std::path::Path| -> std::io::Result<()> {
            synced.lock().expect("sync log").push(target.to_path_buf());
            Ok(())
        }
    };
    let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
    data.set_starred("song-1".to_string(), 100);
    super::write_user_diff_inner(
        &path,
        &storage,
        &complete_records(&data),
        &[],
        true,
        &sync,
        &|| Ok(()),
        &super::PendingDirSyncs::default(),
    )
    .expect("creation publishes");
    assert_eq!(
        *synced.lock().expect("sync log"),
        bounded_sync_chain(&path, &storage),
        "a nested fresh creation syncs from the storage directory down, ancestor first"
    );
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[test]
fn creation_chain_ends_at_the_storage_directory() {
    let dir = TempDir::new().expect("temp dir");
    let storage = dir.path().join("a").join("b").join("storage");
    let path = user_file(&storage, "music:alice");
    let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let sync = {
        let synced = Arc::clone(&synced);
        move |target: &std::path::Path| -> std::io::Result<()> {
            synced.lock().expect("sync log").push(target.to_path_buf());
            Ok(())
        }
    };
    let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
    data.set_starred("song-1".to_string(), 100);
    super::write_user_diff_inner(
        &path,
        &storage,
        &complete_records(&data),
        &[],
        true,
        &sync,
        &|| Ok(()),
        &super::PendingDirSyncs::default(),
    )
    .expect("creation publishes");
    assert_eq!(
        *synced.lock().expect("sync log"),
        vec![storage.clone(), storage.join("subsonic"), storage.join("subsonic").join("users"), path.clone(),],
        "only the storage directory down to the database syncs; ancestors above it do not"
    );
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[test]
fn storage_parent_permission_denied_does_not_fail_creation() {
    let dir = TempDir::new().expect("temp dir");
    let storage = dir.path().join("storage");
    let path = user_file(&storage, "music:alice");
    let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let sync = {
        let synced = Arc::clone(&synced);
        let storage_parent_step = storage.clone();
        move |target: &std::path::Path| -> std::io::Result<()> {
            synced.lock().expect("sync log").push(target.to_path_buf());
            if target == storage_parent_step {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected storage parent permission denied",
                ));
            }
            Ok(())
        }
    };
    let pending = super::PendingDirSyncs::default();
    let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
    data.set_starred("song-1".to_string(), 100);
    super::write_user_diff_inner(&path, &storage, &complete_records(&data), &[], true, &sync, &|| Ok(()), &pending)
        .expect("a denied storage parent sync does not fail the creation");
    assert_eq!(
        *synced.lock().expect("sync log"),
        vec![storage.clone(), storage.join("subsonic"), storage.join("subsonic").join("users"), path.clone(),],
        "the pass continues past the denied storage parent step"
    );
    assert!(!pending.is_pending(&path), "the denied storage parent step keeps no pending flag");
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[test]
fn storage_parent_other_error_keeps_the_pending_flag() {
    let dir = TempDir::new().expect("temp dir");
    let storage = dir.path().join("storage");
    let path = user_file(&storage, "music:alice");
    let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let sync = {
        let synced = Arc::clone(&synced);
        let storage_parent_step = storage.clone();
        move |target: &std::path::Path| -> std::io::Result<()> {
            synced.lock().expect("sync log").push(target.to_path_buf());
            if target == storage_parent_step {
                return Err(std::io::Error::other("injected storage parent sync failure"));
            }
            Ok(())
        }
    };
    let pending = super::PendingDirSyncs::default();
    let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
    data.set_starred("song-1".to_string(), 100);
    let err =
        super::write_user_diff_inner(&path, &storage, &complete_records(&data), &[], true, &sync, &|| Ok(()), &pending)
            .expect_err("a non-permission storage parent failure surfaces");
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert_eq!(*synced.lock().expect("sync log"), vec![storage.clone()], "the pass stops at the failed step");
    assert!(pending.is_pending(&path), "the failed storage parent sync keeps the pending flag");
}

#[test]
fn stale_retry_does_not_clear_a_newer_pending_flag() {
    let dir = TempDir::new().expect("temp dir");
    let storage = dir.path().join("storage");
    let path = user_file(&storage, "music:alice");
    let pending = Arc::new(super::PendingDirSyncs::default());
    assert_eq!(pending.mark_pending(&path), 1, "the first failed publication owns generation 1");
    let newer = Arc::clone(&pending);
    let newer_path = path.clone();
    let sync = move |target: &std::path::Path| -> std::io::Result<()> {
        if target == newer_path {
            // A newer publication fails and marks the database
            // pending again while this retry still runs.
            assert_eq!(newer.mark_pending(&newer_path), 2, "the newer publication owns generation 2");
        }
        Ok(())
    };
    pending.sync_chain(&path, &storage, &sync, None).expect("the stale retry sync itself succeeds");
    assert!(pending.is_pending(&path), "the newer pending flag survives the stale retry");
    assert_eq!(pending.pending_generation(&path), Some(2));
    pending.sync_chain(&path, &storage, &|_| Ok(()), Some(1)).expect("the stale generation retry syncs");
    assert_eq!(pending.pending_generation(&path), Some(2), "a stale generation clears nothing");
    pending.sync_chain(&path, &storage, &|_| Ok(()), Some(2)).expect("the current generation retry syncs");
    assert_eq!(pending.pending_generation(&path), None, "the current generation clears its flag");
}
