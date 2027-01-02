use super::*;

#[tokio::test]
async fn on_item_boundary_extends_short_playout_horizon_past_48h() {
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
                viewer_ttl: Duration::from_secs(60),
                wait: Duration::from_secs(5),
            },
            &target,
        )
        .await
        .unwrap();
    assert_eq!(instances.pipeline(0).starts(), 1);

    // Shrink the playout horizon so less than HORIZON_REBUILD_THRESHOLD_MS remains.
    let now = now_ms();
    {
        let mut inner = channel.inner.lock().await;
        let mut enumerators = [tuliprox_channels::AnyEnumerator::chronological()];
        let mut filler = tuliprox_channels::AnyEnumerator::chronological();
        let short = TvPlayout::build(
            &[tuliprox_channels::TvScheduleSpec::dynamic(tuliprox_channels::TvMode::Flood)],
            &[vec![TvCandidate::new(
                "movie-1",
                600_000,
                TvEpgInfo { title: "movie-1".into(), desc: None, icon: None },
            )]],
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            now.saturating_sub(60_000),
            600_000,
        );
        inner.playout = Some(Arc::new(std::sync::Mutex::new(short)));
    }

    boundary(&channel, "movie-1", 0).await.unwrap();
    let end = {
        let inner = channel.inner.lock().await;
        inner
            .playout
            .as_ref()
            .and_then(|playout| playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).horizon_end_ms())
            .unwrap()
    };
    assert!(
        end >= now + HORIZON_REBUILD_THRESHOLD_MS,
        "horizon must extend past HORIZON_REBUILD_THRESHOLD_MS at item boundary: end={end} now={now}"
    );
}

#[tokio::test]
async fn cold_start_keeps_persisted_items_after_the_current_one() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
    let entries = movie_entries(300);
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
    let before = guide_titles(&channel, &storage, &entries, 3).await;
    assert_eq!(before.len(), 3, "the guide shows the current item and the next two");
    assert_eq!(before[0], "movie-0", "the first build starts at the pool head");

    // A fresh channel over the same storage loads the persisted playout.
    let cold = TvChannel::new("test-tv::Prime".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new());
    cold.inner.lock().await.builder = Some(instances.builder());
    let cold = Arc::new(cold);
    let target2 = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-s2",
    };
    cold.watch_on_entries(
        &state,
        &facts(&entries, &storage, "viewer-s2", Duration::from_secs(60), Duration::from_secs(5)),
        &target2,
    )
    .await
    .unwrap();
    assert_eq!(
        guide_titles(&cold, &storage, &entries, 3).await,
        before,
        "a cold start resumes the persisted items instead of rebuilding past them"
    );
}

#[tokio::test]
async fn pending_rebuild_does_not_rebuild_the_playout_on_every_poll() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let user = target_user();
    let entries = movie_entries(1000);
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

    channel.apply_config(channel_1080()).await;
    channel
        .watch_on_entries(
            &state,
            &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
            &target,
        )
        .await
        .unwrap();
    let after_first_poll = guide_titles(&channel, &storage, &entries, 2).await;
    channel
        .watch_on_entries(
            &state,
            &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
            &target,
        )
        .await
        .unwrap();
    assert_eq!(
        guide_titles(&channel, &storage, &entries, 2).await,
        after_first_poll,
        "only the first poll after the edit rebuilds; later polls keep the playout"
    );
}

#[tokio::test]
async fn stale_ensure_playout_cannot_overwrite_the_newer_generation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let gate = TestGate::new();
    channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = movie_entries(600);

    let stale = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            channel
                .ensure_playout(
                    &storage,
                    &movie_entries(600),
                    &Arc::new(video_infos(&movie_entries(600))),
                    false,
                    channel.config_generation_snapshot().await,
                    &[],
                )
                .await
        })
    };
    gate.wait_entered().await;

    let mut edited = flood_channel();
    edited.schedule[0].mode = TvMode::Multiple(3);
    channel.apply_config(edited.clone()).await;
    let position = channel
        .ensure_playout(
            &storage,
            &entries,
            &Arc::new(video_infos(&entries)),
            true,
            channel.config_generation_snapshot().await,
            &[],
        )
        .await;
    assert!(position.is_some(), "the newer build installs its playout");

    gate.open();
    bounded(stale).await.unwrap();

    let inner = channel.inner.lock().await;
    let facts = inner.shared_schedule.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    assert_eq!(facts.specs, tv_schedule_specs(&edited), "the stale build must not overwrite the newer schedule facts");
    let playout = inner.playout.as_ref().expect("playout installed");
    let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (item, _) = guard.item_at(now_ms()).expect("the newer playout covers now");
    assert_eq!(item.candidate_id, "movie-0", "the newer playout stays installed");
}

#[tokio::test]
async fn ensure_playout_rejects_directories_mismatch_at_current_generation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries = movie_entries(600);
    channel.inner.lock().await.directories = vec!["/media/a".to_string()];
    let generation = channel.config_generation_snapshot().await;

    let rejected = channel
        .ensure_playout(
            &storage,
            &entries,
            &Arc::new(video_infos(&entries)),
            true,
            generation,
            &["/media/b".to_string()],
        )
        .await;
    assert_eq!(rejected, None, "a build over a stale selection installs nothing");
    {
        let inner = channel.inner.lock().await;
        assert!(inner.playout.is_none(), "the stale build must not install a playout");
        let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(videos.is_empty(), "the stale build must not publish its catalog");
    }
    let accepted = channel
        .ensure_playout(
            &storage,
            &entries,
            &Arc::new(video_infos(&entries)),
            true,
            generation,
            &["/media/a".to_string()],
        )
        .await;
    assert!(accepted.is_some(), "a build over the recorded selection installs");
}

#[tokio::test]
async fn refresh_schedule_facts_rejects_a_selection_the_channel_does_not_record() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    channel.set_app_state(Arc::downgrade(&state));
    channel.inner.lock().await.directories = vec!["/media/a".to_string()];
    state.app_config.sources.store(sources_with_dirs(&["/media/b"]));
    let entries = Arc::new(vec![fake_entry("movie-b", "/media/b/movie.mp4", 3_600_000)]);
    state.tv.catalogs.lock().await.insert(
        ("test-tv".to_string(), vec!["/media/b".to_string()]),
        (tokio::time::Instant::now(), Arc::clone(&entries), Arc::new(video_infos(&entries))),
    );

    channel.refresh_schedule_facts().await;
    {
        let inner = channel.inner.lock().await;
        let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(videos.is_empty(), "a catalog over /media/b must not install while the channel records /media/a");
    }

    channel.inner.lock().await.directories = vec!["/media/b".to_string()];
    channel.refresh_schedule_facts().await;
    let inner = channel.inner.lock().await;
    let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(videos.len(), 1, "the recorded selection installs its catalog");
    assert!(videos.contains_key("movie-b"), "the recorded selection installs its catalog");
}

#[tokio::test]
async fn cancelled_ensure_runtime_keeps_pending_playout_edit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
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

    let gate = TestGate::new();
    channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
    let mut edited = flood_channel();
    edited.schedule[0].mode = TvMode::Multiple(3);
    channel.apply_config(edited).await;
    assert!(channel.inner.lock().await.pending_playout);

    let task = {
        let channel = Arc::clone(&channel);
        let storage = storage.clone();
        tokio::spawn(async move {
            let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
            channel
                .ensure_runtime(
                    &facts_at(
                        &channel,
                        &entries,
                        &storage,
                        "viewer-s1",
                        Duration::from_secs(60),
                        Duration::from_secs(5),
                    )
                    .await,
                )
                .await
        })
    };
    gate.wait_entered().await;
    task.abort();
    assert!(bounded(task).await.is_err(), "the watch was cancelled inside the playout build");
    assert!(channel.inner.lock().await.pending_playout, "a cancelled build must keep the schedule edit pending");

    gate.open();
    channel
        .ensure_runtime(
            &facts_at(&channel, &entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)).await,
        )
        .await
        .unwrap();
    assert!(!channel.inner.lock().await.pending_playout, "the next watch applies the kept edit");
}

#[tokio::test]
async fn restart_keeps_playout_edit_landing_during_its_build() {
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

    let gate = TestGate::new();
    channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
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
    let mut edited = flood_channel();
    edited.schedule[0].mode = TvMode::Multiple(3);
    channel.apply_config(edited).await;
    gate.open();
    bounded(task).await.unwrap().unwrap();

    assert_eq!(instances.count(), 1, "the config edit fenced the restart out of the runtime swap");
    assert!(channel.inner.lock().await.pending_playout, "an edit landing during the restart build stays pending");
}

#[tokio::test]
async fn boundary_keeps_playout_edit_when_shared_facts_are_stale() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let entries =
        vec![fake_entry("movie-1", "/media/movie.mp4", 600_000), fake_entry("movie-2", "/media/movie2.mp4", 600_000)];
    let user = target_user();
    let target = TvPlaylistTarget {
        base_url: "http://127.0.0.1:8080",
        user: &user,
        target_id: 1,
        input_id: 7,
        virtual_id: 42,
        session_token: "viewer-s1",
    };
    let mut drama = flood_channel();
    drama.schedule[0].filter = Some("Title = \"movie-1\"".to_string());
    channel.apply_config(drama.clone()).await;
    channel
        .watch_on_entries(
            &state,
            &facts_at(&channel, &entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)).await,
            &target,
        )
        .await
        .unwrap();
    assert_eq!(guide_titles(&channel, &storage, &entries, 2).await, ["movie-1", "movie-1"]);

    let mut comedy = drama.clone();
    comedy.schedule[0].filter = Some("Title = \"movie-2\"".to_string());
    channel.apply_config(comedy).await;
    boundary(&channel, "movie-1", 0).await.unwrap();
    assert!(
        channel.inner.lock().await.pending_playout,
        "facts resolved for the old filter must not consume the new filter edit"
    );
}

#[tokio::test]
async fn save_playout_file_after_stop_does_not_recreate_deleted_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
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

    let directory = TvChannel::playout_directory(&storage);
    let file_name = channel.playout_file_name();
    let path = directory.join(&file_name);
    assert!(path.exists(), "the watch saved the playout file");
    let (shared, generation, data) = {
        let inner = channel.inner.lock().await;
        let shared = inner.playout.as_ref().expect("playout installed").clone();
        let (generation, data) = {
            let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.mutation_generation(), guard.data().clone())
        };
        (shared, generation, data)
    };
    assert!(channel.save_playout_file(&directory, &file_name, &shared, generation, &data).await);

    channel.remove_playout_file(&storage).await;
    assert!(!path.exists(), "removal deletes the playout file");
    channel.stop(&storage).await;
    assert!(!channel.save_playout_file(&directory, &file_name, &shared, generation, &data).await);
    assert!(!path.exists(), "a stopped channel must not recreate its playout file");
}

#[tokio::test]
async fn save_after_replacement_does_not_mark_replaced_playout_saved() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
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

    let directory = TvChannel::playout_directory(&storage);
    let file_name = channel.playout_file_name();
    let (shared, old_generation, old_data) = {
        let inner = channel.inner.lock().await;
        let shared = inner.playout.as_ref().expect("playout installed").clone();
        let snapshot = {
            let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.mutation_generation(), guard.data().clone())
        };
        (shared, snapshot.0, snapshot.1)
    };
    // A replacement lands with the same mutation generation but
    // different data, still unsaved.
    let replacement_entries = vec![fake_entry("movie-2", "/media/movie-2.mp4", 3_600_000)];
    let channel_config = channel.inner.lock().await.channel.clone();
    let facts = channel.resolve_schedule_facts(&channel_config, &replacement_entries);
    let built = build_playout(&channel_config, &facts, Some(&old_data), now_ms(), true, &channel.id);
    assert_ne!(built.data(), &old_data);
    *shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = built;

    assert!(
        !channel.save_playout_file(&directory, &file_name, &shared, old_generation, &old_data).await,
        "a stale snapshot is rejected before writing"
    );
    assert!(
        shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
        "the older save must not mark the replaced playout clean"
    );

    let (generation, data) = {
        let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard.mutation_generation(), guard.data().clone())
    };
    assert!(channel.save_playout_file(&directory, &file_name, &shared, generation, &data).await);
    assert!(
        !shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
        "saving the current snapshot marks it clean"
    );
    assert_eq!(
        TvPlayout::load(&directory, &file_name).await.expect("saved playout loads").as_ref(),
        Some(&data),
        "the current snapshot is the one on disk"
    );
}

#[tokio::test]
async fn root_change_dirties_playout_and_save_to_old_root_stays_dirty() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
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
    let shared = channel.inner.lock().await.playout.clone().expect("playout installed");
    assert!(
        !shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
        "the watch saved the snapshot clean"
    );

    let new_root = temp.path().join("new-root");
    let new_storage = new_root.to_string_lossy().into_owned();
    channel.note_storage_dir(&new_storage).await;
    assert!(
        shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
        "a root change dirties the checkpoint for transfer to the new root"
    );

    // A save landing under the old root (captured before the
    // move) writes there but must not mark the snapshot clean.
    let (generation, data) = {
        let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard.mutation_generation(), guard.data().clone())
    };
    let old_directory = TvChannel::playout_directory(&storage);
    let file_name = channel.playout_file_name();
    assert!(channel.save_playout_file(&old_directory, &file_name, &shared, generation, &data).await);
    assert!(
        shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
        "saving to the retired root must not mark the snapshot clean"
    );

    let new_directory = TvChannel::playout_directory(&new_storage);
    assert!(channel.save_playout_file(&new_directory, &file_name, &shared, generation, &data).await);
    assert!(
        !shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
        "saving to the current root marks the snapshot clean"
    );
    assert!(new_directory.join(&file_name).exists(), "the checkpoint landed under the new root");
}
