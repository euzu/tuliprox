use super::*;

#[tokio::test]
async fn state_reloads_from_disk_in_a_new_store() {
    let dir = TempDir::new().expect("temp dir");
    let root = dir.path().to_path_buf();
    let first = test_store(&root);
    first
        .update("music:bob", |data| {
            data.set_rating("album-1".to_string(), 4);
            data.set_play("song-1".to_string(), super::PlayStat { count: 2, last_ms: 500 });
            Ok(())
        })
        .await
        .expect("commit");
    first.flush_user("music:bob").await.expect("flush");
    let second = test_store(&root);
    let loaded = second.snapshot("music:bob").await.expect("snapshot");
    assert_eq!(loaded.ratings.get("album-1"), Some(&4));
    assert_eq!(loaded.plays.get("song-1").map(|stat| stat.count), Some(2));
    assert_eq!(loaded.version, 1);
}

#[tokio::test]
async fn corrupt_state_file_moves_aside_and_starts_empty() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    std::fs::write(&path, b"not json").expect("corrupt file");
    let store = test_store(dir.path());
    let loaded = store.snapshot("music:alice").await.expect("corrupt file loads empty");
    assert_eq!(loaded.version, 0);
    assert!(loaded.starred.is_empty());
    assert!(!path.exists(), "corrupt file moved aside");
    let mut moved: Vec<PathBuf> = std::fs::read_dir(path.parent().expect("parent"))
        .expect("read users dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|candidate| candidate.file_name().is_some_and(|name| name.to_string_lossy().contains(".corrupt-")))
        .collect();
    assert_eq!(moved.len(), 1);
    let aside = moved.pop().expect("moved file");
    assert_eq!(std::fs::read(&aside).expect("aside bytes"), b"not json");
    // The empty start owns a fresh file on the next commit.
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit after corrupt file");
    store.flush_user("music:alice").await.expect("flush after corrupt file");
    assert!(path.exists(), "fresh state file written");
}

#[tokio::test]
async fn unreadable_state_file_fails_the_caller_without_overwriting() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(&path).expect("blocking directory");
    let store = test_store(dir.path());
    let read_err = store.snapshot("music:alice").await.expect_err("read must fail");
    assert!(matches!(read_err, UserStateError::Io(_)), "read error is Io: {read_err}");
    let update_err = store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect_err("update must fail");
    assert!(matches!(update_err, UserStateError::Io(_)), "update error is Io: {update_err}");
    assert!(path.is_dir(), "blocking directory untouched");
    // The entry stayed not loaded: fixing the file lets the same
    // store read the real state.
    std::fs::remove_dir(&path).expect("remove blocking directory");
    let stored = UserStateData {
        username: "alice".to_string(),
        version: 7,
        starred: std::collections::HashMap::from([("song-9".to_string(), 900)]),
        ..UserStateData::default()
    };
    write_state_db(&path, &stored);
    let loaded = store.snapshot("music:alice").await.expect("fixed file loads");
    assert_eq!(loaded.version, 7);
    assert_eq!(loaded.starred.get("song-9"), Some(&900));
}

#[tokio::test]
async fn store_stays_bound_to_its_start_dir_after_provider_switch() {
    let dir_a = TempDir::new().expect("temp dir a");
    let dir_b = TempDir::new().expect("temp dir b");
    let current = Arc::new(std::sync::Mutex::new(dir_a.path().to_path_buf()));
    let provider = Arc::clone(&current);
    let store = SubsonicUserState::new(move || provider.lock().expect("provider lock").clone());
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    // A reload that changes storage_dir: the provider now answers
    // the new directory, but this store keeps the old one.
    *current.lock().expect("provider lock") = dir_b.path().to_path_buf();
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    assert!(user_file(dir_a.path(), "music:alice").exists(), "state writes to the start directory");
    assert!(!user_file(dir_b.path(), "music:alice").exists(), "state must not write into the new directory");
}

#[tokio::test]
async fn corrupt_file_that_cannot_move_aside_fails_and_stays_unloaded() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    std::fs::write(&path, b"not json").expect("corrupt file");
    // Block the quarantine target names with directories, so the
    // rename of the corrupt file onto one fails for every user.
    // The names carry the current second; cover the next ones too.
    let secs =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |duration| duration.as_secs());
    let mut blockers = Vec::new();
    for offset in 0..3 {
        let mut name = path.clone().into_os_string();
        name.push(format!(".corrupt-{}", secs + offset));
        let blocker = PathBuf::from(name);
        std::fs::create_dir(&blocker).expect("blocking directory");
        blockers.push(blocker);
    }
    let store = test_store(dir.path());
    let result = store.snapshot("music:alice").await;
    for blocker in &blockers {
        std::fs::remove_dir(blocker).expect("remove blocking directory");
    }
    assert!(matches!(result, Err(UserStateError::Io(_))), "rename failure is Io: {result:?}");
    let loaded = store.snapshot("music:alice").await.expect("entry stayed unloaded, retry loads");
    assert_eq!(loaded.version, 0);
    assert!(!path.exists(), "corrupt file moved aside on retry");
}

#[tokio::test]
async fn idle_unload_after_five_minutes_and_reload_gives_identical_data() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.username = "alice".to_string();
            data.set_starred("song-1".to_string(), 100);
            data.set_rating("song-2".to_string(), 4);
            data.record_play("song-1", 1000);
            let order = data.next_playlist_order;
            data.next_playlist_order = data.next_playlist_order.saturating_add(1);
            data.upsert_playlist(super::PlaylistData {
                id: "pl-1".to_string(),
                name: "Mix".to_string(),
                comment: None,
                public: true,
                created_ms: 1,
                changed_ms: 1,
                entries: vec!["song-1".to_string(), "song-2".to_string()],
                source_url: None,
                order,
                revision: 1,
            });
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    let before = store.snapshot("music:alice").await.expect("snapshot");
    assert!(store.is_loaded("music:alice"));
    store.unload_idle_entries().await;
    assert!(store.is_loaded("music:alice"), "a fresh state stays loaded");
    let entry = store.entry_for("music:alice");
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:alice"), "the idle state unloads");
    let after = store.snapshot("music:alice").await.expect("reload");
    assert_eq!(after, before, "the reloaded state matches the unloaded one");
}

#[tokio::test(start_paused = true)]
async fn idle_sweep_task_unloads_after_five_minutes() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    let mut alice = UserStateData { username: "alice".to_string(), version: 1, ..UserStateData::default() };
    alice.starred.insert("song-1".to_string(), 100);
    write_state_db(&path, &alice);
    store.snapshot("music:alice").await.expect("load");
    assert!(store.is_loaded("music:alice"));
    store.spawn_idle_sweep();
    // Let the sweep task register its timer before the clock
    // moves, or the interval would start from the advanced time.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(std::time::Duration::from_secs(300)).await;
    for _ in 0..500 {
        if !store.is_loaded("music:alice") {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(!store.is_loaded("music:alice"), "the sweep task unloaded the idle state");
    let after = store.snapshot("music:alice").await.expect("reload");
    assert_eq!(after.starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn dirty_entry_flushes_before_unload() {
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
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:alice"), "the idle state unloads");
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.version, 1);
    assert_eq!(on_disk.starred.get("song-1"), Some(&100), "the unload flushed the dirty record");
}

#[tokio::test]
async fn write_racing_unload_is_not_lost() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("seed commit");
    store.flush_user("music:alice").await.expect("seed flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 100);
            Ok(())
        })
        .await
        .expect("dirty commit");
    // Park the unload inside its flush write, with the write
    // gate held by the blocking write. A writer committing
    // meanwhile touches access, so the drop recheck keeps the
    // state loaded and the racing write survives.
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::DuringAtomicWrite);
    let _release = HoldReleaseGuard(Arc::clone(&hold));
    let entry = store.entry_for("music:alice");
    backdate_access(&entry, 301);
    let unload_store = Arc::clone(&store);
    let unload = tokio::spawn(async move { unload_store.unload_idle_entries().await });
    for _ in 0..1000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the unload flush parked inside its write");
    store
        .update("music:alice", |data| {
            data.set_starred("song-3".to_string(), 300);
            Ok(())
        })
        .await
        .expect("racing write commits");
    hold.release();
    unload.await.expect("unload task");
    assert!(store.is_loaded("music:alice"), "the racing write refreshed access, so the state stays loaded");
    let data = store.snapshot("music:alice").await.expect("snapshot");
    assert_eq!(data.starred.get("song-1"), Some(&100));
    assert_eq!(data.starred.get("song-2"), Some(&100));
    assert_eq!(data.starred.get("song-3"), Some(&300), "the racing write is not lost");
    store.flush_user("music:alice").await.expect("flush");
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.starred.get("song-3"), Some(&300), "the racing write reaches disk");
}

#[tokio::test]
async fn stale_writer_after_unload_is_fenced() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("seed commit");
    store.flush_user("music:alice").await.expect("seed flush");
    let epoch = store.epoch("music:alice");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeCommit);
    let _release = HoldReleaseGuard(Arc::clone(&hold));
    let writer_store = Arc::clone(&store);
    let writer = tokio::spawn(async move {
        writer_store
            .update_if_epoch("music:alice", epoch, |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
    });
    for _ in 0..1000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the writer parked before its commit");
    let entry = store.entry_for("music:alice");
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:alice"), "the idle state unloads under the parked writer");
    hold.release();
    let result = writer.await.expect("writer task");
    assert!(matches!(result, Err(UserStateError::Stale)), "the stale writer fences: {result:?}");
    let after = store.snapshot("music:alice").await.expect("reload");
    assert_eq!(after.starred.get("song-1"), Some(&100));
    assert_eq!(after.starred.get("song-2"), None, "the fenced write never lands");
    assert_eq!(after.starred.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn debounced_flush_waiting_on_the_capture_lock_never_captures_an_unloaded_state() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("seed commit");
    store.flush_user("music:alice").await.expect("seed flush");
    let entry = store.entry_for("music:alice");
    // Hold the capture lock so the debounced flush reaches its
    // recheck only after the unload drop simulated below.
    let capture_hold = entry.capture_lock.lock().await;
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("dirty commit");
    // Let the debounced flush register its timer before the
    // clock moves, then let it wake and queue on the hold.
    for _ in 0..1000 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    for _ in 0..1000 {
        tokio::task::yield_now().await;
    }
    // A cancelled flush left the baseline unknown and the
    // unload drop cleared the loaded copy while the debounced
    // flush waited on the capture lock.
    entry.mark_baseline_unknown();
    entry.loaded.store(false, std::sync::atomic::Ordering::SeqCst);
    *super::lock(&entry.data) = UserStateData::default();
    drop(capture_hold);
    // FIFO: taking the capture lock again proves the waiting
    // flush ran to its end (skip or persist) before the read.
    let _settle = entry.capture_lock.lock().await;
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.version, 1);
    assert_eq!(
        on_disk.starred.get("song-1"),
        Some(&100),
        "the waiting flush never captures the dropped copy over the disk state"
    );
}

#[tokio::test]
async fn reload_after_the_file_vanished_persists_the_next_commits() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    for index in 1..=5_u64 {
        store
            .update("music:alice", |data| {
                data.set_starred(format!("song-{index}"), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
    }
    let entry = store.entry_for("music:alice");
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:alice"), "the idle state unloads");
    // The file vanishes outside the store, sidecars included.
    let path = user_file(dir.path(), "music:alice");
    let stem = path.file_stem().expect("stem").to_string_lossy().into_owned();
    for sidecar in std::fs::read_dir(path.parent().expect("parent")).expect("users dir") {
        let sidecar = sidecar.expect("dir entry");
        if sidecar.file_name().to_string_lossy().starts_with(&stem) {
            std::fs::remove_file(sidecar.path()).expect("state file removed");
        }
    }
    for index in 6..=10_u64 {
        store
            .update("music:alice", |data| {
                data.set_starred(format!("song-{index}"), 100);
                Ok(())
            })
            .await
            .expect("commit after vanish");
        store.flush_user("music:alice").await.expect("flush after vanish");
    }
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.version, 5);
    assert_eq!(on_disk.starred.len(), 5, "every commit after the vanish reaches disk: {:?}", on_disk.starred);
    for index in 6..=10_u64 {
        assert_eq!(on_disk.starred.get(&format!("song-{index}")), Some(&100));
    }
}

#[tokio::test]
async fn idle_unload_never_unloads_with_a_pending_directory_sync() {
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
    // The reconciled flush clears the baseline and the dirty
    // keys, then fails the chain sync retry: only the pending
    // sync obligation remains.
    let failed = store.flush_user("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "the retry failure surfaces: {failed:?}");
    assert!(!entry.baseline_is_unknown(), "the reconciled flush clears the unknown baseline");
    let path = user_file(dir.path(), "music:alice");
    assert!(store.pending_dir_syncs.is_pending(&path), "the chain sync stays pending");
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(store.is_loaded("music:alice"), "a pending directory sync keeps the state loaded");
    entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:alice"), "the cleared sync lets the state unload");
    assert!(!store.pending_dir_syncs.is_pending(&path), "the unload flush cleared the pending sync");
}

#[tokio::test]
async fn unload_reload_flush_creates_no_file_for_a_read_only_user() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let path = user_file(dir.path(), "music:alice");
    store.snapshot("music:alice").await.expect("load without a database");
    assert!(!path.exists(), "the load creates no file");
    let entry = store.entry_for("music:alice");
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:alice"), "the idle state unloads");
    store.snapshot("music:alice").await.expect("reload without a database");
    store.flush_user("music:alice").await.expect("flush after reload");
    assert!(!path.exists(), "the flush of an empty reloaded state creates no file");
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush after commit");
    assert!(path.exists(), "the first real commit creates the file");
    assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn idle_sweep_prunes_empty_web_evidence_shells() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    super::lock(&store.web_reports).insert("music:alice".to_string(), std::collections::VecDeque::new());
    super::lock(&store.web_reports)
        .insert("music:bob".to_string(), std::collections::VecDeque::from([std::time::Instant::now()]));
    super::lock(&store.web_playbacks).insert("music:alice".to_string(), Vec::new());
    super::lock(&store.web_playbacks).insert("music:bob".to_string(), Vec::new());
    store.unload_idle_entries().await;
    assert!(!super::lock(&store.web_reports).contains_key("music:alice"), "empty report deque prunes");
    assert!(super::lock(&store.web_reports).contains_key("music:bob"), "a live report deque stays");
    assert!(!super::lock(&store.web_playbacks).contains_key("music:alice"), "empty playback vec prunes");
    assert!(!super::lock(&store.web_playbacks).contains_key("music:bob"), "empty playback vec prunes");
}

#[tokio::test]
async fn uncommitted_wal_recovers_on_load() {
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
    let path = user_file(dir.path(), "music:alice");
    tuliprox_btree::test_support::leave_committed_test_wal(&path).expect("leave wal");
    assert!(tuliprox_repository::wal_path(&path).exists(), "the wal is pending before the load");

    let fresh = test_store(dir.path());
    let loaded = fresh.snapshot("music:alice").await.expect("load recovers the wal");
    assert_eq!(loaded.version, 1);
    assert_eq!(loaded.starred.get("song-1"), Some(&100));
    assert!(!tuliprox_repository::wal_path(&path).exists(), "recovery consumes the wal");
}

#[tokio::test]
async fn delete_state_removes_db_wal_and_sidecar_files() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    for key in ["music:alice", "music:bob"] {
        store
            .update(key, |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user(key).await.expect("flush");
    }
    let path = user_file(dir.path(), "music:alice");
    let wal = tuliprox_repository::wal_path(&path);
    let wal_tmp = tuliprox_repository::wal_temporary_path(&path);
    let index = tuliprox_repository::get_file_path_for_db_index(&path);
    let lock = tuliprox_repository::sidecar_lock_path(&path);
    for sidecar in [&wal, &wal_tmp, &index] {
        std::fs::write(sidecar, b"sidecar").expect("sidecar file");
    }
    let _ = std::fs::File::create(&lock).expect("lock file");
    assert!(lock.exists(), "the lock sidecar is there before the delete");

    store.delete_state_for_key("music:alice").await;

    assert!(!path.exists(), "the database file is gone");
    assert!(!wal.exists(), "the wal file is gone");
    assert!(!wal_tmp.exists(), "the wal temp file is gone");
    assert!(!index.exists(), "the index sidecar is gone");
    assert!(!lock.exists(), "the lock sidecar is gone");
    assert!(user_file(dir.path(), "music:bob").exists(), "the other user file stays");
}

#[tokio::test]
async fn legacy_json_state_file_is_ignored() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let legacy = dir.path().join("subsonic").join("users").join(format!("{}.json", super::state_stem("music:alice")));
    std::fs::create_dir_all(legacy.parent().expect("parent")).expect("users dir");
    let stored = UserStateData {
        username: "alice".to_string(),
        version: 9,
        starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
        ..UserStateData::default()
    };
    std::fs::write(&legacy, serde_json::to_vec(&stored).expect("legacy json")).expect("legacy file");
    let loaded = store.snapshot("music:alice").await.expect("loads empty beside the legacy file");
    assert_eq!(loaded.version, 0);
    assert!(loaded.starred.is_empty(), "the legacy JSON state is not read");
    assert!(legacy.exists(), "the legacy file stays on disk");
}

#[cfg(unix)]
#[tokio::test]
async fn io_error_on_load_keeps_entry_unloaded_and_db_in_place() {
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
    let path = user_file(dir.path(), "music:alice");
    let saved_mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
    if std::fs::File::open(&path).is_ok() {
        // Permission bits do not block this process (root): the
        // case cannot be exercised, so restore and stop.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(saved_mode)).expect("restore mode");
        return;
    }
    let fresh = test_store(dir.path());
    let result = fresh.snapshot("music:alice").await;
    assert!(matches!(result, Err(UserStateError::Io(_))), "an io error surfaces as Io: {result:?}");
    assert!(path.exists(), "the database stays in place");
    let mut siblings: Vec<String> = Vec::new();
    let listing = std::fs::read_dir(path.parent().expect("parent")).expect("users dir listing");
    for entry in listing {
        siblings.push(entry.expect("listing entry").file_name().to_string_lossy().into_owned());
    }
    assert!(!siblings.iter().any(|name| name.contains(".corrupt-")), "no quarantine file was created: {siblings:?}");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(saved_mode)).expect("restore mode");
    let loaded = fresh.snapshot("music:alice").await.expect("the next call retries and loads");
    assert_eq!(loaded.starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn invalid_wal_fails_as_io_and_keeps_the_main_database() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    let db_bytes = std::fs::read(&path).expect("db bytes");
    std::fs::write(tuliprox_repository::wal_path(&path), vec![0xff_u8; 128]).expect("wal written");

    let fresh = test_store(dir.path());
    let failed = fresh.snapshot("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "wal failure is Io: {failed:?}");
    assert_eq!(std::fs::read(&path).expect("db still there"), db_bytes, "main database untouched");
    let siblings: Vec<String> = std::fs::read_dir(path.parent().expect("parent"))
        .expect("users dir")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!siblings.iter().any(|name| name.contains(".corrupt-")), "no quarantine file: {siblings:?}");

    std::fs::remove_file(tuliprox_repository::wal_path(&path)).expect("wal removed");
    let loaded = fresh.snapshot("music:alice").await.expect("retry after wal removal");
    assert_eq!(loaded.starred.get("song-1"), Some(&100));
}

#[tokio::test]
async fn wal_without_main_database_fails_as_io_instead_of_loading_empty() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    std::fs::write(tuliprox_repository::wal_path(&path), vec![0xff_u8; 128]).expect("wal written");
    let store = test_store(dir.path());
    let failed = store.snapshot("music:alice").await;
    assert!(matches!(failed, Err(UserStateError::Io(_))), "wal-only state is Io: {failed:?}");
    assert!(!path.exists(), "no empty database is created over the pending wal");
    assert!(!store.is_loaded("music:alice"), "entry stays unloaded after wal-only failure");
    std::fs::remove_file(tuliprox_repository::wal_path(&path)).expect("wal removed");
    let loaded = store.snapshot("music:alice").await.expect("retry after wal removal");
    assert_eq!(loaded.version, 0);
    assert!(loaded.starred.is_empty());
}

#[tokio::test]
async fn temporary_wal_without_main_database_loads_empty() {
    let dir = TempDir::new().expect("temp dir");
    let path = user_file(dir.path(), "music:alice");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    std::fs::write(tuliprox_repository::wal_temporary_path(&path), vec![0xff_u8; 128]).expect("temp wal written");
    let store = test_store(dir.path());
    let loaded = store.snapshot("music:alice").await.expect("temp-only wal loads empty");
    assert_eq!(loaded.version, 0);
    assert!(!tuliprox_repository::wal_temporary_path(&path).exists(), "recovery consumes the temp wal");
}
