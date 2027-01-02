use super::{
    channel::TvChannel,
    registry::TvRegistry,
    runtime::{TvRuntime, TvRuntimeBuilder},
};
use crate::model::TvChannel as TvChannelConfig;
use bytes::Bytes;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tuliprox_channels::{
    supervisor::{SupervisorError, SupervisorStatus},
    ChannelSupervisor, HlsOrigin, RingFanout,
};

/// Fake TV pipeline for tests: registers a fixed number of
/// segments into its origin at start, then idles until stopped.
/// No ffmpeg process runs.
/// A one-shot gate for fake pipeline steps: the first caller parks
/// until the test opens the gate, later callers pass at once.
pub(crate) struct TestGate {
    entered: std::sync::atomic::AtomicBool,
    taken: std::sync::atomic::AtomicBool,
    release: tokio::sync::Notify,
}

impl TestGate {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: std::sync::atomic::AtomicBool::new(false),
            taken: std::sync::atomic::AtomicBool::new(false),
            release: tokio::sync::Notify::new(),
        })
    }

    pub(super) async fn pass_once(&self) {
        if !self.taken.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.entered.store(true, std::sync::atomic::Ordering::SeqCst);
            self.release.notified().await;
        }
    }

    pub(super) fn entered(&self) -> bool { self.entered.load(std::sync::atomic::Ordering::SeqCst) }

    pub(super) fn open(&self) { self.release.notify_one(); }

    pub(super) async fn wait_entered(&self) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if self.entered() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("gate was never entered");
    }
}

pub(crate) struct FakeTvPipeline {
    starts: std::sync::atomic::AtomicUsize,
    stops: std::sync::atomic::AtomicUsize,
    origin: Arc<HlsOrigin>,
    seed_segments: usize,
    fail_saturation: bool,
    width: u32,
    panic_on_start: std::sync::atomic::AtomicBool,
    start_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
}

impl FakeTvPipeline {
    pub(crate) fn new(origin: Arc<HlsOrigin>, seed_segments: usize, width: u32) -> Arc<Self> {
        Arc::new(Self {
            starts: std::sync::atomic::AtomicUsize::new(0),
            stops: std::sync::atomic::AtomicUsize::new(0),
            origin,
            seed_segments,
            fail_saturation: false,
            width,
            panic_on_start: std::sync::atomic::AtomicBool::new(false),
            start_gate: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn saturating(origin: Arc<HlsOrigin>) -> Arc<Self> {
        Arc::new(Self {
            starts: std::sync::atomic::AtomicUsize::new(0),
            stops: std::sync::atomic::AtomicUsize::new(0),
            origin,
            seed_segments: 0,
            fail_saturation: true,
            width: 1280,
            panic_on_start: std::sync::atomic::AtomicBool::new(false),
            start_gate: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn starts(&self) -> usize { self.starts.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn stops(&self) -> usize { self.stops.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn width(&self) -> u32 { self.width }

    pub(super) fn set_start_gate(&self, gate: Option<Arc<TestGate>>) {
        *self.start_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = gate;
    }

    pub(super) fn set_panic_on_start(&self, panic: bool) {
        self.panic_on_start.store(panic, std::sync::atomic::Ordering::SeqCst);
    }
}

impl tuliprox_channels::Pipeline for FakeTvPipeline {
    type Handle = ();

    async fn start(
        &self,
        _candidate_id: &str,
        _offset_ms: u64,
        _start_utc_ms: Option<u64>,
    ) -> Result<Self::Handle, tuliprox_channels::PipelineError> {
        assert!(!self.panic_on_start.load(std::sync::atomic::Ordering::SeqCst), "fake pipeline start panic");
        let gate = self.start_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(gate) = gate.as_ref() {
            gate.pass_once().await;
        }
        tokio::task::yield_now().await;
        self.starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_saturation {
            return Err(tuliprox_channels::PipelineError::new(tuliprox_channels::SATURATED_MESSAGE));
        }
        let dir = self.origin.dir().to_path_buf();
        tokio::fs::create_dir_all(&dir).await.map_err(|err| tuliprox_channels::PipelineError::new(err.to_string()))?;
        for index in 0..self.seed_segments {
            let name = tuliprox_channels::segment_file_name(index as u64);
            tokio::fs::write(dir.join(&name), b"segment-bytes")
                .await
                .map_err(|err| tuliprox_channels::PipelineError::new(err.to_string()))?;
            self.origin.register(tuliprox_channels::SegmentRecord::new(index as u64, 4000, false)).await;
        }
        Ok(())
    }

    async fn stop(&self, _handle: Self::Handle) { self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
}

/// Fake TS remuxer for tests: seeds fixed aligned chunks at start
/// (chunk i carries marker byte i at offset 4, two packets each),
/// then idles until stopped. No ffmpeg process runs.
pub(crate) struct FakeTvTsPipeline {
    starts: std::sync::atomic::AtomicUsize,
    fanout: std::sync::Mutex<RingFanout<Bytes>>,
    seed_chunks: usize,
}

impl FakeTvTsPipeline {
    pub(crate) fn new(seed_chunks: usize) -> Arc<Self> {
        Arc::new(Self {
            starts: std::sync::atomic::AtomicUsize::new(0),
            fanout: std::sync::Mutex::new(RingFanout::new(16)),
            seed_chunks,
        })
    }

    pub(crate) fn starts(&self) -> usize { self.starts.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn fanout(&self) -> RingFanout<Bytes> {
        self.fanout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

pub(super) fn fake_ts_chunk(marker: u8) -> Vec<u8> {
    let mut packet = vec![0xFFu8; 188];
    packet[0] = 0x47;
    packet[1] = 0x40;
    packet[2] = 0x00;
    packet[3] = 0x10;
    packet[4] = marker;
    [packet.clone(), packet].concat()
}

impl tuliprox_channels::Pipeline for FakeTvTsPipeline {
    type Handle = ();

    async fn start(
        &self,
        _candidate_id: &str,
        _offset_ms: u64,
        _start_utc_ms: Option<u64>,
    ) -> Result<Self::Handle, tuliprox_channels::PipelineError> {
        tokio::task::yield_now().await;
        self.starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let fanout = RingFanout::new(16);
        for index in 0..self.seed_chunks {
            #[allow(clippy::cast_possible_truncation)]
            fanout.write(Bytes::from(fake_ts_chunk(index as u8)), None);
        }
        *self.fanout.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = fanout;
        Ok(())
    }

    async fn stop(&self, _handle: Self::Handle) { tokio::task::yield_now().await; }
}

pub(crate) struct FakeRuntime {
    pub(super) supervisor: Arc<ChannelSupervisor<FakeTvPipeline>>,
    pub(super) pipeline: Arc<FakeTvPipeline>,
    pub(super) ts_supervisor: Arc<ChannelSupervisor<FakeTvTsPipeline>>,
    pub(super) ts_pipeline: Arc<FakeTvTsPipeline>,
    pub(super) encoder_subscribe_gate: Option<Arc<TestGate>>,
    pub(super) unsubscribe_gate: Option<Arc<TestGate>>,
    pub(super) stop_gate: Option<Arc<TestGate>>,
    pub(super) ts_subscribe_gate: Option<Arc<TestGate>>,
    pub(super) panic_on_stop: std::sync::atomic::AtomicBool,
}

impl FakeRuntime {
    pub(super) fn set_panic_on_stop(&self, panic: bool) {
        self.panic_on_stop.store(panic, std::sync::atomic::Ordering::SeqCst);
    }
}

impl TvRuntime for FakeRuntime {
    fn subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(gate) = self.encoder_subscribe_gate.as_ref() {
                gate.pass_once().await;
            }
            self.supervisor.subscribe(candidate_id, offset_ms).await
        })
    }

    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.supervisor);
        let gate = self.unsubscribe_gate.clone();
        Box::pin(async move {
            if let Some(gate) = gate.as_ref() {
                gate.pass_once().await;
            }
            supervisor.unsubscribe().await;
        })
    }

    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(self.supervisor.is_running())
    }

    fn status(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = SupervisorStatus> + Send + '_>> {
        Box::pin(self.supervisor.status())
    }

    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.supervisor);
        let ts_supervisor = Arc::clone(&self.ts_supervisor);
        let gate = self.stop_gate.clone();
        let panic_on_stop = self.panic_on_stop.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            assert!(!panic_on_stop, "fake runtime stop panic");
            if let Some(gate) = gate.as_ref() {
                gate.pass_once().await;
            }
            ts_supervisor.stop().await;
            supervisor.stop().await;
        })
    }

    fn on_item_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.on_item_boundary(candidate_id, offset_ms))
    }

    fn on_item_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms))
    }

    fn origin(&self) -> Arc<HlsOrigin> { Arc::clone(&self.pipeline.origin) }

    fn ts_subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(gate) = self.ts_subscribe_gate.as_ref() {
                gate.pass_once().await;
            }
            self.ts_supervisor.subscribe(candidate_id, offset_ms).await
        })
    }

    fn ts_unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.ts_supervisor);
        Box::pin(async move { supervisor.unsubscribe().await })
    }

    fn ts_fanout(&self) -> RingFanout<Bytes> { self.ts_pipeline.fanout() }

    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.mark_stopped())
    }

    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
        Box::pin(self.supervisor.subscriber_count())
    }

    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.seed_subscribers(count))
    }

    fn start_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.start_boundary(candidate_id, offset_ms))
    }

    fn start_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.start_boundary_at(candidate_id, offset_ms, start_utc_ms))
    }
}

/// Every fake pipeline instance a test channel built, in build
/// order, with the supervisor that drives it.
pub(crate) struct FakeTvInstances {
    base_dir: PathBuf,
    seed_segments: usize,
    pipelines: std::sync::Mutex<Vec<Arc<FakeTvPipeline>>>,
    supervisors: std::sync::Mutex<Vec<Arc<ChannelSupervisor<FakeTvPipeline>>>>,
    ts_pipelines: std::sync::Mutex<Vec<Arc<FakeTvTsPipeline>>>,
    ts_supervisors: std::sync::Mutex<Vec<Arc<ChannelSupervisor<FakeTvTsPipeline>>>>,
    runtimes: std::sync::Mutex<Vec<Arc<FakeRuntime>>>,
    pipeline_start_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
    pipeline_panic_on_start: std::sync::Mutex<bool>,
    pub(super) unsubscribe_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
    pub(super) stop_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
    pub(super) ts_subscribe_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
}

impl FakeTvInstances {
    pub(crate) fn set_pipeline_start_gate(&self, gate: Arc<TestGate>) {
        *self.pipeline_start_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    pub(crate) fn set_pipeline_panic_on_start(&self, panic: bool) {
        *self.pipeline_panic_on_start.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = panic;
    }

    pub(crate) fn set_unsubscribe_gate(&self, gate: Arc<TestGate>) {
        *self.unsubscribe_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    pub(crate) fn set_stop_gate(&self, gate: Arc<TestGate>) {
        *self.stop_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    pub(crate) fn set_ts_subscribe_gate(&self, gate: Arc<TestGate>) {
        *self.ts_subscribe_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    pub(crate) fn new(base_dir: PathBuf, seed_segments: usize) -> Arc<Self> {
        Arc::new(Self {
            base_dir,
            seed_segments,
            pipelines: std::sync::Mutex::new(Vec::new()),
            supervisors: std::sync::Mutex::new(Vec::new()),
            ts_pipelines: std::sync::Mutex::new(Vec::new()),
            ts_supervisors: std::sync::Mutex::new(Vec::new()),
            runtimes: std::sync::Mutex::new(Vec::new()),
            pipeline_start_gate: std::sync::Mutex::new(None),
            pipeline_panic_on_start: std::sync::Mutex::new(false),
            unsubscribe_gate: std::sync::Mutex::new(None),
            stop_gate: std::sync::Mutex::new(None),
            ts_subscribe_gate: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn builder(self: &Arc<Self>) -> TvRuntimeBuilder {
        let instances = Arc::clone(self);
        Arc::new(move |channel, _playout, _limiter| {
            let index = instances.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();
            let dir = instances.base_dir.join(format!("fake-{index}"));
            let origin = Arc::new(HlsOrigin::new(dir, 6, 3, 6));
            let width = channel.profile.as_ref().map_or(1280, |profile| match profile.resolution {
                shared::model::TvResolution::H1080 => 1920,
                shared::model::TvResolution::H720 => 1280,
            });
            let pipeline = FakeTvPipeline::new(origin, instances.seed_segments, width);
            pipeline.set_panic_on_start(
                *instances.pipeline_panic_on_start.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            pipeline.set_start_gate(
                instances.pipeline_start_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            );
            instances.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Arc::clone(&pipeline));
            let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), TvChannel::supervisor_config(channel));
            instances
                .supervisors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&supervisor));
            let ts_pipeline = FakeTvTsPipeline::new(6);
            instances
                .ts_pipelines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&ts_pipeline));
            let ts_supervisor = ChannelSupervisor::new(Arc::clone(&ts_pipeline), TvChannel::ts_supervisor_config());
            instances
                .ts_supervisors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&ts_supervisor));
            let fake = Arc::new(FakeRuntime {
                supervisor,
                pipeline,
                ts_supervisor,
                ts_pipeline,
                encoder_subscribe_gate: None,
                unsubscribe_gate: instances
                    .unsubscribe_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                stop_gate: instances.stop_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
                ts_subscribe_gate: instances
                    .ts_subscribe_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                panic_on_stop: std::sync::atomic::AtomicBool::new(false),
            });
            instances.runtimes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Arc::clone(&fake));
            let runtime: Arc<dyn TvRuntime> = fake;
            runtime
        })
    }

    pub(crate) fn runtime(&self, index: usize) -> Arc<FakeRuntime> {
        Arc::clone(&self.runtimes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn count(&self) -> usize {
        self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    pub(crate) fn pipeline(&self, index: usize) -> Arc<FakeTvPipeline> {
        Arc::clone(&self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn supervisor(&self, index: usize) -> Arc<ChannelSupervisor<FakeTvPipeline>> {
        Arc::clone(&self.supervisors.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn ts_pipeline(&self, index: usize) -> Arc<FakeTvTsPipeline> {
        Arc::clone(&self.ts_pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn ts_supervisor(&self, index: usize) -> Arc<ChannelSupervisor<FakeTvTsPipeline>> {
        Arc::clone(&self.ts_supervisors.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }
}

impl TvChannel {
    pub(crate) async fn install_builder_for_test(&self, builder: TvRuntimeBuilder) {
        self.inner.lock().await.builder = Some(builder);
    }
}

impl TvRegistry {
    /// Registers one channel running on fake pipelines and returns
    /// the channel so tests can drive boundaries and viewers.
    pub(crate) async fn register_fake_channel_for_test(
        &self,
        channel_id: &str,
        input_name: &str,
        channel: TvChannelConfig,
        instances: &Arc<FakeTvInstances>,
    ) -> Arc<TvChannel> {
        let entry = TvChannel::new(channel_id.to_string(), Arc::from(input_name), channel, Vec::new());
        entry.inner.lock().await.builder = Some(instances.builder());
        let entry = Arc::new(entry);
        self.channels.lock().await.insert(channel_id.to_string(), Arc::clone(&entry));
        entry
    }
}
