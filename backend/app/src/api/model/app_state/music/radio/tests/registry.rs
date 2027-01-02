use super::{
    handoff::{gated_runtime, wait_for_event},
    *,
};

#[cfg(unix)]
#[tokio::test]
async fn now_playing_does_not_rewrite_unchanged_playout() {
    use std::os::unix::fs::MetadataExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
    state.radio.seed_catalog_for_test(vec![fake_track()]).await;

    let first = station.now_playing(&state.radio, &state).await;
    assert!(first.is_some());
    let playout_path = RadioStation::playout_directory(&storage).join(station.playout_file_name());
    let ino_before = std::fs::metadata(&playout_path).expect("playout saved").ino();

    let second = station.now_playing(&state.radio, &state).await;
    assert!(second.is_some());
    let ino_after = std::fs::metadata(&playout_path).expect("playout still present").ino();
    assert_eq!(ino_before, ino_after, "unchanged playout must not be rewritten on every now_playing poll");
}

#[tokio::test]
async fn now_playing_poll_does_not_rewrite_the_playout_of_a_running_station() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline, 192).await;

    let mut other = fake_track();
    other.candidate_id = "track-2".to_string();
    other.title = "Other".to_string();
    let listener =
        station.listen_on_tracks(vec![fake_track(), other.clone()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let active_playout = station.inner.lock().await.playout.clone().expect("playout installed");

    // An edit removes the playing track from the catalog and
    // changes the station order; the poll must still read the
    // active schedule instead of rebuilding it mid-playback.
    state.radio.seed_catalog_for_test(vec![other]).await;
    station.apply_config(RadioStationConfig { order: RadioOrder::Sequential, ..station_config(192) }).await;

    let playing = station.now_playing(&state.radio, &state).await.expect("playing track reported");
    assert_eq!(playing.title, "Time", "poll reports the track the feeder still plays");
    assert_eq!(playing.artist, "Pink Floyd");
    let after = station.inner.lock().await.playout.clone().expect("playout still installed");
    assert!(
        Arc::ptr_eq(&active_playout, &after),
        "now-playing poll must not replace the playout object the feeder holds"
    );
    drop(listener);
}

#[tokio::test]
async fn shutdown_wins_over_a_concurrent_sync() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stop_gate = Arc::new(tokio::sync::Notify::new());
    let blues_runtime =
        gated_runtime(Arc::clone(&events), RingFanout::new(16), Some(Arc::clone(&stop_gate)), None, None);
    let blues = Arc::new(RadioStation::new("test-radio::Blues".to_string(), station_config(192)));
    blues.inner.lock().await.runtime = Some(blues_runtime as Arc<dyn StationRuntime>);
    let (jazz, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    {
        let mut stations = state.radio.stations.lock().await;
        stations.insert("test-radio::Jazz".to_string(), Arc::clone(&jazz));
        stations.insert("test-radio::Blues".to_string(), Arc::clone(&blues));
    }
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        })],
        ..tuliprox_core::model::SourcesConfig::default()
    }));

    let sync_state = Arc::clone(&state);
    let syncing = tokio::spawn(async move { sync_state.radio.sync(&sync_state).await });
    wait_for_event(&events, "stop-begin").await;

    let shutdown_state = Arc::clone(&state);
    let shutting_down = tokio::spawn(async move { shutdown_state.radio.shutdown().await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    stop_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), syncing).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), shutting_down).await.unwrap().unwrap();
    assert_eq!(state.radio.station_count().await, 0, "no station may reappear after shutdown");
}

#[tokio::test]
async fn removed_station_playout_file_is_deleted_on_sync() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        })],
        ..tuliprox_core::model::SourcesConfig::default()
    }));
    state.radio.sync(&state).await;
    let station = state.radio.station("test-radio::Jazz").await.unwrap();
    let instances = FakeInstances::new();
    station.inner.lock().await.builder = Some(instances.builder());
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    drop(listener);
    let playout_path = RadioStation::playout_directory(&storage).join(station.playout_file_name());
    assert!(playout_path.exists(), "listen persists the playout");

    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig::default()));
    state.radio.sync(&state).await;
    assert!(state.radio.station("test-radio::Jazz").await.is_none());
    assert!(!playout_path.exists(), "removed station leaves no playout file behind");
}

#[tokio::test]
async fn sync_stops_removed_stations_concurrently() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    // Two registered stations whose stops block on a boundary
    // handoff, plus their playout files. The desired sources are
    // empty, so the sync removes both.
    let mut stations = Vec::new();
    for id in ["test-radio::Jazz", "test-radio::Rock"] {
        let station = Arc::new(RadioStation::new(id.to_string(), station_config(192)));
        {
            let inner = station.inner.lock().await;
            *inner.handoff_in_progress.lock().unwrap() = true;
        }
        let playout_path = RadioStation::playout_directory(&storage).join(station.playout_file_name());
        tokio::fs::create_dir_all(playout_path.parent().expect("playout parent")).await.expect("playout dir");
        tokio::fs::write(&playout_path, b"playout").await.expect("playout file");
        state.radio.stations.lock().await.insert(id.to_string(), Arc::clone(&station));
        stations.push((station, playout_path));
    }

    let sync_state = Arc::clone(&state);
    let syncing = tokio::spawn(async move { sync_state.radio.sync(&sync_state).await });

    // Both stops must be in flight at once: a sequential stop
    // would leave the second station unstopped behind the first
    // one's blocked handoff.
    let both_stopping = async {
        loop {
            let mut stopped = 0;
            for (station, _) in &stations {
                if station.inner.lock().await.stopped {
                    stopped += 1;
                }
            }
            if stopped == stations.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), both_stopping)
        .await
        .expect("both removed stations stop concurrently, not one after another");
    assert!(!syncing.is_finished(), "sync still waits for the blocked handoffs");

    for (station, _) in &stations {
        let inner = station.inner.lock().await;
        *inner.handoff_in_progress.lock().unwrap() = false;
    }
    for (station, _) in &stations {
        station.handoff_notify.notify_waiters();
    }
    tokio::time::timeout(Duration::from_secs(5), syncing).await.expect("sync finishes").expect("sync task");
    assert_eq!(state.radio.station_count().await, 0, "removed stations leave the registry");
    for (_, playout_path) in &stations {
        assert!(!playout_path.exists(), "removed station leaves no playout file behind");
    }
}

#[tokio::test]
async fn now_playing_does_not_retain_track_maps_and_stop_clears_them() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    state.radio.seed_catalog_for_test(vec![fake_track()]).await;

    let now_playing = station.now_playing(&state.radio, &state).await;
    assert!(now_playing.is_some());
    {
        let inner = station.inner.lock().await;
        assert_eq!(inner.tracks.len(), 0, "now-playing must not retain the track map");
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "now-playing must not publish shared tracks");
    }

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    drop(listener);
    {
        let inner = station.inner.lock().await;
        assert_eq!(inner.tracks.len(), 1, "listen publishes the track map");
    }
    station.stop().await;
    let inner = station.inner.lock().await;
    assert_eq!(inner.tracks.len(), 0, "stop clears the track map");
    assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "stop clears shared tracks");
    assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "stop clears shared candidates");
}
