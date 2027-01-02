#[cfg(test)]
use super::test_support::TestGate;
use super::{
    playout::{apply_pending_playout_edit, playout_save_info, SharedTvPlayout, TvScheduleFacts},
    runtime::{TvRuntime, TvRuntimeBuilder},
    viewers::TvViewer,
    watch_error, TvWatchError,
};
use crate::{api::model::AppState, model::TvChannel as TvChannelConfig};
use log::warn;
use shared::model::TvIdle;
use std::{collections::HashMap, path::Path, sync::Arc};
use tokio::sync::Mutex;
use tuliprox_channels::{
    remove_channel_dir, supervisor::SupervisorError, tv_channel_dir, HlsOrigin, TranscodeLimiter, TvVideoInfo,
};
use tuliprox_processing::processor::library::TvCatalogEntry;

/// Outcome of one boundary handoff attempt under the gate: the
/// fresh runtime to start after the old one stopped, or delegation
/// to the runtime that replaced the caller's meanwhile.
pub(super) enum BoundarySwapOutcome {
    Swap(Arc<dyn TvRuntime>, bool),
    Delegate(Option<Arc<dyn TvRuntime>>),
}

pub(super) struct TvInner {
    pub(super) channel: TvChannelConfig,
    pub(super) runtime: Option<Arc<dyn TvRuntime>>,
    pub(super) builder: Option<TvRuntimeBuilder>,
    pub(super) limiter: Option<TranscodeLimiter>,
    pub(super) playout: Option<SharedTvPlayout>,
    /// Last watch, status or guide request that read the schedule.
    pub(super) last_used: tokio::time::Instant,
    pub(super) shared_videos: Arc<std::sync::RwLock<Arc<HashMap<String, TvVideoInfo>>>>,
    pub(super) shared_schedule: Arc<std::sync::RwLock<TvScheduleFacts>>,
    pub(super) pending_rebuild: bool,
    /// A schedule edit not yet folded into the playout.
    pub(super) pending_playout: bool,
    /// Bumped by every applied config change. A playout build that
    /// snapshotted an older generation must not install over it.
    pub(super) config_generation: u64,
    /// Bumped by every runtime install. A boundary task spawned by
    /// a retired runtime carries its generation and must not act
    /// on the runtime that replaced it.
    pub(super) runtime_generation: u64,
    /// Test gate parked inside the playout build so a test can
    /// land a config change while one build is in flight.
    #[cfg(test)]
    pub(super) playout_gate: Option<Arc<TestGate>>,
    /// Test gate parked after a TS join, before its holder registers.
    #[cfg(test)]
    pub(super) ts_join_gate: Option<Arc<TestGate>>,
    /// Test gate parked inside a TS holder release, between the
    /// holder decision and the viewer removal.
    #[cfg(test)]
    pub(super) ts_release_gate: Option<Arc<TestGate>>,
    /// Test gate parked after a successful TS subscribe, before
    /// the pending count transfers to the listener.
    #[cfg(test)]
    pub(super) ts_transfer_gate: Option<Arc<TestGate>>,
    /// Test gate parked after a successful TS subscribe, before
    /// the handoff-gate validation of the subscribed runtime.
    #[cfg(test)]
    pub(super) ts_validation_gate: Option<Arc<TestGate>>,
    pub(super) stopped: bool,
    pub(super) storage_dir: String,
    /// Directory selection of the channel's input as of the last
    /// sync. A change rebuilds the playout over the new catalog
    /// even when the child channel config is unchanged.
    pub(super) directories: Vec<String>,
    pub(super) viewers: HashMap<String, TvViewer>,
    /// Open TS streams per viewer session token, with whether the
    /// first holder inserted the viewer entry. The entry is stored
    /// with the count, not on the dropping guard, so the last
    /// holder to close releases the viewer whichever stream
    /// inserted it. The viewer entry leaves only when the last TS
    /// stream of a session that inserted it closes.
    pub(super) ts_holders: HashMap<String, (usize, bool)>,
}

/// One configured TV channel and its lazy pipeline runtime.
pub struct TvChannel {
    pub(super) id: String,
    pub(super) input_name: Arc<str>,
    pub(super) inner: Mutex<TvInner>,
    /// Weak owner reference so a boundary rebuild can re-resolve
    /// the schedule facts from the live catalog, like radio does.
    pub(super) app_state_ref: std::sync::Mutex<Option<std::sync::Weak<AppState>>>,
    /// Serializes runtime handoffs: a replacement runtime is exposed
    /// and started only after its predecessor stopped, and a viewer
    /// subscribe never lands in the middle of the swap. Held as an
    /// owned guard inside a detached handoff task, so cancelling
    /// the caller cannot release it early.
    pub(super) handoff_gate: Arc<Mutex<()>>,
    /// Serializes playout file writes against removal, so a save in
    /// flight at channel removal cannot recreate the deleted file.
    pub(super) playout_file_gate: Mutex<()>,
}

impl TvChannel {
    pub(super) fn new(id: String, input_name: Arc<str>, channel: TvChannelConfig, directories: Vec<String>) -> Self {
        Self {
            id,
            input_name,
            app_state_ref: std::sync::Mutex::new(None),
            handoff_gate: Arc::new(Mutex::new(())),
            playout_file_gate: Mutex::new(()),
            inner: Mutex::new(TvInner {
                channel,
                runtime: None,
                builder: None,
                limiter: None,
                playout: None,
                last_used: tokio::time::Instant::now(),
                shared_videos: Arc::new(std::sync::RwLock::new(Arc::new(HashMap::new()))),
                shared_schedule: Arc::new(std::sync::RwLock::new(TvScheduleFacts {
                    specs: Vec::new(),
                    collections: Vec::new(),
                    filler_collection: Arc::from(Vec::new()),
                    filters: Vec::new(),
                    filler_present: false,
                    filler_filter: None,
                    tz: chrono_tz::UTC,
                })),
                pending_rebuild: false,
                pending_playout: false,
                config_generation: 0,
                runtime_generation: 0,
                #[cfg(test)]
                playout_gate: None,
                #[cfg(test)]
                ts_join_gate: None,
                #[cfg(test)]
                ts_release_gate: None,
                #[cfg(test)]
                ts_transfer_gate: None,
                #[cfg(test)]
                ts_validation_gate: None,
                stopped: false,
                storage_dir: String::new(),
                directories,
                viewers: HashMap::new(),
                ts_holders: HashMap::new(),
            }),
        }
    }

    pub fn id(&self) -> &str { &self.id }

    pub fn input_name(&self) -> &Arc<str> { &self.input_name }

    pub(super) fn set_app_state(&self, app_state: std::sync::Weak<AppState>) {
        *self.app_state_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(app_state);
    }

    pub(super) fn app_state(&self) -> Option<Arc<AppState>> {
        let slot = self.app_state_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref().and_then(std::sync::Weak::upgrade)
    }

    /// Snapshots the config generation before a catalog fetch, so
    /// a later ensure rejects catalog data fetched before a bump.
    pub(super) async fn config_generation_snapshot(&self) -> u64 { self.inner.lock().await.config_generation }

    /// Directory selection recorded for the channel, as of the
    /// last sync.
    pub(super) async fn recorded_directories(&self) -> Vec<String> { self.inner.lock().await.directories.clone() }

    pub(super) async fn current_runtime(&self) -> Option<Arc<dyn TvRuntime>> { self.inner.lock().await.runtime.clone() }

    /// The shared origin of the current runtime, when one exists.
    /// The viewer routes resolve it per request, so a boundary
    /// rebuild moves every viewer to the new origin at once.
    pub async fn current_origin(&self) -> Option<Arc<HlsOrigin>> {
        self.current_runtime().await.map(|runtime| runtime.origin())
    }

    /// Applies a changed channel configuration. Nothing restarts
    /// here: the next item boundary swaps in a new pipeline with
    /// the new settings, and a watch after an idle stop rebuilds
    /// immediately when the pipeline is not running.
    pub(super) async fn apply_config(&self, config: TvChannelConfig) {
        let mut inner = self.inner.lock().await;
        if inner.channel == config {
            return;
        }
        inner.channel = config;
        inner.pending_rebuild = true;
        inner.pending_playout = true;
        inner.config_generation = inner.config_generation.saturating_add(1);
    }

    /// Tracks the configured storage directory. A change marks the
    /// channel for a runtime rebuild so the next boundary (or watch
    /// on an idle pipeline) builds the runtime under the new root,
    /// and dirties the playout snapshot so the next boundary save
    /// carries the checkpoint to the new root before the encoder
    /// starts there.
    pub(super) async fn note_storage_dir(&self, storage_dir: &str) {
        let mut inner = self.inner.lock().await;
        if !inner.storage_dir.is_empty() && inner.storage_dir != storage_dir {
            inner.pending_rebuild = true;
            if let Some(shared) = inner.playout.as_ref() {
                shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).mark_dirty();
            }
        }
        inner.storage_dir = storage_dir.to_string();
    }

    /// Tracks the input directory selection. A change invalidates
    /// the playout (and fences in-flight builds over the old
    /// catalog) so the next watch rebuilds schedule and
    /// collections from the new selection; an unchanged selection
    /// keeps the fast path.
    pub(super) async fn note_directories(&self, directories: &[String]) {
        let mut inner = self.inner.lock().await;
        if inner.directories != directories {
            inner.directories = directories.to_vec();
            inner.pending_playout = true;
            inner.config_generation = inner.config_generation.saturating_add(1);
        }
    }

    /// Item boundary hook. A pending rebuild swaps in a new
    /// pipeline instance with the new settings at exactly this
    /// boundary, keeping the playout position; one subscription
    /// on the new runtime stands in for the connected viewers,
    /// whose sessions stay in the viewer map. Without a pending
    /// rebuild the hook delegates to the supervisor unchanged.
    pub async fn on_item_boundary_for(
        self: &Arc<Self>,
        runtime_generation: u64,
        candidate_id: &str,
        offset_ms: u64,
    ) -> Result<(), SupervisorError> {
        self.on_item_boundary_for_at(runtime_generation, candidate_id, offset_ms, None).await
    }

    pub async fn on_item_boundary_for_at(
        self: &Arc<Self>,
        runtime_generation: u64,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        if self.inner.lock().await.pending_playout {
            self.refresh_schedule_facts().await;
        }
        let (runtime, pending, save_info) = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(SupervisorError::Stopped);
            }
            if inner.runtime_generation != runtime_generation {
                return Ok(());
            }
            // A schedule edit applies at this boundary even when no
            // new watch arrives; the save path below persists it.
            if inner.pending_playout {
                apply_pending_playout_edit(&mut inner, &self.id);
            }
            let save_info = playout_save_info(&inner);
            (inner.runtime.clone(), inner.pending_rebuild, save_info)
        };
        if let Some((shared, storage_dir, gen, data)) = save_info {
            let directory = Self::playout_directory(&storage_dir);
            let file_name = self.playout_file_name();
            self.save_playout_file(&directory, &file_name, &shared, gen, &data).await;
        }
        let Some(runtime) = runtime else { return Ok(()) };
        if !pending {
            return runtime.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await;
        }
        let running = runtime.is_running().await;
        // Hold the gate from the swap until the fresh runtime
        // started: no viewer subscribes to it while the old runtime
        // still stops and removes the shared segment directory.
        let gate = self.handoff_gate.lock().await;
        let outcome = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(SupervisorError::Stopped);
            }
            if inner.runtime_generation != runtime_generation {
                return Ok(());
            }
            // Read limiter and storage root under the gate lock, so a
            // root noted while this task waited applies to the build
            // instead of being overwritten by the stale snapshot.
            let limiter = inner.limiter.clone().unwrap_or_else(|| TranscodeLimiter::new(0));
            let storage_dir = inner.storage_dir.clone();
            let still_current = inner.runtime.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(current, &runtime));
            if still_current {
                // Freeze the old supervisor before sampling, so a joining
                // viewer either counts here or retries on the new runtime.
                runtime.mark_stopped().await;
                let surviving = runtime.subscriber_count().await;
                let keep_running = inner.channel.idle == TvIdle::KeepRunning;
                let should_start = surviving > 0 || (running && keep_running);
                let generation = inner.runtime_generation.saturating_add(1);
                let built =
                    Self::build_runtime_for(&Arc::downgrade(self), &self.id, &inner, limiter, &storage_dir, generation);
                if surviving > 0 {
                    built.seed_subscribers(surviving).await;
                }
                inner.runtime = Some(Arc::clone(&built));
                inner.runtime_generation = generation;
                inner.pending_rebuild = false;
                BoundarySwapOutcome::Swap(built, should_start)
            } else {
                BoundarySwapOutcome::Delegate(inner.runtime.clone())
            }
        };
        let (fresh, should_start) = match outcome {
            BoundarySwapOutcome::Delegate(current) => {
                drop(gate);
                return match current {
                    Some(current) => current.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await,
                    None => Ok(()),
                };
            }
            BoundarySwapOutcome::Swap(fresh, should_start) => (fresh, should_start),
        };
        runtime.stop().await;
        if should_start {
            fresh.start_boundary_at(candidate_id, offset_ms, start_utc_ms).await?;
        }
        Ok(())
    }

    /// Stops the pipeline for good, refuses later watches, and
    /// removes the channel segment directory.
    pub async fn stop(&self, storage_dir: &str) {
        let old_storage_dir = {
            let mut inner = self.inner.lock().await;
            inner.stopped = true;
            inner.viewers.clear();
            inner.ts_holders.clear();
            inner.storage_dir.clone()
        };
        // Wait out an in-flight boundary handoff before the final
        // stop and directory removal: the handoff holds the gate
        // from its swap until the fresh runtime started, so no
        // live writer remains below the channel directory.
        let _gate = self.handoff_gate.lock().await;
        let runtime = {
            let mut inner = self.inner.lock().await;
            inner.runtime_generation = inner.runtime_generation.saturating_add(1);
            inner.runtime.take()
        };
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
        let dir = tv_channel_dir(Path::new(storage_dir), &self.id);
        if let Err(err) = remove_channel_dir(&dir).await {
            warn!("tv channel {} dir cleanup failed {}: {err}", self.id, dir.display());
        }
        if !old_storage_dir.is_empty() && old_storage_dir != storage_dir {
            let old_dir = tv_channel_dir(Path::new(&old_storage_dir), &self.id);
            if let Err(err) = remove_channel_dir(&old_dir).await {
                warn!("tv channel {} dir cleanup failed {}: {err}", self.id, old_dir.display());
            }
        }
    }

    /// Rebuilds the playout keeping the current item and restarts any active
    /// runtime (or resets an errored/idle runtime for the next start).
    pub async fn restart(
        self: &Arc<Self>,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        limiter: TranscodeLimiter,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> Result<(), TvWatchError> {
        let generation = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
            // A restart or config change since the catalog fetch
            // superseded this snapshot: installing it would undo
            // the newer rebuild, so report success without acting.
            if inner.config_generation != expected_generation || inner.directories != expected_directories {
                return Ok(());
            }
            inner.limiter = Some(limiter.clone());
            inner.storage_dir = storage_dir.to_string();
            // Fence every playout build in flight with an older
            // catalog snapshot: it must not overwrite this restart.
            inner.config_generation = inner.config_generation.saturating_add(1);
            inner.config_generation
        };
        let position = self.ensure_playout(storage_dir, entries, videos, true, generation, expected_directories).await;
        // Hold the gate from the swap until the fresh runtime
        // started, like the boundary handoff. The owned guard
        // moves into the detached handoff below, so cancelling
        // this restart cannot release it while the handoff runs.
        let gate = Arc::clone(&self.handoff_gate).lock_owned().await;
        let (old_runtime, fresh, should_start, position) = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
            // A restart or config change landed while this
            // restart built its playout: the build came back
            // fenced, so swapping now would undo the newer
            // state. Report success without acting, like the
            // entry fence above.
            if inner.config_generation != generation || inner.directories != expected_directories {
                return Ok(());
            }
            inner.pending_rebuild = false;
            // The replacement runtime is installed under the same lock
            // that retires the old one, and the old supervisor is frozen
            // before sampling: a viewer leaving or joining meanwhile
            // either counts in the sample or acts on the replacement.
            let old_runtime = inner.runtime.take();
            let (running, surviving) = match old_runtime.as_ref() {
                Some(old) => {
                    let running = old.is_running().await;
                    old.mark_stopped().await;
                    (running, old.subscriber_count().await)
                }
                None => (false, 0),
            };
            let keep_running = inner.channel.idle == TvIdle::KeepRunning;
            let should_start = position.is_some() && (surviving > 0 || (running && keep_running));
            let generation = inner.runtime_generation.saturating_add(1);
            inner.runtime_generation = generation;
            let fresh = if old_runtime.is_some() {
                let built = Self::build_runtime_for(
                    &Arc::downgrade(self),
                    &self.id,
                    &inner,
                    limiter.clone(),
                    storage_dir,
                    generation,
                );
                if surviving > 0 {
                    built.seed_subscribers(surviving).await;
                }
                inner.runtime = Some(Arc::clone(&built));
                Some(built)
            } else {
                None
            };
            (old_runtime, fresh, should_start, position)
        };
        // The old stop and the fresh start run detached: this restart
        // future belongs to the admin request, and cancelling it must
        // not orphan the old encoder in the shared segment directory
        // or leave the exposed fresh runtime unstarted.
        let handle = tokio::spawn(async move {
            let _gate = gate;
            if let Some(old) = old_runtime.as_ref() {
                old.stop().await;
            }
            if let (true, Some(fresh), Some((candidate_id, offset_ms, start_utc_ms))) = (should_start, fresh, position)
            {
                fresh.start_boundary_at(&candidate_id, offset_ms, start_utc_ms).await?;
            }
            Ok::<(), SupervisorError>(())
        });
        // A completed handoff reports its start failure to the caller;
        // a cancelled restart leaves the detached task to finish it.
        // A panicked handoff never started the fresh runtime, so it
        // reports unavailable instead of success.
        match handle.await {
            Ok(result) => result.map_err(watch_error),
            Err(_) => Err(TvWatchError::Unavailable("tv pipeline restart handoff failed".to_string())),
        }
    }
}
