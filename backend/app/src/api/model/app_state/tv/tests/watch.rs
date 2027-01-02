use super::*;

#[tokio::test]
async fn three_viewers_share_one_start_and_subscribe_once_each() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 3).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

    for token in ["viewer-s1", "viewer-s2", "viewer-s3"] {
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: token,
        };
        let text = channel
            .watch_on_entries(
                &state,
                &TvWatchFacts {
                    config_generation: 0,
                    directories: Vec::new(),
                    entries: &entries,
                    videos: Arc::new(video_infos(&entries)),
                    limiter: TranscodeLimiter::new(4),
                    storage_dir: &storage,
                    session_token: token,
                    viewer_ttl: Duration::from_secs(60),
                    wait: Duration::from_secs(5),
                },
                &target,
            )
            .await
            .unwrap();
        assert!(text.contains("#EXTINF:4.000,"), "{text}");
        assert!(text.contains("/hls/tv-viewer/tv-pass/1/7/42/"), "segment URIs carry route auth: {text}");
        assert!(!text.lines().any(|line| line == "seg-000000.ts"), "plain names rewritten: {text}");
        let segment_token = text
            .lines()
            .find(|line| line.contains("/hls/"))
            .and_then(|line| line.rsplit('/').next())
            .expect("segment token present");
        let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            segment_token,
        )
        .expect("segment token decodes");
        assert_eq!(decoded.session_token.as_deref(), Some(token));
        assert!(
            decoded.url.starts_with("tvchannel://test-tv::Prime/r") && decoded.url.ends_with("-seg-000000.ts"),
            "segment URL is bound to its encoder run: {}",
            decoded.url
        );
    }
    assert_eq!(instances.pipeline(0).starts(), 1, "one pipeline start for three viewers");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 3);
    assert_eq!(channel.viewer_count().await, 3);

    // A playlist poll of a known session joins nothing new.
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
            &TvWatchFacts {
                config_generation: 0,
                directories: Vec::new(),
                entries: &entries,
                videos: Arc::new(video_infos(&entries)),
                limiter: TranscodeLimiter::new(4),
                storage_dir: &storage,
                session_token: "viewer-s1",
                viewer_ttl: Duration::from_secs(60),
                wait: Duration::from_secs(5),
            },
            &target,
        )
        .await
        .unwrap();
    assert_eq!(instances.pipeline(0).starts(), 1);
    assert_eq!(instances.supervisor(0).subscriber_count().await, 3, "poll counts once per session");

    // The playout persists below channels/tv/.
    let playout_file = temp.path().join("channels/tv/test-tv%3A%3APrime.json");
    assert!(playout_file.is_file(), "playout persisted at {}", playout_file.display());
    let loaded = TvPlayout::load(&temp.path().join("channels/tv"), "test-tv%3A%3APrime.json").await.unwrap();
    assert!(loaded.is_some(), "persisted playout parses");
}

#[tokio::test]
async fn empty_collection_keeps_channel_on_air_with_slate() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
    let target = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-s1",
    };
    let text = channel
        .watch_on_entries(
            &state,
            &TvWatchFacts {
                config_generation: 0,
                directories: Vec::new(),
                entries: &[],
                videos: Arc::new(video_infos(&[])),
                limiter: TranscodeLimiter::new(4),
                storage_dir: &storage,
                session_token: "viewer-s1",
                viewer_ttl: Duration::from_secs(60),
                wait: Duration::from_secs(5),
            },
            &target,
        )
        .await
        .unwrap();
    assert!(text.contains("#EXTINF:4.000,"), "slate segments answer: {text}");
    assert_eq!(instances.pipeline(0).starts(), 1);
}

#[tokio::test]
async fn saturated_limiter_and_saturated_pipeline_refuse_without_start() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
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
    let err = channel
        .watch_on_entries(
            &state,
            &TvWatchFacts {
                config_generation: 0,
                directories: Vec::new(),
                entries: &entries,
                videos: Arc::new(video_infos(&entries)),
                limiter: TranscodeLimiter::new(0),
                storage_dir: &storage,
                session_token: "viewer-s1",
                viewer_ttl: Duration::from_secs(60),
                wait: Duration::from_secs(5),
            },
            &target,
        )
        .await
        .unwrap_err();
    assert_eq!(err, TvWatchError::Saturated);
    assert_eq!(err.retry_after_secs(), 5);
    assert_eq!(instances.pipeline(0).starts(), 0, "saturated limiter starts nothing");

    // A pipeline start that reports saturation maps the same way.
    let origin = Arc::new(HlsOrigin::new(temp.path().join("saturated-origin"), 6, 3, 6));
    let pipeline = FakeTvPipeline::saturating(origin);
    let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), tuliprox_channels::SupervisorConfig::default());
    let ts_pipeline = FakeTvTsPipeline::new(0);
    let ts_supervisor = ChannelSupervisor::new(Arc::clone(&ts_pipeline), TvChannel::ts_supervisor_config());
    let runtime: Arc<dyn TvRuntime> = Arc::new(FakeRuntime {
        supervisor,
        pipeline: Arc::clone(&pipeline),
        ts_supervisor,
        ts_pipeline,
        encoder_subscribe_gate: None,
        unsubscribe_gate: None,
        stop_gate: None,
        ts_subscribe_gate: None,
        panic_on_stop: std::sync::atomic::AtomicBool::new(false),
    });
    let saturated_channel =
        TvChannel::new("test-tv::Full".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new());
    saturated_channel.inner.lock().await.builder =
        Some(Arc::new(move |_channel, _playout, _limiter| Arc::clone(&runtime)));
    let saturated_channel = Arc::new(saturated_channel);
    let err = saturated_channel
        .watch_on_entries(
            &state,
            &TvWatchFacts {
                config_generation: 0,
                directories: Vec::new(),
                entries: &entries,
                videos: Arc::new(video_infos(&entries)),
                limiter: TranscodeLimiter::new(4),
                storage_dir: &storage,
                session_token: "viewer-s1",
                viewer_ttl: Duration::from_secs(60),
                wait: Duration::from_secs(5),
            },
            &target,
        )
        .await
        .unwrap_err();
    assert_eq!(err, TvWatchError::Saturated);
    assert_eq!(pipeline.starts(), 1, "the saturated start was attempted once");
}

#[tokio::test]
async fn segment_wait_timeout_is_bounded() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 0).await;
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
    let err = channel
        .watch_on_entries(
            &state,
            &TvWatchFacts {
                config_generation: 0,
                directories: Vec::new(),
                entries: &entries,
                videos: Arc::new(video_infos(&entries)),
                limiter: TranscodeLimiter::new(4),
                storage_dir: &storage,
                session_token: "viewer-s1",
                viewer_ttl: Duration::from_secs(60),
                wait: Duration::from_millis(300),
            },
            &target,
        )
        .await
        .unwrap_err();
    assert_eq!(err, TvWatchError::Timeout);
    assert_eq!(err.retry_after_secs(), 5);
    assert_eq!(instances.pipeline(0).starts(), 1, "pipeline started, segments never arrived");
}

#[tokio::test]
async fn cancelled_playlist_wait_releases_fresh_viewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 0).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let watch = {
        let channel = Arc::clone(&channel);
        let state = Arc::clone(&state);
        let storage = storage.clone();
        tokio::spawn(async move {
            let user = target_user();
            let target = TvPlaylistTarget {
                base_url: "http://127.0.0.1:8080",
                user: &user,
                target_id: 1,
                input_id: 7,
                virtual_id: 42,
                session_token: "viewer-s1",
            };
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_on_entries(
                    &state,
                    &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(60)),
                    &target,
                )
                .await
        })
    };
    // The fresh viewer joined and waits for records that
    // never land (seed 0): parked in the startup wait.
    for _ in 0..200 {
        if channel.viewer_count().await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.viewer_count().await, 1, "the fresh viewer joined before the wait");
    watch.abort();
    for _ in 0..200 {
        if channel.viewer_count().await == 0 && instances.supervisor(0).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.viewer_count().await, 0, "a cancelled playlist wait releases the fresh viewer at once");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
}

#[tokio::test]
async fn starting_runtime_is_not_replaced_by_a_concurrent_watch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_pipeline_start_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();

    let watch_a = {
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
                session_token: "viewer-a",
            };
            channel
                .watch_on_entries(
                    &state,
                    &facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)),
                    &target,
                )
                .await
        })
    };
    gate.wait_entered().await;
    channel.apply_config(channel_1080()).await;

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
    assert_eq!(instances.count(), 1, "a starting runtime is active and must not be replaced");

    gate.open();
    bounded(watch_a).await.unwrap().unwrap();
    bounded(watch_b).await.unwrap().unwrap();
    assert_eq!(instances.count(), 1);
    assert_eq!(instances.pipeline(0).starts(), 1, "both viewers share the single start");
    assert_eq!(instances.pipeline(0).stops(), 0, "the starting pipeline is never stopped underneath");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 2);
    assert_eq!(channel.viewer_count().await, 2);
}

#[tokio::test(start_paused = true)]
async fn existing_viewer_restarts_crashed_pipeline_on_poll_and_on_restart() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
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
    let watch_facts = || facts(&entries, &storage, "viewer-s1", Duration::from_secs(3600), Duration::from_secs(5));
    channel.watch_on_entries(&state, &watch_facts(), &target).await.unwrap();
    assert_eq!(instances.pipeline(0).starts(), 1);

    instances.supervisor(0).report_failure().await;
    tokio::time::advance(Duration::from_secs(2)).await;
    channel.watch_on_entries(&state, &watch_facts(), &target).await.unwrap();
    assert_eq!(instances.pipeline(0).starts(), 2, "a poll of a connected viewer restarts the crashed encoder");

    instances.supervisor(0).report_failure().await;
    tokio::time::advance(Duration::from_secs(2)).await;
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
    assert_eq!(instances.count(), 2, "admin restart builds a fresh runtime");
    assert_eq!(instances.pipeline(1).starts(), 1, "admin restart starts it for the surviving viewer");
    assert_eq!(instances.supervisor(1).subscriber_count().await, 1);
}

#[tokio::test]
async fn existing_viewer_restart_waits_for_the_boundary_handoff() {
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
    instances.supervisor(0).report_failure().await;

    channel.apply_config(channel_1080()).await;
    let boundary = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
    };
    gate.wait_entered().await;
    assert_eq!(instances.count(), 2, "the boundary installed the fresh runtime");

    let current = channel.current_runtime().await.expect("fresh runtime installed");
    let joining = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move {
            channel.join_viewer(&current, "viewer-s1", "movie-1", 0, None, Duration::from_secs(60), false).await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        instances.pipeline(1).starts(),
        0,
        "the existing viewer must not start the fresh runtime while the old stop runs"
    );
    assert!(!joining.is_finished(), "the existing viewer waits out the handoff");

    gate.open();
    bounded(boundary).await.unwrap().unwrap();
    bounded(joining).await.unwrap().unwrap();
    assert_eq!(instances.pipeline(1).starts(), 1, "the fresh runtime starts once after the handoff");
}

#[tokio::test]
async fn ensure_runtime_seeds_fresh_runtime_with_old_subscriber_count() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

    let (old_runtime, _candidate, _offset, _start_utc) = channel
        .ensure_runtime(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(instances.count(), 1);
    // Viewer A subscribed on the old runtime but its join future was
    // cancelled before the viewer entry landed in the channel map.
    instances.supervisor(0).seed_subscribers(1).await;
    assert_eq!(channel.viewer_count().await, 0);

    channel.apply_config(channel_1080()).await;
    let (fresh, candidate, offset, _start_utc) = channel
        .ensure_runtime(&facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(instances.count(), 2);
    assert_eq!(
        instances.supervisor(1).subscriber_count().await,
        1,
        "the fresh runtime inherits the in-flight viewer from the old runtime"
    );

    drop(JoinGuard {
        channel: Arc::downgrade(&channel),
        runtime: Arc::clone(&old_runtime),
        armed: true,
        handle: tokio::runtime::Handle::try_current().ok(),
    });
    for _ in 0..200 {
        if instances.supervisor(1).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(instances.supervisor(1).subscriber_count().await, 0, "the cancelled join releases its count");

    channel.subscribe_current(&fresh, &candidate, offset, None).await.unwrap();
    assert_eq!(instances.supervisor(1).subscriber_count().await, 1, "viewer B keeps the channel on air");
    assert_eq!(instances.pipeline(1).starts(), 1);
}

#[tokio::test]
async fn aborted_ensure_runtime_still_stops_replaced_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_stop_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

    channel
        .ensure_runtime(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(instances.count(), 1);
    channel.apply_config(channel_1080()).await;

    let task = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .ensure_runtime(&facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5)))
                .await
        })
    };
    gate.wait_entered().await;
    assert_eq!(instances.count(), 2, "the replacement runtime is exposed before the old one stops");
    task.abort();
    gate.open();

    let mut stopped = false;
    for _ in 0..200 {
        match instances.ts_supervisor(0).subscribe("movie-1", 0).await {
            Err(SupervisorError::Stopped) => {
                stopped = true;
                break;
            }
            Ok(()) => {
                instances.ts_supervisor(0).unsubscribe().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    assert!(stopped, "the replaced runtime stops even when the watch is cancelled");
}

#[tokio::test]
async fn cancelled_ensure_runtime_keeps_handoff_gate_until_old_runtime_stops() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_stop_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

    channel
        .ensure_runtime(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)))
        .await
        .unwrap();
    channel.apply_config(channel_1080()).await;

    let task = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .ensure_runtime(&facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5)))
                .await
        })
    };
    gate.wait_entered().await;
    task.abort();
    let _ = bounded(task).await;
    assert!(
        channel.handoff_gate.try_lock().is_err(),
        "the handoff gate stays held by the detached stop after the caller is cancelled"
    );
    gate.open();
    for _ in 0..200 {
        if channel.handoff_gate.try_lock().is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(channel.handoff_gate.try_lock().is_ok(), "the gate frees once the detached stop completes");
    assert!(
        matches!(instances.ts_supervisor(0).subscribe("movie-1", 0).await, Err(SupervisorError::Stopped)),
        "the replaced runtime is stopped"
    );
}

#[tokio::test]
async fn ensure_runtime_reports_unavailable_when_detached_stop_panics() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

    channel
        .ensure_runtime(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)))
        .await
        .unwrap();
    channel.apply_config(channel_1080()).await;
    instances.runtime(0).set_panic_on_stop(true);

    let generation = channel.inner.lock().await.config_generation;
    let mut watch_facts = facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5));
    watch_facts.config_generation = generation;
    let result = channel.ensure_runtime(&watch_facts).await;
    assert!(matches!(result, Err(TvWatchError::Unavailable(_))), "a panicked detached stop reports unavailable");
}

#[tokio::test]
async fn watch_uses_published_storage_root_until_sync_publishes_new_one() {
    let temp_a = tempfile::tempdir().expect("tempdir");
    let temp_b = tempfile::tempdir().expect("tempdir");
    let stale_dir_b = temp_b.path().join("channels").join("tv").join("StaleChannel");
    std::fs::create_dir_all(&stale_dir_b).expect("stale dir creates");
    std::fs::write(stale_dir_b.join("segment.ts"), b"stale").expect("stale segment writes");

    let state = test_state(temp_a.path());
    state.app_config.sources.store(sources_with(flood_channel()));
    state.tv.sync(&state).await;
    let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
    let instances = FakeTvInstances::new(temp_a.path().join("fake-origin"), 2);
    channel.inner.lock().await.builder = Some(instances.builder());
    let root_a = temp_a.path().to_string_lossy().into_owned();
    let root_b = temp_b.path().to_string_lossy().into_owned();

    // The config points at the new root, but sync has not published it:
    // watches keep placing writers below the published root.
    let config_b = Config {
        storage_dir: root_b.clone(),
        backup_dir: Some(temp_b.path().join("backup").to_string_lossy().into_owned()),
        ..Config::default()
    };
    state.app_config.config.store(Arc::new(config_b));
    let user = target_user();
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
    assert_eq!(channel.inner.lock().await.storage_dir, root_a, "pre-sync watches keep the published root");
    assert!(stale_dir_b.exists(), "no cleanup runs before publish");

    state.tv.sync(&state).await;
    assert!(!stale_dir_b.exists(), "sync cleans the new root before publishing it");
    let target = TvPlaylistTarget { session_token: "viewer-s2", ..target };
    state
        .tv
        .watch(&state, "test-tv::Prime", "viewer-s2", Duration::from_secs(60), Duration::from_secs(5), &target)
        .await
        .unwrap();
    assert_eq!(channel.inner.lock().await.storage_dir, root_b, "published watches use the new root");
}

#[tokio::test]
async fn watch_uses_storage_dir_noted_while_waiting_for_the_gate() {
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
        .ensure_runtime(&facts(&entries, &old_storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();
    assert!(runtime0.origin().dir().starts_with(&old_root), "dir={:?}", runtime0.origin().dir());

    // The watch snapshots the old root, then waits for the
    // handoff gate. A root-only reload landing in between
    // must govern the rebuild, not the stale snapshot.
    let gate = channel.handoff_gate.lock().await;
    let watch = {
        let channel = Arc::clone(&channel);
        let old_storage = old_storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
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
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!watch.is_finished(), "the watch waits for the handoff gate");
    channel.note_storage_dir(&new_storage).await;
    drop(gate);

    let (runtime1, _candidate, _offset, _start_utc) = bounded(watch).await.unwrap().unwrap();
    assert!(
        runtime1.origin().dir().starts_with(&new_root),
        "the rebuild must build under the noted root: dir={:?}",
        runtime1.origin().dir()
    );
    assert_eq!(
        channel.inner.lock().await.storage_dir,
        new_storage,
        "the stale snapshot must not overwrite the noted root"
    );
}

#[tokio::test]
async fn stale_watch_after_restart_cannot_overwrite_shared_videos() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let old_entries = vec![fake_entry("movie-old", "/media/movie-old.mp4", 3_600_000)];
    let new_entries = vec![fake_entry("movie-new", "/media/movie-new.mp4", 3_600_000)];
    // Snapshot taken before the catalog fetch of a watch that
    // reads the old catalog.
    let stale_generation = channel.config_generation_snapshot().await;

    let generation = channel.config_generation_snapshot().await;
    channel
        .restart(
            &storage,
            &new_entries,
            &Arc::new(video_infos(&new_entries)),
            TranscodeLimiter::new(4),
            generation,
            &[],
        )
        .await
        .unwrap();
    channel.apply_config(channel_1080()).await;

    let position = channel
        .ensure_playout(&storage, &old_entries, &Arc::new(video_infos(&old_entries)), true, stale_generation, &[])
        .await;
    assert_eq!(position.map(|(candidate, _, _)| candidate), Some("movie-new".to_string()));
    let inner = channel.inner.lock().await;
    let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut keys: Vec<&str> = videos.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["movie-new"], "the stale watch must not overwrite the shared videos");
    assert!(inner.pending_playout, "the stale watch must not consume the pending edit");
}
