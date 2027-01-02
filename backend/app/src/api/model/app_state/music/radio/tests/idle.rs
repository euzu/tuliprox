use super::*;
use crate::api::model::app_state::music::radio::playout::SharedPlayout;

#[tokio::test]
async fn idle_handoff_seeds_paused_cursor_on_the_fresh_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let paused_config = RadioStationConfig { idle: RadioIdle::PauseOnIdle, ..station_config(192) };
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig {
                stations: vec![RadioStationConfig { filter: Some("Genre = \"Jazz\"".to_string()), ..paused_config }],
            }),
            ..ConfigInput::default()
        })],
        ..tuliprox_core::model::SourcesConfig::default()
    }));
    state.radio.sync(&state).await;
    state.radio.bind_app_state(&state).await;
    let mut jazz = fake_track();
    jazz.genre = "Jazz".to_string();
    state.radio.seed_catalog_for_test(vec![jazz]).await;
    let station = state.radio.station("test-radio::Jazz").await.unwrap();
    let instances = FakeInstances::new();
    station.inner.lock().await.builder = Some(instances.builder());

    let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
    drop(listener);
    for _ in 0..100 {
        if instances.supervisor(0).subscriber_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    station
        .apply_config(RadioStationConfig {
            filter: Some("Genre = \"Jazz\"".to_string()),
            bitrate_kbps: 256,
            idle: RadioIdle::PauseOnIdle,
            ..station_config(192)
        })
        .await;
    station.on_item_boundary("track-1", 0).await.unwrap();

    assert_eq!(instances.count(), 2, "the handoff installs a fresh runtime");
    let paused = instances.supervisor(1).paused_position().await.expect("fresh runtime carries the paused cursor");
    assert_eq!(paused.0, "track-1");
    assert!(paused.1 < 3_600_000, "the seeded offset lands inside the boundary track: {paused:?}");
    assert!(paused.2.is_some(), "the seeded cursor names its occurrence: {paused:?}");
}

#[tokio::test(start_paused = true)]
async fn idle_stop_releases_the_shared_track_maps() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
    drop(listener);
    for _ in 0..60 {
        tokio::time::advance(Duration::from_secs(1)).await;
        if instances.supervisor(0).subscriber_count().await == 0
            && station.inner.lock().await.shared_tracks.read().unwrap().is_empty()
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    let inner = station.inner.lock().await;
    assert_eq!(
        inner.shared_tracks.read().unwrap().len(),
        0,
        "idle stop releases shared tracks for the process lifetime"
    );
    assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "idle stop releases shared candidates");
}

#[tokio::test(start_paused = true)]
async fn idle_release_keeps_the_runtime_until_the_encoder_has_stopped() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    instances.pipeline(0).stop_delay_ms.store(5_000, Ordering::SeqCst);
    drop(listener);
    for _ in 0..120 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if station.inner.lock().await.runtime.is_none() {
            break;
        }
    }
    assert!(station.inner.lock().await.runtime.is_none(), "the idle release drops the runtime");
    assert_eq!(instances.pipeline(0).stops(), 1, "the runtime goes only after its encoder stopped");
}

fn second_fake_track() -> RadioTrack {
    let mut track = fake_track();
    track.candidate_id = "track-2".to_string();
    track.title = "Money".to_string();
    track
}

#[tokio::test(start_paused = true)]
async fn idle_stop_drops_playout_and_runtime_and_next_listen_reloads_the_same_item() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;
    let listener = station
        .listen_on_tracks(vec![fake_track(), second_fake_track()], TranscodeLimiter::new(4), &storage)
        .await
        .unwrap();
    let before = {
        let inner = station.inner.lock().await;
        let playout = inner.playout.as_ref().expect("playout installed");
        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.item_at(now_ms()).expect("current item").0.candidate_id.clone()
    };
    drop(listener);
    for _ in 0..120 {
        tokio::time::advance(Duration::from_secs(1)).await;
        {
            let inner = station.inner.lock().await;
            if inner.runtime.is_none() && inner.playout.is_none() {
                break;
            }
        }
        tokio::task::yield_now().await;
    }
    {
        let inner = station.inner.lock().await;
        assert!(inner.runtime.is_none(), "idle stop drops the runtime handle");
        assert!(inner.playout.is_none(), "idle stop drops the playout object");
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "idle stop releases shared tracks");
        assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "idle stop releases shared candidates");
    }
    assert_eq!(instances.count(), 1);
    let listener = station
        .listen_on_tracks(vec![fake_track(), second_fake_track()], TranscodeLimiter::new(4), &storage)
        .await
        .unwrap();
    assert_eq!(instances.count(), 2, "the next listen builds a fresh runtime after the idle drop");
    let after = {
        let inner = station.inner.lock().await;
        let playout = inner.playout.as_ref().expect("playout reloaded");
        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.item_at(now_ms()).expect("current item").0.candidate_id.clone()
    };
    assert_eq!(after, before, "the reloaded persisted playout resolves the same current item");
    drop(listener);
}

#[tokio::test(start_paused = true)]
async fn keep_running_station_keeps_playout_and_runtime_after_last_listener() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline, 192).await;
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let runtime_before = station.inner.lock().await.runtime.clone().expect("runtime installed");
    drop(listener);
    for _ in 0..90 {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    flush_tasks().await;
    let inner = station.inner.lock().await;
    assert!(inner.playout.is_some(), "KeepRunning keeps its playout object");
    assert!(
        inner.runtime.as_ref().is_some_and(|runtime| Arc::ptr_eq(runtime, &runtime_before)),
        "KeepRunning keeps its runtime handle"
    );
    assert_eq!(inner.shared_tracks.read().unwrap().len(), 1, "KeepRunning keeps the published track map");
}

#[tokio::test(start_paused = true)]
async fn pause_on_idle_resumes_the_paused_occurrence_after_the_idle_drop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let instances = FakeInstances::new();
    let station = RadioStation::new(
        "test-radio::Jazz".to_string(),
        RadioStationConfig { idle: RadioIdle::PauseOnIdle, ..station_config_on_demand(192, RadioFormat::Mp3) },
    );
    station.inner.lock().await.builder = Some(instances.builder());
    let station = Arc::new(station);
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    drop(listener);
    let mut paused = None;
    for _ in 0..120 {
        tokio::time::advance(Duration::from_secs(1)).await;
        paused = instances.supervisor(0).paused_position().await;
        if paused.is_some() {
            break;
        }
        tokio::task::yield_now().await;
    }
    let paused = paused.expect("paused cursor recorded at the idle stop");
    for _ in 0..120 {
        tokio::time::advance(Duration::from_secs(1)).await;
        if station.inner.lock().await.runtime.is_none() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(station.inner.lock().await.runtime.is_none(), "idle stop drops the runtime handle");
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(instances.count(), 2, "the next listen builds a fresh runtime after the idle drop");
    assert_eq!(
        instances.pipeline(1).last_start(),
        Some(paused),
        "the fresh runtime starts at the paused occurrence carried across the drop"
    );
    drop(listener);
}

/// Test runtime with atomic idle state and a one-shot gate on
/// the first `is_starting` read. The gate holds the idle
/// release inside its pre-check while the test lands the
/// subscribe its later reads must observe.
struct IdleGateRuntime {
    subscribers: std::sync::atomic::AtomicUsize,
    running: std::sync::atomic::AtomicBool,
    gate_armed: std::sync::atomic::AtomicBool,
    gate_entered: std::sync::atomic::AtomicBool,
    gate_open: std::sync::atomic::AtomicBool,
    subscribe_held: std::sync::atomic::AtomicBool,
    subscribe_entered: std::sync::atomic::AtomicBool,
    fanout: RingFanout<Vec<u8>>,
}

impl IdleGateRuntime {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            subscribers: std::sync::atomic::AtomicUsize::new(0),
            running: std::sync::atomic::AtomicBool::new(false),
            gate_armed: std::sync::atomic::AtomicBool::new(true),
            gate_entered: std::sync::atomic::AtomicBool::new(false),
            gate_open: std::sync::atomic::AtomicBool::new(false),
            subscribe_held: std::sync::atomic::AtomicBool::new(false),
            subscribe_entered: std::sync::atomic::AtomicBool::new(false),
            fanout: RingFanout::new(16),
        })
    }
}

impl StationRuntime for IdleGateRuntime {
    fn subscribe<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            self.subscribe_entered.store(true, Ordering::SeqCst);
            // A sleep lets the paused test clock advance; a yield loop would hold it.
            while self.subscribe_held.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            self.subscribers.fetch_add(1, Ordering::SeqCst);
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        })
    }

    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ =
                self.subscribers.try_update(Ordering::SeqCst, Ordering::SeqCst, |count| Some(count.saturating_sub(1)));
        })
    }

    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(std::future::ready(self.running.load(Ordering::SeqCst)))
    }

    fn is_starting(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            if self.gate_armed.swap(false, Ordering::SeqCst) {
                self.gate_entered.store(true, Ordering::SeqCst);
                while !self.gate_open.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            }
            false
        })
    }

    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
        Box::pin(std::future::ready(self.subscribers.load(Ordering::SeqCst)))
    }

    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move { self.subscribers.store(count, Ordering::SeqCst) })
    }

    fn start_boundary<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        })
    }

    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move { self.running.store(false, Ordering::SeqCst) })
    }

    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move { self.running.store(false, Ordering::SeqCst) })
    }

    fn on_item_boundary<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }

    fn codec(&self) -> CodecKind { CodecKind::Mp3 }
}

#[tokio::test(start_paused = true)]
async fn idle_release_keeps_runtime_and_playout_when_a_listener_subscribes_after_the_pre_check() {
    let gate_runtime = IdleGateRuntime::new();
    let runtime_dyn: Arc<dyn StationRuntime> = gate_runtime.clone();
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    let candidates = vec![PlayoutCandidate::new("track-1".to_string(), 3_600_000, "Time".to_string())];
    let shared_playout: SharedPlayout = Arc::new(std::sync::Mutex::new(Playout::build(
        &StaticResolver::new(candidates),
        tuliprox_channels::AnyEnumerator::chronological(),
        now_ms(),
    )));
    let publish_generation = {
        let mut inner = station.inner.lock().await;
        inner.runtime = Some(runtime_dyn.clone());
        inner.playout = Some(shared_playout.clone());
        inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).insert(
            "track-1".to_string(),
            TrackInfo::new(PathBuf::from("/music/song.mp3"), "Time".to_string(), 3_600_000),
        );
        inner.publish_generation
    };
    let release = {
        let station_ref = Arc::downgrade(&station);
        let runtime = runtime_dyn.clone();
        tokio::spawn(async move {
            RadioStation::release_shared_maps_after_idle(station_ref, runtime, publish_generation).await;
        })
    };
    for _ in 0..120 {
        if gate_runtime.gate_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    assert!(gate_runtime.gate_entered.load(Ordering::SeqCst), "the release pre-check reaches the gated read");
    // The listener completes its subscribe between the
    // pre-check reads and the station lock.
    gate_runtime.subscribers.store(1, Ordering::SeqCst);
    gate_runtime.running.store(true, Ordering::SeqCst);
    gate_runtime.gate_open.store(true, Ordering::SeqCst);
    for _ in 0..120 {
        if release.is_finished() {
            break;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    assert!(release.is_finished(), "the release loop ends after its retries");
    let inner = station.inner.lock().await;
    assert!(
        inner.runtime.as_ref().is_some_and(|runtime| Arc::ptr_eq(runtime, &runtime_dyn)),
        "the subscribed runtime stays installed"
    );
    assert!(
        inner.playout.as_ref().is_some_and(|playout| Arc::ptr_eq(playout, &shared_playout)),
        "the playout stays installed"
    );
    assert_eq!(inner.shared_tracks.read().unwrap().len(), 1, "the published tracks stay");
}

#[tokio::test(start_paused = true)]
async fn idle_release_keeps_the_runtime_while_a_warm_listen_waits_to_subscribe() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let gate_runtime = IdleGateRuntime::new();
    gate_runtime.gate_armed.store(false, Ordering::SeqCst);
    gate_runtime.running.store(true, Ordering::SeqCst);
    gate_runtime.subscribe_held.store(true, Ordering::SeqCst);
    let runtime_dyn: Arc<dyn StationRuntime> = gate_runtime.clone();
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    let publish_generation = {
        let mut inner = station.inner.lock().await;
        inner.runtime = Some(runtime_dyn.clone());
        inner.playout = Some(Arc::new(std::sync::Mutex::new(Playout::build(
            &StaticResolver::new(vec![PlayoutCandidate::new("track-1".to_string(), 3_600_000, "Time".to_string())]),
            tuliprox_channels::AnyEnumerator::chronological(),
            now_ms(),
        ))));
        inner.publish_generation
    };
    let listen = {
        let station = Arc::clone(&station);
        tokio::spawn(
            async move { station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await },
        )
    };
    for _ in 0..120 {
        if gate_runtime.subscribe_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(gate_runtime.subscribe_entered.load(Ordering::SeqCst), "the warm listen reaches its subscribe");
    // The idle timer stops the pipeline while the listen waits.
    gate_runtime.running.store(false, Ordering::SeqCst);
    RadioStation::release_shared_maps_after_idle(Arc::downgrade(&station), runtime_dyn.clone(), publish_generation)
        .await;
    assert!(
        station.inner.lock().await.runtime.as_ref().is_some_and(|runtime| Arc::ptr_eq(runtime, &runtime_dyn)),
        "the runtime stays installed for the waiting listen"
    );
    gate_runtime.subscribe_held.store(false, Ordering::SeqCst);
    let listener = listen.await.expect("listen task").expect("listener");
    let inner = station.inner.lock().await;
    assert_eq!(inner.pending_starts, 0, "the listen hands its pin back");
    assert!(inner.runtime.as_ref().is_some_and(|runtime| Arc::ptr_eq(runtime, &listener.guard.runtime)));
}

#[tokio::test(start_paused = true)]
async fn idle_release_saves_a_dirty_playout_before_dropping_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;
    station.set_app_state(Arc::downgrade(&state));
    let tracks = vec![fake_track(), second_fake_track()];
    let listener = station.listen_on_tracks(tracks.clone(), TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(instances.count(), 1);
    let (saved_generation, saved_horizon_end) = {
        let inner = station.inner.lock().await;
        let playout = inner.playout.as_ref().expect("playout installed");
        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!guard.is_dirty(), "the listen persists its playout");
        (guard.mutation_generation(), guard.horizon_end_ms().expect("saved horizon end"))
    };
    let (mutated_items, mutated_anchor, mutated_horizon_end, current_id) = {
        let inner = station.inner.lock().await;
        let playout = inner.playout.as_ref().expect("playout installed");
        let mut guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let candidates: Vec<PlayoutCandidate> = tracks
            .iter()
            .map(|track| {
                PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone())
                    .with_group(track.album_artist.clone())
            })
            .collect();
        assert!(
            guard.ensure_horizon_from(&candidates, 0, now_ms().saturating_add(30 * 24 * 60 * 60 * 1000)),
            "the extension mutates the schedule"
        );
        assert!(guard.is_dirty(), "the extension leaves unsaved mutations");
        assert_eq!(guard.mutation_generation(), saved_generation.saturating_add(1));
        (
            guard.data().items,
            guard.anchor_utc_ms(),
            guard.horizon_end_ms().expect("mutated horizon end"),
            guard.item_at(now_ms()).expect("current item").0.candidate_id.clone(),
        )
    };
    assert!(mutated_horizon_end > saved_horizon_end, "the mutation extends the saved horizon");
    drop(listener);
    for _ in 0..120 {
        tokio::time::advance(Duration::from_secs(1)).await;
        {
            let inner = station.inner.lock().await;
            if inner.runtime.is_none() && inner.playout.is_none() {
                break;
            }
        }
        tokio::task::yield_now().await;
    }
    {
        let inner = station.inner.lock().await;
        assert!(inner.runtime.is_none(), "idle stop drops the runtime handle");
        assert!(inner.playout.is_none(), "idle stop drops the saved playout object");
    }
    let listener = station.listen_on_tracks(tracks, TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(instances.count(), 2, "the next listen builds a fresh runtime after the idle drop");
    let inner = station.inner.lock().await;
    let playout = inner.playout.as_ref().expect("playout reloaded");
    let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(guard.data().items, mutated_items, "the next listen resolves the mutated schedule");
    assert_eq!(guard.anchor_utc_ms(), mutated_anchor);
    assert_eq!(guard.horizon_end_ms(), Some(mutated_horizon_end));
    assert_eq!(guard.item_at(now_ms()).expect("current item").0.candidate_id.as_str(), current_id.as_str());
    drop(guard);
    drop(inner);
    drop(listener);
}
