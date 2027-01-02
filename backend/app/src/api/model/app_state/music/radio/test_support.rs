use super::{
    runtime::{PipelineFanout, RuntimeBuilder, StationRuntime, SupervisorRuntime},
    RadioRegistry, RadioStation, RadioTrack,
};
use crate::model::RadioStation as RadioStationConfig;
use shared::model::RadioFormat;
use std::{sync::Arc, time::Duration};
use tuliprox_channels::{supervisor::IdlePolicy, ChannelSupervisor, CodecKind, RingFanout};

/// Fake pipeline for tests: writes one tagged audio chunk shortly
/// after start, then idles until stopped. No ffmpeg process runs.
pub(crate) struct FakePipeline {
    starts: std::sync::atomic::AtomicUsize,
    stops: std::sync::atomic::AtomicUsize,
    last_start: std::sync::Mutex<Option<(String, u64, Option<u64>)>>,
    fanout: RingFanout<Vec<u8>>,
    codec: CodecKind,
    bitrate_kbps: u16,
    marker: u8,
    pub(super) stop_delay_ms: std::sync::atomic::AtomicU64,
}

pub(crate) struct FakeHandle {
    writer: tokio::task::AbortHandle,
}

impl FakePipeline {
    pub(crate) fn new() -> Arc<Self> { Self::with_settings(CodecKind::Mp3, 192, b'a', None) }

    pub(crate) fn with_settings(
        codec: CodecKind,
        bitrate_kbps: u16,
        marker: u8,
        fanout: Option<RingFanout<Vec<u8>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            starts: std::sync::atomic::AtomicUsize::new(0),
            stops: std::sync::atomic::AtomicUsize::new(0),
            last_start: std::sync::Mutex::new(None),
            fanout: fanout.unwrap_or_else(|| RingFanout::new(16)),
            codec,
            bitrate_kbps,
            marker,
            stop_delay_ms: std::sync::atomic::AtomicU64::new(0),
        })
    }

    pub(crate) fn starts(&self) -> usize { self.starts.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn stops(&self) -> usize { self.stops.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn bitrate_kbps(&self) -> u16 { self.bitrate_kbps }

    pub(crate) fn last_start(&self) -> Option<(String, u64, Option<u64>)> {
        self.last_start.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

impl PipelineFanout for FakePipeline {
    fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }

    fn codec(&self) -> CodecKind { self.codec }
}

impl tuliprox_channels::supervisor::Pipeline for FakePipeline {
    type Handle = FakeHandle;

    async fn start(
        &self,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<Self::Handle, tuliprox_channels::PipelineError> {
        tokio::task::yield_now().await;
        *self.last_start.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((candidate_id.to_string(), offset_ms, start_utc_ms));
        self.starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let fanout = self.fanout.clone();
        let marker = self.marker;
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            fanout.write(vec![marker; 20_000], Some("Pink Floyd - Time".to_string()));
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        Ok(FakeHandle { writer: task.abort_handle() })
    }

    async fn stop(&self, handle: Self::Handle) {
        let delay = self.stop_delay_ms.load(std::sync::atomic::Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        handle.writer.abort();
    }
}

/// Every fake pipeline instance a test station built, in build
/// order, with the supervisor that drives it. A boundary rebuild
/// appends the next instance; tests read settings, starts, and
/// stops per instance.
pub(crate) struct FakeInstances {
    pub(super) pipelines: std::sync::Mutex<Vec<Arc<FakePipeline>>>,
    pub(super) supervisors: std::sync::Mutex<Vec<Arc<ChannelSupervisor<FakePipeline>>>>,
}

impl FakeInstances {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { pipelines: std::sync::Mutex::new(Vec::new()), supervisors: std::sync::Mutex::new(Vec::new()) })
    }

    pub(super) fn seed(&self, pipeline: Arc<FakePipeline>, supervisor: Arc<ChannelSupervisor<FakePipeline>>) {
        self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(pipeline);
        self.supervisors.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(supervisor);
    }

    /// The runtime builder a test station installs: each build
    /// creates a new fake instance from the station settings at
    /// build time and records it before handing out the runtime.
    pub(super) fn builder(self: &Arc<Self>) -> RuntimeBuilder {
        let instances = Arc::clone(self);
        Arc::new(move |station, _tracks, _playout, _limiter, shared_fanout| {
            let mut pipelines = instances.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let marker = b'a'.saturating_add(u8::try_from(pipelines.len()).unwrap_or(u8::MAX));
            let codec = match station.format {
                RadioFormat::Mp3 => CodecKind::Mp3,
                RadioFormat::Aac => CodecKind::Aac,
            };
            let pipeline = FakePipeline::with_settings(codec, station.bitrate_kbps, marker, shared_fanout);
            pipelines.push(Arc::clone(&pipeline));
            drop(pipelines);
            let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), RadioStation::supervisor_config(station));
            instances
                .supervisors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&supervisor));
            let runtime: Arc<dyn StationRuntime> = Arc::new(SupervisorRuntime { supervisor, pipeline });
            runtime
        })
    }

    pub(crate) fn count(&self) -> usize {
        self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    pub(crate) fn pipeline(&self, index: usize) -> Arc<FakePipeline> {
        Arc::clone(&self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn supervisor(&self, index: usize) -> Arc<ChannelSupervisor<FakePipeline>> {
        Arc::clone(&self.supervisors.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }
}

impl RadioRegistry {
    /// Seeds the catalog snapshot served to station resolutions.
    pub(crate) async fn seed_catalog_for_test(&self, tracks: Vec<RadioTrack>) {
        *self.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(tracks)));
    }

    /// Registers one station running on a fake pipeline and returns
    /// the pipeline so tests can count starts and stops.
    pub(crate) async fn register_fake_station_for_test(
        &self,
        station_id: &str,
        station: RadioStationConfig,
    ) -> Arc<FakePipeline> {
        let codec = match station.format {
            RadioFormat::Mp3 => CodecKind::Mp3,
            RadioFormat::Aac => CodecKind::Aac,
        };
        let pipeline = FakePipeline::with_settings(codec, station.bitrate_kbps, b'a', None);
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            tuliprox_channels::SupervisorConfig {
                idle_policy: IdlePolicy::KeepRunning,
                ..tuliprox_channels::SupervisorConfig::default()
            },
        );
        let entry = RadioStation::new(station_id.to_string(), station);
        let instances = FakeInstances::new();
        instances.seed(Arc::clone(&pipeline), Arc::clone(&supervisor));
        let runtime: Arc<dyn StationRuntime> =
            Arc::new(SupervisorRuntime { supervisor, pipeline: Arc::clone(&pipeline) });
        {
            let mut inner = entry.inner.lock().await;
            inner.runtime = Some(runtime);
            inner.builder = Some(instances.builder());
        }
        self.stations.lock().await.insert(station_id.to_string(), Arc::new(entry));
        pipeline
    }
}
