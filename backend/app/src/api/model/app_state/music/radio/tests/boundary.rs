use super::*;
use crate::api::model::app_state::music::radio::boundary::live_replacement_adopt_decision;

#[tokio::test]
async fn reload_changed_bitrate_rebuilds_at_boundary_and_removed_station_stops() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));

    // One listener joins the first pipeline and reads its chunk.
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(listener.codec, CodecKind::Mp3);
    let mut body = Box::pin(radio_body_stream(listener, false));
    let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(first.len(), 20_000);
    assert!(first.iter().all(|byte| *byte == b'a'), "first chunk comes from the first pipeline");
    assert_eq!(instances.count(), 1);
    assert_eq!(instances.pipeline(0).bitrate_kbps(), 192);

    let sources_with = |bitrate: u16| {
        Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(bitrate)] }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        })
    };
    state.app_config.sources.store(sources_with(320));
    state.radio.sync(&state).await;
    assert_eq!(instances.count(), 1, "no new pipeline before the boundary");
    assert_eq!((instances.pipeline(0).starts(), instances.pipeline(0).stops()), (1, 0));

    // At the boundary a new pipeline instance starts with the
    // new bitrate; the listener stays connected and reads the
    // new instance chunk from the shared fan-out.
    station.on_item_boundary("track-1", 0).await.unwrap();
    assert_eq!(instances.count(), 2, "boundary built exactly one new pipeline");
    assert_eq!(instances.pipeline(0).stops(), 1, "old pipeline stops at the boundary");
    assert_eq!(instances.pipeline(1).bitrate_kbps(), 320, "new pipeline carries the new bitrate");
    assert_eq!(instances.pipeline(1).codec(), CodecKind::Mp3);
    assert_eq!(instances.pipeline(1).starts(), 1, "new pipeline starts at the boundary");
    let second = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(second.len(), 20_000);
    assert!(second.iter().all(|byte| *byte == b'b'), "listener still receives, now from the new pipeline");

    // The surviving listener guard releases the current runtime.
    drop(body);
    for _ in 0..100 {
        if instances.supervisor(1).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        instances.supervisor(1).subscriber_count().await,
        0,
        "pre-rebuild listener unsubscribes from the rebuilt runtime"
    );

    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig::default()));
    state.radio.sync(&state).await;
    assert!(state.radio.station("test-radio::Jazz").await.is_none(), "removed station leaves the registry");
    assert_eq!(instances.pipeline(1).stops(), 1, "removed station stops its current pipeline");
    assert_eq!(
        instances.supervisor(1).subscribe("track-1", 0).await,
        Err(SupervisorError::Stopped),
        "removed station supervisor is stopped"
    );
}

#[tokio::test]
async fn reload_changed_format_ends_listeners_at_the_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(listener.codec, CodecKind::Mp3);
    let mut body = Box::pin(radio_body_stream(listener, false));
    let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
    assert!(first.iter().all(|byte| *byte == b'a'), "first chunk comes from the mp3 pipeline");
    assert_eq!(instances.count(), 1);

    station.apply_config(station_config_with_format(192, RadioFormat::Aac)).await;
    assert_eq!(instances.count(), 1, "no new pipeline before the boundary");

    station.on_item_boundary("track-1", 0).await.unwrap();
    assert_eq!(instances.count(), 2, "boundary built exactly one new pipeline");
    assert_eq!(instances.pipeline(0).stops(), 1, "mp3 pipeline stops at the boundary");
    assert_eq!(instances.pipeline(1).codec(), CodecKind::Aac, "new pipeline encodes aac");
    assert_eq!(instances.pipeline(1).starts(), 1, "aac pipeline starts at the boundary");

    // The mp3 response ends here: its content type cannot
    // become audio/aac mid-response.
    let ended = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap();
    assert!(ended.is_none(), "format change ends the existing listener response at the boundary");
    drop(body);

    // A listener that joins now gets the new format.
    let joined = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(joined.codec, CodecKind::Aac);
    let mut joined_body = Box::pin(radio_body_stream(joined, false));
    let chunk = tokio::time::timeout(Duration::from_secs(5), joined_body.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(chunk.len(), 20_000);
    assert!(chunk.iter().all(|byte| *byte == b'b'), "new listener hears the aac pipeline");
    assert_eq!(instances.count(), 2, "joining the rebuilt station builds no further pipeline");
}

#[tokio::test(start_paused = true)]
async fn boundary_rebuild_preserves_multi_listener_count_without_premature_stop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;

    let listener_one = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let listener_two = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(instances.supervisor(0).subscriber_count().await, 2);

    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
    station.on_item_boundary("track-1", 0).await.unwrap();
    assert_eq!(instances.count(), 2);
    assert_eq!(
        instances.supervisor(1).subscriber_count().await,
        2,
        "same-format boundary rebuild must preserve all surviving listeners"
    );

    drop(listener_one);
    flush_tasks().await;
    assert_eq!(instances.supervisor(1).subscriber_count().await, 1);
    tokio::time::advance(Duration::from_secs(35)).await;
    flush_tasks().await;
    assert!(instances.supervisor(1).is_running().await, "second listener still connected");
    assert_eq!(instances.pipeline(1).stops(), 0);

    drop(listener_two);
    flush_tasks().await;
    assert_eq!(instances.supervisor(1).subscriber_count().await, 0);
    tokio::time::advance(Duration::from_secs(31)).await;
    flush_tasks().await;
    assert!(!instances.supervisor(1).is_running().await);
    assert_eq!(instances.pipeline(1).stops(), 1);
}

#[tokio::test(start_paused = true)]
async fn boundary_rebuild_during_idle_grace_with_zero_listeners_does_not_leak_phantom_subscriber() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    drop(listener);
    flush_tasks().await;
    assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
    assert!(instances.supervisor(0).is_running().await);

    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
    station.on_item_boundary("track-1", 0).await.unwrap();
    assert_eq!(instances.count(), 2);
    assert_eq!(
        instances.supervisor(1).subscriber_count().await,
        0,
        "zero-listener rebuild must not invent a phantom subscriber"
    );
    assert!(!instances.supervisor(1).is_running().await);
    assert_eq!(instances.pipeline(1).starts(), 0);
}

#[tokio::test(start_paused = true)]
async fn boundary_rebuild_on_format_change_seeds_zero_subscribers_and_old_guards_do_not_corrupt_new_listener() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;

    let old_listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    station.apply_config(station_config_with_format(192, RadioFormat::Aac)).await;
    station.on_item_boundary("track-1", 0).await.unwrap();

    assert_eq!(instances.pipeline(1).starts(), 1);
    assert_eq!(
        instances.supervisor(1).subscriber_count().await,
        0,
        "format change closes old listeners and seeds zero surviving subscribers"
    );

    let new_listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(instances.supervisor(1).subscriber_count().await, 1);

    drop(old_listener);
    flush_tasks().await;
    assert_eq!(
        instances.supervisor(1).subscriber_count().await,
        1,
        "closing old format listener guard must not decrement new format listener count"
    );
    drop(new_listener);
    flush_tasks().await;
    assert_eq!(instances.supervisor(1).subscriber_count().await, 0);
}

#[tokio::test]
async fn boundary_keeps_upcoming_occurrence_when_the_feeder_reports_ahead_of_the_clock() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    station.set_app_state(Arc::downgrade(&state));

    let mut other = fake_track();
    other.candidate_id = "track-2".to_string();
    other.title = "Other".to_string();
    state.radio.seed_catalog_for_test(vec![fake_track(), other.clone()]).await;
    let _listener =
        station.listen_on_tracks(vec![fake_track(), other], TranscodeLimiter::new(4), &storage).await.unwrap();

    let first_start = {
        let inner = station.inner.lock().await;
        let playout = inner.playout.as_ref().expect("playout installed");
        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.item_at(now_ms()).expect("current item").0.start_utc_ms
    };
    let second_start = first_start + 3_600_000;

    station.apply_config(station_config(320)).await;
    station.on_item_boundary_at("track-2", 0, Some(second_start)).await.unwrap();

    assert_eq!(instances.count(), 2, "boundary built the fresh pipeline");
    assert_eq!(
        instances.pipeline(1).last_start(),
        Some(("track-2".to_string(), 0, Some(second_start))),
        "the upcoming boundary wins over the still-current previous track"
    );
}

#[tokio::test]
async fn empty_collection_retirement_is_fenced_to_the_runtime_and_generation_it_retired() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    let _listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let (old_runtime, generation) = {
        let inner = station.inner.lock().await;
        (inner.runtime.clone().expect("runtime installed"), inner.config_generation)
    };

    // A newer reload and listen publish a replacement runtime
    // and fresh maps after the empty refresh released the lock.
    let replacement = {
        let mut inner = station.inner.lock().await;
        let fresh = RadioStation::build_runtime_for(&inner, TranscodeLimiter::new(4), None, &Arc::downgrade(&station));
        inner.runtime = Some(Arc::clone(&fresh));
        inner.runtime_predecessors.clear();
        fresh
    };
    station.apply_config(station_config(320)).await;
    let new_generation = station.inner.lock().await.config_generation;
    assert_ne!(new_generation, generation);

    assert!(!station.retire_empty_collection(&old_runtime, generation).await, "a superseded runtime retires nothing");
    assert!(!station.retire_empty_collection(&replacement, generation).await, "a stale generation retires nothing");
    {
        let inner = station.inner.lock().await;
        assert!(
            inner.runtime.as_ref().is_some_and(|current| Arc::ptr_eq(current, &replacement)),
            "replacement runtime stays installed"
        );
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 1, "replacement maps stay intact");
        assert_eq!(inner.tracks.len(), 1, "replacement test track map stays intact");
    }

    {
        let inner = station.inner.lock().await;
        assert!(
            !*inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            "a stale retirement arms no stop barrier"
        );
    }
    assert!(station.retire_empty_collection(&replacement, new_generation).await, "the owning refresh retires");
    let inner = station.inner.lock().await;
    assert!(
        *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
        "the owning retirement arms the stop barrier together with the detach"
    );
    assert!(inner.runtime.is_none(), "runtime retired");
    assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "maps cleared by the owning retirement");
}

#[tokio::test]
async fn reload_during_boundary_refresh_defers_the_prepare_to_the_next_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    station.set_app_state(Arc::downgrade(&state));
    state.radio.seed_catalog_for_test(vec![fake_track()]).await;

    let _listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let playout_file = RadioStation::playout_directory(&storage).join(station.playout_file_name());
    let saved_before = std::fs::read(&playout_file).expect("listen persists the seeded playout");

    // Order change: the boundary refresh stages a replacement
    // snapshot, then preparation installs it only while the
    // refresh generation still owns the station.
    station.apply_config(RadioStationConfig { order: RadioOrder::Sequential, ..station_config(192) }).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *station.boundary_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let station_ref = Arc::clone(&station);
    let boundary = tokio::spawn(async move { station_ref.on_item_boundary("track-1", 0).await });

    // Wait until the refresh finished staging and reached the
    // gate, then land the next reload before preparation can
    // reacquire the station lock and install anything.
    tokio::time::timeout(std::time::Duration::from_secs(5), station.boundary_reached.notified())
        .await
        .expect("boundary refresh reaches the gate");
    station.apply_config(RadioStationConfig { order: RadioOrder::Sequential, ..station_config(128) }).await;
    gate.notify_one();
    boundary.await.expect("boundary task").unwrap();

    assert_eq!(instances.count(), 1, "no fresh pipeline is built from the stale refresh");
    assert_eq!(instances.pipeline(0).stops(), 0, "the old runtime is not retired");
    assert!(station.inner.lock().await.pending_rebuild, "the rebuild stays pending for the next boundary");
    assert_eq!(
        std::fs::read(&playout_file).expect("playout file still there"),
        saved_before,
        "a discarded refresh must not persist its staged snapshot"
    );
}

#[tokio::test]
async fn stale_boundary_callback_from_a_replaced_session_is_rejected() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    let _listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let installed = station.inner.lock().await.runtime.clone().expect("runtime installed");
    let delegating = Arc::new(DelegatingRuntime::new(installed, 7));
    let boundary_calls = Arc::clone(&delegating.boundary_calls);
    station.inner.lock().await.runtime = Some(delegating);

    // A callback emitted by session 9 reaches the station after
    // session 7 was installed: it must not touch the new runtime.
    station.on_item_boundary_from(9, "track-1", 0, None).await.expect("stale callback is dropped");
    assert!(
        boundary_calls.lock().unwrap().is_empty(),
        "the installed runtime must not see a callback from another session"
    );

    station.on_item_boundary_from(7, "track-1", 0, None).await.expect("own callback delegates");
    assert_eq!(boundary_calls.lock().unwrap().as_slice(), ["track-1"], "the emitting session's callback lands");
}

#[tokio::test]
async fn station_stop_waits_for_empty_collection_retirement_to_finish_stopping() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    station.set_app_state(Arc::downgrade(&state));
    state.radio.seed_catalog_for_test(vec![fake_track()]).await;
    let _listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();

    let installed = station.inner.lock().await.runtime.clone().expect("runtime installed");
    let mut delegating = DelegatingRuntime::new(installed, 7);
    delegating.stop_blocking = true;
    let delegating = Arc::new(delegating);
    station.inner.lock().await.runtime = Some(Arc::clone(&delegating) as Arc<dyn StationRuntime>);

    // The filter now matches nothing and a rebuild is pending:
    // the next boundary retires the runtime and stops it.
    state.radio.seed_catalog_for_test(vec![]).await;
    station.apply_config(station_config(128)).await;
    let station_ref = Arc::clone(&station);
    let boundary = tokio::spawn(async move { station_ref.on_item_boundary("track-1", 0).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), delegating.stop_entered.notified())
        .await
        .expect("retirement reaches the blocking stop");

    let station_ref = Arc::clone(&station);
    let stop = tokio::spawn(async move { station_ref.stop().await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!stop.is_finished(), "station stop must wait out the retirement cleanup");

    delegating.stop_release.notify_one();
    boundary.await.expect("boundary task").expect("boundary completes");
    tokio::time::timeout(std::time::Duration::from_secs(5), stop)
        .await
        .expect("station stop finishes in time")
        .expect("join");
}

#[tokio::test]
async fn filter_change_refreshes_tracks_at_the_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let mut jazz_track = fake_track();
    jazz_track.candidate_id = "track-2".to_string();
    jazz_track.genre = "Jazz".to_string();
    jazz_track.title = "Blue".to_string();

    let sources_with_filter = |filter: &str| {
        Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig {
                    stations: vec![RadioStationConfig { filter: Some(filter.to_string()), ..station_config(192) }],
                }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        })
    };
    state.app_config.sources.store(sources_with_filter("Genre = \"Rock\""));
    state.radio.sync(&state).await;
    state.radio.bind_app_state(&state).await;
    state.radio.seed_catalog_for_test(vec![fake_track(), jazz_track.clone()]).await;
    let station = state.radio.station("test-radio::Jazz").await.unwrap();
    let instances = FakeInstances::new();
    station.inner.lock().await.builder = Some(instances.builder());

    let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
    drop(listener);
    {
        let inner = station.inner.lock().await;
        let shared = inner.shared_tracks.read().unwrap();
        assert_eq!(shared.len(), 1);
        assert!(shared.contains_key("track-1"), "rock filter publishes the rock track");
    }

    state.app_config.sources.store(sources_with_filter("Genre = \"Jazz\""));
    state.radio.sync(&state).await;
    state.radio.bind_app_state(&state).await;
    state.radio.seed_catalog_for_test(vec![fake_track(), jazz_track]).await;
    station.on_item_boundary("track-2", 0).await.unwrap();
    let inner = station.inner.lock().await;
    let shared = inner.shared_tracks.read().unwrap();
    assert_eq!(shared.len(), 1);
    assert!(shared.contains_key("track-2"), "boundary rebuild must publish the new filter tracks: {shared:?}");
}

#[test]
fn replacement_adopt_decision_keeps_a_resumed_feeder_occurrence() {
    // The feeder still plays its resumed occurrence (hook at 100)
    // while the wall clock already stands on the next item (200):
    // the replacement must start the hook occurrence, not skip it.
    assert!(!live_replacement_adopt_decision(Some(100), Some(200), false, true, true));
    // The schedule no longer contains the hook occurrence (order
    // or filter change): fall back to the wall-clock item.
    assert!(live_replacement_adopt_decision(Some(100), Some(200), false, true, false));
    // Ordinary boundary, feeder ahead of the wall clock, hook
    // still upcoming in the schedule: keep the hook.
    assert!(!live_replacement_adopt_decision(Some(200), Some(100), false, false, true));
    // Ordinary boundary the refresh already passed: adopt current.
    assert!(live_replacement_adopt_decision(Some(100), Some(100), false, false, true));
    assert!(!live_replacement_adopt_decision(Some(100), Some(100), true, false, true));
    // Without occurrence timestamps the candidate position decides.
    assert!(live_replacement_adopt_decision(None, None, false, false, false));
    assert!(!live_replacement_adopt_decision(None, None, true, false, false));
}

#[tokio::test]
async fn boundary_with_an_empty_filtered_collection_ends_listeners_without_playing_old_tracks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let sources_with_filter = |filter: &str| {
        Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig {
                    stations: vec![RadioStationConfig { filter: Some(filter.to_string()), ..station_config(192) }],
                }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        })
    };
    state.app_config.sources.store(sources_with_filter("Genre = \"Rock\""));
    state.radio.sync(&state).await;
    state.radio.bind_app_state(&state).await;
    state.radio.seed_catalog_for_test(vec![fake_track()]).await;
    let station = state.radio.station("test-radio::Jazz").await.unwrap();
    let instances = FakeInstances::new();
    station.inner.lock().await.builder = Some(instances.builder());
    let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
    assert_eq!(instances.pipeline(0).starts(), 1);

    state.app_config.sources.store(sources_with_filter("Genre = \"Nope\""));
    state.radio.sync(&state).await;
    state.radio.bind_app_state(&state).await;
    state.radio.seed_catalog_for_test(vec![fake_track()]).await;
    station.on_item_boundary("track-1", 0).await.unwrap();

    {
        let inner = station.inner.lock().await;
        assert_eq!(inner.tracks.len(), 0, "the empty filter clears the track map");
        assert_eq!(
            inner.shared_tracks.read().unwrap().len(),
            0,
            "the empty filter publishes no tracks to the pipeline"
        );
        assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "the empty filter clears the candidates");
    }
    assert_eq!(instances.count(), 1, "no fresh runtime is built for an empty collection");
    assert_eq!(instances.pipeline(0).starts(), 1, "the old pipeline never restarts on old-filter tracks");
    assert!(instances.pipeline(0).fanout().is_closed(), "connected listeners end at the boundary");
    drop(listener);

    let refused = state.radio.listen(&state, "test-radio::Jazz").await;
    assert!(matches!(refused, Err(RadioListenError::EmptyCollection)), "a later listen reports the empty collection");
}

#[tokio::test]
async fn boundary_rebuild_starts_fresh_on_a_current_collection_track() {
    let (_temp, _state, station, builds, listener) = jazz_station_listening(3_600_000).await;
    station
        .apply_config(RadioStationConfig { filter: Some("Genre = \"Rock\"".to_string()), ..station_config(192) })
        .await;
    station.on_item_boundary("track-2", 0).await.unwrap();

    let starts = builds.lock().unwrap()[1].boundary_starts.lock().unwrap().clone();
    assert_eq!(starts, vec![("track-1".to_string(), 0)], "fresh runtime plays the new filter current track");
    let inner = station.inner.lock().await;
    let mut shared_ids: Vec<String> = inner.shared_tracks.read().unwrap().keys().cloned().collect();
    shared_ids.sort();
    assert_eq!(shared_ids, vec!["track-1".to_string()]);
    drop(listener);
}

#[tokio::test]
async fn boundary_with_only_zero_duration_tracks_ends_without_a_fresh_runtime() {
    let (_temp, _state, station, builds, listener) = jazz_station_listening(0).await;
    station
        .apply_config(RadioStationConfig { filter: Some("Genre = \"Rock\"".to_string()), ..station_config(192) })
        .await;
    station.on_item_boundary("track-2", 0).await.unwrap();

    assert_eq!(builds.lock().unwrap().len(), 1, "no fresh runtime starts on an unplayable collection");
    assert!(station.current_runtime().await.is_none(), "the old runtime is retired");
    assert!(builds.lock().unwrap()[0].fanout.is_closed(), "connected listeners end");
    {
        let inner = station.inner.lock().await;
        assert_eq!(
            inner.shared_tracks.read().unwrap().len(),
            0,
            "an unplayable refresh must not leave published tracks behind"
        );
        assert_eq!(
            inner.shared_candidates.read().unwrap().len(),
            0,
            "an unplayable refresh must not leave published candidates behind"
        );
    }
    drop(listener);
}

#[tokio::test]
async fn boundary_rebuild_starts_at_the_playout_current_not_a_stale_hook_track() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let (jazz, _rock) = jazz_and_rock_tracks(3_600_000);
    let mut jazz_two = jazz.clone();
    jazz_two.candidate_id = "track-3".to_string();
    jazz_two.title = "Other".to_string();
    state.app_config.sources.store(sources_with_station_filter("Genre = \"Jazz\""));
    state.radio.sync(&state).await;
    state.radio.bind_app_state(&state).await;
    state.radio.seed_catalog_for_test(vec![jazz, jazz_two]).await;
    let station = state.radio.station("test-radio::Jazz").await.unwrap();
    let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
    station.inner.lock().await.builder = Some(recording_builder(Arc::clone(&builds)));
    let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();

    let current_id = {
        let inner = station.inner.lock().await;
        let playout = inner.playout.as_ref().expect("playout after listen");
        let guard = playout.lock().unwrap();
        guard.item_at(now_ms()).expect("current item").0.candidate_id.clone()
    };
    let stale_id = if current_id == "track-2" { "track-3" } else { "track-2" };
    station
        .apply_config(RadioStationConfig {
            filter: Some("Genre = \"Jazz\"".to_string()),
            bitrate_kbps: 320,
            ..station_config(192)
        })
        .await;
    station.on_item_boundary(stale_id, 777_000).await.unwrap();

    let starts = builds.lock().unwrap()[1].boundary_starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 1, "fresh runtime starts once at the boundary");
    assert_eq!(starts[0].0, current_id, "fresh runtime starts at the playout current track");
    assert_ne!(starts[0].1, 777_000, "fresh runtime must not replay the stale hook offset");
    drop(listener);
}

#[tokio::test]
async fn second_reload_during_boundary_refresh_builds_fresh_under_the_latest_config() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let (jazz, rock) = jazz_and_rock_tracks(3_600_000);
    state.app_config.sources.store(sources_with_station_filter("Genre = \"Rock\""));
    state.radio.sync(&state).await;
    state.radio.bind_app_state(&state).await;
    state.radio.seed_catalog_for_test(vec![rock, jazz]).await;
    let station = state.radio.station("test-radio::Jazz").await.unwrap();
    let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
    station.inner.lock().await.builder = Some(recording_builder(Arc::clone(&builds)));
    let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();

    station
        .apply_config(RadioStationConfig {
            filter: Some("Genre = \"Rock\"".to_string()),
            bitrate_kbps: 320,
            ..station_config(192)
        })
        .await;
    // Hold the catalog lock so the boundary refresh blocks
    // mid-fetch while the second reload lands.
    let catalog_guard = state.radio.catalog.lock().await;
    let boundary_station = Arc::clone(&station);
    let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    station
        .apply_config(RadioStationConfig {
            filter: Some("Genre = \"Jazz\"".to_string()),
            order: RadioOrder::Sequential,
            bitrate_kbps: 384,
            ..station_config(192)
        })
        .await;
    drop(catalog_guard);
    boundary.await.unwrap().unwrap();

    {
        let builds = builds.lock().unwrap();
        assert_eq!(builds.len(), 2, "one fresh runtime for the boundary");
        assert_eq!(builds[1].config.bitrate_kbps, 384);
        assert_eq!(builds[1].config.order, RadioOrder::Sequential);
        let snapshot_ids = builds[1].snapshot_ids.as_ref().expect("fresh runtime carries the rebuilt playout");
        assert!(!snapshot_ids.is_empty(), "rebuilt playout schedules tracks");
        assert!(
            snapshot_ids.iter().all(|id| id == "track-2"),
            "rebuilt playout only schedules the latest filter: {snapshot_ids:?}"
        );
        let starts = builds[1].boundary_starts.lock().unwrap().clone();
        assert_eq!(starts, vec![("track-2".to_string(), 0)]);
    }
    let inner = station.inner.lock().await;
    let mut shared_ids: Vec<String> = inner.shared_tracks.read().unwrap().keys().cloned().collect();
    shared_ids.sort();
    assert_eq!(shared_ids, vec!["track-2".to_string()], "shared tracks follow the latest filter");
    drop(listener);
}

#[tokio::test]
async fn listener_joins_the_running_pipeline_while_a_rebuild_is_pending() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    let first = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    station.apply_config(station_config(320)).await;

    let joined_empty = station.listen_on_tracks(Vec::new(), TranscodeLimiter::new(4), &storage).await.unwrap();
    let mut other = fake_track();
    other.candidate_id = "track-9".to_string();
    let joined_other = station.listen_on_tracks(vec![other], TranscodeLimiter::new(4), &storage).await.unwrap();

    assert_eq!(pipeline.starts(), 1, "pending rebuild does not restart the running pipeline");
    {
        let inner = station.inner.lock().await;
        assert!(inner.pending_rebuild, "rebuild still waits for the next boundary");
        let shared = inner.shared_tracks.read().unwrap();
        assert_eq!(shared.len(), 1, "pending filter must not overwrite shared tracks mid-item");
        assert!(shared.contains_key("track-1"), "running pipeline keeps its track map: {shared:?}");
    }
    drop(joined_empty);
    drop(joined_other);
    drop(first);
}

#[tokio::test]
async fn order_only_reload_lets_new_listeners_join_the_running_pipeline() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    let first = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    station.apply_config(RadioStationConfig { order: RadioOrder::Sequential, ..station_config(192) }).await;

    let joined = station.listen_on_tracks(Vec::new(), TranscodeLimiter::new(4), &storage).await.unwrap();

    assert_eq!(pipeline.starts(), 1, "order-only reload does not restart the running pipeline");
    drop(joined);
    drop(first);
}
