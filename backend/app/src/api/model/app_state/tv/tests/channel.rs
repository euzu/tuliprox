use super::*;

#[tokio::test]
async fn boundary_stop_finishes_before_fresh_runtime_starts_for_new_viewers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_stop_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let target = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-a",
    };
    channel
        .watch_on_entries(
            &state,
            &facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)),
            &target,
        )
        .await
        .unwrap();

    channel.apply_config(channel_1080()).await;
    let boundary = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
    };
    gate.wait_entered().await;

    let watch_b = {
        let channel = Arc::clone(&channel);
        let state = Arc::clone(&state);
        let storage = storage.clone();
        let user = user.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            let target = TvPlaylistTarget {
                base_url: "http://127.0.0.1:8080",
                user: &user,
                target_id: 1,
                input_id: 7,
                virtual_id: 42,
                session_token: "viewer-b",
            };
            channel
                .watch_on_entries(
                    &state,
                    &facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5)),
                    &target,
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(instances.count(), 2, "the boundary built the fresh runtime");
    assert_eq!(instances.pipeline(1).starts(), 0, "the fresh runtime starts only after the old stop");
    assert!(!watch_b.is_finished(), "the new viewer waits out the handoff");

    gate.open();
    bounded(boundary).await.unwrap().unwrap();
    bounded(watch_b).await.unwrap().unwrap();
    assert_eq!(instances.pipeline(1).starts(), 1);
    assert_eq!(instances.supervisor(1).subscriber_count().await, 2, "seeded viewer plus the new viewer");
    assert_eq!(channel.viewer_count().await, 2);
}

#[tokio::test]
async fn schedule_edit_applies_at_the_boundary_without_a_new_watch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
    let entries = movie_entries(600);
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
    assert_eq!(guide_titles(&channel, &storage, &entries, 2).await, ["movie-0", "movie-1"]);

    let mut edited = flood_channel();
    edited.schedule[0].order = TvOrder::Shuffled;
    channel.apply_config(edited).await;
    boundary(&channel, "movie-0", 0).await.unwrap();

    let titles = guide_titles(&channel, &storage, &entries, 2).await;
    assert_eq!(titles[0], "movie-0", "the item on air survives the schedule edit");
    assert_ne!(titles[1], "movie-1", "the boundary rebuilt the playout with the new order");
    assert!(!channel.inner.lock().await.pending_playout, "the boundary consumed the pending edit");
}

#[tokio::test]
async fn boundary_applies_a_shrunk_schedule_without_stale_facts() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
    let entries = movie_entries(600);
    let target = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-s1",
    };
    let mut two_slots = flood_channel();
    two_slots.schedule.push(TvScheduleItem {
        filter: None,
        order: TvOrder::Chronological,
        mode: TvMode::Flood,
        start: TvStart::Dynamic,
        ..Default::default()
    });
    channel.apply_config(two_slots).await;
    channel
        .watch_on_entries(
            &state,
            &facts_at(&channel, &entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)).await,
            &target,
        )
        .await
        .unwrap();
    assert_eq!(guide_titles(&channel, &storage, &entries, 2).await, ["movie-0", "movie-1"]);

    channel.apply_config(flood_channel()).await;
    boundary(&channel, "movie-0", 0).await.unwrap();

    let titles = guide_titles(&channel, &storage, &entries, 2).await;
    assert_eq!(titles[0], "movie-0", "the item on air survives the schedule edit");
    assert!(titles[1].starts_with("movie-"), "the shrunk schedule plays the next movie, not the slate: {titles:?}");
    assert!(!channel.inner.lock().await.pending_playout, "the edit is consumed exactly once");
}

#[tokio::test]
async fn channel_stop_waits_for_the_in_flight_boundary_handoff() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_stop_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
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

    channel.apply_config(channel_1080()).await;
    let boundary = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
    };
    gate.wait_entered().await;

    let stopping = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move { channel.stop(&storage).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!stopping.is_finished(), "stop waits for the in-flight handoff to finish");

    gate.open();
    bounded(boundary).await.unwrap().unwrap();
    bounded(stopping).await.unwrap();
    assert!(channel.inner.lock().await.runtime.is_none(), "stop leaves no runtime behind");
    assert_eq!(instances.pipeline(1).starts(), 1, "the handoff started the fresh runtime");
    assert_eq!(instances.pipeline(1).stops(), 1, "stop reaps the fresh runtime it waited for");
}

#[tokio::test]
async fn aborted_restart_still_stops_old_and_starts_fresh() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_stop_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let user = target_user();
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
    assert_eq!(instances.pipeline(0).starts(), 1);

    let task = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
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
        })
    };
    gate.wait_entered().await;
    assert_eq!(instances.count(), 2, "restart exposed the fresh runtime before stopping the old one");
    task.abort();
    gate.open();
    for _ in 0..200 {
        if instances.pipeline(0).stops() == 1 && instances.pipeline(1).starts() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(instances.pipeline(0).stops(), 1, "the old encoder stops despite the aborted restart");
    assert_eq!(instances.pipeline(1).starts(), 1, "the fresh runtime starts despite the aborted restart");
}

#[tokio::test]
async fn stale_boundary_hook_does_not_swap_the_replacement_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let user = target_user();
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
    assert_eq!(instances.count(), 1);
    let retired_generation = channel.inner.lock().await.runtime_generation;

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
    assert_eq!(instances.count(), 2, "restart installed the replacement runtime");

    channel.apply_config(channel_1080()).await;
    // A boundary task the retired runtime spawned runs only now.
    channel.on_item_boundary_for(retired_generation, "movie-1", 0).await.unwrap();
    assert_eq!(instances.count(), 2, "the stale boundary must not swap the replacement runtime");
    assert_eq!(instances.pipeline(1).stops(), 0, "the replacement runtime keeps playing");
}

#[tokio::test]
async fn restart_generation_fence_rejects_stale_playout_build() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries_old = movie_entries(600);
    let user = target_user();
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
            &facts(&entries_old, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
            &target,
        )
        .await
        .unwrap();
    let generation_before = channel.inner.lock().await.config_generation;

    let gate = TestGate::new();
    channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
    let old_build = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            channel
                .ensure_playout(
                    &storage,
                    &movie_entries(600),
                    &Arc::new(video_infos(&movie_entries(600))),
                    true,
                    channel.config_generation_snapshot().await,
                    &[],
                )
                .await
        })
    };
    gate.wait_entered().await;

    let entries_new =
        vec![fake_entry("new-1", "/media/new-1.mp4", 600_000), fake_entry("new-2", "/media/new-2.mp4", 600_000)];
    channel
        .restart(
            &storage,
            &entries_new,
            &Arc::new(video_infos(&entries_new)),
            TranscodeLimiter::new(4),
            channel.config_generation_snapshot().await,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(instances.count(), 2);

    gate.open();
    bounded(old_build).await.unwrap();

    assert_eq!(
        channel.inner.lock().await.config_generation,
        generation_before + 1,
        "restart bumps the generation once"
    );
    assert_eq!(
        guide_titles(&channel, &storage, &entries_new, 2).await,
        ["movie-0", "new-1"],
        "the restart keeps the item on air and plays the new catalog, unoverwritten by the stale build"
    );
}

#[tokio::test]
async fn restart_fenced_out_during_ensure_does_not_swap_the_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = movie_entries(3);
    let user = target_user();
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
    let runtime_before = channel.current_runtime().await.expect("watch installed a runtime");
    let count_before = instances.count();
    let generation_before = channel.inner.lock().await.config_generation;
    let runtime_generation_before = channel.inner.lock().await.runtime_generation;

    let gate = TestGate::new();
    channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
    let restart_a = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            channel
                .restart(
                    &storage,
                    &movie_entries(600),
                    &Arc::new(video_infos(&movie_entries(600))),
                    TranscodeLimiter::new(4),
                    generation_before,
                    &[],
                )
                .await
        })
    };
    gate.wait_entered().await;

    // A config change lands while restart A builds its
    // playout: it bumps the generation and waits for the
    // next boundary to apply.
    channel.apply_config(channel_1080()).await;
    gate.open();
    let result = bounded(restart_a).await.expect("restart task joins");
    assert!(result.is_ok(), "a fenced-out restart reports success without acting: {result:?}");

    assert_eq!(instances.count(), count_before, "the fenced restart must not build a runtime");
    let runtime_after = channel.current_runtime().await.expect("runtime stays installed");
    assert!(Arc::ptr_eq(&runtime_after, &runtime_before), "the fenced restart keeps the current runtime");
    let inner = channel.inner.lock().await;
    assert!(inner.pending_rebuild, "the config change stays pending for the next boundary");
    assert_eq!(inner.runtime_generation, runtime_generation_before, "no runtime swap happened");
    assert_eq!(inner.config_generation, generation_before + 2, "only the restart bump and the config bump landed");
}

#[tokio::test]
async fn boundary_uses_storage_dir_noted_while_waiting_for_the_gate() {
    let temp = tempfile::tempdir().expect("tempdir");
    let old_root = temp.path().join("old-root");
    let new_root = temp.path().join("new-root");
    tokio::fs::create_dir_all(&old_root).await.unwrap();
    tokio::fs::create_dir_all(&new_root).await.unwrap();
    let old_storage = old_root.to_string_lossy().into_owned();
    let new_storage = new_root.to_string_lossy().into_owned();
    let channel =
        Arc::new(TvChannel::new("test-tv::Prime".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new()));
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let (runtime0, _candidate, _offset, _start_utc) = channel
        .ensure_runtime(&TvWatchFacts {
            config_generation: 0,
            directories: Vec::new(),
            entries: &entries,
            videos: Arc::new(video_infos(&entries)),
            limiter: TranscodeLimiter::new(4),
            storage_dir: &old_storage,
            session_token: "viewer-s1",
            viewer_ttl: Duration::from_secs(60),
            wait: Duration::ZERO,
        })
        .await
        .unwrap();
    assert!(runtime0.origin().dir().starts_with(&old_root), "dir={:?}", runtime0.origin().dir());

    channel.apply_config(channel_1080()).await;
    let gate = channel.handoff_gate.lock().await;
    let boundary = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!boundary.is_finished(), "the boundary waits for the handoff gate");
    channel.note_storage_dir(&new_storage).await;
    drop(gate);
    bounded(boundary).await.unwrap().unwrap();

    let runtime1 = channel.current_runtime().await.expect("boundary installed a fresh runtime");
    assert!(
        runtime1.origin().dir().starts_with(&new_root),
        "the fresh runtime must build under the noted root: dir={:?}",
        runtime1.origin().dir()
    );
    assert!(!channel.inner.lock().await.pending_rebuild);
}

#[tokio::test]
async fn cancelled_restart_keeps_handoff_gate_until_handoff_completes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_stop_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let user = target_user();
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

    let task = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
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
        })
    };
    gate.wait_entered().await;
    task.abort();
    let _ = bounded(task).await;
    assert!(
        channel.handoff_gate.try_lock().is_err(),
        "the handoff gate stays held by the detached handoff after the caller is cancelled"
    );
    gate.open();
    for _ in 0..200 {
        if instances.pipeline(0).stops() == 1 && instances.pipeline(1).starts() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(instances.pipeline(0).stops(), 1);
    assert_eq!(instances.pipeline(1).starts(), 1);
    assert!(channel.handoff_gate.try_lock().is_ok(), "the gate frees once the detached handoff completes");
}

#[tokio::test]
async fn restart_reports_unavailable_when_detached_handoff_panics() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let user = target_user();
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
    instances.set_pipeline_panic_on_start(true);

    let result = channel
        .restart(
            &storage,
            &entries,
            &Arc::new(video_infos(&entries)),
            TranscodeLimiter::new(4),
            channel.config_generation_snapshot().await,
            &[],
        )
        .await;
    assert!(
        matches!(result, Err(TvWatchError::Unavailable(_))),
        "a panicked detached handoff reports unavailable, got {result:?}"
    );
}

#[tokio::test]
async fn status_of_a_stopped_channel_does_not_recreate_its_playout() {
    let temp = tempfile::tempdir().expect("tempdir");
    let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
    let channel = TvChannel::new("test-tv::Prime".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new());
    channel.inner.lock().await.builder = Some(instances.builder());
    let channel = Arc::new(channel);
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    channel.stop(&storage).await;

    let status = channel
        .status_snapshot(
            &storage,
            &entries,
            &Arc::new(video_infos(&entries)),
            now_ms(),
            channel.config_generation_snapshot().await,
            &[],
        )
        .await;
    assert_eq!(status.state, TvChannelRuntimeState::Idle);
    let playout_file = temp.path().join("channels/tv/test-tv%3A%3APrime.json");
    assert!(!playout_file.exists(), "a stopped channel recreates no playout file");

    let guide = channel
        .guide_page(
            &storage,
            &entries,
            &Arc::new(video_infos(&entries)),
            now_ms(),
            2,
            0,
            10,
            channel.config_generation_snapshot().await,
            &[],
        )
        .await;
    assert_eq!(guide.total, 0);
    assert!(!playout_file.exists(), "the guide path recreates no playout file either");
}
