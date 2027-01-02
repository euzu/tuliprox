use super::*;

#[tokio::test]
async fn closure_commit_bumps_version_and_stale_write_is_skipped() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("flush");
    let entry = store.entry_for("music:alice");
    let stale = FlushSnapshot {
        generation: entry.rollover_generation.load(std::sync::atomic::Ordering::SeqCst),
        version: 1,
        upserts: Vec::new(),
        deletes: Vec::new(),
        dirty_keys: std::collections::BTreeSet::default(),
        removed_keys: std::collections::BTreeSet::default(),
    };
    persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", stale)
        .await
        .expect("stale write stays ok");
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.version, 1);
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    // A closure that validates before it mutates leaves the state
    // unchanged when it answers an error.
    let failed = store
        .update("music:alice", |data| {
            if data.starred.contains_key("song-1") {
                return Err(UserStateError::limit("no room"));
            }
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await;
    assert!(failed.is_err());
    let after = store.snapshot("music:alice").await.expect("snapshot");
    assert_eq!(after.version, 1);
    assert!(!after.starred.contains_key("song-2"));
}

#[tokio::test(start_paused = true)]
async fn burst_commits_flush_once_after_the_delay() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    for index in 0..3 {
        let id = format!("song-{index}");
        store
            .update("music:alice", move |data| {
                data.set_starred(id, 100);
                Ok(())
            })
            .await
            .expect("commit");
    }
    assert!(!user_file(dir.path(), "music:alice").exists(), "flush waits for the delay");
    // Wait for the blocking write on real time (bounded at
    // ten seconds) while stepping the paused clock past the
    // delay: the flush timer may register after a single
    // advance, and paused-clock sleeps alone spin past a slow
    // blocking write and wore out the old iteration budget.
    let entry = store.entry_for("music:alice");
    let mut flushed = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if entry.persisted_marker() == (0, 3) {
            flushed = true;
            break;
        }
        tokio::time::advance(std::time::Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(flushed, "flush runs after the delay");
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.starred.len(), 3);
    assert_eq!(on_disk.version, 3);
}

#[tokio::test]
async fn flush_all_writes_every_dirty_user() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    for (key, song) in [("music:alice", "song-1"), ("music:bob", "song-2")] {
        store
            .update(key, |data| {
                data.set_starred(song.to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
    }
    assert!(!user_file(dir.path(), "music:alice").exists());
    assert!(!user_file(dir.path(), "music:bob").exists());
    store.flush_all().await;
    for (key, song) in [("music:alice", "song-1"), ("music:bob", "song-2")] {
        let on_disk = read_state_db(&user_file(dir.path(), key));
        assert_eq!(on_disk.version, 1);
        assert_eq!(on_disk.starred.get(song), Some(&100));
    }
}

#[tokio::test]
async fn flush_user_propagates_a_persist_failure() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("first flush");
    let users_dir = user_file(dir.path(), "music:alice").parent().expect("parent").to_path_buf();
    std::fs::remove_dir_all(&users_dir).expect("remove users dir");
    std::fs::write(&users_dir, b"blocked").expect("blocking file");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let result = store.flush_user("music:alice").await;
    assert!(matches!(result, Err(UserStateError::Io(_))), "persist failure propagates: {result:?}");
    assert_eq!(store.entry_for("music:alice").persisted_marker(), (0, 1));
}

#[tokio::test]
async fn version_overflow_resets_and_persists() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
    write_state_db(&path, &stored);
    let store = test_store(dir.path());
    let loaded = store.snapshot("music:alice").await.expect("snapshot at max version");
    assert_eq!(loaded.version, u64::MAX);
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit past max version");
    let after = store.snapshot("music:alice").await.expect("snapshot after overflow");
    assert_eq!(after.version, 1, "overflow resets version to 1");
    store.flush_user("music:alice").await.expect("flush after overflow");
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.version, 1, "reset version reaches disk");
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let after = store.snapshot("music:alice").await.expect("snapshot after second commit");
    assert_eq!(after.version, 2);
    store.flush_user("music:alice").await.expect("second flush");
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.version, 2);
    assert_eq!(on_disk.starred.get("song-2"), Some(&200));
}

#[tokio::test]
async fn stale_flush_snapshot_does_not_mark_the_rollover_version_persisted() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
    write_state_db(&path, &stored);
    let store = test_store(dir.path());
    let loaded = store.snapshot("music:alice").await.expect("snapshot at max version");
    assert_eq!(loaded.version, u64::MAX);
    // A flush snapshot captured before the rollover, like a
    // debounced flush captures it.
    let entry = store.entry_for("music:alice");
    let stale = FlushSnapshot {
        generation: 0,
        version: u64::MAX,
        upserts: Vec::new(),
        deletes: Vec::new(),
        dirty_keys: std::collections::BTreeSet::default(),
        removed_keys: std::collections::BTreeSet::default(),
    };
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("rollover commit");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", stale)
        .await
        .expect("stale persist");
    assert_eq!(entry.persisted_marker(), (1, 0), "pre-rollover snapshot must not mark the new version persisted");
    store.flush_user("music:alice").await.expect("flush current state");
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.version, 2);
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    assert_eq!(on_disk.starred.get("song-2"), Some(&200));
}

#[tokio::test]
async fn explicit_flush_across_a_rollover_persists_the_latest_version() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
    write_state_db(&path, &stored);
    let store = Arc::new(test_store(dir.path()));
    assert_eq!(store.snapshot("music:alice").await.expect("snapshot").version, u64::MAX);
    let entry = store.entry_for("music:alice");
    let guard = entry.write_lock.lock().await;
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("rollover commit");
    drop(guard);
    flush.await.expect("flush task").expect("explicit flush persists");
    let memory = store.snapshot("music:alice").await.expect("snapshot after flush");
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.version, memory.version, "disk holds the in-memory version");
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
}

#[tokio::test(start_paused = true)]
async fn shutdown_token_flushes_without_the_delay() {
    let dir = TempDir::new().expect("temp dir");
    let token = tokio_util::sync::CancellationToken::new();
    let store = SubsonicUserState {
        storage_dir: dir.path().to_path_buf(),
        users: std::sync::Mutex::new(std::collections::HashMap::new()),
        retired_entries: std::sync::Mutex::new(std::collections::HashMap::new()),
        write_locks: tuliprox_core::utils::KeyedLocks::new(),
        pending_dir_syncs: std::sync::Arc::new(super::PendingDirSyncs::default()),
        accounts: std::sync::Mutex::new(super::MusicAccounts::default()),
        now_playing: std::sync::Mutex::new(Vec::new()),
        now_playing_reports: std::sync::atomic::AtomicU64::new(0),
        web_reports: std::sync::Mutex::new(std::collections::HashMap::new()),
        web_playbacks: std::sync::Mutex::new(std::collections::HashMap::new()),
        web_claims: std::sync::atomic::AtomicU64::new(0),
        scrobble_hook: std::sync::Mutex::new(None),
        lastfm_pending: std::sync::Mutex::new(std::collections::HashMap::new()),
        shutdown: Some(token.clone()),
        disk_cache: std::sync::Arc::new(std::sync::Mutex::new(super::DiskHeaderCache::default())),
        disk_listing_cache: std::sync::Arc::new(std::sync::Mutex::new(None)),
        disk_listing_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        disk_reads: std::sync::atomic::AtomicU64::new(0),
        epochs: std::sync::Mutex::new(std::collections::HashMap::new()),
        incarnations: std::sync::atomic::AtomicU64::new(0),
        lastfm_attempts: std::sync::atomic::AtomicU64::new(0),
        #[cfg(test)]
        test_load_hold: std::sync::Mutex::new(None),
        #[cfg(test)]
        test_disk_listing: std::sync::Mutex::new(None),
    };
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    assert!(!user_file(dir.path(), "music:alice").exists(), "flush waits behind the delay");
    token.cancel();
    // The write runs on the blocking pool, so wait for it on
    // real time (bounded at ten seconds) instead of counting
    // paused-clock iterations a slow runner outruns. Virtual
    // time advances at most one second in total, half the
    // debounce delay, so only the cancellation branch can
    // satisfy this wait.
    let mut on_disk = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut advanced_ms = 0_u64;
    while std::time::Instant::now() < deadline {
        if let Ok(Some(data)) = super::load_user_db(&user_file(dir.path(), "music:alice")) {
            if data.version == 1 && data.starred.get("song-1") == Some(&100) {
                on_disk = Some(data);
                break;
            }
        }
        if advanced_ms < 1000 {
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            advanced_ms += 1;
        }
        tokio::task::yield_now().await;
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let on_disk = on_disk.expect("token cancel wakes the debounced flush before the delay");
    assert_eq!(on_disk.version, 1);
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn flush_all_skips_unloaded_users_and_retries_only_their_pending_sync() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    for (key, song) in [("music:alice", "song-1"), ("music:bob", "song-2")] {
        store
            .update(key, |data| {
                data.set_starred(song.to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user(key).await.expect("flush");
    }
    let entry = store.entry_for("music:bob");
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:bob"), "bob unloads");
    let bob_path = user_file(dir.path(), "music:bob");
    store.pending_dir_syncs.mark_pending(&bob_path);
    store.flush_all().await;
    assert!(!store.is_loaded("music:bob"), "the shutdown flush does not load bob");
    assert!(!store.pending_dir_syncs.is_pending(&bob_path), "the pending sync retries without loading");
    assert_eq!(read_state_db(&bob_path).starred.get("song-2"), Some(&100));
}

#[tokio::test]
async fn flush_of_unloaded_entry_with_pending_sync_returns_the_retry_error() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:bob", |data| {
            data.set_starred("song-2".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:bob").await.expect("flush");
    let entry = store.entry_for("music:bob");
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:bob"), "bob unloads");
    let path = user_file(dir.path(), "music:bob");
    store.pending_dir_syncs.mark_pending(&path);
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:bob").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the pending sync failure surfaces: {failed:?}");
    assert!(store.pending_dir_syncs.is_pending(&path), "the failed retry keeps the sync pending");
    assert!(!store.is_loaded("music:bob"), "the flush does not load the unloaded state");
    entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
    store.flush_user("music:bob").await.expect("the cleared retry flushes");
    assert!(!store.pending_dir_syncs.is_pending(&path), "the retry clears the pending sync");
    assert!(!store.is_loaded("music:bob"), "the flush stays unloaded");
}

#[tokio::test]
async fn ambiguous_commit_error_reloads_baseline_before_next_diff() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");

    let entry = store.entry_for("music:alice");
    entry.test_fail_after_write.store(true, std::sync::atomic::Ordering::SeqCst);
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the injected error surfaces: {failed:?}");
    assert_eq!(
        read_state_db(&user_file(dir.path(), "music:alice")).starred.get("song-1"),
        Some(&200),
        "the batch landed on disk despite the error"
    );

    // Reverting to the pre-error value must still reach the disk:
    // the next diff runs against the reloaded baseline, not the
    // snapshot from before the ambiguous write.
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("revert commit");
    store.flush_user("music:alice").await.expect("flush after revert");
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    assert_eq!(on_disk.version, 3);
}

#[tokio::test]
async fn rollover_reload_does_not_mark_the_unwritten_version_persisted() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
    write_state_db(&path, &stored);
    let store = test_store(dir.path());
    assert_eq!(store.snapshot("music:alice").await.expect("snapshot at max").version, u64::MAX);
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("rollover commit");
    let entry = store.entry_for("music:alice");
    assert_eq!(entry.persisted_marker(), (1, 0), "rollover reset the marker");

    // The first flush of the new generation fails before its
    // batch lands: a directory takes the database place, so the
    // disk still holds the pre-rollover version u64::MAX.
    let held = PathBuf::from(format!("{}-held", path.display()));
    std::fs::rename(&path, &held).expect("db held aside");
    std::fs::create_dir(&path).expect("directory in place of db");
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "blocked flush is Io: {failed:?}");
    std::fs::remove_dir(&path).expect("directory removed");
    std::fs::rename(&held, &path).expect("db restored");

    store.flush_user("music:alice").await.expect("flush after restore");
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.version, 1, "the new generation version reaches disk");
    assert_eq!(on_disk.starred.get("song-1"), Some(&100), "the rollover edit reaches disk");
    assert_eq!(entry.persisted_marker(), (1, 1));
}

#[tokio::test]
async fn flush_after_database_loss_writes_the_complete_state() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    let path = user_file(dir.path(), "music:alice");
    std::fs::remove_file(&path).expect("database removed");
    let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
    let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    store.flush_user("music:alice").await.expect("flush after loss");
    let reopened = test_store(dir.path());
    let loaded = reopened.snapshot("music:alice").await.expect("reopened snapshot");
    assert_eq!(loaded.starred.get("song-1"), Some(&100), "the earlier star survives the loss");
    assert_eq!(loaded.starred.get("song-2"), Some(&200), "the later star lands");
}

#[tokio::test]
async fn explicit_flush_after_database_loss_without_edit_recreates_database() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store.flush_user("music:bob").await.expect("empty flush");
    assert!(!user_file(dir.path(), "music:bob").exists(), "a new account without state creates no database");
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    let path = user_file(dir.path(), "music:alice");
    std::fs::remove_file(&path).expect("database removed");
    let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
    let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
    store.flush_user("music:alice").await.expect("flush after loss without edit");
    assert!(path.exists(), "the explicit flush recreates the lost database instead of skipping the write");
    let reopened = test_store(dir.path());
    let loaded = reopened.snapshot("music:alice").await.expect("reopened snapshot");
    assert_eq!(loaded.starred.get("song-1"), Some(&100), "the complete state lands after the loss");
}

#[tokio::test]
async fn directory_sync_failure_after_publication_marks_the_baseline_unknown() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
    assert!(entry.baseline_is_unknown(), "the sync failure leaves the baseline unknown");
    let path = user_file(dir.path(), "music:alice");
    assert!(
        store.pending_dir_syncs.is_pending(&path),
        "the sync failure leaves the chain sync pending for the database"
    );
    assert!(path.exists(), "the database was published before the sync failed");
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
    store.flush_user("music:alice").await.expect("next flush reconciles");
    assert!(!entry.baseline_is_unknown(), "the reconciled flush clears the unknown baseline");
    assert!(!store.pending_dir_syncs.is_pending(&path), "the reconciled flush syncs and clears the pending flag");
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn failed_directory_sync_retries_on_the_next_unchanged_flush() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
    assert_eq!(entry.persisted_marker(), (0, 0), "the failed flush marks nothing persisted");
    let path = user_file(dir.path(), "music:alice");
    assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
    assert!(path.exists(), "the database was published before the sync failed");
    let still_failing = store.flush_user("music:alice").await;
    assert!(
        matches!(still_failing, Err(UserStateError::Io(_))),
        "the unchanged flush retries the sync instead of acknowledging: {still_failing:?}"
    );
    assert!(store.pending_dir_syncs.is_pending(&path), "the failed retry keeps the chain sync pending");
    entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
    store.flush_user("music:alice").await.expect("the next flush retries the sync and succeeds");
    assert!(!store.pending_dir_syncs.is_pending(&path), "the successful retry clears the pending flag");
    assert_eq!(entry.persisted_marker(), (0, 1), "the retried flush marks the version persisted");
    assert!(!entry.baseline_is_unknown(), "the retried flush clears the unknown baseline");
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn epoch_bound_flush_rejects_a_replaced_entry() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_lastfm(Some(super::LastFmSessionData {
                session_key: "lf-secret-key".to_string(),
                username: "lfuser".to_string(),
            }));
            Ok(())
        })
        .await
        .expect("credential commit");
    store.flush_user("music:alice").await.expect("credential on disk");
    let epoch = store.epoch("music:alice");
    store
        .update_if_epoch("music:alice", epoch, |data| {
            data.set_lastfm(None);
            Ok(())
        })
        .await
        .expect("disconnect commit");
    // A reload removes and re-adds the same music id before
    // the flush selects its entry.
    store.seed_accounts_for_test(&[]);
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    let err = store.flush_user_if_epoch("music:alice", epoch).await.expect_err("the replaced entry must not flush");
    assert!(matches!(err, UserStateError::Stale), "the stale epoch answers Stale: {err:?}");
    let stored = store.snapshot("music:alice").await.expect("successor snapshot");
    assert!(stored.lastfm.is_some(), "the successor still sees the on-disk credential");
    let current = store.epoch("music:alice");
    assert_ne!(current, epoch, "the re-added account owns a new epoch");
    store.flush_user_if_epoch("music:alice", current).await.expect("the current epoch flushes");
}

#[tokio::test]
async fn failed_sync_flags_stay_per_database() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
    let path = user_file(dir.path(), "music:alice");
    assert!(store.pending_dir_syncs.is_pending(&path), "the first failure keeps the chain sync pending");
    std::fs::remove_file(&path).expect("database vanishes");
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the recreation sync failure surfaces: {failed:?}");
    assert!(store.pending_dir_syncs.is_pending(&path), "the recreation failure keeps the chain sync pending");
    // A second account publication failure sets its own
    // flag without dropping the first account flag.
    store
        .update("music:bob", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("bob commit");
    let bob_entry = store.entry_for("music:bob");
    bob_entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let bob_path = user_file(dir.path(), "music:bob");
    let failed = store.flush_user("music:bob").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the bob sync failure surfaces: {failed:?}");
    assert!(store.pending_dir_syncs.is_pending(&path), "the alice flag survives the bob failure");
    assert!(store.pending_dir_syncs.is_pending(&bob_path), "the bob flag joins the set");
    entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
    bob_entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
    store.flush_user("music:alice").await.expect("the alice flush retries its pending targets");
    assert!(!store.pending_dir_syncs.is_pending(&path), "the alice retry clears only the alice flag");
    assert!(store.pending_dir_syncs.is_pending(&bob_path), "the alice retry keeps the bob flag");
    store.flush_user("music:bob").await.expect("the bob flush retries its pending target");
    assert!(
        !store.pending_dir_syncs.is_pending(&path) && !store.pending_dir_syncs.is_pending(&bob_path),
        "both retries clear their flags"
    );
}

#[tokio::test]
async fn pending_sync_survives_entry_replacement() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
    store.seed_accounts_for_test(&[]);
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    let replacement = store.entry_for("music:alice");
    assert!(!Arc::ptr_eq(&entry, &replacement), "the reload replaces the account entry");
    replacement.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    store.read("music:alice", |_| ()).await.expect("the replacement loads the published file");
    let failed = store.flush_user("music:alice").await;
    assert!(
        matches!(failed, Err(UserStateError::Io(_))),
        "the unchanged flush retries the pending sync instead of acknowledging: {failed:?}"
    );
    let path = user_file(dir.path(), "music:alice");
    assert!(store.pending_dir_syncs.is_pending(&path), "the pending flag survives the entry replacement");
    replacement.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
    store.flush_user("music:alice").await.expect("the retry syncs the pending chain");
    assert!(!store.pending_dir_syncs.is_pending(&path), "the retry clears the pending flag");
}

#[tokio::test]
async fn flush_all_retries_pending_syncs_of_a_restored_account_without_a_request() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
    let path = user_file(dir.path(), "music:alice");
    assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
    store.seed_accounts_for_test(&[]);
    store.flush_all().await;
    assert!(store.pending_dir_syncs.is_pending(&path), "the shutdown flush leaves a retired account pending");
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    // No music request loads the restored account before this
    // shutdown flush; the flush alone must retry the sync.
    store.flush_all().await;
    assert!(
        !store.pending_dir_syncs.is_pending(&path),
        "the shutdown flush retries the pending sync without a loaded entry"
    );
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn flush_all_waits_for_an_admitted_writer_that_records_a_pending_flag() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    let path = user_file(dir.path(), "music:alice");
    assert!(!path.exists(), "no database exists before the admitted writer");
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::DuringAtomicWrite);
    let _release_keepalive = hold.released.subscribe();
    let _release_guard = HoldReleaseGuard(Arc::clone(&hold));
    let writer_store = Arc::clone(&store);
    let writer = tokio::spawn(async move { writer_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the admitted writer parks inside the batch commit");
    // The writer outlives a removal and a restoration of its
    // account, so the restored key has no loaded entry and no
    // pending target until the writer publishes and its sync
    // fails.
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    let flush_store = Arc::clone(&store);
    let mut shutdown = tokio::spawn(async move { flush_store.flush_all().await });
    let waited = tokio::time::timeout(std::time::Duration::from_millis(150), &mut shutdown).await;
    // Release before asserting: a broken wait must not hang the
    // parked writer with the test process.
    hold.release();
    assert!(waited.is_err(), "the shutdown flush waits for the admitted writer before its final scan");
    let written = writer.await.expect("writer task");
    assert!(matches!(written, Err(UserStateError::Io(_))), "the sync failure surfaces: {written:?}");
    shutdown.await.expect("shutdown flush task");
    assert!(
        !store.pending_dir_syncs.is_pending(&path),
        "the shutdown flush retries the flag the waited-for writer recorded"
    );
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn flush_all_does_not_wait_for_a_blocked_retired_writer() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:bob", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("bob commit");
    let hold = store.arm_test_hold("music:bob", super::TestGatePoint::DuringAtomicWrite);
    let _release_keepalive = hold.released.subscribe();
    let release_guard = HoldReleaseGuard(Arc::clone(&hold));
    let bob_store = Arc::clone(&store);
    let bob_writer = tokio::spawn(async move { bob_store.flush_user("music:bob").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the retired writer parks inside the batch commit");
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("alice commit");
    let flush_store = Arc::clone(&store);
    let flushed =
        tokio::time::timeout(std::time::Duration::from_secs(3), async move { flush_store.flush_all().await }).await;
    assert!(flushed.is_ok(), "the shutdown flush must not wait for the blocked retired writer");
    let alice_path = user_file(dir.path(), "music:alice");
    assert_eq!(read_state_db(&alice_path).starred.get("song-1"), Some(&100), "the configured account flushes");
    drop(release_guard);
    let _ = bob_writer.await.expect("bob writer task");
}

#[cfg(unix)]
#[tokio::test]
async fn delete_keeps_pending_sync_until_the_database_is_confirmed_gone() {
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
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
    let path = user_file(dir.path(), "music:alice");
    let users_dir = dir.path().join("subsonic").join("users");
    assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
    // Listing needs read permission, stating a child also needs
    // search permission: with read only, enumeration succeeds
    // while every stat answers PermissionDenied.
    std::fs::set_permissions(&users_dir, std::fs::Permissions::from_mode(0o400)).expect("chmod users dir");
    if std::fs::metadata(&path).is_ok() {
        // Permission bits do not block this process (root): the
        // case cannot be exercised, so restore and stop.
        std::fs::set_permissions(&users_dir, std::fs::Permissions::from_mode(0o700)).expect("restore mode");
        return;
    }
    store.delete_state_for_key("music:alice").await;
    std::fs::set_permissions(&users_dir, std::fs::Permissions::from_mode(0o700)).expect("restore mode");
    assert!(path.exists(), "the database stays in place behind the denied stat");
    assert!(store.pending_dir_syncs.is_pending(&path), "an unconfirmed database keeps its pending flag");
    store.delete_state_for_key("music:alice").await;
    assert!(!path.exists(), "the second delete unlinks the database");
    assert!(!store.pending_dir_syncs.is_pending(&path), "a successful unlink clears the flag");
    store.pending_dir_syncs.mark_pending(&path);
    store.delete_state_for_key("music:alice").await;
    assert!(!store.pending_dir_syncs.is_pending(&path), "a NotFound result clears the flag");
}

#[tokio::test]
async fn delete_with_a_gone_users_dir_clears_the_pending_flag() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
    let path = user_file(dir.path(), "music:alice");
    let users_dir = dir.path().join("subsonic").join("users");
    assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
    std::fs::remove_dir_all(&users_dir).expect("users dir removed");
    store.delete_state_for_key("music:alice").await;
    assert!(!store.pending_dir_syncs.is_pending(&path), "a gone users dir confirms the absence and clears the flag");
}

#[cfg(unix)]
#[tokio::test]
async fn flush_retries_directory_sync_when_the_cold_database_is_unreadable() {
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
    let entry = store.entry_for("music:alice");
    entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
    let path = user_file(dir.path(), "music:alice");
    assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
    // The database file refuses reads while its parent
    // directories still open and sync.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod database");
    if std::fs::File::open(&path).is_ok() {
        // Permission bits do not block this process (root): the
        // case cannot be exercised, so restore and stop.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("restore mode");
        return;
    }
    store.seed_accounts_for_test(&[]);
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the unreadable database fails the load: {failed:?}");
    assert!(!store.pending_dir_syncs.is_pending(&path), "the chain sync retries without loading the cold database");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("restore mode");
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100), "the database stays exact");
}

#[tokio::test]
async fn database_loss_after_the_flush_check_reconciles_instead_of_an_incremental_write() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
    let _release_keepalive = hold.released.subscribe();
    let release_guard = HoldReleaseGuard(Arc::clone(&hold));
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the flush parks after its database check");
    let path = user_file(dir.path(), "music:alice");
    std::fs::remove_file(&path).expect("database removed while the flush parks");
    let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
    let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
    drop(release_guard);
    flush.await.expect("flush task").expect("flush after loss");
    let reopened = test_store(dir.path());
    let loaded = reopened.snapshot("music:alice").await.expect("reopened snapshot");
    assert_eq!(loaded.starred.get("song-1"), Some(&100), "the earlier star survives an incremental-looking write");
    assert_eq!(loaded.starred.get("song-2"), Some(&200), "the later star lands");
}

#[tokio::test]
async fn reconciled_diff_against_existing_database_never_creates_after_loss() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    // Land one batch on disk behind an ambiguous commit error, so
    // the next flush reconciles against the existing database
    // instead of trusting its tracked record keys.
    let entry = store.entry_for("music:alice");
    entry.test_fail_after_write.store(true, std::sync::atomic::Ordering::SeqCst);
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the injected error surfaces: {failed:?}");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 300);
            Ok(())
        })
        .await
        .expect("third commit");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
    let _release_keepalive = hold.released.subscribe();
    let release_guard = HoldReleaseGuard(Arc::clone(&hold));
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the flush parks after reconciling against the existing database");
    let path = user_file(dir.path(), "music:alice");
    std::fs::remove_file(&path).expect("database removed while the flush parks");
    let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
    let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
    drop(release_guard);
    flush.await.expect("flush task").expect("flush after loss");
    let reopened = test_store(dir.path());
    let loaded = reopened.snapshot("music:alice").await.expect("reopened snapshot");
    assert_eq!(loaded.starred.get("song-1"), Some(&200), "the reconciled star survives the loss");
    assert_eq!(loaded.starred.get("song-2"), Some(&300), "the later star lands after the loss");
    assert_eq!(loaded.version, 3);
}

#[tokio::test]
async fn missing_database_retry_keeps_the_write_gate_through_reconciliation() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let path = user_file(dir.path(), "music:alice");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
    let _release_keepalive = hold.released.subscribe();
    let release_guard = HoldReleaseGuard(Arc::clone(&hold));
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the flush parks before its write");
    let retry_hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeRetryReconcile);
    std::fs::remove_file(&path).expect("database removed while the flush parks");
    let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
    let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
    drop(release_guard);
    for _ in 0..5000 {
        if retry_hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(retry_hold.entered_count(), 1, "the retry parks before reconciling");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    let delete_store = Arc::clone(&store);
    let delete = tokio::spawn(async move { delete_store.delete_state_for_key("music:alice").await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!delete.is_finished(), "the delete waits while the retry reconciles");
    retry_hold.release();
    flush.await.expect("flush task").expect("flush after loss");
    delete.await.expect("delete task");
    assert!(!path.exists(), "the retry never recreates a deleted account state");
}

#[tokio::test]
async fn failed_retry_reload_marks_baseline_unknown_and_next_flush_reconciles() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let path = user_file(dir.path(), "music:alice");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
    let _release_keepalive = hold.released.subscribe();
    let release_guard = HoldReleaseGuard(Arc::clone(&hold));
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the flush parks before its write");
    let retry_hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeRetryReconcile);
    std::fs::remove_file(&path).expect("database removed while the flush parks");
    let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
    let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
    drop(release_guard);
    for _ in 0..5000 {
        if retry_hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(retry_hold.entered_count(), 1, "the retry parks before reconciling");
    std::fs::write(&path, b"not json").expect("corrupt database");
    retry_hold.release();
    let failed = flush.await.expect("flush task");
    assert!(matches!(failed, Err(UserStateError::Io(_))), "reload failure surfaces: {failed:?}");
    let entry = store.entry_for("music:alice");
    assert!(entry.baseline_is_unknown(), "failed reload leaves the baseline unknown");
    // An older database that never held song-1: only a full
    // reconcile on the next flush can restore it.
    let mut older = UserStateData { username: "alice".to_string(), version: 1, ..UserStateData::default() };
    older.starred.insert("song-9".to_string(), 900);
    write_state_db(&path, &older);
    store.flush_user("music:alice").await.expect("next flush reconciles");
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.starred.get("song-1"), Some(&100), "the reconciled flush restores song-1");
    assert_eq!(on_disk.starred.get("song-2"), Some(&200), "the pending edit lands");
    assert!(!on_disk.starred.contains_key("song-9"), "the stale record leaves with the reconcile");
    assert_eq!(on_disk.version, 2);
}

#[tokio::test]
async fn creation_plan_reconciles_when_a_database_appears_before_dispatch() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    let path = user_file(dir.path(), "music:alice");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
    let _release_keepalive = hold.released.subscribe();
    let release_guard = HoldReleaseGuard(Arc::clone(&hold));
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the flush parks before its write");
    // A database appears before dispatch holding a record the
    // live state removed: the creation plan must not land on it.
    let mut appeared = UserStateData { username: "alice".to_string(), version: 1, ..UserStateData::default() };
    appeared.starred.insert("song-1".to_string(), 100);
    appeared.starred.insert("song-2".to_string(), 200);
    write_state_db(&path, &appeared);
    drop(release_guard);
    flush.await.expect("flush task").expect("flush reconciles against the appeared database");
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    assert!(!on_disk.starred.contains_key("song-2"), "the removed record stays removed");
    assert_eq!(on_disk.version, 1);
}

#[tokio::test]
async fn timed_out_dispatched_write_keeps_the_gate_until_it_commits() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::DuringAtomicWrite);
    let _release_keepalive = hold.released.subscribe();
    let release_guard = HoldReleaseGuard(Arc::clone(&hold));
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the dispatched write parks inside the batch commit");
    // Drop the waiting flush as a shutdown timeout would: the
    // blocking write keeps running and must keep the gate.
    flush.abort();
    let _ = flush.await;
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("revert commit");
    let retry_store = Arc::clone(&store);
    let mut retry = tokio::spawn(async move { retry_store.flush_user("music:alice").await });
    let waited = tokio::time::timeout(std::time::Duration::from_millis(150), &mut retry).await;
    // Release before asserting: if the retry finished early,
    // the assertion panics and the parked blocking write must
    // still be let go instead of hanging the test process.
    drop(release_guard);
    assert!(waited.is_err(), "the retry waits for the dispatched write instead of reading a stale baseline");
    let retried = retry.await.expect("retry task");
    retried.expect("retry flush completes");
    store.flush_all().await;
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.starred.get("song-1"), Some(&100), "the revert wins over the timed-out write");
    assert_eq!(on_disk.version, 3, "the disk version matches the reverted state");
}

#[tokio::test]
async fn cancelled_flush_restores_taken_record_keys() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let entry = store.entry_for("music:alice");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
    // Keeps one receiver alive so the release below still
    // stores its value after the aborted flush drops its own.
    let _release_keepalive = hold.released.subscribe();
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the flush parks before the atomic write");
    flush.abort();
    let _ = flush.await;
    let pending = store.snapshot("music:alice").await.expect("snapshot after abort");
    assert!(
        pending.dirty_records.contains(&(super::KIND_STAR, "song-2".to_string())),
        "the taken star key is pending again: {:?}",
        pending.dirty_records
    );
    assert!(entry.baseline_is_unknown(), "the cancelled write leaves the disk baseline uncertain");
    hold.release();
    store.flush_user("music:alice").await.expect("flush after abort");
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    assert_eq!(on_disk.starred.get("song-2"), Some(&200), "the later flush still saves the edit");
}
