use super::{
    playout::{SharedPlayout, StagedPlayout},
    runtime::StationRuntime,
    RadioStation,
};
use shared::model::RadioIdle;
use std::sync::Arc;
use tuliprox_channels::{supervisor::SupervisorError, TranscodeLimiter};

enum BoundaryPhase {
    Delegate(Option<Arc<dyn StationRuntime>>),
    HandoffBusy,
    Prepared {
        fresh: Arc<dyn StationRuntime>,
        format_changed: bool,
        should_start: bool,
        pending_save: Option<(SharedPlayout, u64, tuliprox_channels::PlayoutData)>,
    },
}

/// Clears the handoff flag on every exit path of a boundary handoff,
/// including cancellation, so listeners never wait on a dead handoff.
struct HandoffGuard {
    flag: Arc<std::sync::Mutex<bool>>,
    notify: Arc<tokio::sync::Notify>,
    armed: bool,
}

impl Drop for HandoffGuard {
    fn drop(&mut self) {
        if self.armed {
            *self.flag.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            self.notify.notify_waiters();
        }
    }
}

/// Whether a pending-rebuild handoff adopts the replacement
/// schedule's current item instead of starting at the hook
/// boundary. The feeder can report the start of the next track
/// while the wall clock still falls inside the previous one;
/// adopting that earlier occurrence would restart the previous
/// track, so an upcoming hook item the schedule still contains
/// is kept. A hook item the refresh already passed moves forward
/// to the current item, unless the feeder still plays exactly
/// that occurrence (a station resumed behind the wall clock on
/// its paused cursor): then the occurrence the listener hears
/// now stays the start, or the resumed track would be skipped.
pub(super) fn live_replacement_adopt_decision(
    hook_start: Option<u64>,
    current_start: Option<u64>,
    same_position: bool,
    feeder_on_hook: bool,
    hook_contained: bool,
) -> bool {
    match (hook_start, current_start) {
        (Some(hook), Some(current)) if current < hook => !hook_contained,
        (Some(hook), Some(current)) => {
            if feeder_on_hook && current > hook && hook_contained {
                return false;
            }
            current != hook || !same_position
        }
        _ => !same_position,
    }
}

impl RadioStation {
    /// Retires the runtime and clears the published maps for an
    /// empty refreshed collection, but only while this refresh
    /// still owns both: the runtime is still the installed one (or
    /// already gone) and the config generation has not moved. A
    /// newer reload and listen that published a replacement in the
    /// meantime keep their runtime and maps intact. Returns
    /// whether the retirement happened.
    pub(super) async fn retire_empty_collection(&self, runtime: &Arc<dyn StationRuntime>, generation: u64) -> bool {
        let mut inner = self.inner.lock().await;
        let still_current = inner.runtime.as_ref().is_none_or(|current| Arc::ptr_eq(current, runtime));
        let owns = still_current && inner.config_generation == generation;
        if owns {
            // Arm the stop barrier in the same critical section as
            // the detach: a concurrent station stop between the two
            // would otherwise see neither runtime nor barrier and
            // return while the encoder still cleans up.
            *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            inner.runtime = None;
            inner.runtime_predecessors.clear();
            inner.paused_cursor = None;
            inner.pending_rebuild = false;
            // Clearing the runtime above fences the idle release
            // off, so drop any maps the refresh published here.
            #[cfg(test)]
            inner.tracks.clear();
            inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        }
        owns
    }

    /// Item boundary hook. A pending rebuild swaps in a new
    /// pipeline instance with the new settings at exactly this
    /// boundary, keeping the playout position. A same-format
    /// rebuild shares the fan-out, so connected listeners stay
    /// connected. A format change changes the response content
    /// type, so the old fan-out closes and existing listener
    /// responses end at the boundary; new listeners join the new
    /// format. Without a pending rebuild the hook delegates to
    /// the supervisor unchanged. In production the feeder reports
    /// every track start here through the pipeline transition
    /// hook; tests call it directly.
    pub async fn on_item_boundary(self: &Arc<Self>, candidate_id: &str, offset_ms: u64) -> Result<(), SupervisorError> {
        self.on_item_boundary_at(candidate_id, offset_ms, None).await
    }

    pub async fn on_item_boundary_at(
        self: &Arc<Self>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        self.on_item_boundary_inner(None, candidate_id, offset_ms, start_utc_ms).await
    }

    /// Boundary callback tagged with the emitting pipeline
    /// session. A callback queued by a runtime that has since
    /// been replaced is rejected before it can update the new
    /// runtime position or retire it for a pending rebuild.
    pub(super) async fn on_item_boundary_from(
        self: &Arc<Self>,
        session_id: u64,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        self.on_item_boundary_inner(Some(session_id), candidate_id, offset_ms, start_utc_ms).await
    }

    #[allow(clippy::too_many_lines)]
    async fn on_item_boundary_inner(
        self: &Arc<Self>,
        emitter_session: Option<u64>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        let (runtime, pending, mut generation) = {
            let inner = self.inner.lock().await;
            if inner.stopped {
                return Err(SupervisorError::Stopped);
            }
            (inner.runtime.clone(), inner.pending_rebuild, inner.config_generation)
        };
        let Some(runtime) = runtime else { return Ok(()) };
        if let Some(emitter) = emitter_session {
            if runtime.session_id().await != emitter {
                return Ok(());
            }
        }
        if !pending {
            return runtime.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await;
        }
        // Whether the feeder still plays exactly the hook
        // occurrence, captured before the refresh fetch: a
        // station resumed on its paused cursor sits behind the
        // wall clock on that occurrence.
        let feeder_on_hook = match start_utc_ms {
            Some(hook_start) => matches!(
                runtime.current_position().await,
                Some((id, _, Some(start))) if id == candidate_id && start == hook_start
            ),
            None => false,
        };
        // Refresh the track snapshot for a filter or order change
        // before rebuilding, so the fresh pipeline never plays the
        // previous filter's tracks. Production stations hold a weak
        // app-state reference; test stations skip the refresh. The
        // config and its generation read under one lock, and a
        // reload landing during the fetch retries the refresh
        // under the latest config instead of building the fresh
        // runtime from the older snapshot.
        let mut collection_empty = false;
        let mut boundary_start = (candidate_id.to_string(), offset_ms, start_utc_ms);
        let mut staged_playout: Option<StagedPlayout> = None;
        if let Some(state) = self.app_state() {
            let mut refreshed = false;
            for _attempt in 0..3 {
                let (station_config, attempt_generation) = {
                    let inner = self.inner.lock().await;
                    (inner.station.clone(), inner.config_generation)
                };
                let filtered = self.filtered_tracks(&state.radio, &state, &station_config).await;
                let storage_dir = state.app_config.config.load().storage_dir.clone();
                let inner = self.inner.lock().await;
                if inner.stopped {
                    return Err(SupervisorError::Stopped);
                }
                if !inner.pending_rebuild {
                    // A listen already rebuilt for the current
                    // config; the Prepared phase delegates below.
                    refreshed = true;
                    break;
                }
                if inner.config_generation != attempt_generation {
                    continue;
                }
                generation = attempt_generation;
                if filtered.is_empty() {
                    // Stage nothing and mutate nothing: the retirement
                    // below clears the live maps only while this
                    // refresh still owns the runtime and generation.
                    collection_empty = true;
                } else {
                    let staged =
                        self.stage_playout(&station_config, &storage_dir, &filtered, inner.playout.clone()).await;
                    let current = staged.current.clone();
                    let staged_arc = Arc::clone(&staged.playout);
                    staged_playout = Some(staged);
                    match current {
                        Some(current) => {
                            // The refresh fetch can outlast the hook
                            // track: compare scheduled occurrence
                            // times, not candidate and offset (see
                            // live_replacement_adopt_decision).
                            let same_position = (current.0.as_str(), current.1) == (candidate_id, offset_ms);
                            let hook_contained = match (start_utc_ms, current.2) {
                                (Some(hook_start), Some(current_start))
                                    if current_start < hook_start || (feeder_on_hook && current_start > hook_start) =>
                                {
                                    let guard = staged_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    guard.item_at(hook_start).is_some_and(|(item, _)| {
                                        item.candidate_id == candidate_id && item.start_utc_ms == hook_start
                                    })
                                }
                                _ => false,
                            };
                            let adopt = live_replacement_adopt_decision(
                                start_utc_ms,
                                current.2,
                                same_position,
                                feeder_on_hook,
                                hook_contained,
                            );
                            if adopt {
                                boundary_start = current;
                            }
                        }
                        None => collection_empty = true,
                    }
                }
                refreshed = true;
                break;
            }
            if !refreshed {
                return runtime.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await;
            }
        }
        #[cfg(test)]
        let boundary_gate = { self.boundary_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() };
        #[cfg(test)]
        if let Some(gate) = boundary_gate {
            self.boundary_reached.notify_one();
            gate.notified().await;
        }
        if collection_empty {
            // The edited filter matches nothing: end the connected
            // listeners and stop the old pipeline instead of
            // rebuilding it on the previous filter's tracks. The
            // refresh released the lock during its fetch, so a
            // newer reload and listen can have published a playable
            // replacement meanwhile: only retire and clear when
            // this refresh still owns the runtime and its
            // generation. Otherwise the newer runtime and its maps
            // stay intact and the pending rebuild re-evaluates at
            // the next boundary.
            // Clone the barrier before retiring: the retirement
            // arms it under the same lock that detaches the
            // runtime, and the guard below keeps it armed until
            // the stop completes without an await in between.
            let (flag, notify) = {
                let inner = self.inner.lock().await;
                (Arc::clone(&inner.handoff_in_progress), Arc::clone(&self.handoff_notify))
            };
            let owns = self.retire_empty_collection(&runtime, generation).await;
            if owns {
                let _guard = HandoffGuard { flag, notify, armed: true };
                runtime.fanout().close();
                runtime.stop().await;
            }
            return Ok(());
        }
        let limiter = self.inner.lock().await.limiter.clone();
        let limiter = limiter.unwrap_or_else(|| TranscodeLimiter::new(0));
        let (phase, mut handoff_guard) = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(SupervisorError::Stopped);
            }
            if *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
                (BoundaryPhase::HandoffBusy, None)
            } else {
                let still_current =
                    inner.runtime.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(current, &runtime));
                // Recheck the refresh generation under the
                // preparation lock: a reload that landed after the
                // refresh released `inner` must not retire the old
                // runtime for a build that mixes the new settings
                // with the previous refresh's tracks. Leaving the
                // old runtime in place lets the next boundary
                // refresh under the new generation.
                let generation_current = inner.config_generation == generation;
                // The refresh above released the lock: a runtime
                // that failed and restarted on the same supervisor
                // carries a different session id by now. Its boundary
                // is not this emitter's to hand off; delegate to the
                // current runtime and keep the rebuild pending.
                let emitter_current = match emitter_session {
                    None => true,
                    Some(emitter) => runtime.session_id().await == emitter,
                };
                if still_current && generation_current && emitter_current {
                    // Install the staged snapshot only now that ownership
                    // and generation check out: the fresh runtime built
                    // below picks up the staged Arcs, while the old
                    // runtime keeps its own snapshot until it stops.
                    let mut accepted_save = None;
                    if let Some(staged) = staged_playout.take() {
                        accepted_save = staged.pending_save;
                        inner.shared_candidates = Arc::new(std::sync::RwLock::new(staged.candidates));
                        inner.shared_tracks = Arc::new(std::sync::RwLock::new(staged.tracks));
                        #[cfg(test)]
                        {
                            inner.tracks = staged.tracks_test;
                        }
                        inner.playout = Some(staged.playout);
                        inner.publish_generation = inner.publish_generation.saturating_add(1);
                    }
                    let running = runtime.is_running().await;
                    // Freeze `runtime` before sampling subscribers so a concurrent
                    // `listen_on_tracks` either lands before the snapshot or retries
                    // on `fresh` instead of joining a retired runtime.
                    runtime.mark_stopped().await;
                    let format_changed = runtime.codec() != Self::audio_settings(&inner.station).codec;
                    let surviving = if format_changed { 0 } else { runtime.subscriber_count().await };
                    let should_start = running && (surviving > 0 || inner.station.idle == RadioIdle::KeepRunning);
                    let shared_fanout = (!format_changed).then(|| runtime.fanout());
                    let fresh = Self::build_runtime_for(&inner, limiter, shared_fanout, &Arc::downgrade(self));
                    if should_start && surviving > 0 {
                        fresh.seed_subscribers(surviving).await;
                    }
                    // Listen calls wait out the handoff flag from here
                    // until the fresh runtime installs below. The guard
                    // clears it on cancellation too. Listener releases
                    // during the handoff target the fresh runtime.
                    *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                    inner.handoff_runtime = Some(Arc::clone(&fresh));
                    inner.handoff_predecessors = if format_changed {
                        Vec::new()
                    } else {
                        let mut chain = inner.runtime_predecessors.clone();
                        chain.push(Arc::clone(&runtime));
                        chain
                    };
                    // The chain carries only runtimes a live
                    // listener joined; seeded counts on the fresh
                    // runtime keep the rest accounted for.
                    inner.prune_predecessors();
                    let guard = HandoffGuard {
                        flag: Arc::clone(&inner.handoff_in_progress),
                        notify: Arc::clone(&self.handoff_notify),
                        armed: true,
                    };
                    (
                        BoundaryPhase::Prepared { fresh, format_changed, should_start, pending_save: accepted_save },
                        Some(guard),
                    )
                } else {
                    // A listen rebuilt the runtime first; this boundary
                    // belongs to the current runtime.
                    (BoundaryPhase::Delegate(inner.runtime.clone()), None)
                }
            }
        };
        let (fresh, format_changed, should_start, pending_save) = match phase {
            BoundaryPhase::Delegate(current) => {
                return match current {
                    Some(current) => current.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await,
                    None => Ok(()),
                };
            }
            BoundaryPhase::HandoffBusy => return Ok(()),
            BoundaryPhase::Prepared { fresh, format_changed, should_start, pending_save } => {
                (fresh, format_changed, should_start, pending_save)
            }
        };
        // The fence accepted this snapshot: persist it now. A
        // discarded refresh never reaches this point, so its
        // schedule cannot become the restart schedule.
        if let Some((shared, gen, data)) = &pending_save {
            if let Some(state) = self.app_state() {
                let storage_dir = state.app_config.config.load().storage_dir.clone();
                self.save_playout_snapshot(&storage_dir, shared, *gen, data).await;
            }
        }
        if format_changed {
            // Responses already sent carry the old content type.
            // Closing drains the retained chunks, then ends them.
            runtime.fanout().close();
        }
        // Stop the old pipeline before the fresh one starts: its
        // transcode permit frees first, and no second encoder ever
        // writes into the shared fan-out at the same time.
        runtime.stop().await;
        if !should_start && self.inner.lock().await.station.idle == RadioIdle::PauseOnIdle {
            // No encoder starts now, but the next listener must
            // resume the paused sequence at this boundary instead
            // of joining the wall clock. OnDemand keeps its
            // wall-clock lookup.
            fresh.seed_paused_position(&boundary_start.0, boundary_start.1, boundary_start.2).await;
        }
        if should_start {
            if let Err(err) = fresh.start_boundary_at(&boundary_start.0, boundary_start.1, boundary_start.2).await {
                {
                    let mut inner = self.inner.lock().await;
                    if inner.runtime.as_ref().is_some_and(|current| Arc::ptr_eq(current, &runtime)) {
                        inner.runtime = None;
                        inner.runtime_predecessors.clear();
                    }
                    inner.handoff_runtime = None;
                    inner.handoff_predecessors.clear();
                }
                fresh.fanout().close();
                fresh.stop().await;
                {
                    let inner = self.inner.lock().await;
                    *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                }
                if let Some(guard) = handoff_guard.as_mut() {
                    guard.armed = false;
                }
                self.handoff_notify.notify_waiters();
                return Err(err);
            }
        }
        let stopped_now;
        let installed = {
            let mut inner = self.inner.lock().await;
            stopped_now = inner.stopped;
            let still_current = inner.runtime.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(current, &runtime));
            // A reload landing mid-handoff still installs the fresh
            // runtime: connected listeners stay on its fan-out, and
            // pending_rebuild stays set so the next boundary rebuilds
            // with the newer config. Only a stop or a superseding
            // runtime keeps the fresh one unpublished.
            let installed = !inner.stopped && still_current;
            if installed {
                inner.runtime = Some(Arc::clone(&fresh));
                inner.handoff_runtime = None;
                inner.runtime_predecessors = std::mem::take(&mut inner.handoff_predecessors);
                if inner.config_generation == generation {
                    inner.pending_rebuild = false;
                    if !should_start {
                        // An idle fresh runtime holds no tracks until the
                        // next listen republishes them.
                        #[cfg(test)]
                        inner.tracks.clear();
                        inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                        inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                    }
                }
                *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            }
            installed
        };
        if installed {
            if let Some(guard) = handoff_guard.as_mut() {
                guard.armed = false;
            }
            self.handoff_notify.notify_waiters();
        } else {
            // Stop the unpublished fresh runtime before clearing the
            // handoff flag, so a waiting stop never returns while it
            // still runs. Its shared fan-out stays open for the
            // listeners that still own it.
            fresh.stop().await;
            {
                let mut inner = self.inner.lock().await;
                inner.handoff_runtime = None;
                inner.handoff_predecessors.clear();
                *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            }
            if let Some(guard) = handoff_guard.as_mut() {
                guard.armed = false;
            }
            self.handoff_notify.notify_waiters();
            if stopped_now {
                return Err(SupervisorError::Stopped);
            }
        }
        Ok(())
    }

    /// Stops the pipeline for good, closes any connected fan-out, and refuses later listens.
    pub async fn stop(&self) {
        {
            let mut inner = self.inner.lock().await;
            inner.stopped = true;
            inner.paused_cursor = None;
            #[cfg(test)]
            inner.tracks.clear();
        }
        // Wait out an in-flight boundary handoff: it stops and
        // starts runtimes behind the flag, and the flag clears only
        // after that work finished, so no encoder outlives the stop.
        loop {
            let notified = self.handoff_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            let busy = {
                let inner = self.inner.lock().await;
                let busy = *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                busy
            };
            if !busy {
                break;
            }
            notified.await;
        }
        let runtime = {
            let mut inner = self.inner.lock().await;
            inner.handoff_runtime = None;
            inner.handoff_predecessors.clear();
            inner.runtime_predecessors.clear();
            inner.runtime.take()
        };
        {
            let shared_tracks = {
                let inner = self.inner.lock().await;
                Arc::clone(&inner.shared_tracks)
            };
            shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            let shared_candidates = {
                let inner = self.inner.lock().await;
                Arc::clone(&inner.shared_candidates)
            };
            shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        }
        self.handoff_notify.notify_waiters();
        if let Some(runtime) = runtime {
            runtime.fanout().close();
            runtime.stop().await;
        }
    }
}
