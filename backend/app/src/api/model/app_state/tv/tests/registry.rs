use super::*;

#[tokio::test]
async fn boot_sync_registers_reload_rebuilds_at_boundary_and_removal_stops() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    let user = target_user();

    // Boot sync with no tv input registers nothing.
    state.tv.sync(&state).await;
    assert_eq!(state.tv.channel_count().await, 0);

    // Boot sync with a configured channel registers it without
    // starting anything.
    state.app_config.sources.store(sources_with(flood_channel()));
    state.tv.sync(&state).await;
    assert_eq!(state.tv.channel_count().await, 1);
    let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");

    // Swap in the fake builder and watch once: one start.
    let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
    channel.inner.lock().await.builder = Some(instances.builder());
    let channel_dir = tv_channel_dir(temp.path(), "test-tv::Prime");
    tokio::fs::create_dir_all(&channel_dir).await.unwrap();
    tokio::fs::write(channel_dir.join("seg-000000.ts"), b"stale").await.unwrap();
    let target = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-s1",
    };
    let text = state
        .tv
        .watch(&state, "test-tv::Prime", "viewer-s1", Duration::from_secs(60), Duration::from_secs(5), &target)
        .await
        .unwrap();
    assert!(text.contains("#EXTINF:4.000,"), "{text}");
    assert_eq!(instances.count(), 1);
    assert_eq!(instances.pipeline(0).width(), 1280);
    assert_eq!(instances.pipeline(0).starts(), 1);

    // A changed profile waits for the item boundary.
    state.app_config.sources.store(sources_with(channel_1080()));
    state.tv.sync(&state).await;
    assert_eq!(instances.count(), 1, "no rebuild before the boundary");
    boundary(&channel, "movie-1", 0).await.unwrap();
    assert_eq!(instances.count(), 2, "boundary built exactly one new pipeline");
    assert_eq!(instances.pipeline(0).stops(), 1, "old pipeline stops at the boundary");
    assert_eq!(instances.pipeline(1).width(), 1920, "new pipeline carries the new profile");
    assert_eq!(instances.pipeline(1).starts(), 1, "new pipeline starts at the boundary");
    assert_eq!(channel.viewer_count().await, 1, "viewer session survives the rebuild");

    // Removal stops the channel and cleans its directory.
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig::default()));
    state.tv.sync(&state).await;
    assert!(state.tv.channel("test-tv::Prime").await.is_none(), "removed channel leaves the registry");
    assert_eq!(instances.pipeline(1).stops(), 1, "removed channel stops its pipeline");
    assert_eq!(
        instances.supervisor(1).subscribe("movie-1", 0).await,
        Err(SupervisorError::Stopped),
        "removed channel supervisor is stopped"
    );
    assert!(!channel_dir.exists(), "removed channel directory is cleaned");
}

#[tokio::test]
async fn directory_selection_change_invalidates_playout_in_sync() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    state.app_config.sources.store(sources_with_dirs(&["/media/a"]));
    state.tv.sync(&state).await;
    let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
    // Settle the directory baseline, then prove an unchanged
    // selection keeps the fast path.
    state.tv.sync(&state).await;
    let (generation, pending) = {
        let inner = channel.inner.lock().await;
        (inner.config_generation, inner.pending_playout)
    };
    state.tv.sync(&state).await;
    {
        let inner = channel.inner.lock().await;
        assert_eq!(inner.config_generation, generation, "unchanged selection must not bump the generation");
        assert_eq!(inner.pending_playout, pending, "unchanged selection must not invalidate the playout");
    }
    // Consume any pending state from settling, then change
    // only the directory selection (child config unchanged).
    channel.inner.lock().await.pending_playout = false;
    let generation = channel.inner.lock().await.config_generation;
    state.app_config.sources.store(sources_with_dirs(&["/media/b"]));
    state.tv.sync(&state).await;
    let inner = channel.inner.lock().await;
    assert_eq!(inner.config_generation, generation + 1, "a selection change fences older builds");
    assert!(inner.pending_playout, "a selection change invalidates the playout for rebuild");
    assert_eq!(inner.directories, vec!["/media/b".to_string()]);
}

#[tokio::test]
async fn new_channel_starts_with_desired_directories() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    state.app_config.sources.store(sources_with_dirs(&["/media/a"]));
    state.tv.sync(&state).await;
    let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
    {
        let inner = channel.inner.lock().await;
        assert_eq!(inner.directories, vec!["/media/a".to_string()], "a new channel records its desired selection");
        assert_eq!(inner.config_generation, 0, "registration alone does not bump the generation");
    }
    state.app_config.sources.store(sources_with_dirs(&[]));
    state.tv.sync(&state).await;
    let inner = channel.inner.lock().await;
    assert_eq!(inner.config_generation, 1, "clearing the selection fences older builds");
    assert!(inner.pending_playout, "clearing the selection invalidates the playout");
    assert_eq!(inner.directories, Vec::<String>::new());
}

#[test]
fn origin_dir_is_under_only_the_exact_storage_root() {
    let dir = Path::new("/data").join("channels").join("tv").join("test-tv%3A%3APrime");
    assert!(origin_dir_is_under(&dir, "/data"));
    assert!(!origin_dir_is_under(&dir, "/other"));
    assert!(!origin_dir_is_under(&dir, "/dat"));
    let other = Path::new("/data-other").join("channels").join("tv").join("k");
    assert!(!origin_dir_is_under(&other, "/data"));
}

#[tokio::test]
async fn registry_shutdown_stops_running_channels_and_cleans_dirs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    channel
        .restart(
            &storage,
            &entries,
            &Arc::new(video_infos(&entries)),
            TranscodeLimiter::new(4),
            channel.config_generation_snapshot().await,
            &[],
        )
        .await
        .unwrap();
    let facts = TvWatchFacts {
        config_generation: 0,
        directories: Vec::new(),
        entries: &entries,
        videos: Arc::new(video_infos(&entries)),
        limiter: TranscodeLimiter::new(4),
        storage_dir: &storage,
        session_token: "viewer-s1",
        viewer_ttl: Duration::from_secs(60),
        wait: Duration::from_secs(5),
    };
    let (runtime, candidate_id, offset_ms, _start_utc) = channel.ensure_runtime(&facts).await.unwrap();
    channel.subscribe_current(&runtime, &candidate_id, offset_ms, None).await.unwrap();
    let last = instances.count() - 1;
    assert!(instances.supervisor(last).is_running().await);
    let channel_dir = tv_channel_dir(temp.path(), "test-tv::Prime");
    tokio::fs::create_dir_all(&channel_dir).await.unwrap();

    registry.shutdown(&storage).await;
    assert_eq!(registry.channel_count().await, 0);
    assert_eq!(instances.pipeline(last).stops(), 1, "shutdown stops the running encoder");
    assert!(!channel_dir.exists(), "shutdown removes the segment directory");
}

#[tokio::test]
async fn sync_after_shutdown_does_not_reregister_channels() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    let user = target_user();
    state.app_config.sources.store(sources_with(flood_channel()));
    let storage = temp.path().to_string_lossy().into_owned();
    let registry = Arc::new(TvRegistry::new(4));
    registry.sync(&state).await;
    assert_eq!(registry.channel_count().await, 1);
    let channel = registry.channel("test-tv::Prime").await.expect("channel registered");
    let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
    let gate = TestGate::new();
    instances.set_stop_gate(Arc::clone(&gate));
    channel.inner.lock().await.builder = Some(instances.builder());
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let target = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-s1",
    };
    channel
        .watch_on_entries(
            &state,
            &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
            &target,
        )
        .await
        .unwrap();

    // Shutdown parks in the channel stop; a racing sync must not
    // re-register the drained channels behind its back.
    let shutting = {
        let registry = Arc::clone(&registry);
        let storage = storage.clone();
        tokio::spawn(async move { registry.shutdown(&storage).await })
    };
    gate.wait_entered().await;
    let syncing = {
        let registry = Arc::clone(&registry);
        let state = Arc::clone(&state);
        tokio::spawn(async move { registry.sync(&state).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!syncing.is_finished(), "sync waits while shutdown runs");

    gate.open();
    bounded(shutting).await.unwrap();
    bounded(syncing).await.unwrap();
    assert_eq!(registry.channel_count().await, 0, "sync after shutdown must not re-register channels");
}

#[tokio::test]
async fn sync_stops_removed_channels_concurrently() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    let registry = Arc::new(TvRegistry::new(4));

    // Two registered channels whose stops block on the boundary
    // handoff gate. The desired sources are empty, so the sync
    // removes both.
    let mut channels = Vec::new();
    for id in ["test-tv::Prime", "test-tv::Second"] {
        let channel = Arc::new(TvChannel::new(id.to_string(), Arc::from("test-tv"), flood_channel(), Vec::new()));
        registry.channels.lock().await.insert(id.to_string(), Arc::clone(&channel));
        channels.push(channel);
    }
    let mut gates = Vec::new();
    for channel in &channels {
        gates.push(channel.handoff_gate.lock().await);
    }

    let syncing = {
        let registry = Arc::clone(&registry);
        let state = Arc::clone(&state);
        tokio::spawn(async move { registry.sync(&state).await })
    };

    // Both stops must be in flight at once: a sequential stop
    // would leave the second channel unstopped behind the first
    // one's blocked handoff gate.
    let both_stopping = async {
        loop {
            let mut stopped = 0;
            for channel in &channels {
                if channel.inner.lock().await.stopped {
                    stopped += 1;
                }
            }
            if stopped == channels.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), both_stopping)
        .await
        .expect("both removed channels stop concurrently, not one after another");
    assert!(!syncing.is_finished(), "sync still waits for the blocked handoffs");

    drop(gates);
    tokio::time::timeout(Duration::from_secs(5), syncing).await.expect("sync finishes").expect("sync task");
    assert_eq!(registry.channel_count().await, 0, "removed channels leave the registry");
}

#[tokio::test]
async fn removal_deletes_the_persisted_playout_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    let user = target_user();
    state.app_config.sources.store(sources_with(flood_channel()));
    state.tv.sync(&state).await;
    let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
    let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
    channel.inner.lock().await.builder = Some(instances.builder());
    let target = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-s1",
    };
    state
        .tv
        .watch(&state, "test-tv::Prime", "viewer-s1", Duration::from_secs(60), Duration::from_secs(5), &target)
        .await
        .unwrap();
    let playout_file = temp.path().join("channels/tv/test-tv%3A%3APrime.json");
    assert!(playout_file.is_file(), "playout persisted before removal");

    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig::default()));
    state.tv.sync(&state).await;
    assert!(state.tv.channel("test-tv::Prime").await.is_none());
    assert!(!playout_file.exists(), "removal deletes the persisted playout so a re-created channel starts fresh");
}

#[tokio::test]
async fn sync_marks_channels_for_rebuild_when_storage_dir_changes() {
    let temp_a = tempfile::tempdir().expect("tempdir");
    let temp_b = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp_a.path());
    let user = target_user();
    state.app_config.sources.store(sources_with(flood_channel()));
    state.tv.sync(&state).await;
    let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
    assert_eq!(channel.inner.lock().await.storage_dir, temp_a.path().to_string_lossy(), "known from the first sync");
    let instances = FakeTvInstances::new(temp_a.path().join("fake-origin"), 2);
    channel.inner.lock().await.builder = Some(instances.builder());
    let target = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-s1",
    };
    state
        .tv
        .watch(&state, "test-tv::Prime", "viewer-s1", Duration::from_secs(60), Duration::from_secs(5), &target)
        .await
        .unwrap();
    assert!(!channel.inner.lock().await.pending_rebuild);

    let config_b = Config {
        storage_dir: temp_b.path().to_string_lossy().into_owned(),
        backup_dir: Some(temp_b.path().join("backup").to_string_lossy().into_owned()),
        ..Config::default()
    };
    state.app_config.config.store(Arc::new(config_b));
    state.tv.sync(&state).await;
    assert!(channel.inner.lock().await.pending_rebuild, "a storage_dir change marks the channel for a runtime rebuild");
}

#[tokio::test]
async fn sync_after_storage_dir_change_cleans_stale_channel_dirs_in_new_root() {
    let temp_a = tempfile::tempdir().expect("tempdir");
    let temp_b = tempfile::tempdir().expect("tempdir");
    let stale_dir = temp_b.path().join("channels").join("tv").join("StaleChannel");
    std::fs::create_dir_all(&stale_dir).expect("stale dir creates");
    std::fs::write(stale_dir.join("segment.ts"), b"stale").expect("stale segment writes");

    let state = test_state(temp_a.path());
    state.app_config.sources.store(sources_with(flood_channel()));
    state.tv.sync(&state).await;
    assert!(stale_dir.exists(), "first sync under the old root leaves the new root untouched");

    let config_b = Config {
        storage_dir: temp_b.path().to_string_lossy().into_owned(),
        backup_dir: Some(temp_b.path().join("backup").to_string_lossy().into_owned()),
        ..Config::default()
    };
    state.app_config.config.store(Arc::new(config_b));
    state.tv.sync(&state).await;
    assert!(!stale_dir.exists(), "storage_dir change cleans stale channel dirs in the new root");
}

#[tokio::test]
async fn expired_catalog_entries_are_evicted_on_the_next_load() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    let registry = TvRegistry::new(4);
    registry.catalogs.lock().await.insert(
        ("old-input".to_string(), Vec::new()),
        (tokio::time::Instant::now() - Duration::from_secs(120), Arc::new(Vec::new()), Arc::new(HashMap::new())),
    );
    let input = crate::model::ConfigInput { name: Arc::from("test-tv"), ..crate::model::ConfigInput::default() };
    registry.catalog(&state, &input).await;
    let catalogs = registry.catalogs.lock().await;
    assert!(!catalogs.contains_key(&("old-input".to_string(), Vec::new())), "expired catalog snapshots are evicted");
    assert!(catalogs.contains_key(&("test-tv".to_string(), Vec::new())), "the fresh snapshot stays cached");
}

#[tokio::test]
async fn disabled_tv_input_registers_no_channels() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    let registry = Arc::new(TvRegistry::new(4));
    let sources = |enabled: bool| {
        Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(crate::model::ConfigInput {
                name: Arc::from("test-tv"),
                input_type: shared::model::InputType::TvChannel,
                enabled,
                channels: Some(TvInputConfig { channels: vec![flood_channel()] }),
                ..crate::model::ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        })
    };

    state.app_config.sources.store(sources(false));
    registry.sync(&state).await;
    assert_eq!(registry.channel_count().await, 0, "a disabled tv input registers no channel");

    state.app_config.sources.store(sources(true));
    registry.sync(&state).await;
    assert_eq!(registry.channel_count().await, 1, "an enabled tv input registers its channel");

    state.app_config.sources.store(sources(false));
    registry.sync(&state).await;
    assert_eq!(registry.channel_count().await, 0, "disabling the input removes its channel");
}

#[tokio::test]
async fn stale_tv_catalog_store_is_rejected_after_invalidation() {
    let registry = TvRegistry::new(4);
    let stale_generation = *registry.catalog_generation.lock().await;
    registry.invalidate_catalogs().await;
    let stored = registry
        .store_catalog_if_current(
            stale_generation,
            ("test-tv".to_string(), Vec::new()),
            Arc::new(vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)]),
            Arc::new(HashMap::new()),
        )
        .await;
    assert!(!stored, "a scan that finished after invalidation must not repopulate the cache");
    assert!(!registry.catalogs.lock().await.contains_key(&("test-tv".to_string(), Vec::new())));

    let generation = *registry.catalog_generation.lock().await;
    let stored = registry
        .store_catalog_if_current(
            generation,
            ("test-tv".to_string(), Vec::new()),
            Arc::new(vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)]),
            Arc::new(HashMap::new()),
        )
        .await;
    assert!(stored);
    assert_eq!(registry.catalogs.lock().await.get(&("test-tv".to_string(), Vec::new())).unwrap().1.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn tv_catalog_snapshot_expires_after_ttl_without_access() {
    let registry = TvRegistry::new(4);
    let generation = *registry.catalog_generation.lock().await;
    let key = ("test-tv".to_string(), Vec::new());
    let stored = registry
        .store_catalog_if_current(
            generation,
            key.clone(),
            Arc::new(vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)]),
            Arc::new(HashMap::new()),
        )
        .await;
    assert!(stored);
    assert_eq!(registry.catalogs.lock().await.get(&key).unwrap().1.len(), 1);
    tokio::time::advance(CATALOG_TTL + Duration::from_secs(1)).await;
    for _ in 0..100 {
        if !registry.catalogs.lock().await.contains_key(&key) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        registry.catalogs.lock().await.len(),
        0,
        "the expiry timer armed at store time drops the snapshot at TTL with no access"
    );
}

#[tokio::test(start_paused = true)]
async fn tv_newer_catalog_survives_the_earlier_snapshot_expiry_timer() {
    let registry = TvRegistry::new(4);
    let generation = *registry.catalog_generation.lock().await;
    let key = ("test-tv".to_string(), Vec::new());
    let first = registry
        .store_catalog_if_current(
            generation,
            key.clone(),
            Arc::new(vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)]),
            Arc::new(HashMap::new()),
        )
        .await;
    assert!(first);
    tokio::time::advance(Duration::from_secs(30)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let second = registry
        .store_catalog_if_current(
            generation,
            key.clone(),
            Arc::new(vec![
                fake_entry("movie-1", "/media/movie.mp4", 3_600_000),
                fake_entry("movie-2", "/media/movie2.mp4", 3_600_000),
            ]),
            Arc::new(HashMap::new()),
        )
        .await;
    assert!(second);
    // Past the first snapshot deadline, before the second one.
    tokio::time::advance(Duration::from_secs(31)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        registry.catalogs.lock().await.get(&key).unwrap().1.len(),
        2,
        "a newer catalog stored after the timer armed survives the earlier timer"
    );
    tokio::time::advance(Duration::from_secs(30)).await;
    for _ in 0..100 {
        if !registry.catalogs.lock().await.contains_key(&key) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(registry.catalogs.lock().await.len(), 0, "the second snapshot expires at its own TTL");
}

#[tokio::test]
async fn catalog_cache_key_includes_input_directories() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = test_state(temp.path());
    let registry = TvRegistry::new(4);
    let input_a = crate::model::ConfigInput {
        name: Arc::from("test-tv"),
        directories: vec![Arc::from("/media-a")],
        ..crate::model::ConfigInput::default()
    };
    let input_b = crate::model::ConfigInput {
        name: Arc::from("test-tv"),
        directories: vec![Arc::from("/media-b")],
        ..crate::model::ConfigInput::default()
    };
    registry.catalogs.lock().await.insert(
        ("test-tv".to_string(), vec!["/media-a".to_string()]),
        (
            tokio::time::Instant::now(),
            Arc::new(vec![fake_entry("movie-a", "/media-a/movie.mp4", 3_600_000)]),
            Arc::new(HashMap::new()),
        ),
    );

    let (entries_a, _, directories_a) = registry.catalog_with_videos(&state, &input_a).await;
    assert_eq!(entries_a.len(), 1, "the unchanged selection hits its cached snapshot");
    assert_eq!(directories_a, vec!["/media-a".to_string()]);
    let (entries_b, _, directories_b) = registry.catalog_with_videos(&state, &input_b).await;
    assert_eq!(directories_b, vec!["/media-b".to_string()]);
    assert!(
        entries_b.is_empty(),
        "a changed selection must not hit the previous selection cache, got {} entries",
        entries_b.len()
    );
}

#[tokio::test]
async fn unchanged_catalog_reuses_the_cached_video_map() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = movie_entries(3);
    let videos = Arc::new(video_infos(&entries));

    channel
        .ensure_playout(&storage, &entries, &videos, false, channel.config_generation_snapshot().await, &[])
        .await
        .expect("playout builds");
    let first = {
        let inner = channel.inner.lock().await;
        let slot = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(&slot)
    };
    channel
        .ensure_playout(&storage, &entries, &videos, false, channel.config_generation_snapshot().await, &[])
        .await
        .expect("playout stays");
    let second = {
        let inner = channel.inner.lock().await;
        let slot = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(&slot)
    };
    assert!(Arc::ptr_eq(&first, &second), "an unchanged catalog reuses the same video map Arc");
    assert_eq!(second.len(), 3);
    assert_eq!(second.get("movie-1").map(|info| info.title.as_str()), Some("movie-1"));
    assert_eq!(second.get("movie-1").map(|info| info.duration_ms), Some(600_000));
}
