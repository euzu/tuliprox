mod boundary;
mod catalog;
mod handoff;
mod idle;
mod listen;
mod playout;
mod registry;
mod visibility;

pub(super) use super::{
    catalog::load_music_catalog,
    registry::desired_stations,
    runtime::{
        PipelineFanout, RuntimeBuilder, StationPositionFuture, StationRuntime, StationSessionIdFuture,
        SupervisorRuntime,
    },
    *,
};
pub(super) use crate::{
    api::{api_utils::radio_body_stream, model::app_state::AppState},
    auth::Fingerprint,
    model::{Config, ConfigInput, ProxyUserCredentials, RadioStation as RadioStationConfig},
};
pub(super) use futures::StreamExt;
pub(super) use shared::model::{
    LibraryContentType, PlaylistItemType, ProcessingOrder, RadioFormat, RadioIdle, RadioOrder, StreamChannel,
    UserConnectionPermission, XtreamCluster,
};
pub(super) use std::{
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
pub(super) use tuliprox_channels::{
    supervisor::{IdlePolicy, SupervisorConfig, SupervisorError},
    AudioSettings, ChannelSupervisor, CodecKind, Playout, PlayoutCandidate, RingFanout, StaticResolver, TrackInfo,
    TranscodeLimiter,
};
pub(super) use tuliprox_core::model::ConfigTarget;
pub(super) use tuliprox_library::library::{resolve_metadata_storage_path, MediaMetadata};

pub(super) fn fake_track() -> RadioTrack {
    RadioTrack {
        candidate_id: "track-1".to_string(),
        path: PathBuf::from("/music/song.mp3"),
        artist: "Pink Floyd".to_string(),
        title: "Time".to_string(),
        album: "Dark Side".to_string(),
        album_artist: "Pink Floyd".to_string(),
        genre: "Rock".to_string(),
        cover_url: Some("/api/v1/library/thumbnail/track-1".to_string()),
        duration_ms: 3_600_000,
        track_no: Some(1),
    }
}

/// Delegating runtime with a fixed session id, boundary
/// recording, and an optionally blocking stop.
pub(super) struct DelegatingRuntime {
    pub(super) inner: Arc<dyn StationRuntime>,
    pub(super) session: u64,
    pub(super) boundary_calls: Arc<std::sync::Mutex<Vec<String>>>,
    pub(super) stop_entered: Arc<tokio::sync::Notify>,
    pub(super) stop_release: Arc<tokio::sync::Notify>,
    pub(super) stop_blocking: bool,
}

impl DelegatingRuntime {
    pub(super) fn new(inner: Arc<dyn StationRuntime>, session: u64) -> Self {
        Self {
            inner,
            session,
            boundary_calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            stop_entered: Arc::new(tokio::sync::Notify::new()),
            stop_release: Arc::new(tokio::sync::Notify::new()),
            stop_blocking: false,
        }
    }
}

impl StationRuntime for DelegatingRuntime {
    fn subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move { self.inner.subscribe(candidate_id, offset_ms).await })
    }

    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move { self.inner.unsubscribe().await })
    }

    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move { self.inner.is_running().await })
    }

    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
        Box::pin(async move { self.inner.subscriber_count().await })
    }

    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move { self.inner.seed_subscribers(count).await })
    }

    fn start_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move { self.inner.start_boundary(candidate_id, offset_ms).await })
    }

    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move { self.inner.mark_stopped().await })
    }

    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if self.stop_blocking {
                self.stop_entered.notify_one();
                self.stop_release.notified().await;
            }
            self.inner.stop().await;
        })
    }

    fn on_item_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move { self.inner.on_item_boundary(candidate_id, offset_ms).await })
    }

    fn on_item_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            self.boundary_calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(candidate_id.to_string());
            self.inner.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await
        })
    }

    fn session_id(&self) -> StationSessionIdFuture<'_> { Box::pin(std::future::ready(self.session)) }

    fn fanout(&self) -> RingFanout<Vec<u8>> { self.inner.fanout() }

    fn codec(&self) -> CodecKind { self.inner.codec() }
}

pub(super) fn station_config(bitrate_kbps: u16) -> RadioStationConfig {
    station_config_with_format(bitrate_kbps, RadioFormat::Mp3)
}

pub(super) fn station_config_with_format(bitrate_kbps: u16, format: RadioFormat) -> RadioStationConfig {
    RadioStationConfig {
        name: Arc::from("Jazz"),
        logo: None,
        filter: None,
        order: RadioOrder::Shuffle,
        format,
        bitrate_kbps,
        idle: RadioIdle::KeepRunning,
        ..Default::default()
    }
}

pub(super) async fn fake_station(
    pipeline: Arc<FakePipeline>,
    bitrate_kbps: u16,
) -> (Arc<RadioStation>, Arc<ChannelSupervisor<FakePipeline>>) {
    let supervisor = ChannelSupervisor::new(
        Arc::clone(&pipeline),
        SupervisorConfig { idle_policy: IdlePolicy::KeepRunning, ..SupervisorConfig::default() },
    );
    let station = RadioStation::new("test-radio::Jazz".to_string(), station_config(bitrate_kbps));
    let instances = FakeInstances::new();
    instances.seed(Arc::clone(&pipeline), Arc::clone(&supervisor));
    let runtime: Arc<dyn StationRuntime> =
        Arc::new(SupervisorRuntime { supervisor: Arc::clone(&supervisor), pipeline });
    {
        let mut inner = station.inner.lock().await;
        inner.runtime = Some(runtime);
        inner.builder = Some(instances.builder());
    }
    (Arc::new(station), supervisor)
}

/// A station whose runtimes come from its own fake instances
/// registry, so tests can watch every rebuilt pipeline.
pub(super) async fn fake_station_with_instances(
    bitrate_kbps: u16,
    format: RadioFormat,
) -> (Arc<RadioStation>, Arc<FakeInstances>) {
    let instances = FakeInstances::new();
    let station = RadioStation::new("test-radio::Jazz".to_string(), station_config_with_format(bitrate_kbps, format));
    station.inner.lock().await.builder = Some(instances.builder());
    (Arc::new(station), instances)
}

pub(super) fn test_target(name: &str) -> ConfigTarget {
    ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id: 1,
        enabled: true,
        name: name.to_string(),
        options: None,
        sort: None,
        filter: shared::foundation::Filter::default().into(),
        output: Vec::new(),
        rename: None,
        mapping_ids: None,
        mapping: Arc::new(arc_swap::ArcSwapOption::default()),
        favourites: None,
        processing_order: ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    }
}

pub(super) fn station_config_on_demand(bitrate_kbps: u16, format: RadioFormat) -> RadioStationConfig {
    RadioStationConfig {
        name: Arc::from("Jazz"),
        logo: None,
        filter: None,
        order: RadioOrder::Shuffle,
        format,
        bitrate_kbps,
        idle: RadioIdle::OnDemand,
        ..Default::default()
    }
}

pub(super) async fn fake_on_demand_station_with_instances(
    bitrate_kbps: u16,
    format: RadioFormat,
) -> (Arc<RadioStation>, Arc<FakeInstances>) {
    let instances = FakeInstances::new();
    let station = RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(bitrate_kbps, format));
    station.inner.lock().await.builder = Some(instances.builder());
    (Arc::new(station), instances)
}

pub(super) async fn flush_tasks() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

/// Test runtime that records the exact boundary starts it
/// receives, so a test can assert which track a rebuild plays.
/// One-shot gate on `subscribe_at`: the first caller announces
/// itself and waits until the test opens the gate.
#[derive(Default)]
pub(super) struct RunningGate {
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl RunningGate {
    pub(super) fn arm(&self) { self.armed.store(true, Ordering::SeqCst); }
    pub(super) fn open(&self) { self.release.notify_waiters(); }
    pub(super) async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.entered.notified())
            .await
            .expect("gated subscribe_at must be entered");
    }
    pub(super) async fn wait_if_armed(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_waiters();
            self.release.notified().await;
        }
    }
}

pub(super) type RecordedPositions = Arc<std::sync::Mutex<Vec<(String, u64, Option<u64>)>>>;
pub(super) type RecordedPosition = Arc<std::sync::Mutex<Option<(String, u64, Option<u64>)>>>;

pub(super) struct RecordingRuntime {
    pub(super) fanout: RingFanout<Vec<u8>>,
    pub(super) starting: bool,
    pub(super) running: std::sync::atomic::AtomicBool,
    pub(super) subscribers: std::sync::atomic::AtomicUsize,
    pub(super) boundary_starts: Arc<std::sync::Mutex<Vec<(String, u64)>>>,
    pub(super) subscribes: Arc<std::sync::atomic::AtomicUsize>,
    pub(super) subscribed: RecordedPositions,
    pub(super) seeded: RecordedPositions,
    pub(super) live_position: RecordedPosition,
    pub(super) paused: RecordedPosition,
    pub(super) running_gate: Arc<RunningGate>,
}

impl RecordingRuntime {
    pub(super) fn new(fanout: RingFanout<Vec<u8>>, starting: bool) -> Arc<Self> {
        Self::with_gate(fanout, starting, Arc::new(RunningGate::default()))
    }

    pub(super) fn with_gate(fanout: RingFanout<Vec<u8>>, starting: bool, running_gate: Arc<RunningGate>) -> Arc<Self> {
        Arc::new(Self {
            fanout,
            starting,
            running: std::sync::atomic::AtomicBool::new(false),
            subscribers: std::sync::atomic::AtomicUsize::new(0),
            boundary_starts: Arc::new(std::sync::Mutex::new(Vec::new())),
            subscribes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            subscribed: Arc::new(std::sync::Mutex::new(Vec::new())),
            seeded: Arc::new(std::sync::Mutex::new(Vec::new())),
            live_position: Arc::new(std::sync::Mutex::new(None)),
            paused: Arc::new(std::sync::Mutex::new(None)),
            running_gate,
        })
    }
}

impl StationRuntime for RecordingRuntime {
    fn subscribe<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            self.subscribes.fetch_add(1, Ordering::SeqCst);
            self.subscribers.fetch_add(1, Ordering::SeqCst);
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.subscribers.fetch_sub(1, Ordering::SeqCst);
        })
    }
    fn subscribe_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            self.running_gate.wait_if_armed().await;
            self.subscribed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((
                candidate_id.to_string(),
                offset_ms,
                start_utc_ms,
            ));
            *self.live_position.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((candidate_id.to_string(), offset_ms, start_utc_ms));
            self.subscribes.fetch_add(1, Ordering::SeqCst);
            self.subscribers.fetch_add(1, Ordering::SeqCst);
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(std::future::ready(self.running.load(Ordering::SeqCst)))
    }
    fn current_position(&self) -> StationPositionFuture<'_> {
        Box::pin(std::future::ready(
            self.live_position.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
        ))
    }
    fn paused_position(&self) -> StationPositionFuture<'_> {
        Box::pin(std::future::ready(self.paused.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()))
    }
    fn seed_paused_position<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let position = (candidate_id.to_string(), offset_ms, start_utc_ms);
            self.seeded.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(position.clone());
            *self.paused.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(position);
        })
    }
    fn is_starting(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(std::future::ready(self.starting))
    }
    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
        Box::pin(std::future::ready(self.subscribers.load(Ordering::SeqCst)))
    }
    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin({
            self.subscribers.store(count, Ordering::SeqCst);
            std::future::ready(())
        })
    }
    fn start_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            self.boundary_starts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((candidate_id.to_string(), offset_ms));
            self.running.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin({
            self.running.store(false, Ordering::SeqCst);
            std::future::ready(())
        })
    }
    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin({
            self.running.store(false, Ordering::SeqCst);
            std::future::ready(())
        })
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

pub(super) struct RecordedBuild {
    pub(super) config: RadioStationConfig,
    pub(super) snapshot_ids: Option<Vec<String>>,
    pub(super) boundary_starts: Arc<std::sync::Mutex<Vec<(String, u64)>>>,
    pub(super) subscribed: RecordedPositions,
    pub(super) live_position: RecordedPosition,
    pub(super) fanout: RingFanout<Vec<u8>>,
}

pub(super) fn recording_builder(builds: Arc<std::sync::Mutex<Vec<RecordedBuild>>>) -> RuntimeBuilder {
    recording_builder_with_gate(builds, Arc::new(RunningGate::default()))
}

pub(super) fn recording_builder_with_gate(
    builds: Arc<std::sync::Mutex<Vec<RecordedBuild>>>,
    gate: Arc<RunningGate>,
) -> RuntimeBuilder {
    Arc::new(move |cfg, _tracks, playout, _limiter, shared_fanout| {
        let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
        let runtime = RecordingRuntime::with_gate(fanout.clone(), false, Arc::clone(&gate));
        builds.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(RecordedBuild {
            config: cfg.clone(),
            snapshot_ids: playout.map(|p| p.items().iter().map(|item| item.candidate_id.clone()).collect()),
            boundary_starts: Arc::clone(&runtime.boundary_starts),
            subscribed: Arc::clone(&runtime.subscribed),
            live_position: Arc::clone(&runtime.live_position),
            fanout,
        });
        runtime
    })
}

pub(super) fn jazz_and_rock_tracks(rock_duration_ms: u64) -> (RadioTrack, RadioTrack) {
    let mut jazz = fake_track();
    jazz.candidate_id = "track-2".to_string();
    jazz.genre = "Jazz".to_string();
    jazz.title = "Blue".to_string();
    let mut rock = fake_track();
    rock.duration_ms = rock_duration_ms;
    (jazz, rock)
}

pub(super) fn sources_with_station_filter(filter: &str) -> Arc<tuliprox_core::model::SourcesConfig> {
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
}

pub(super) async fn jazz_station_listening(
    rock_duration_ms: u64,
) -> (tempfile::TempDir, Arc<AppState>, Arc<RadioStation>, Arc<std::sync::Mutex<Vec<RecordedBuild>>>, RadioListener) {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let (jazz, rock) = jazz_and_rock_tracks(rock_duration_ms);
    state.app_config.sources.store(sources_with_station_filter("Genre = \"Jazz\""));
    state.radio.sync(&state).await;
    state.radio.bind_app_state(&state).await;
    state.radio.seed_catalog_for_test(vec![rock, jazz]).await;
    let station = state.radio.station("test-radio::Jazz").await.unwrap();
    let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
    station.inner.lock().await.builder = Some(recording_builder(Arc::clone(&builds)));
    let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
    (temp, state, station, builds, listener)
}
