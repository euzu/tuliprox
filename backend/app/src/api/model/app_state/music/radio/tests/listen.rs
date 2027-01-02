use super::*;
use crate::api::model::app_state::music::radio::listen::SubscriptionReservation;

#[tokio::test]
async fn uncommitted_subscription_reservation_rolls_back_the_joined_count() {
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline, 192).await;
    let runtime = station.inner.lock().await.runtime.clone().expect("installed runtime");
    station.inner.lock().await.note_listener_joined(&runtime);
    assert_eq!(station.inner.lock().await.joined_listener_counts.values().sum::<usize>(), 1);
    let reservation = SubscriptionReservation {
        station: Arc::downgrade(&station),
        runtime: Arc::clone(&runtime),
        handle: tokio::runtime::Handle::current(),
        committed: false,
    };
    drop(reservation);
    // The rollback runs on a spawned task; yield until it lands.
    for _ in 0..100 {
        if station.inner.lock().await.joined_listener_counts.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        station.inner.lock().await.joined_listener_counts.is_empty(),
        "uncommitted reservation must roll back its joined count"
    );
}

#[tokio::test]
async fn two_listeners_share_one_supervisor_start() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pipeline = FakePipeline::new();
    let (station, supervisor) = fake_station(pipeline.clone(), 192).await;
    let storage = temp.path().to_string_lossy().into_owned();
    let limiter = TranscodeLimiter::new(4);

    let first = station.listen_on_tracks(vec![fake_track()], limiter.clone(), &storage).await.unwrap();
    let second = station.listen_on_tracks(vec![fake_track()], limiter, &storage).await.unwrap();

    assert_eq!(pipeline.starts(), 1, "one pipeline start for two listeners");
    assert_eq!(supervisor.subscriber_count().await, 2);
    drop(first);
    drop(second);
    for _ in 0..50 {
        if supervisor.subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(supervisor.subscriber_count().await, 0, "both listeners released their subscription");
}

#[tokio::test]
async fn empty_collection_and_saturated_limiter_never_start_the_pipeline() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    let storage = temp.path().to_string_lossy().into_owned();

    let empty = station.listen_on_tracks(Vec::new(), TranscodeLimiter::new(4), &storage).await;
    let empty_err = empty.err().unwrap();
    assert_eq!(empty_err, RadioListenError::EmptyCollection);
    assert_eq!(empty_err.retry_after_secs(), 5);

    let saturated = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(0), &storage).await;
    assert_eq!(saturated.err().unwrap(), RadioListenError::Saturated);
    assert_eq!(pipeline.starts(), 0, "no pipeline start for empty or saturated stations");
}

async fn collect_body_bytes(stream: crate::api::model::BoxedProviderStream, want: usize) -> Vec<u8> {
    let mut stream = Box::pin(stream);
    let mut bytes = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while bytes.len() < want {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, stream.next()).await {
            Ok(Some(Ok(chunk))) => bytes.extend_from_slice(&chunk),
            Ok(_) | Err(_) => break,
        }
    }
    bytes
}

#[tokio::test]
async fn icy_metadata_switches_the_body_at_the_exact_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();

    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let plain = collect_body_bytes(radio_body_stream(listener, false), 20_000).await;
    assert_eq!(plain.len(), 20_000);
    assert!(plain.iter().all(|byte| *byte == b'a'), "plain body is audio only");

    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let icy = collect_body_bytes(radio_body_stream(listener, true), 16_000 + 64).await;
    assert!(icy[..16_000].iter().all(|byte| *byte == b'a'), "audio fills the first metaint bytes");
    // "StreamTitle='Pink Floyd - Time';" is 32 bytes: two 16 byte blocks.
    assert_eq!(icy[16_000], 2, "metadata length byte at the exact boundary");
    let block = &icy[16_001..16_001 + 32];
    assert_eq!(&block[..32], b"StreamTitle='Pink Floyd - Time';", "exact metadata block");
    assert_eq!(icy[16_001 + 32], b'a', "audio resumes after the block");
}

#[tokio::test]
async fn radio_handler_counts_and_releases_the_user_stream_without_a_provider() {
    use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
    use axum::response::IntoResponse;

    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), user_access_control: true, ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
    *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

    let mut user = ProxyUserCredentials::default();
    user.username = "radio-alice".to_string();
    user.max_connections = 1;
    let target = test_target("test");
    let input = ConfigInput {
        name: Arc::from("test-radio"),
        input_type: shared::model::InputType::MusicRadio,
        enabled: true,
        radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
        ..ConfigInput::default()
    };
    let channel = || StreamChannel {
        target_id: 1,
        virtual_id: 42,
        provider_id: 0,
        input_name: Arc::from("test-radio"),
        item_type: PlaylistItemType::Live,
        cluster: XtreamCluster::Live,
        group: Arc::from("test-radio"),
        title: Arc::from("Jazz"),
        url: Arc::from("radio://test-radio::Jazz"),
        ..StreamChannel::default()
    };

    let first_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55141".parse().unwrap());
    let first_token = create_session_fingerprint(&first_fp, &user.username, 42, false);
    let first = radio_stream_response_guarded(
        &first_fp,
        &state,
        channel(),
        "test-radio::Jazz",
        &axum::http::HeaderMap::default(),
        &input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        Some(first_token.as_str()),
        None,
        None,
        None,
        false,
    )
    .await
    .into_response();
    assert_eq!(first.status(), axum::http::StatusCode::OK);
    assert_eq!(first.headers().get("content-type").unwrap(), "audio/mpeg");
    assert_eq!(first.headers().get("icy-name").unwrap(), "Jazz");
    assert_eq!(first.headers().get("icy-metaint"), None);
    assert_eq!(first.headers().get("cache-control").unwrap(), "private, no-cache");
    assert_eq!(state.active_users.user_connections(&user.username).await, 1, "listener counts as a user stream");
    assert_eq!(pipeline.starts(), 1);

    let second_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55142".parse().unwrap());
    let second_token = create_session_fingerprint(&second_fp, &user.username, 42, false);
    let _second = radio_stream_response_guarded(
        &second_fp,
        &state,
        channel(),
        "test-radio::Jazz",
        &axum::http::HeaderMap::default(),
        &input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        Some(second_token.as_str()),
        None,
        None,
        None,
        false,
    )
    .await
    .into_response();
    assert_eq!(state.active_users.user_connections(&user.username).await, 1, "second listener is refused");
    assert_eq!(pipeline.starts(), 1, "still one shared pipeline start");

    drop(first);
    for _ in 0..100 {
        if state.active_users.user_connections(&user.username).await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state.active_users.user_connections(&user.username).await, 0, "slot releases when the body ends");
}

#[tokio::test]
async fn radio_handler_sends_icy_metaint_only_when_requested() {
    use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
    use axum::response::IntoResponse;

    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config =
        Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
    *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

    let mut user = ProxyUserCredentials::default();
    user.username = "radio-icy".to_string();
    user.max_connections = 1;
    let target = test_target("test");
    let input = ConfigInput {
        name: Arc::from("test-radio"),
        input_type: shared::model::InputType::MusicRadio,
        enabled: true,
        radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
        ..ConfigInput::default()
    };
    let channel = StreamChannel {
        target_id: 1,
        virtual_id: 42,
        provider_id: 0,
        input_name: Arc::from("test-radio"),
        item_type: PlaylistItemType::Live,
        cluster: XtreamCluster::Live,
        group: Arc::from("test-radio"),
        title: Arc::from("Jazz"),
        url: Arc::from("radio://test-radio::Jazz"),
        ..StreamChannel::default()
    };

    let mut icy_headers = axum::http::HeaderMap::default();
    icy_headers.insert("Icy-MetaData", axum::http::HeaderValue::from_static("1"));
    let icy_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55143".parse().unwrap());
    let icy_token = create_session_fingerprint(&icy_fp, &user.username, 42, false);
    let icy_resp = radio_stream_response_guarded(
        &icy_fp,
        &state,
        channel,
        "test-radio::Jazz",
        &icy_headers,
        &input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        Some(icy_token.as_str()),
        None,
        None,
        None,
        false,
    )
    .await
    .into_response();
    assert_eq!(icy_resp.status(), axum::http::StatusCode::OK);
    assert_eq!(icy_resp.headers().get("icy-metaint").unwrap(), "16000");
    drop(icy_resp);
    for _ in 0..100 {
        if state.active_users.user_connections(&user.username).await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state.active_users.user_connections(&user.username).await, 0);
}

#[tokio::test]
async fn mapped_station_url_still_streams_and_non_radio_input_is_refused() {
    use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
    use axum::{http::StatusCode, response::IntoResponse};

    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config =
        Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
    *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

    let mut user = ProxyUserCredentials::default();
    user.username = "radio-mapped".to_string();
    user.max_connections = 1;
    let target = test_target("test");
    let radio_input = ConfigInput {
        name: Arc::from("test-radio"),
        input_type: shared::model::InputType::MusicRadio,
        enabled: true,
        radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
        ..ConfigInput::default()
    };
    // A target mapping rewrote the station item url; the
    // channel (and its mappable url) no longer shows radio://.
    let channel = || StreamChannel {
        target_id: 1,
        virtual_id: 42,
        provider_id: 0,
        input_name: Arc::from("test-radio"),
        item_type: PlaylistItemType::Live,
        cluster: XtreamCluster::Live,
        group: Arc::from("test-radio"),
        title: Arc::from("Jazz"),
        url: Arc::from("https://rewritten.example/jazz"),
        ..StreamChannel::default()
    };

    let fingerprint = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55161".parse().unwrap());
    let token = create_session_fingerprint(&fingerprint, &user.username, 42, false);
    let response = radio_stream_response_guarded(
        &fingerprint,
        &state,
        channel(),
        "test-radio::Jazz",
        &axum::http::HeaderMap::default(),
        &radio_input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        Some(token.as_str()),
        None,
        None,
        None,
        false,
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK, "mapped station item still streams the station");
    assert_eq!(response.headers().get("content-type").unwrap(), "audio/mpeg");
    assert_eq!(pipeline.starts(), 1, "station pipeline starts, never a provider stream");
    assert_eq!(state.active_users.user_connections(&user.username).await, 1);
    drop(response);
    for _ in 0..100 {
        if state.active_users.user_connections(&user.username).await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state.active_users.user_connections(&user.username).await, 0, "slot releases on drop");

    // The same station id through a non-radio input is refused
    // before any listen: a live item mapped to radio:// never
    // becomes a station.
    let live_input = ConfigInput {
        name: Arc::from("test-radio"),
        input_type: shared::model::InputType::M3u,
        ..ConfigInput::default()
    };
    let refused = radio_stream_response_guarded(
        &fingerprint,
        &state,
        channel(),
        "test-radio::Jazz",
        &axum::http::HeaderMap::default(),
        &live_input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        Some(token.as_str()),
        None,
        None,
        None,
        false,
    )
    .await
    .into_response();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    assert_eq!(pipeline.starts(), 1, "refused item starts no station pipeline");
    assert_eq!(state.active_users.user_connections(&user.username).await, 0, "refused item takes no slot");
}

#[tokio::test]
async fn lagged_listener_body_ends_and_releases_admission() {
    use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
    use axum::{http::StatusCode, response::IntoResponse};
    use http_body_util::BodyExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config =
        Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
    *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

    let mut user = ProxyUserCredentials::default();
    user.username = "radio-laggy".to_string();
    user.max_connections = 1;
    let target = test_target("test");
    let input = ConfigInput {
        name: Arc::from("test-radio"),
        input_type: shared::model::InputType::MusicRadio,
        enabled: true,
        radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
        ..ConfigInput::default()
    };
    let channel = StreamChannel {
        target_id: 1,
        virtual_id: 42,
        provider_id: 0,
        input_name: Arc::from("test-radio"),
        item_type: PlaylistItemType::Live,
        cluster: XtreamCluster::Live,
        group: Arc::from("test-radio"),
        title: Arc::from("Jazz"),
        url: Arc::from("radio://test-radio::Jazz"),
        ..StreamChannel::default()
    };

    let fingerprint = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55151".parse().unwrap());
    let token = create_session_fingerprint(&fingerprint, &user.username, 42, false);
    let response = radio_stream_response_guarded(
        &fingerprint,
        &state,
        channel,
        "test-radio::Jazz",
        &axum::http::HeaderMap::default(),
        &input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        Some(token.as_str()),
        None,
        None,
        None,
        false,
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(state.active_users.user_connections(&user.username).await, 1, "listener holds the user slot");

    // The fake encoder writes one chunk; the body is never polled, so
    // the listener cursor stays behind what follows.
    let fanout = pipeline.fanout();
    assert_eq!(fanout.capacity(), 16);
    for _ in 0..200 {
        if fanout.next_seq() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fanout.next_seq(), 1, "first chunk landed in the ring");
    // Twenty more chunks push the retained window past the unread cursor.
    for _ in 0..20 {
        fanout.write(vec![b'x'; 100], None);
    }
    assert_eq!(fanout.oldest_seq(), 5, "seq 0 fell out of the 16 chunk window");

    // The body finishes at once: the lagged reader gets no live bytes.
    let body = response.into_body();
    let collected =
        tokio::time::timeout(Duration::from_secs(5), body.collect()).await.expect("lagged body must finish");
    let collected = collected.expect("lagged body collect succeeds");
    assert_eq!(collected.to_bytes().len(), 0, "no byte reaches a listener that lagged out");

    for _ in 0..100 {
        if state.active_users.user_connections(&user.username).await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state.active_users.user_connections(&user.username).await, 0, "lag end releases admission");
}

#[tokio::test]
async fn radio_station_stop_closes_connected_listener_stream() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let pipeline = FakePipeline::new();
    let (station, supervisor) = fake_station(pipeline.clone(), 192).await;

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let mut body = Box::pin(radio_body_stream(listener, false));
    let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(first.len(), 20_000);

    station.stop().await;
    assert_eq!(pipeline.stops(), 1);
    assert!(!supervisor.is_running().await);
    let ended = tokio::time::timeout(Duration::from_secs(1), body.next()).await.expect("stop must end body stream");
    assert!(ended.is_none(), "listener body must finish when station stops");
}

/// An encoder stand-in that stays alive until the gate file
/// named by `TULIPROX_TEST_ENCODER_GATE` appears, then exits.
#[cfg(unix)]
fn gated_encoder_script(dir: &std::path::Path) -> PathBuf {
    let script = dir.join("gated-encoder.sh");
    tuliprox_channels::test_support::write_executable_script(
        &script,
        "#!/bin/sh\nwhile [ ! -e \"$TULIPROX_TEST_ENCODER_GATE\" ]; do sleep 0.02; done\nexit 0\n",
    );
    script
}

#[cfg(unix)]
#[tokio::test]
async fn dead_encoder_on_radio_station_reports_failure_and_closes_listener() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let gate = temp.path().join("encoder-gate");
    std::env::set_var("TULIPROX_TEST_ENCODER_GATE", &gate);
    let cfg = station_config(192);
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), cfg.clone()));
    let settings = AudioSettings {
        ffmpeg_path: gated_encoder_script(temp.path()),
        stall_timeout: Duration::from_secs(30),
        stop_timeout: Duration::from_secs(5),
        ..AudioSettings::default()
    };
    let station_ref = Arc::downgrade(&station);
    let builder: RuntimeBuilder = Arc::new(move |cfg, tracks, playout, limiter, shared_fanout| {
        let shared_tracks = Arc::new(std::sync::RwLock::new(
            tracks
                .values()
                .map(|track| {
                    (
                        track.candidate_id.clone(),
                        TrackInfo::new(
                            track.path.clone(),
                            tuliprox_channels::audio::pipeline::format_track_title(&track.artist, &track.title),
                            track.duration_ms,
                        ),
                    )
                })
                .collect(),
        ));
        let shared_candidates = Arc::new(std::sync::RwLock::new(
            tracks
                .values()
                .map(|track| PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone()))
                .collect(),
        ));
        let shared_playout = playout.map(|p| Arc::new(std::sync::Mutex::new(p.clone())));
        RadioStation::build_runtime_with_settings(
            cfg,
            shared_tracks,
            shared_candidates,
            shared_playout,
            limiter,
            shared_fanout,
            &station_ref,
            settings.clone(),
        )
    });
    station.inner.lock().await.builder = Some(builder);

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let mut body = Box::pin(radio_body_stream(listener, false));
    // Release the encoder only after the session is installed.
    std::fs::write(&gate, b"").unwrap();
    let ended =
        tokio::time::timeout(Duration::from_secs(2), body.next()).await.expect("dead encoder must close listener body");
    assert!(ended.is_none());

    let runtime = station.current_runtime().await.expect("runtime");
    let started = tokio::time::Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        if !runtime.is_running().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!runtime.is_running().await, "dead encoder must report failure to supervisor");
    // No retry assertion here: whether the backoff still covers
    // the next listen depends on real elapsed time, and the
    // paused-clock supervisor tests own the retry timing.
}

#[tokio::test]
async fn saturated_cold_listen_releases_published_track_maps() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline, 192).await;
    let storage = temp.path().to_string_lossy().into_owned();

    let saturated = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(0), &storage).await;
    assert_eq!(saturated.err().unwrap(), RadioListenError::Saturated);

    let inner = station.inner.lock().await;
    assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "saturated cold listen keeps no track map");
    assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "saturated cold listen keeps no candidates");
    assert_eq!(inner.tracks.len(), 0, "saturated cold listen keeps no test track map");
}

#[tokio::test]
async fn saturated_second_listen_keeps_pending_start_track_maps() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
    let gate = Arc::new(RunningGate::default());
    gate.arm();
    let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
    station.inner.lock().await.builder = Some(recording_builder_with_gate(Arc::clone(&builds), Arc::clone(&gate)));
    let station_first = Arc::clone(&station);
    let storage_first = storage.clone();
    let first = tokio::spawn(async move {
        station_first.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage_first).await
    });
    gate.entered().await;
    // A second cold listen publishes newer maps and fails on the
    // saturated limiter: it must not clear the maps the pending
    // first start still needs.
    let saturated = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(0), &storage).await;
    assert_eq!(saturated.err().unwrap(), RadioListenError::Saturated);
    gate.open();
    let listener = first.await.unwrap().unwrap();
    let inner = station.inner.lock().await;
    assert_eq!(inner.shared_tracks.read().unwrap().len(), 1, "the pending start keeps its track map");
    assert_eq!(inner.shared_candidates.read().unwrap().len(), 1, "the pending start keeps its candidates");
    drop(listener);
}

#[tokio::test]
async fn cancelled_cold_listen_releases_published_track_maps() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
    let gate = Arc::new(RunningGate::default());
    gate.arm();
    let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
    station.inner.lock().await.builder = Some(recording_builder_with_gate(Arc::clone(&builds), Arc::clone(&gate)));
    let station_first = Arc::clone(&station);
    let storage_first = storage.clone();
    let first = tokio::spawn(async move {
        station_first.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage_first).await
    });
    gate.entered().await;
    assert_eq!(station.inner.lock().await.shared_tracks.read().unwrap().len(), 1, "maps published before the wait");
    first.abort();
    // The cancellation rollback runs on a spawned task; poll
    // until it lands instead of assuming a fixed delay.
    for _ in 0..200 {
        if station.inner.lock().await.shared_tracks.read().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let inner = station.inner.lock().await;
    assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "cancelled cold listen releases its maps");
    assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "cancelled cold listen releases its candidates");
}

#[tokio::test]
async fn stale_listen_generation_is_refused_without_starting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
    let stale_generation = station.inner.lock().await.config_generation;
    station.apply_config(station_config(320)).await;

    let refused = station
        .listen_on_tracks_fenced(Arc::new(vec![fake_track()]), TranscodeLimiter::new(4), &storage, stale_generation)
        .await;
    assert!(matches!(refused, Err(RadioListenError::Unavailable(_))), "stale listen must be refused");
    assert_eq!(instances.count(), 0, "stale listen builds no pipeline");

    let current_generation = station.inner.lock().await.config_generation;
    let listener = station
        .listen_on_tracks_fenced(Arc::new(vec![fake_track()]), TranscodeLimiter::new(4), &storage, current_generation)
        .await
        .unwrap();
    drop(listener);
    assert_eq!(instances.count(), 1);
}

#[tokio::test]
async fn head_request_never_starts_the_radio_pipeline() {
    use crate::api::api_utils::radio_stream_response_guarded;
    use axum::response::IntoResponse;

    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config =
        Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
    *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

    let mut user = ProxyUserCredentials::default();
    user.username = "head-alice".to_string();
    user.max_connections = 1;
    let target = test_target("test");
    let input = ConfigInput {
        name: Arc::from("test-radio"),
        input_type: shared::model::InputType::MusicRadio,
        enabled: true,
        radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
        ..ConfigInput::default()
    };
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(input.clone())],
        ..tuliprox_core::model::SourcesConfig::default()
    }));
    let channel = StreamChannel {
        target_id: 1,
        virtual_id: 42,
        provider_id: 0,
        input_name: Arc::from("test-radio"),
        item_type: PlaylistItemType::Live,
        cluster: XtreamCluster::Live,
        group: Arc::from("test-radio"),
        title: Arc::from("Jazz"),
        url: Arc::from("radio://test-radio::Jazz"),
        ..StreamChannel::default()
    };
    let fingerprint = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55211".parse().unwrap());
    let response = radio_stream_response_guarded(
        &fingerprint,
        &state,
        channel,
        "test-radio::Jazz",
        &axum::http::HeaderMap::default(),
        &input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        None,
        None,
        None,
        None,
        true,
    )
    .await
    .into_response();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(response.headers().get("content-type").unwrap(), "audio/mpeg");
    assert_eq!(response.headers().get("icy-name").unwrap(), "Jazz");
    assert_eq!(pipeline.starts(), 0, "HEAD must not start the station pipeline");
    assert_eq!(state.active_users.user_connections(&user.username).await, 0, "HEAD must not take a user slot");
}

#[tokio::test]
async fn exhausted_user_slot_is_refused_before_the_pipeline_starts() {
    use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
    use axum::response::IntoResponse;

    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config =
        Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let jazz_pipeline = FakePipeline::new();
    let (jazz, _supervisor) = fake_station(jazz_pipeline.clone(), 192).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&jazz));

    let blues_instances = FakeInstances::new();
    let mut blues_config = station_config(192);
    blues_config.name = Arc::from("Blues");
    let blues = Arc::new(RadioStation::new("test-radio::Blues".to_string(), blues_config));
    blues.inner.lock().await.builder = Some(blues_instances.builder());
    state.radio.stations.lock().await.insert("test-radio::Blues".to_string(), Arc::clone(&blues));
    *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

    let mut user = ProxyUserCredentials::default();
    user.username = "race-alice".to_string();
    user.max_connections = 1;
    let target = test_target("test");
    let input = ConfigInput {
        name: Arc::from("test-radio"),
        input_type: shared::model::InputType::MusicRadio,
        enabled: true,
        radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
        ..ConfigInput::default()
    };
    let channel = |title: &str, url: &str| StreamChannel {
        target_id: 1,
        virtual_id: 42,
        provider_id: 0,
        input_name: Arc::from("test-radio"),
        item_type: PlaylistItemType::Live,
        cluster: XtreamCluster::Live,
        group: Arc::from("test-radio"),
        title: Arc::from(title),
        url: Arc::from(url),
        ..StreamChannel::default()
    };

    let first_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55221".parse().unwrap());
    let first_token = create_session_fingerprint(&first_fp, &user.username, 42, false);
    let first = radio_stream_response_guarded(
        &first_fp,
        &state,
        channel("Jazz", "radio://test-radio::Jazz"),
        "test-radio::Jazz",
        &axum::http::HeaderMap::default(),
        &input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        Some(first_token.as_str()),
        None,
        None,
        None,
        false,
    )
    .await
    .into_response();
    assert_eq!(first.status(), axum::http::StatusCode::OK);
    assert_eq!(state.active_users.user_connections(&user.username).await, 1);

    let second_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55222".parse().unwrap());
    let second_token = create_session_fingerprint(&second_fp, &user.username, 43, false);
    let mut blues_channel = channel("Blues", "radio://test-radio::Blues");
    blues_channel.virtual_id = 43;
    let _second = radio_stream_response_guarded(
        &second_fp,
        &state,
        blues_channel,
        "test-radio::Blues",
        &axum::http::HeaderMap::default(),
        &input,
        &target,
        &user,
        UserConnectionPermission::Allowed,
        crate::api::model::ConnectionKind::Normal,
        Some(second_token.as_str()),
        None,
        None,
        None,
        false,
    )
    .await
    .into_response();
    assert_eq!(blues_instances.count(), 0, "the refused listener must not build or start the Blues pipeline");
    assert_eq!(state.active_users.user_connections(&user.username).await, 1);
}

#[tokio::test]
async fn listen_with_only_zero_duration_tracks_leaves_no_shared_maps() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, _supervisor) = fake_station(FakePipeline::new(), 192).await;
    {
        let mut inner = station.inner.lock().await;
        inner.runtime = None;
    }
    let mut silent = fake_track();
    silent.duration_ms = 0;
    let refused = station.listen_on_tracks(vec![silent], TranscodeLimiter::new(4), &storage).await;
    assert!(
        matches!(&refused, Err(RadioListenError::Unavailable(message)) if message.contains("no probed duration")),
        "zero-duration tracks name the missing duration"
    );
    let inner = station.inner.lock().await;
    assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "refused listen leaves no published tracks");
    assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "refused listen leaves no candidates");
}

#[tokio::test]
async fn listener_guard_drop_outside_a_runtime_still_unsubscribes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
    let runtime = RecordingRuntime::new(RingFanout::new(16), false);
    let probe = Arc::clone(&runtime);
    let runtime_dyn: Arc<dyn StationRuntime> = runtime;
    station.inner.lock().await.runtime = Some(runtime_dyn);

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(probe.subscribers.load(Ordering::SeqCst), 1, "listen subscribes once");
    let guard = listener.guard;
    std::thread::spawn(move || drop(guard)).join().expect("drop thread joins");

    for _ in 0..200 {
        if probe.subscribers.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(probe.subscribers.load(Ordering::SeqCst), 0, "guard dropped off-runtime still unsubscribes");
}

#[tokio::test]
async fn a_starting_runtime_is_not_rejected_as_saturated() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
    let runtime = RecordingRuntime::new(RingFanout::new(16), true);
    let subscribes = Arc::clone(&runtime.subscribes);
    let runtime_dyn: Arc<dyn StationRuntime> = runtime;
    station.inner.lock().await.runtime = Some(runtime_dyn);

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(0), &storage).await.unwrap();
    assert_eq!(subscribes.load(Ordering::SeqCst), 1, "joining the starting pipeline subscribes once");
    drop(listener);
}

#[test]
fn listener_guard_drop_outside_a_runtime_does_not_panic() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
    let recording = RecordingRuntime::new(RingFanout::new(16), false);
    recording.subscribers.store(1, Ordering::SeqCst);
    let runtime_dyn: Arc<dyn StationRuntime> = recording.clone();
    let guard =
        ListenerGuard { station: Arc::downgrade(&station), runtime: runtime_dyn, handle: runtime.handle().clone() };
    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(guard)));
    assert!(dropped.is_ok(), "guard drop outside a Tokio runtime must not panic");
    runtime.block_on(async {
        for _ in 0..200 {
            if recording.subscribers.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    });
    assert_eq!(recording.subscribers.load(Ordering::SeqCst), 0, "off-runtime drop still unsubscribes");

    let late_recording = RecordingRuntime::new(RingFanout::new(16), false);
    late_recording.subscribers.store(1, Ordering::SeqCst);
    let late_runtime: Arc<dyn StationRuntime> = late_recording.clone();
    let late_handle = runtime.handle().clone();
    let late_guard = ListenerGuard { station: Arc::downgrade(&station), runtime: late_runtime, handle: late_handle };
    drop(runtime);
    let dropped_late = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(late_guard)));
    assert!(dropped_late.is_ok(), "guard drop after runtime shutdown must not panic");
}
