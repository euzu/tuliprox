use super::{
    channel::{TvChannel, TvInner},
    now_ms,
    playout::{LiveTvPlayoutSource, LiveTvVideoSource, SharedTvPlayout, TvScheduleFacts},
};
use crate::model::TvChannel as TvChannelConfig;
use bytes::Bytes;
use shared::model::TvIdle;
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tuliprox_channels::{
    supervisor::{IdlePolicy, SupervisorError, SupervisorStatus},
    ChannelSupervisor, HlsOrigin, RingFanout, TranscodeLimiter, TvCandidate, TvHlsPipeline, TvHlsSettings,
    TvHwaccel as ChannelHwaccel, TvPlayout, TvProfileSettings, TvTsPipeline, TvTsSettings, TvVideoInfo,
    DEFAULT_HORIZON_MS,
};

/// The pipeline operations a channel viewer needs. The production
/// runtime wraps the TV HLS supervisor; tests substitute a fake
/// pipeline through the same trait. Futures are boxed so the trait
/// stays dyn compatible.
pub(crate) trait TvRuntime: Send + Sync {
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
    fn status(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = SupervisorStatus> + Send + '_>>;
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
    fn origin(&self) -> Arc<HlsOrigin>;
    fn ts_subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>;
    fn ts_unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn ts_fanout(&self) -> RingFanout<Bytes>;
    /// Refuses later subscribes on the encoder supervisor, so a
    /// boundary handoff samples a stable viewer count.
    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>>;
    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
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
}

pub(super) struct ProdRuntime {
    supervisor: Arc<ChannelSupervisor<TvHlsPipeline>>,
    pipeline: Arc<TvHlsPipeline>,
    ts_supervisor: Arc<ChannelSupervisor<TvTsPipeline>>,
    ts_pipeline: Arc<TvTsPipeline>,
}

impl TvRuntime for ProdRuntime {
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

    fn status(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = SupervisorStatus> + Send + '_>> {
        Box::pin(self.supervisor.status())
    }

    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let ts_supervisor = Arc::clone(&self.ts_supervisor);
        let supervisor = Arc::clone(&self.supervisor);
        Box::pin(async move {
            // Stop the remuxer before the encoder removes the
            // segment directory it reads from.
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

    fn origin(&self) -> Arc<HlsOrigin> { Arc::clone(self.pipeline.origin()) }

    fn ts_subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.ts_supervisor.subscribe(candidate_id, offset_ms))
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

/// Builds one channel runtime from the current channel facts. The
/// production builder wraps the TV HLS pipeline; tests substitute
/// a fake pipeline through the same signature.
pub(super) type TvRuntimeBuilder =
    Arc<dyn Fn(&TvChannelConfig, Option<&TvPlayout>, TranscodeLimiter) -> Arc<dyn TvRuntime> + Send + Sync>;

impl TvChannel {
    pub(super) fn supervisor_config(channel: &TvChannelConfig) -> tuliprox_channels::SupervisorConfig {
        tuliprox_channels::SupervisorConfig {
            idle_policy: match channel.idle {
                TvIdle::OnDemand => IdlePolicy::OnDemand,
                TvIdle::KeepRunning => IdlePolicy::KeepRunning,
            },
            ..tuliprox_channels::SupervisorConfig::default()
        }
    }

    /// The TS remuxer always stops on idle, whatever the encoder
    /// idle policy is, and stops inside the encoder grace so it
    /// never reads a segment directory the encoder already removed.
    pub(super) fn ts_supervisor_config() -> tuliprox_channels::SupervisorConfig {
        tuliprox_channels::SupervisorConfig {
            idle_policy: IdlePolicy::OnDemand,
            idle_grace: Duration::from_secs(5),
            ..tuliprox_channels::SupervisorConfig::default()
        }
    }

    pub(super) fn hls_settings(channel: &TvChannelConfig, storage_dir: &str) -> TvHlsSettings {
        let profile = channel.profile.as_ref().map_or_else(TvProfileSettings::default, |profile| {
            let (width, height) = match profile.resolution {
                shared::model::TvResolution::H1080 => (1920, 1080),
                shared::model::TvResolution::H720 => (1280, 720),
            };
            TvProfileSettings::new(width, height, profile.video_bitrate_kbps, profile.audio_bitrate_kbps)
        });
        TvHlsSettings {
            storage_dir: PathBuf::from(storage_dir),
            profile,
            hwaccel: match channel.hwaccel {
                shared::model::TvHwaccel::None => ChannelHwaccel::None,
                shared::model::TvHwaccel::Vaapi => ChannelHwaccel::Vaapi,
                shared::model::TvHwaccel::Nvenc => ChannelHwaccel::Nvenc,
                shared::model::TvHwaccel::Qsv => ChannelHwaccel::Qsv,
                shared::model::TvHwaccel::Videotoolbox => ChannelHwaccel::Videotoolbox,
            },
            ..TvHlsSettings::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_runtime_prod(
        channel_ref: &std::sync::Weak<TvChannel>,
        channel_id: &str,
        channel: &TvChannelConfig,
        shared_videos: Arc<std::sync::RwLock<Arc<HashMap<String, TvVideoInfo>>>>,
        shared_schedule: Arc<std::sync::RwLock<TvScheduleFacts>>,
        playout: Option<&SharedTvPlayout>,
        limiter: TranscodeLimiter,
        storage_dir: &str,
        runtime_generation: u64,
    ) -> Arc<dyn TvRuntime> {
        let playout = playout.cloned().unwrap_or_else(|| {
            let mut enumerators: [tuliprox_channels::AnyEnumerator; 0] = [];
            let mut filler = tuliprox_channels::AnyEnumerator::chronological();
            Arc::new(std::sync::Mutex::new(TvPlayout::build::<Vec<TvCandidate>>(
                &[],
                &[],
                &[],
                &mut enumerators,
                &mut filler,
                chrono_tz::UTC,
                now_ms(),
                DEFAULT_HORIZON_MS,
            )))
        });
        let settings = Self::hls_settings(channel, storage_dir);
        let pipeline = Arc::new(TvHlsPipeline::with_playout_source(
            settings,
            channel_id.to_string(),
            Arc::new(LiveTvVideoSource { videos: shared_videos }),
            Arc::new(LiveTvPlayoutSource { playout, schedule: shared_schedule }),
            Some(limiter),
        ));
        // Production boundary driver: the encoder reports every item
        // start, and the channel applies a pending rebuild or persists
        // an extended playout there.
        let hook_channel = channel_ref.clone();
        pipeline.set_transition_hook(Arc::new(
            move |candidate_id: String, offset_ms: u64, start_utc_ms: Option<u64>| {
                if let Some(channel) = hook_channel.upgrade() {
                    if tokio::runtime::Handle::try_current().is_ok() {
                        tokio::spawn(async move {
                            let _ = channel
                                .on_item_boundary_for_at(runtime_generation, &candidate_id, offset_ms, start_utc_ms)
                                .await;
                        });
                    }
                }
            },
        ));
        let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), Self::supervisor_config(channel));
        let hls_weak = Arc::downgrade(&supervisor);
        pipeline.set_failure_hook(Arc::new(move |session_id| {
            if let Some(supervisor) = hls_weak.upgrade() {
                if tokio::runtime::Handle::try_current().is_ok() {
                    tokio::spawn(async move { supervisor.report_failure_for(session_id).await });
                }
            }
        }));
        let ts_pipeline =
            Arc::new(TvTsPipeline::new(TvTsSettings::default(), channel_id, Arc::clone(pipeline.origin())));
        let ts_supervisor = ChannelSupervisor::new(Arc::clone(&ts_pipeline), Self::ts_supervisor_config());
        // A remuxer that ends on its own reports the failure to
        // its supervisor, which backs off before the next start.
        let ts_weak = Arc::downgrade(&ts_supervisor);
        ts_pipeline.set_failure_hook(Arc::new(move |session_id| {
            if let Some(supervisor) = ts_weak.upgrade() {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move { supervisor.report_failure_for(session_id).await });
                }
            }
        }));
        Arc::new(ProdRuntime { supervisor, pipeline, ts_supervisor, ts_pipeline })
    }

    /// Builds the next runtime from the channel facts in `inner`:
    /// the test builder when one is installed, the TV HLS pipeline
    /// otherwise.
    pub(super) fn build_runtime_for(
        channel_ref: &std::sync::Weak<TvChannel>,
        channel_id: &str,
        inner: &TvInner,
        limiter: TranscodeLimiter,
        storage_dir: &str,
        runtime_generation: u64,
    ) -> Arc<dyn TvRuntime> {
        match inner.builder.as_ref() {
            Some(builder) => {
                let snapshot = inner
                    .playout
                    .as_ref()
                    .map(|playout| playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone());
                builder(&inner.channel, snapshot.as_ref(), limiter)
            }
            None => Self::build_runtime_prod(
                channel_ref,
                channel_id,
                &inner.channel,
                Arc::clone(&inner.shared_videos),
                Arc::clone(&inner.shared_schedule),
                inner.playout.as_ref(),
                limiter,
                storage_dir,
                runtime_generation,
            ),
        }
    }
}
