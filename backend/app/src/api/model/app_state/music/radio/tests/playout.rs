use super::*;

#[test]
fn playout_file_name_contains_no_colon_or_path_separator() {
    let station = RadioStation::new("my/input::Jazz:Night".to_string(), station_config(192));
    let file_name = station.playout_file_name();
    assert_eq!(file_name, "my%2Finput%3A%3AJazz%3ANight.json");
    assert!(!file_name.contains(':'), "playout filename must be valid on Windows: {file_name}");
    assert!(!file_name.contains('/'), "playout filename must have no slash: {file_name}");
    assert!(!file_name.contains('\\'), "playout filename must have no backslash: {file_name}");
}

#[tokio::test]
async fn joining_a_running_station_does_not_prune_its_playout() {
    use tuliprox_channels::playout::{PlayoutData, PlayoutItem};
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
    let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
    station.inner.lock().await.builder =
        Some(recording_builder_with_gate(Arc::clone(&builds), Arc::new(RunningGate::default())));
    let mut track_b = fake_track();
    track_b.candidate_id = "track-b".to_string();
    let mut track_c = fake_track();
    track_c.candidate_id = "track-c".to_string();
    let tracks = vec![fake_track(), track_b, track_c];
    let first = station.listen_on_tracks(tracks.clone(), TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(builds.lock().unwrap().len(), 1);
    // Rewind the shared schedule to an old segment the feeder is
    // still playing through, with B next after A.
    let candidates: Vec<tuliprox_channels::PlayoutCandidate> = tracks
        .iter()
        .map(|track| {
            tuliprox_channels::PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone())
        })
        .collect();
    let old_schedule = PlayoutData {
        anchor_utc_ms: 1_000,
        horizon_ms: 300_000,
        items: vec![
            PlayoutItem { candidate_id: "track-1".to_string(), start_utc_ms: 1_000, duration_ms: 100_000 },
            PlayoutItem { candidate_id: "track-b".to_string(), start_utc_ms: 101_000, duration_ms: 100_000 },
            PlayoutItem { candidate_id: "track-c".to_string(), start_utc_ms: 201_000, duration_ms: 100_000 },
        ],
        enumerator: tuliprox_channels::enumerator::EnumeratorState::Chronological { position: 3 },
    };
    {
        let mut inner = station.inner.lock().await;
        inner.playout = Some(Arc::new(std::sync::Mutex::new(Playout::from_data(old_schedule, &candidates))));
    }
    builds.lock().unwrap()[0].live_position.lock().unwrap().replace(("track-1".to_string(), 50_000, Some(1_000)));

    let second = station.listen_on_tracks(tracks.clone(), TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(builds.lock().unwrap().len(), 1, "joining a running station builds no fresh runtime");
    let subscribed = builds.lock().unwrap()[0].subscribed.lock().unwrap().clone();
    assert_eq!(subscribed.last().cloned(), Some(("track-1".to_string(), 50_000, Some(1_000))));
    let inner = station.inner.lock().await;
    let items = inner.playout.as_ref().expect("playout kept").lock().unwrap();
    let starts: Vec<u64> = items.items().iter().map(|item| item.start_utc_ms).collect();
    assert!(starts.contains(&101_000), "the running schedule keeps B after A: {starts:?}");
    drop(second);
    drop(first);
}

#[tokio::test]
async fn order_change_rebuilds_the_playout_with_the_configured_enumerator() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    let candidates = vec![PlayoutCandidate::new("track-1", 3_600_000, "Time")];
    let resolver = StaticResolver::new(candidates);
    let saved = Playout::build(&resolver, tuliprox_channels::AnyEnumerator::chronological(), now_ms());
    Playout::save_data(&RadioStation::playout_directory(&storage), &station.playout_file_name(), &saved.data())
        .await
        .unwrap();

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    drop(listener);
    let inner = station.inner.lock().await;
    let enumerator = inner.playout.as_ref().unwrap().lock().unwrap().data().enumerator;
    assert!(
        matches!(enumerator, tuliprox_channels::EnumeratorState::Shuffled { .. }),
        "shuffle order must replace the persisted chronological enumerator: {enumerator:?}"
    );
}

#[tokio::test]
async fn corrupt_playout_rebuilds_with_the_configured_order() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let mut config = station_config(192);
    config.order = RadioOrder::Sequential;
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), config));
    let instances = FakeInstances::new();
    station.inner.lock().await.builder = Some(instances.builder());
    let directory = RadioStation::playout_directory(&storage);
    tokio::fs::create_dir_all(&directory).await.unwrap();
    tokio::fs::write(directory.join(station.playout_file_name()), b"not json").await.unwrap();

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    drop(listener);
    let inner = station.inner.lock().await;
    let enumerator = inner.playout.as_ref().unwrap().lock().unwrap().data().enumerator;
    assert!(
        matches!(enumerator, tuliprox_channels::EnumeratorState::Chronological { .. }),
        "sequential order must rebuild a corrupt playout chronologically: {enumerator:?}"
    );
}
