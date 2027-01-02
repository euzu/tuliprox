use super::*;

#[tokio::test(start_paused = true)]
async fn on_demand_stops_after_viewer_expiry_and_idle_grace() {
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
                viewer_ttl: Duration::from_secs(10),
                wait: Duration::from_secs(5),
            },
            &target,
        )
        .await
        .unwrap();
    assert!(instances.supervisor(0).is_running().await);
    assert_eq!(channel.viewer_count().await, 1);
    // Let the expiry timer poll once and register its deadline
    // before the clock moves.
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }

    // The viewer stays silent past the session idle timeout:
    // the subscription drops, the grace clock starts. Poll the
    // timer task instead of counting yields: how many yields a
    // wakeup needs is a scheduler detail.
    tokio::time::advance(Duration::from_secs(10)).await;
    for _ in 0..10_000 {
        if channel.viewer_count().await == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(channel.viewer_count().await, 0, "viewer expired after the idle timeout");
    // Let the unsubscribe land and the idle timer register.
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
    assert!(instances.supervisor(0).is_running().await, "grace keeps the pipeline");

    tokio::time::advance(Duration::from_secs(29)).await;
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert!(instances.supervisor(0).is_running().await, "still inside the idle grace");
    assert_eq!(instances.pipeline(0).stops(), 0);

    tokio::time::advance(Duration::from_secs(1)).await;
    for _ in 0..10_000 {
        if !instances.supervisor(0).is_running().await {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(!instances.supervisor(0).is_running().await, "grace expired: pipeline stopped");
    assert_eq!(instances.pipeline(0).stops(), 1);
}

#[tokio::test(start_paused = true)]
async fn idle_channel_releases_its_schedule_and_resumes_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    channel.inner.lock().await.storage_dir.clone_from(&storage);
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let videos = Arc::new(video_infos(&entries));
    let first = channel.ensure_playout(&storage, &entries, &videos, false, 0, &[]).await.expect("item on air");

    tokio::time::advance(IDLE_RELEASE_AFTER / 2).await;
    channel.release_idle().await;
    assert!(channel.inner.lock().await.playout.is_some(), "still inside the idle time");

    let viewer = TvViewer { last_seen: tokio::time::Instant::now(), hls_joined: true, pending_ts: 0 };
    channel.inner.lock().await.viewers.insert("viewer-s1".to_string(), viewer);
    tokio::time::advance(IDLE_RELEASE_AFTER).await;
    channel.release_idle().await;
    assert!(channel.inner.lock().await.playout.is_some(), "a viewer keeps the schedule");

    channel.inner.lock().await.viewers.clear();
    channel.release_idle().await;
    assert!(channel.inner.lock().await.playout.is_some(), "the idle time starts after the last viewer");
    tokio::time::advance(IDLE_RELEASE_AFTER).await;
    channel.release_idle().await;
    {
        let inner = channel.inner.lock().await;
        assert!(inner.playout.is_none());
        assert!(inner.shared_videos.read().unwrap().is_empty());
        assert_eq!(inner.shared_schedule.read().unwrap().collections.len(), 0);
    }

    let resumed = channel.ensure_playout(&storage, &entries, &videos, false, 0, &[]).await.expect("item on air");
    assert_eq!((&resumed.0, resumed.2), (&first.0, first.2), "the stored playout goes on");
    assert_ne!(channel.inner.lock().await.shared_schedule.read().unwrap().collections.len(), 0);
}

#[tokio::test]
async fn boundary_rebuild_keeps_every_viewer_and_a_leave_does_not_stop_the_rest() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    for token in ["viewer-s1", "viewer-s2"] {
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: token,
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
                    session_token: token,
                    viewer_ttl: Duration::from_secs(60),
                    wait: Duration::from_secs(5),
                },
                &target,
            )
            .await
            .unwrap();
    }
    assert_eq!(instances.supervisor(0).subscriber_count().await, 2);

    channel.apply_config(channel_1080()).await;
    boundary(&channel, "movie-1", 0).await.unwrap();
    assert_eq!(instances.count(), 2, "boundary built one new pipeline");
    assert_eq!(instances.supervisor(1).subscriber_count().await, 2, "both viewers move to the new pipeline");
    assert_eq!(instances.pipeline(1).starts(), 1);

    channel.leave_viewer("viewer-s1").await;
    assert_eq!(instances.supervisor(1).subscriber_count().await, 1);
    assert!(instances.supervisor(1).is_running().await, "one leave keeps the pipeline for the other viewer");
    assert_eq!(instances.pipeline(1).stops(), 0);
}

#[tokio::test]
async fn late_subscribe_on_retired_runtime_moves_to_the_replacement() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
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
    let (retired, candidate_id, offset_ms, _start_utc) = channel.ensure_runtime(&facts).await.unwrap();
    // A boundary handoff retires the runtime between resolve and subscribe.
    channel.apply_config(channel_1080()).await;
    boundary(&channel, &candidate_id, offset_ms).await.unwrap();
    let joined = channel.subscribe_current(&retired, &candidate_id, offset_ms, None).await.unwrap();
    assert!(!Arc::ptr_eq(&joined, &retired), "subscribe lands on the replacement runtime");
    let last = instances.count() - 1;
    assert_eq!(instances.supervisor(last).subscriber_count().await, 1);
}

#[tokio::test]
async fn leave_during_boundary_handoff_does_not_seed_the_new_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_unsubscribe_gate(Arc::clone(&gate));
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
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

    channel.apply_config(channel_1080()).await;
    let leaving = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move { channel.leave_viewer("viewer-s1").await })
    };
    gate.wait_entered().await;
    let boundary = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
    };
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert!(!boundary.is_finished(), "the boundary must wait for the leave unsubscribe");
    assert_eq!(instances.count(), 1, "no fresh runtime while the leave is in flight");

    gate.open();
    bounded(leaving).await.unwrap();
    bounded(boundary).await.unwrap().unwrap();
    assert_eq!(instances.count(), 2);
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
    assert_eq!(instances.supervisor(1).subscriber_count().await, 0, "the fresh runtime inherits no ghost");
    assert_eq!(channel.viewer_count().await, 0);
}

#[tokio::test]
async fn ts_watch_retries_on_the_replacement_runtime_after_a_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_ts_subscribe_gate(Arc::clone(&gate));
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

    let ts_watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    gate.wait_entered().await;
    channel.apply_config(channel_1080()).await;
    bounded(boundary(&channel, "movie-1", 0)).await.unwrap();
    gate.open();

    let listener = bounded(ts_watch).await.unwrap().expect("the TS watch lands on the replacement runtime");
    assert_eq!(instances.ts_pipeline(1).starts(), 1, "the replacement remuxer started for the TS viewer");
    drop(listener);
}

#[tokio::test]
async fn ts_holder_inserted_viewer_flag_merges_across_concurrent_streams() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_ts_subscribe_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

    let first = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    gate.wait_entered().await;
    let second = bounded(channel.watch_ts_on_entries(&facts(
        &entries,
        &storage,
        "viewer-s1",
        Duration::from_secs(60),
        Duration::ZERO,
    )))
    .await
    .unwrap();
    gate.open();
    let first = bounded(first).await.unwrap().unwrap();

    drop(first);
    drop(second);
    for _ in 0..200 {
        if channel.viewer_count().await == 0 && instances.supervisor(0).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.viewer_count().await, 0, "the session that inserted the viewer leaves with its last stream");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
}

#[tokio::test]
async fn cancelled_ts_watch_releases_the_encoder_viewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_ts_subscribe_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();

    let watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    gate.wait_entered().await;
    watch.abort();
    gate.open();
    for _ in 0..200 {
        if channel.viewer_count().await == 0 && instances.supervisor(0).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.viewer_count().await, 0, "a cancelled TS watch leaves no viewer entry");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0, "a cancelled TS watch leaks no subscription");
}

#[tokio::test]
async fn cancelled_ts_watch_at_validation_gate_releases_remuxer_subscription() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    channel.inner.lock().await.ts_validation_gate = Some(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();

    let watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    // Parked after the subscribe succeeded and recorded on
    // the guard, before the handoff-gate validation.
    gate.wait_entered().await;
    watch.abort();
    gate.open();
    for _ in 0..200 {
        if channel.viewer_count().await == 0 && instances.ts_supervisor(0).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        instances.ts_supervisor(0).subscriber_count().await,
        0,
        "a cancel at the validation gate must drop the counted remuxer subscription"
    );
    assert_eq!(channel.viewer_count().await, 0, "a cancelled TS watch leaves no viewer entry");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
}

#[tokio::test]
async fn cancelled_ts_watch_at_release_gate_in_terminal_branch_releases_holder() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let validation_gate = TestGate::new();
    channel.inner.lock().await.ts_validation_gate = Some(Arc::clone(&validation_gate));
    let release_gate = TestGate::new();
    channel.inner.lock().await.ts_release_gate = Some(Arc::clone(&release_gate));
    let storage = temp.path().to_string_lossy().into_owned();

    let watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-term", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    validation_gate.wait_entered().await;
    // Retire the runtime slot so the validation branch ends the
    // join as a terminal failure and releases the TS holder.
    channel.inner.lock().await.runtime = None;
    validation_gate.open();
    release_gate.wait_entered().await;
    watch.abort();
    release_gate.open();
    for _ in 0..200 {
        if channel.inner.lock().await.ts_holders.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        channel.inner.lock().await.ts_holders.len(),
        0,
        "a cancel during the terminal holder release must still release the holder"
    );
    assert_eq!(channel.viewer_count().await, 0, "a cancelled TS watch leaves no viewer entry");
    assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0);
}

#[tokio::test]
async fn cancelled_ts_watch_retry_after_retiring_old_runtime_keeps_other_subscriber() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let validation_gate = TestGate::new();
    channel.inner.lock().await.ts_validation_gate = Some(Arc::clone(&validation_gate));
    let storage = temp.path().to_string_lossy().into_owned();

    let watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(
                    &entries,
                    &storage,
                    "viewer-retry",
                    Duration::from_secs(60),
                    Duration::ZERO,
                ))
                .await
        })
    };
    validation_gate.wait_entered().await;
    // Another subscriber shares the old remuxer: the watch
    // joins (count 2), then a direct subscribe adds one more.
    let _ = instances.ts_supervisor(0).subscribe("movie-1", 0).await;
    assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 2, "watch plus direct subscriber");
    let ts_sub_gate = TestGate::new();
    instances.set_ts_subscribe_gate(Arc::clone(&ts_sub_gate));
    channel.apply_config(channel_1080()).await;
    bounded(boundary(&channel, "movie-1", 0)).await.unwrap();
    validation_gate.open();
    // The mismatch retires the old subscription and retries on
    // the replacement; park inside that retry subscribe.
    ts_sub_gate.wait_entered().await;
    assert_eq!(
        instances.ts_supervisor(0).subscriber_count().await,
        1,
        "retiring the old runtime drops only the watch subscription"
    );
    watch.abort();
    for _ in 0..200 {
        if channel.viewer_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.viewer_count().await, 0, "a cancelled TS watch leaves no viewer entry");
    assert_eq!(
        instances.ts_supervisor(0).subscriber_count().await,
        1,
        "a cancel during the retry subscribe must not unsubscribe the retired runtime again"
    );
    assert_eq!(instances.ts_supervisor(1).subscriber_count().await, 0);
}

#[tokio::test]
async fn ts_attach_after_boundary_uses_replacement_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    channel.inner.lock().await.ts_transfer_gate = Some(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();

    let ts_watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    // Parked after the subscribe validated on runtime 0,
    // before the fan-out reader attaches.
    gate.wait_entered().await;
    channel.apply_config(channel_1080()).await;
    bounded(boundary(&channel, "movie-1", 0)).await.unwrap();
    gate.open();

    let mut listener = bounded(ts_watch).await.unwrap().expect("the TS watch lands on the replacement runtime");
    assert_eq!(instances.ts_pipeline(1).starts(), 1, "the replacement remuxer started for the TS viewer");
    let first = tokio::time::timeout(Duration::from_secs(2), listener.reader.recv()).await;
    assert!(first.is_ok_and(|chunk| chunk.is_ok_and(|chunk| chunk.is_some())), "listener reads from the replacement");
    drop(listener);
}

#[tokio::test]
async fn ts_guard_drop_outside_a_runtime_does_not_panic() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let listener = channel
        .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();
    let joined = std::thread::spawn(move || drop(listener)).join();
    assert!(joined.is_ok(), "dropping the TS guard on a plain thread must not panic");
    // The captured runtime still runs the release: the holder, the
    // viewer and both subscriptions leave.
    for _ in 0..200 {
        let holder_left = !channel.inner.lock().await.ts_holders.contains_key("viewer-s1");
        if holder_left
            && channel.viewer_count().await == 0
            && instances.ts_supervisor(0).subscriber_count().await == 0
            && instances.supervisor(0).subscriber_count().await == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!channel.inner.lock().await.ts_holders.contains_key("viewer-s1"), "TS holder released");
    assert_eq!(channel.viewer_count().await, 0, "viewer released");
    assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0, "remuxer subscription released");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0, "encoder subscription released");
}

#[tokio::test]
async fn ts_join_guard_drop_does_not_unsubscribe_another_viewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let listener = channel
        .watch_ts_on_entries(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();
    assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1);

    drop(TsJoinGuard {
        channel: Arc::downgrade(&channel),
        runtime: None,
        session_token: "viewer-b".to_string(),
        subscribed: false,
        armed: true,
        handle: tokio::runtime::Handle::try_current().ok(),
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        instances.ts_supervisor(0).subscriber_count().await,
        1,
        "a guard whose subscribe never landed must not drop another viewer subscription"
    );
    drop(listener);
}

#[tokio::test]
async fn ts_touch_fails_closed_without_a_session_identity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let mut listener = channel
        .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();
    let addr: std::net::SocketAddr = "127.0.0.1:55171".parse().expect("addr parses");
    listener.guard.session_owner = Some((Arc::clone(&state), "tv-viewer".to_string(), addr, None));
    assert!(!listener.touch().await, "a bound session without identity ends the TS stream");
}

#[tokio::test]
async fn ts_guard_drop_without_identity_keeps_the_newer_session() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let mut user = target_user();
    user.username = "tv-viewer".to_string();
    let addr: std::net::SocketAddr = "127.0.0.1:55171".parse().expect("addr parses");
    state.connection_manager.add_connection(&addr).await;
    state
        .active_users
        .create_user_session(crate::api::model::CreateUserSessionParams {
            user: &user,
            session_token: "viewer-s1",
            virtual_id: 7,
            provider: "provider-a",
            stream_url: "http://provider-1.example/vod/7.ts",
            addr: &addr,
            client_ip: "",
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            connection_kind: Some(crate::api::model::ConnectionKind::Normal),
            socket_bound: true,
        })
        .await;
    assert!(
        state.active_users.session_identity("tv-viewer", "viewer-s1").await.is_some(),
        "the newer session exists before the drop"
    );

    let mut listener = channel
        .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();
    listener.guard.session_owner = Some((Arc::clone(&state), "tv-viewer".to_string(), addr, None));
    drop(listener);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        state.active_users.session_identity("tv-viewer", "viewer-s1").await.is_some(),
        "dropping a guard without identity must not terminate the newer session"
    );
}

#[tokio::test]
async fn expired_ts_viewer_does_not_evict_later_hls_viewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let listener = channel
        .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();
    assert_eq!(channel.viewer_count().await, 1);
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

    {
        let mut inner = channel.inner.lock().await;
        if let Some(viewer) = inner.viewers.get_mut("viewer-s1") {
            viewer.last_seen = tokio::time::Instant::now() - Duration::from_secs(120);
        }
    }
    assert_eq!(
        channel.expire_viewer("viewer-s1", Duration::from_secs(60)).await,
        Some(Duration::from_secs(60)),
        "an open TS holder never expires through the idle check"
    );
    assert_eq!(channel.viewer_count().await, 1, "the open TS holder keeps its viewer entry");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
    let flag = { channel.inner.lock().await.ts_holders.get("viewer-s1").map(|(_, inserted)| *inserted) };
    assert_eq!(flag, Some(true), "expiry leaves the TS inserted-viewer flag standing");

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
    assert_eq!(channel.viewer_count().await, 1);
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

    assert!(!channel.release_ts_holder("viewer-s1", false).await, "closing the paused TS stream keeps the HLS viewer");
    assert_eq!(channel.viewer_count().await, 1, "the live HLS viewer stays joined");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
    drop(listener);
}

#[tokio::test]
async fn open_ts_holder_survives_prune_until_response_drops() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
    let listener = channel
        .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();

    {
        let mut inner = channel.inner.lock().await;
        if let Some(viewer) = inner.viewers.get_mut("viewer-s1") {
            viewer.last_seen = tokio::time::Instant::now() - Duration::from_secs(120);
        }
    }
    channel.prune_viewers(Duration::from_secs(60)).await;
    assert_eq!(channel.viewer_count().await, 1, "pruning keeps the viewer of an open TS holder");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
    let flag = { channel.inner.lock().await.ts_holders.get("viewer-s1").map(|(_, inserted)| *inserted) };
    assert_eq!(flag, Some(true), "pruning leaves the TS inserted-viewer flag standing");
    assert!(channel.release_ts_holder("viewer-s1", false).await, "the last holder release ends the session");
    assert_eq!(channel.viewer_count().await, 0, "the viewer leaves when the response drops");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
    assert_eq!(channel.inner.lock().await.ts_holders.len(), 0, "the TS holder is released");
    drop(listener);
}

#[tokio::test]
async fn hls_leave_under_ts_holder_lets_last_ts_release_remove_viewer() {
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
    assert_eq!(channel.viewer_count().await, 1);
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

    let listener = channel
        .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();
    assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1);

    channel.leave_viewer("viewer-s1").await;
    assert_eq!(channel.viewer_count().await, 1, "the viewer entry stays while the TS stream plays");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

    drop(listener);
    for _ in 0..200 {
        if channel.viewer_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.viewer_count().await, 0, "the last TS release removes the viewer after the HLS leave");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
    assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0);
}

#[tokio::test]
async fn ts_join_cancelled_after_subscribe_releases_remuxer_subscription() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    channel.inner.lock().await.ts_transfer_gate = Some(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let ts_watch = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    gate.wait_entered().await;
    assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1, "the TS subscribe landed");

    ts_watch.abort();
    let _ = bounded(ts_watch).await;

    for _ in 0..200 {
        if instances.ts_supervisor(0).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        instances.ts_supervisor(0).subscriber_count().await,
        0,
        "a cancel after the subscribe unsubscribes the remuxer"
    );
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0, "the encoder subscription is released");
    assert_eq!(channel.viewer_count().await, 0, "the viewer entry is released");
    assert_eq!(channel.inner.lock().await.ts_holders.len(), 0, "the TS holder is released");
}

#[tokio::test]
async fn hls_join_between_ts_join_and_holder_registration_keeps_hls_viewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    channel.inner.lock().await.ts_join_gate = Some(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();

    let ts_watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    gate.wait_entered().await;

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

    gate.open();
    let listener = bounded(ts_watch).await.unwrap().unwrap();
    drop(listener);
    for _ in 0..200 {
        let holders_empty = channel.inner.lock().await.ts_holders.is_empty();
        if holders_empty {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.inner.lock().await.ts_holders.len(), 0, "the TS holder released");
    assert_eq!(channel.viewer_count().await, 1, "the live HLS viewer survives the TS drop");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
}

#[tokio::test]
async fn ts_holder_release_racing_hls_join_keeps_hls_viewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    channel.inner.lock().await.ts_release_gate = Some(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

    let listener = channel
        .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
        .await
        .unwrap();
    drop(listener);
    gate.wait_entered().await;

    // An HLS poll joins the same session while the TS release is parked
    // between its holder decision and the viewer removal.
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

    gate.open();
    // Settle: a wrongful leave unsubscribes the encoder supervisor.
    for _ in 0..200 {
        if instances.supervisor(0).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.inner.lock().await.ts_holders.len(), 0, "the TS holder released");
    assert_eq!(channel.viewer_count().await, 1, "the HLS viewer that joined during the release survives");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1, "the HLS subscription survives");
}

#[tokio::test]
async fn ts_subscribe_on_retired_runtime_retries_on_the_replacement() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let ts_join_gate = TestGate::new();
    channel.inner.lock().await.ts_join_gate = Some(Arc::clone(&ts_join_gate));
    let stop_gate = TestGate::new();
    instances.set_stop_gate(Arc::clone(&stop_gate));
    let ts_sub_gate = TestGate::new();
    instances.set_ts_subscribe_gate(Arc::clone(&ts_sub_gate));
    let storage = temp.path().to_string_lossy().into_owned();

    let ts_watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
                .await
        })
    };
    ts_join_gate.wait_entered().await;

    // The boundary handoff swaps the runtime and parks while the old
    // runtime stops, holding the handoff gate.
    channel.inner.lock().await.pending_rebuild = true;
    let boundary_task = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
    };
    stop_gate.wait_entered().await;

    ts_join_gate.open();
    for _ in 0..50 {
        if ts_sub_gate.entered() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ts_sub_gate.entered(), "the TS subscribe runs while the handoff stop is parked");

    stop_gate.open();
    ts_sub_gate.open();
    bounded(boundary_task).await.expect("boundary task").expect("boundary handoff");
    let listener = bounded(ts_watch).await.expect("ts watch").expect("ts listener");
    let current = channel.current_runtime().await.expect("current runtime");
    assert!(Arc::ptr_eq(&listener.guard.runtime, &current), "TS listener lands on the replacement runtime");
    assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0, "the retired runtime keeps no TS subscriber");
    assert_eq!(instances.ts_supervisor(1).subscriber_count().await, 1, "the replacement carries the TS subscriber");
    assert_eq!(instances.ts_pipeline(1).starts(), 1, "the replacement remuxer started for the TS viewer");
}

#[tokio::test(start_paused = true)]
async fn ts_startup_keeps_encoder_subscription_past_viewer_ttl() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    instances.set_ts_subscribe_gate(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();

    let ts_watch = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(10), Duration::ZERO))
                .await
        })
    };
    gate.wait_entered().await;

    // Startup outlasts the viewer TTL: the pending join still owns
    // the encoder subscription.
    tokio::time::sleep(Duration::from_secs(11)).await;
    tokio::task::yield_now().await;
    assert_eq!(channel.viewer_count().await, 1, "pending TS startup is not expired");
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

    gate.open();
    let listener = bounded(ts_watch).await.expect("ts watch").expect("ts listener");
    drop(listener);
    for _ in 0..100 {
        if channel.viewer_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(channel.viewer_count().await, 0, "the dropped listener releases the viewer");
}
