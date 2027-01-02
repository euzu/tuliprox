use super::RadioTrack;
use crate::model::RadioStation as RadioStationConfig;
use std::{collections::HashMap, sync::Arc};
use tuliprox_channels::{
    supervisor::SupervisorError, AudioPipeline, ChannelSupervisor, CodecKind, CollectionResolver, Playout,
    PlayoutCandidate, RingFanout, TrackInfo, TrackSource, TranscodeLimiter,
};

/// Shared live track source updated whenever a station refreshes its catalog snapshot.
pub(super) struct LiveTrackSource {
    pub(super) tracks: Arc<std::sync::RwLock<HashMap<String, TrackInfo>>>,
}

impl TrackSource for LiveTrackSource {
    fn track(&self, candidate_id: &str) -> Option<TrackInfo> {
        let guard = self.tracks.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(candidate_id).cloned()
    }
}

/// Shared candidate resolver updated alongside [`LiveTrackSource`].
pub(super) struct LiveCollectionResolver {
    pub(super) candidates: Arc<std::sync::RwLock<Vec<PlayoutCandidate>>>,
}

impl CollectionResolver for LiveCollectionResolver {
    fn resolve(&self) -> Vec<PlayoutCandidate> {
        let guard = self.candidates.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clone()
    }
}

/// The pipeline operations a station listener needs. The real
/// runtime wraps the audio pipeline supervisor; tests substitute a
/// fake pipeline through the same trait. Futures are boxed so the
/// trait stays dyn compatible.
/// Live position future of a station runtime: (candidate,
/// offset, occurrence start) while a session plays.
pub(crate) type StationPositionFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<(String, u64, Option<u64>)>> + Send + 'a>>;

/// Session-id future of a station runtime.
pub(crate) type StationSessionIdFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = u64> + Send + 'a>>;

pub(super) trait StationRuntime: Send + Sync {
    fn subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>;
    /// Subscribe with the scheduled occurrence start. The default
    /// drops the occurrence (test fakes); production forwards it.
    fn subscribe_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        let _ = start_utc_ms;
        self.subscribe(candidate_id, offset_ms)
    }
    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>>;
    fn is_starting(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(std::future::ready(false))
    }
    /// Whether the pipeline is being started or stopped right now.
    fn is_transitioning(&self) -> bool { false }
    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>>;
    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    /// Seeds the paused position on a fresh runtime. The default
    /// ignores it (test fakes); production forwards it.
    fn seed_paused_position<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
        _start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(std::future::ready(()))
    }
    fn start_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>;
    fn start_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        let _ = start_utc_ms;
        self.start_boundary(candidate_id, offset_ms)
    }
    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn on_item_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>;
    fn on_item_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        let _ = start_utc_ms;
        self.on_item_boundary(candidate_id, offset_ms)
    }
    /// Live playback position as (candidate, offset, occurrence
    /// start). The default reports none (test fakes); production
    /// forwards the supervisor position.
    fn current_position(&self) -> StationPositionFuture<'_> { Box::pin(std::future::ready(None)) }
    /// Position saved when the pipeline paused on idle.
    fn paused_position(&self) -> StationPositionFuture<'_> { Box::pin(std::future::ready(None)) }
    /// Session id of the installed pipeline session, or 0 when no
    /// session runs. Boundary callbacks carry the emitting
    /// session id so stale callbacks from a replaced runtime can
    /// be rejected.
    fn session_id(&self) -> StationSessionIdFuture<'_> { Box::pin(std::future::ready(0)) }
    fn fanout(&self) -> RingFanout<Vec<u8>>;
    fn codec(&self) -> CodecKind;
}

/// Fan-out and codec access of one pipeline implementation.
pub(super) trait PipelineFanout {
    fn fanout(&self) -> RingFanout<Vec<u8>>;
    fn codec(&self) -> CodecKind;
}

impl PipelineFanout for AudioPipeline {
    fn fanout(&self) -> RingFanout<Vec<u8>> { AudioPipeline::fanout(self) }

    fn codec(&self) -> CodecKind { self.settings().codec }
}

pub(super) struct SupervisorRuntime<P: tuliprox_channels::Pipeline + PipelineFanout + 'static>
where
    P::Handle: Send,
{
    pub(super) supervisor: Arc<ChannelSupervisor<P>>,
    pub(super) pipeline: Arc<P>,
}

impl<P: tuliprox_channels::Pipeline + PipelineFanout + 'static> StationRuntime for SupervisorRuntime<P>
where
    P::Handle: Send,
{
    fn subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.subscribe(candidate_id, offset_ms))
    }

    fn subscribe_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.subscribe_at(candidate_id, offset_ms, start_utc_ms))
    }

    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.supervisor);
        Box::pin(async move { supervisor.unsubscribe().await })
    }

    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(self.supervisor.is_running())
    }

    fn is_starting(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            self.supervisor.status().await.state == tuliprox_channels::supervisor::SupervisorRuntimeState::Starting
        })
    }

    fn is_transitioning(&self) -> bool { self.supervisor.is_transitioning() }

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

    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.mark_stopped())
    }

    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.stop())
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

    fn current_position(&self) -> StationPositionFuture<'_> { Box::pin(self.supervisor.current_position()) }

    fn paused_position(&self) -> StationPositionFuture<'_> { Box::pin(self.supervisor.paused_position()) }

    fn seed_paused_position<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move { self.supervisor.seed_paused_position(candidate_id, offset_ms, start_utc_ms).await })
    }

    fn session_id(&self) -> StationSessionIdFuture<'_> { Box::pin(self.supervisor.handle_session_id()) }

    fn fanout(&self) -> RingFanout<Vec<u8>> { self.pipeline.fanout() }

    fn codec(&self) -> CodecKind { self.pipeline.codec() }
}

/// Builds one station runtime from the current station facts. The
/// production builder wraps the audio pipeline; tests substitute a
/// fake pipeline through the same signature. A shared fan-out lets
/// a rebuilt pipeline keep feeding listeners that stayed connected.
pub(super) type RuntimeBuilder = Arc<
    dyn Fn(
            &RadioStationConfig,
            &HashMap<String, RadioTrack>,
            Option<&Playout>,
            TranscodeLimiter,
            Option<RingFanout<Vec<u8>>>,
        ) -> Arc<dyn StationRuntime>
        + Send
        + Sync,
>;
