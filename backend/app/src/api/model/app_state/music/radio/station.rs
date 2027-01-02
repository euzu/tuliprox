#[cfg(test)]
use super::RadioTrack;
use super::{
    now_ms,
    playout::SharedPlayout,
    runtime::{LiveCollectionResolver, LiveTrackSource, RuntimeBuilder, StationRuntime, SupervisorRuntime},
};
use crate::{api::model::app_state::AppState, model::RadioStation as RadioStationConfig};
use shared::model::{RadioFormat, RadioIdle};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Mutex;
use tuliprox_channels::{
    supervisor::IdlePolicy, AudioPipeline, AudioSettings, ChannelSupervisor, CodecKind, CollectionResolver, Playout,
    PlayoutCandidate, RingFanout, StaticResolver, TrackInfo, TrackSource, TranscodeLimiter,
};

pub(super) struct StationInner {
    pub(super) station: RadioStationConfig,
    /// The live pipeline handle. It stays resident while the
    /// station plays and through the idle grace; the idle release
    /// drops it after the supervisor stop. A `KeepRunning` station
    /// keeps it resident by design.
    pub(super) runtime: Option<Arc<dyn StationRuntime>>,
    pub(super) builder: Option<RuntimeBuilder>,
    pub(super) limiter: Option<TranscodeLimiter>,
    /// The in-memory schedule. It stays resident while the
    /// station plays and through the idle grace; the idle release
    /// drops it after the supervisor stop. The next listen
    /// reloads the persisted playout through `ensure_playout`.
    pub(super) playout: Option<SharedPlayout>,
    /// The paused occurrence a `PauseOnIdle` station resumes. The
    /// idle release captures it from the runtime it drops; the
    /// next cold listen copies it and clears this slot once the
    /// fresh runtime is installed. One tuple per station.
    pub(super) paused_cursor: Option<(String, u64, Option<u64>)>,
    #[cfg(test)]
    pub(super) tracks: HashMap<String, RadioTrack>,
    pub(super) publish_generation: u64,
    pub(super) shared_tracks: Arc<std::sync::RwLock<HashMap<String, TrackInfo>>>,
    pub(super) shared_candidates: Arc<std::sync::RwLock<Vec<PlayoutCandidate>>>,
    pub(super) pending_rebuild: bool,
    pub(super) stopped: bool,
    pub(super) config_generation: u64,
    pub(super) handoff_in_progress: Arc<std::sync::Mutex<bool>>,
    /// The runtime a boundary handoff is about to install. A
    /// listener leaving during the handoff unsubscribes here, so
    /// the seeded count on the fresh runtime drops with it.
    pub(super) handoff_runtime: Option<Arc<dyn StationRuntime>>,
    /// Runtimes whose subscriptions a same-format handoff seeded
    /// into `runtime`, oldest first. A listener guard releases
    /// through this identity chain instead of the fan-out ring:
    /// only a seeded transfer moves a subscription, never a
    /// format change or a fresh rebuild.
    pub(super) runtime_predecessors: Vec<Arc<dyn StationRuntime>>,
    /// The predecessor chain of `handoff_runtime` while a handoff
    /// is prepared: the current runtime and its own chain.
    pub(super) handoff_predecessors: Vec<Arc<dyn StationRuntime>>,
    /// Live listeners per joined runtime, keyed by runtime
    /// address. A predecessor entry is pruned once no listener
    /// guard references it, so repeated handoffs cannot grow the
    /// chain beyond the runtimes live listeners actually joined.
    pub(super) joined_listener_counts: HashMap<usize, usize>,
    /// Cold listens that published the shared track maps and have
    /// not yet subscribed, committed, or failed. While any start is
    /// pending, another listen's failure rollback must not clear
    /// the maps the pending start is about to play from.
    pub(super) pending_starts: usize,
}

pub(super) fn runtime_key(runtime: &Arc<dyn StationRuntime>) -> usize {
    Arc::as_ptr(runtime).cast::<std::ffi::c_void>() as usize
}

impl StationInner {
    /// Drops predecessor entries no live listener joined. Their
    /// seeded subscriptions already left with the last listener
    /// that referenced them, so only the identity chain shrinks.
    pub(super) fn prune_predecessors(&mut self) {
        let counts = &self.joined_listener_counts;
        self.runtime_predecessors.retain(|runtime| counts.get(&runtime_key(runtime)).copied().unwrap_or(0) > 0);
        self.handoff_predecessors.retain(|runtime| counts.get(&runtime_key(runtime)).copied().unwrap_or(0) > 0);
    }

    pub(super) fn note_listener_joined(&mut self, runtime: &Arc<dyn StationRuntime>) {
        *self.joined_listener_counts.entry(runtime_key(runtime)).or_insert(0) += 1;
    }

    pub(super) fn note_listener_left(&mut self, runtime: &Arc<dyn StationRuntime>) {
        let key = runtime_key(runtime);
        match self.joined_listener_counts.get_mut(&key) {
            Some(count) if *count > 1 => *count -= 1,
            Some(_) => {
                self.joined_listener_counts.remove(&key);
            }
            None => {}
        }
        self.prune_predecessors();
    }
}

/// One configured station and its lazy pipeline runtime.
pub struct RadioStation {
    pub(super) id: String,
    pub(super) inner: Mutex<StationInner>,
    pub(super) app_state_ref: std::sync::Mutex<Option<std::sync::Weak<AppState>>>,
    pub(super) handoff_notify: Arc<tokio::sync::Notify>,
    /// Serializes playout snapshot writes so an older commit can
    /// never overwrite a newer one on disk.
    pub(super) playout_save_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    pub(super) boundary_gate: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
    #[cfg(test)]
    pub(super) boundary_reached: Arc<tokio::sync::Notify>,
}

impl RadioStation {
    pub(super) fn new(id: String, station: RadioStationConfig) -> Self {
        Self {
            id,
            inner: Mutex::new(StationInner {
                station,
                runtime: None,
                builder: None,
                limiter: None,
                playout: None,
                paused_cursor: None,
                #[cfg(test)]
                tracks: HashMap::new(),
                publish_generation: 0,
                shared_tracks: Arc::new(std::sync::RwLock::new(HashMap::new())),
                shared_candidates: Arc::new(std::sync::RwLock::new(Vec::new())),
                pending_rebuild: false,
                pending_starts: 0,
                stopped: false,
                config_generation: 0,
                handoff_in_progress: Arc::new(std::sync::Mutex::new(false)),
                handoff_runtime: None,
                runtime_predecessors: Vec::new(),
                handoff_predecessors: Vec::new(),
                joined_listener_counts: HashMap::new(),
            }),
            app_state_ref: std::sync::Mutex::new(None),
            handoff_notify: Arc::new(tokio::sync::Notify::new()),
            playout_save_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            boundary_gate: std::sync::Mutex::new(None),
            #[cfg(test)]
            boundary_reached: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn id(&self) -> &str { &self.id }

    pub(super) fn set_app_state(&self, app_state: std::sync::Weak<AppState>) {
        *self.app_state_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(app_state);
    }

    pub(super) fn app_state(&self) -> Option<Arc<AppState>> {
        let slot = self.app_state_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref().and_then(std::sync::Weak::upgrade)
    }

    #[cfg(test)]
    pub(super) async fn current_runtime(&self) -> Option<Arc<dyn StationRuntime>> {
        self.inner.lock().await.runtime.clone()
    }

    pub(super) fn audio_settings(station: &RadioStationConfig) -> AudioSettings {
        AudioSettings {
            codec: match station.format {
                RadioFormat::Mp3 => CodecKind::Mp3,
                RadioFormat::Aac => CodecKind::Aac,
            },
            bitrate_kbps: u32::from(station.bitrate_kbps),
            ..AudioSettings::default()
        }
    }

    pub(super) fn supervisor_config(station: &RadioStationConfig) -> tuliprox_channels::SupervisorConfig {
        tuliprox_channels::SupervisorConfig {
            idle_policy: match station.idle {
                RadioIdle::OnDemand => IdlePolicy::OnDemand,
                RadioIdle::PauseOnIdle => IdlePolicy::PauseOnIdle,
                RadioIdle::KeepRunning => IdlePolicy::KeepRunning,
            },
            ..tuliprox_channels::SupervisorConfig::default()
        }
    }

    pub(super) fn build_runtime(
        station: &RadioStationConfig,
        shared_tracks: Arc<std::sync::RwLock<HashMap<String, TrackInfo>>>,
        shared_candidates: Arc<std::sync::RwLock<Vec<PlayoutCandidate>>>,
        playout: Option<SharedPlayout>,
        limiter: TranscodeLimiter,
        shared_fanout: Option<RingFanout<Vec<u8>>>,
        station_ref: &std::sync::Weak<RadioStation>,
    ) -> Arc<dyn StationRuntime> {
        let settings = Self::audio_settings(station);
        Self::build_runtime_with_settings(
            station,
            shared_tracks,
            shared_candidates,
            playout,
            limiter,
            shared_fanout,
            station_ref,
            settings,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_runtime_with_settings(
        station: &RadioStationConfig,
        shared_tracks: Arc<std::sync::RwLock<HashMap<String, TrackInfo>>>,
        shared_candidates: Arc<std::sync::RwLock<Vec<PlayoutCandidate>>>,
        playout: Option<SharedPlayout>,
        limiter: TranscodeLimiter,
        shared_fanout: Option<RingFanout<Vec<u8>>>,
        station_ref: &std::sync::Weak<RadioStation>,
        settings: AudioSettings,
    ) -> Arc<dyn StationRuntime> {
        let source: Arc<dyn TrackSource> = Arc::new(LiveTrackSource { tracks: shared_tracks });
        let resolver: Arc<dyn CollectionResolver> = Arc::new(LiveCollectionResolver { candidates: shared_candidates });
        let playout = playout.unwrap_or_else(|| {
            Arc::new(std::sync::Mutex::new(Playout::build(
                &StaticResolver::default(),
                tuliprox_channels::AnyEnumerator::chronological(),
                now_ms(),
            )))
        });
        let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(settings.fanout_capacity));
        let pipeline = Arc::new(AudioPipeline::with_fanout(settings, source, resolver, playout, Some(limiter), fanout));
        // Production boundary driver: the feeder reports every
        // track transition, and the station applies a pending
        // encoder rebuild at exactly that boundary.
        let hook_station = station_ref.clone();
        let hook_handle = tokio::runtime::Handle::try_current().ok();
        let transition_handle = hook_handle.clone();
        pipeline.set_transition_hook(Arc::new(
            move |session_id: u64, candidate_id: String, offset_ms: u64, start_utc_ms: Option<u64>| {
                if let Some(station) = hook_station.upgrade() {
                    let handle = transition_handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
                    if let Some(handle) = handle {
                        handle.spawn(async move {
                            let _ =
                                station.on_item_boundary_from(session_id, &candidate_id, offset_ms, start_utc_ms).await;
                        });
                    }
                }
            },
        ));
        let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), Self::supervisor_config(station));
        // An encoder that exits on its own reports the failure to
        // its supervisor so it clears the handle and backs off.
        let sup_weak = Arc::downgrade(&supervisor);
        pipeline.set_failure_hook(Arc::new(move |session_id| {
            if let Some(supervisor) = sup_weak.upgrade() {
                let handle = hook_handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
                if let Some(handle) = handle {
                    handle.spawn(async move { supervisor.report_failure_for(session_id).await });
                }
            }
        }));
        Arc::new(SupervisorRuntime { supervisor, pipeline })
    }

    /// Builds the next runtime from the station facts in `inner`:
    /// the test builder when one is installed, the audio pipeline
    /// otherwise.
    pub(super) fn build_runtime_for(
        inner: &StationInner,
        limiter: TranscodeLimiter,
        shared_fanout: Option<RingFanout<Vec<u8>>>,
        station_ref: &std::sync::Weak<RadioStation>,
    ) -> Arc<dyn StationRuntime> {
        match inner.builder.as_ref() {
            Some(builder) => {
                let snapshot =
                    inner.playout.as_ref().map(|p| p.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone());
                #[cfg(test)]
                let tracks = &inner.tracks;
                #[cfg(not(test))]
                let empty_tracks = HashMap::new();
                #[cfg(not(test))]
                let tracks = &empty_tracks;
                builder(&inner.station, tracks, snapshot.as_ref(), limiter, shared_fanout)
            }
            None => Self::build_runtime(
                &inner.station,
                Arc::clone(&inner.shared_tracks),
                Arc::clone(&inner.shared_candidates),
                inner.playout.clone(),
                limiter,
                shared_fanout,
                station_ref,
            ),
        }
    }
}

impl RadioStation {
    /// Applies a changed station configuration. Nothing restarts
    /// here: the next item boundary swaps in a new pipeline with
    /// the new settings, and a listen after an idle stop rebuilds
    /// immediately when the pipeline is not running.
    pub(super) async fn apply_config(&self, config: RadioStationConfig) {
        let mut inner = self.inner.lock().await;
        if inner.station == config {
            return;
        }
        // Keep the current playout: a listen joining the running
        // pipeline reads its current item from it, and the next
        // ensure_playout rebuilds on an order mismatch.
        inner.station = config;
        inner.pending_rebuild = true;
        inner.config_generation = inner.config_generation.saturating_add(1);
    }
}
