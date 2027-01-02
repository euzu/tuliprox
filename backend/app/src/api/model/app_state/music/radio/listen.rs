use super::{
    catalog::filter_tracks, now_ms, playout::SharedPlayout, registry::RadioRegistry, runtime::StationRuntime,
    station::StationInner, RadioListenError, RadioStation, RadioTrack, STALE_CONFIG_MESSAGE,
};
use crate::{api::model::app_state::AppState, model::RadioStation as RadioStationConfig};
use log::warn;
use shared::{
    foundation::get_filter,
    model::{MusicRadioNowPlayingDto, RadioIdle},
};
use std::{sync::Arc, time::Duration};
use tuliprox_channels::{supervisor::SupervisorError, CodecKind, FanoutReader, TranscodeLimiter};

/// Releases one supervisor subscription when the listener goes away.
/// The release runs inside the station lock so a concurrent boundary
/// rebuild sees the exact surviving count before swapping `runtime`,
/// and checks the seeded-transfer chain so a closed format-change
/// listener never unsubscribes from the new-format runtime.
pub struct ListenerGuard {
    pub(super) station: std::sync::Weak<RadioStation>,
    pub(super) runtime: Arc<dyn StationRuntime>,
    pub(super) handle: tokio::runtime::Handle,
}

/// Cancellation-safe subscription reservation, recorded under the
/// station lock before `subscribe_at` runs, so a handoff sees the
/// joining listener in the predecessor chain before it can transfer
/// the subscriber count to the fresh runtime. Dropping uncommitted
/// rolls back only the joined count: `subscribe_at` increments the
/// supervisor count only on the path that returns `Ok`, with no
/// await after the increment, so a failed or cancelled subscribe
/// never counted a subscriber to release.
pub(super) struct SubscriptionReservation {
    pub(super) station: std::sync::Weak<RadioStation>,
    pub(super) runtime: Arc<dyn StationRuntime>,
    pub(super) handle: tokio::runtime::Handle,
    pub(super) committed: bool,
}

impl Drop for SubscriptionReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let station = self.station.clone();
        let runtime = Arc::clone(&self.runtime);
        self.handle.spawn(async move {
            if let Some(station) = station.upgrade() {
                let mut inner = station.inner.lock().await;
                inner.note_listener_left(&runtime);
            }
        });
    }
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        let station = self.station.clone();
        let runtime = Arc::clone(&self.runtime);
        // The guard can drop on a thread without a runtime context,
        // so it spawns through the handle captured at listen time.
        self.handle.spawn(async move {
            if let Some(station) = station.upgrade() {
                station.release_listener(&runtime).await;
            } else {
                runtime.unsubscribe().await;
            }
        });
    }
}

/// One opened station listener: the fan-out reader, its release
/// guard, and the station facts the response headers need.
pub struct RadioListener {
    pub reader: FanoutReader<Vec<u8>>,
    pub guard: ListenerGuard,
    pub codec: CodecKind,
    pub station_name: String,
}

enum ListenStep {
    WaitHandoff,
    Subscribe {
        runtime: Arc<dyn StationRuntime>,
        candidate_id: String,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
        station_name: String,
        pin: PendingStartPin,
    },
}

/// Ownership of one pending listen's place in
/// `StationInner::pending_starts`, taken before the shared track
/// maps are published. Dropping it without an explicit release (a
/// cancelled listen future) spawns the same rollback an error path
/// runs, so the maps cannot leak behind a dead listen.
struct PendingStartPin {
    station: std::sync::Weak<RadioStation>,
    /// `None` in the pin of a spawned rollback: a rollback dropped by a
    /// runtime shutdown must not spawn the next one.
    handle: Option<tokio::runtime::Handle>,
    released: bool,
}

impl PendingStartPin {
    fn new(station: &Arc<RadioStation>) -> Self {
        Self { station: Arc::downgrade(station), handle: Some(tokio::runtime::Handle::current()), released: false }
    }
}

impl Drop for PendingStartPin {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let (Some(handle), Some(station)) = (self.handle.take(), self.station.upgrade()) else {
            return;
        };
        let mut pin = Self { station: self.station.clone(), handle: None, released: false };
        handle.spawn(async move { station.release_pending_start(&mut pin, true).await });
    }
}

impl RadioStation {
    pub(super) async fn release_listener(self: &Arc<Self>, joined_runtime: &Arc<dyn StationRuntime>) {
        let mut inner = self.inner.lock().await;
        // Resolve through the seeded-transfer identity chain: a
        // same-format handoff moved this subscription onto the
        // fresh runtime, a format change or a fresh rebuild did
        // not. The fan-out ring cannot tell those apart.
        let in_chain = |runtime: &Arc<dyn StationRuntime>, predecessors: &[Arc<dyn StationRuntime>]| {
            Arc::ptr_eq(runtime, joined_runtime)
                || predecessors.iter().any(|predecessor| Arc::ptr_eq(predecessor, joined_runtime))
        };
        let handoff_active = *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let target = match &inner.handoff_runtime {
            Some(fresh) if handoff_active && in_chain(fresh, &inner.handoff_predecessors) => Arc::clone(fresh),
            _ => match inner.runtime.as_ref() {
                Some(current) if in_chain(current, &inner.runtime_predecessors) => Arc::clone(current),
                _ => Arc::clone(joined_runtime),
            },
        };
        let publish_generation = inner.publish_generation;
        let keep_running = matches!(inner.station.idle, RadioIdle::KeepRunning);
        // The target is resolved above; only now may this leaving
        // listener stop keeping its joined runtime in the chain.
        inner.note_listener_left(joined_runtime);
        target.unsubscribe().await;
        if keep_running || target.subscriber_count().await > 0 {
            return;
        }
        drop(inner);
        // The supervisor stops the pipeline after its idle grace.
        // Release the published track maps then, fenced on the
        // publish generation so a listen that republished since
        // this release keeps its maps.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let station_ref = Arc::downgrade(self);
            handle.spawn(async move {
                Self::release_shared_maps_after_idle(station_ref, target, publish_generation).await;
            });
        }
    }

    /// Clears the shared track maps, the playout object, and the
    /// runtime handle once the supervisor idle stop landed for
    /// the runtime captured at the last release. A newer publish,
    /// a replacement runtime, a running handoff, or a stopped
    /// station fences the release off. A `KeepRunning` station
    /// keeps its playout and runtime resident by design.
    pub(super) async fn release_shared_maps_after_idle(
        station_ref: std::sync::Weak<RadioStation>,
        runtime: Arc<dyn StationRuntime>,
        publish_generation: u64,
    ) {
        let grace = tuliprox_channels::SupervisorConfig::default().idle_grace;
        tokio::time::sleep(grace).await;
        for _ in 0..40 {
            let Some(station) = station_ref.upgrade() else { return };
            // Cheap pre-check outside the lock. The reads under
            // the lock decide: a listener can complete its start
            // and subscribe between the pre-check and the lock.
            if runtime.subscriber_count().await != 0
                || runtime.is_running().await
                || runtime.is_starting().await
                || runtime.is_transitioning()
            {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            let cleared = {
                let mut inner = station.inner.lock().await;
                if inner.stopped
                    || inner.publish_generation != publish_generation
                    || !inner.runtime.as_ref().is_some_and(|current| Arc::ptr_eq(current, &runtime))
                {
                    return;
                }
                if matches!(inner.station.idle, RadioIdle::KeepRunning)
                    || inner.pending_starts > 0
                    || *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                    || runtime.subscriber_count().await != 0
                    || runtime.is_running().await
                    || runtime.is_starting().await
                    || runtime.is_transitioning()
                {
                    false
                } else {
                    // A dirty playout reaches disk before the drop,
                    // through the snapshot save. The drop needs the
                    // same playout object installed and unchanged
                    // and still idle after the save; a mutation
                    // landing during the save keeps the object
                    // resident for the next retry.
                    let mut ready = true;
                    let dirty = inner.playout.as_ref().and_then(|shared| {
                        let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.is_dirty().then(|| (Arc::clone(shared), guard.mutation_generation(), guard.data()))
                    });
                    if let Some((shared, generation, data)) = dirty {
                        match station.app_state().map(|state| state.app_config.config.load().storage_dir.clone()) {
                            Some(storage_dir) => {
                                station.save_playout_snapshot(&storage_dir, &shared, generation, &data).await;
                                ready = inner.playout.as_ref().is_some_and(|current| Arc::ptr_eq(current, &shared))
                                    && !shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty()
                                    && runtime.subscriber_count().await == 0
                                    && !runtime.is_running().await
                                    && !runtime.is_starting().await
                                    && !runtime.is_transitioning();
                            }
                            None => ready = false,
                        }
                    }
                    if ready {
                        let paused_cursor = runtime.paused_position().await;
                        inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                        inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                        #[cfg(test)]
                        inner.tracks.clear();
                        if matches!(inner.station.idle, RadioIdle::PauseOnIdle) {
                            inner.paused_cursor = paused_cursor;
                        }
                        inner.playout = None;
                        inner.runtime = None;
                        inner.prune_predecessors();
                        true
                    } else {
                        false
                    }
                }
            };
            if cleared {
                if let Some(state) = station.app_state() {
                    state.radio.expire_catalog_if_stale().await;
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub(super) async fn filtered_tracks(
        &self,
        registry: &RadioRegistry,
        state: &AppState,
        station: &RadioStationConfig,
    ) -> Arc<Vec<RadioTrack>> {
        let catalog = registry.catalog(&state.app_config).await;
        let parsed_fallback;
        let filter = match station.t_filter.as_ref() {
            Some(filter) => Some(filter),
            None => match station.filter.as_deref() {
                Some(text) => {
                    let sources = state.app_config.sources.load();
                    match get_filter(text, sources.templates.as_deref()) {
                        Ok(filter) => {
                            parsed_fallback = filter;
                            Some(&parsed_fallback)
                        }
                        Err(err) => {
                            warn!("radio station {} filter does not parse: {err}", self.id);
                            return Arc::new(Vec::new());
                        }
                    }
                }
                None => None,
            },
        };
        // A filter-less station reuses the cached catalog snapshot
        // directly instead of deep-cloning every track per request.
        match filter {
            None => catalog,
            Some(filter) => Arc::new(filter_tracks(&catalog, Some(filter), &station.name)),
        }
    }

    pub(super) async fn listen(
        self: &Arc<Self>,
        registry: &RadioRegistry,
        state: &AppState,
    ) -> Result<RadioListener, RadioListenError> {
        for _attempt in 0..3 {
            let (station_config, generation) = {
                let inner = self.inner.lock().await;
                (inner.station.clone(), inner.config_generation)
            };
            let filtered = self.filtered_tracks(registry, state, &station_config).await;
            let storage_dir = state.app_config.config.load().storage_dir.clone();
            let limiter = registry.limiter().await;
            match self.listen_on_tracks_fenced(filtered, limiter, &storage_dir, generation).await {
                Err(RadioListenError::Unavailable(message)) if message == STALE_CONFIG_MESSAGE => {}
                other => return other,
            }
        }
        Err(RadioListenError::Unavailable(STALE_CONFIG_MESSAGE.to_string()))
    }

    /// Opens a listener over an already resolved collection. The
    /// runtime builds lazily on the first listen and rebuilds after
    /// an idle stop when a reload marked it pending. While the
    /// pipeline runs, a pending rebuild waits for the next item
    /// boundary instead of switching mid-item.
    #[cfg(test)]
    pub(super) async fn listen_on_tracks(
        self: &Arc<Self>,
        filtered: Vec<RadioTrack>,
        limiter: TranscodeLimiter,
        storage_dir: &str,
    ) -> Result<RadioListener, RadioListenError> {
        self.listen_on_tracks_inner(Arc::new(filtered), limiter, storage_dir, None).await
    }

    /// Opens a listener only while the station config still matches
    /// the generation the tracks resolved under.
    pub(super) async fn listen_on_tracks_fenced(
        self: &Arc<Self>,
        filtered: Arc<Vec<RadioTrack>>,
        limiter: TranscodeLimiter,
        storage_dir: &str,
        expected_generation: u64,
    ) -> Result<RadioListener, RadioListenError> {
        self.listen_on_tracks_inner(filtered, limiter, storage_dir, Some(expected_generation)).await
    }

    #[allow(clippy::too_many_lines)]
    async fn listen_on_tracks_inner(
        self: &Arc<Self>,
        filtered: Arc<Vec<RadioTrack>>,
        limiter: TranscodeLimiter,
        storage_dir: &str,
        expected_generation: Option<u64>,
    ) -> Result<RadioListener, RadioListenError> {
        let mut stopped_retries = 0u32;
        let handoff_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let notified = self.handoff_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            let step = {
                let mut inner = self.inner.lock().await;
                if inner.stopped {
                    return Err(RadioListenError::UnknownStation);
                }
                if let Some(expected) = expected_generation {
                    if inner.config_generation != expected {
                        return Err(RadioListenError::Unavailable(STALE_CONFIG_MESSAGE.to_string()));
                    }
                }
                if *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
                    ListenStep::WaitHandoff
                } else {
                    // A cancelled handoff leaves its fresh runtime
                    // unpublished; drop the stale pointer here.
                    inner.handoff_runtime = None;
                    inner.handoff_predecessors.clear();
                    inner.limiter = Some(limiter.clone());
                    let (is_running, is_starting) = match inner.runtime.as_ref() {
                        Some(runtime) => (runtime.is_running().await, runtime.is_starting().await),
                        None => (false, false),
                    };
                    // A running pipeline is joined as-is, rebuild
                    // pending or not: republishing or pruning its
                    // schedule under the feeder would skip the item
                    // the feeder is about to play (a resumed pause
                    // walks a retained segment the wall clock has
                    // already passed). An empty snapshot must not
                    // turn away a listener the pipeline can serve.
                    // A starting pipeline has no feeder yet and may
                    // have no published position: only join it as-is
                    // when a rebuild is pending, else fall through
                    // to the start path that publishes the playout.
                    let join_running = is_running || (is_starting && inner.pending_rebuild);
                    if filtered.is_empty() && !join_running {
                        return Err(RadioListenError::EmptyCollection);
                    }
                    if !join_running && filtered.iter().all(|track| track.duration_ms == 0) {
                        return Err(RadioListenError::Unavailable(format!(
                            "radio station '{}' tracks have no probed duration ({} track(s) without a duration)",
                            inner.station.name,
                            filtered.len()
                        )));
                    }
                    let mut paused_cursor: Option<(String, u64, Option<u64>)> = None;
                    // Pin this listen before the lock is released: the
                    // idle release must not detach the runtime while a
                    // warm listen still waits to subscribe, a
                    // concurrent listen failing must not clear the
                    // published maps, and cancellation while this
                    // listen waits rolls back here.
                    inner.pending_starts += 1;
                    let mut step_pin = PendingStartPin::new(self);
                    let (candidate_id, offset_ms, start_utc_ms) = if join_running {
                        let live = match inner.runtime.as_ref() {
                            Some(runtime) => runtime.current_position().await,
                            None => None,
                        };
                        let current = live.or_else(|| {
                            inner.playout.as_ref().and_then(|playout| {
                                let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard
                                    .item_at(now_ms())
                                    .map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
                            })
                        });
                        match current {
                            Some(current) => current,
                            None => {
                                return Err(RadioListenError::Unavailable("radio pipeline unavailable".to_string()))
                            }
                        }
                    } else {
                        paused_cursor = match inner.runtime.as_ref() {
                            Some(runtime) => runtime.paused_position().await,
                            None => inner.paused_cursor.clone(),
                        };
                        let paused_start = paused_cursor.as_ref().and_then(|(_, _, start)| *start);
                        let (current, _rebuilt) =
                            self.ensure_playout(&mut inner, storage_dir, &filtered, true, paused_start).await;
                        let Some(current) = current else {
                            // ensure_playout already published the maps;
                            // an unplayable collection must not leave
                            // them behind for the process lifetime. The
                            // last pin to leave an idle station clears
                            // them.
                            drop(inner);
                            self.release_pending_start(&mut step_pin, true).await;
                            return Err(RadioListenError::EmptyCollection);
                        };
                        current
                    };
                    if inner.runtime.is_none() || (inner.pending_rebuild && !(is_running || is_starting)) {
                        let fresh = Self::build_runtime_for(&inner, limiter.clone(), None, &Arc::downgrade(self));
                        // Carry the paused cursor into the replacement
                        // when the idle policy and the refreshed
                        // schedule still contain that occurrence, so
                        // the next subscribe resumes it instead of
                        // joining the wall-clock position. An edit
                        // that invalidates the cursor falls back to
                        // the new schedule.
                        if inner.station.idle == RadioIdle::PauseOnIdle {
                            if let Some((paused_id, paused_offset, Some(paused_start))) = &paused_cursor {
                                let still_valid = filtered.iter().any(|track| &track.candidate_id == paused_id)
                                    && inner.playout.as_ref().is_some_and(|playout| {
                                        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                        guard.item_at(*paused_start).is_some_and(|(item, _)| {
                                            &item.candidate_id == paused_id && item.start_utc_ms == *paused_start
                                        })
                                    });
                                if still_valid {
                                    fresh.seed_paused_position(paused_id, *paused_offset, Some(*paused_start)).await;
                                }
                            }
                        }
                        // A fresh rebuild seeds nobody: subscriptions
                        // of the replaced runtime keep releasing on
                        // that runtime alone.
                        inner.runtime_predecessors.clear();
                        inner.handoff_predecessors.clear();
                        if let Some(old) = inner.runtime.replace(fresh) {
                            // Fence subscribes still landing on the old
                            // runtime, then close its fan-out: the fresh
                            // runtime owns a new ring, so old listeners
                            // end instead of hanging on a dead fan-out.
                            old.mark_stopped().await;
                            old.fanout().close();
                            tokio::spawn(async move { old.stop().await });
                        }
                        // Spend the stored paused cursor with this
                        // install: the fresh runtime carries it, or
                        // the refreshed schedule invalidated it.
                        inner.paused_cursor = None;
                        inner.pending_rebuild = false;
                    }
                    let Some(runtime) = inner.runtime.clone() else {
                        return Err(RadioListenError::Unavailable("radio pipeline unavailable".to_string()));
                    };
                    ListenStep::Subscribe {
                        runtime,
                        candidate_id,
                        offset_ms,
                        start_utc_ms,
                        station_name: inner.station.name.to_string(),
                        pin: step_pin,
                    }
                }
            };
            let (runtime, candidate_id, offset_ms, start_utc_ms, station_name, mut pin) = match step {
                ListenStep::WaitHandoff => {
                    let Some(remaining) = handoff_deadline.checked_duration_since(tokio::time::Instant::now()) else {
                        return Err(RadioListenError::Unavailable(
                            "radio pipeline boundary handoff in progress".to_string(),
                        ));
                    };
                    if remaining.is_zero() {
                        return Err(RadioListenError::Unavailable(
                            "radio pipeline boundary handoff in progress".to_string(),
                        ));
                    }
                    let _ = tokio::time::timeout(remaining, notified).await;
                    continue;
                }
                ListenStep::Subscribe { runtime, candidate_id, offset_ms, start_utc_ms, station_name, pin } => {
                    (runtime, candidate_id, offset_ms, start_utc_ms, station_name, pin)
                }
            };
            if !runtime.is_running().await && !runtime.is_starting().await && limiter.available() == 0 {
                self.release_pending_start(&mut pin, true).await;
                return Err(RadioListenError::Saturated);
            }
            // Reserve before subscribing: the joined identity is
            // visible to a racing handoff before the supervisor
            // count can transfer, and the guard rolls it back when
            // admission fails or this listen is cancelled.
            self.inner.lock().await.note_listener_joined(&runtime);
            let mut reservation = SubscriptionReservation {
                station: Arc::downgrade(self),
                runtime: Arc::clone(&runtime),
                handle: tokio::runtime::Handle::current(),
                committed: false,
            };
            match runtime.subscribe_at(&candidate_id, offset_ms, start_utc_ms).await {
                Ok(()) => {
                    // The guard owns the subscription before the next
                    // await, so a cancelled listen still hands it back.
                    let guard = ListenerGuard {
                        station: Arc::downgrade(self),
                        runtime: Arc::clone(&runtime),
                        handle: tokio::runtime::Handle::current(),
                    };
                    reservation.committed = true;
                    let codec = runtime.codec();
                    let reader = runtime.fanout().subscribe_live();
                    self.release_pending_start(&mut pin, false).await;
                    return Ok(RadioListener { reader, guard, codec, station_name });
                }
                Err(SupervisorError::Stopped) => {
                    if self.inner.lock().await.stopped {
                        self.release_pending_start(&mut pin, true).await;
                        return Err(RadioListenError::UnknownStation);
                    }
                    // A concurrent boundary rebuild retired `runtime` before `subscribe` ran; retry on the replacement.
                    stopped_retries += 1;
                    if stopped_retries > 3 {
                        self.release_pending_start(&mut pin, true).await;
                        return Err(RadioListenError::Unavailable(
                            "radio pipeline boundary handoff in progress".to_string(),
                        ));
                    }
                    self.release_pending_start(&mut pin, false).await;
                }
                Err(SupervisorError::Backoff { retry_after }) => {
                    self.release_pending_start(&mut pin, true).await;
                    return Err(RadioListenError::Backoff(retry_after.as_secs()));
                }
                Err(SupervisorError::Pipeline(err)) => {
                    self.release_pending_start(&mut pin, true).await;
                    if err.0.contains("transcode limit saturated") {
                        return Err(RadioListenError::Saturated);
                    }
                    return Err(RadioListenError::Unavailable(err.0));
                }
            }
        }
    }

    /// Hands one pending listen back. With `clear_if_last` the
    /// last failed start to leave releases the shared track maps
    /// when the runtime sits idle, so a failed or cancelled cold
    /// listen cannot leak them for the process lifetime.
    async fn release_pending_start(self: &Arc<Self>, pin: &mut PendingStartPin, clear_if_last: bool) {
        let mut inner = self.inner.lock().await;
        if pin.released {
            return;
        }
        let idle = match inner.runtime.as_ref() {
            Some(runtime) => {
                !runtime.is_running().await && !runtime.is_starting().await && runtime.subscriber_count().await == 0
            }
            None => true,
        };
        // No await from here on: a cancelled listen has either
        // handed its pin back or its drop does it.
        pin.released = true;
        inner.pending_starts = inner.pending_starts.saturating_sub(1);
        if !clear_if_last
            || inner.pending_starts > 0
            || !idle
            || *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return;
        }
        #[cfg(test)]
        inner.tracks.clear();
        inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        // The failed start can have replaced the publish that an
        // earlier idle release waits for.
        if let Some(runtime) = inner.runtime.clone() {
            tokio::spawn(Self::release_shared_maps_after_idle(Arc::downgrade(self), runtime, inner.publish_generation));
        }
    }

    /// The candidate a running station reports: the active
    /// session position when one is live (a resumed pause plays
    /// its saved occurrence while the wall clock already stands
    /// on a later item), else the wall-clock schedule item.
    async fn running_now_playing_candidate(
        &self,
        inner: &StationInner,
        playout: &SharedPlayout,
    ) -> Option<(String, u64, Option<u64>)> {
        let live_position = match inner.runtime.as_ref() {
            Some(runtime) => runtime.current_position().await,
            None => None,
        };
        if let Some((candidate, _offset, occurrence_start)) = live_position {
            let duration = {
                let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .items()
                    .iter()
                    .find(|item| {
                        item.candidate_id == candidate
                            && occurrence_start.is_none_or(|start| item.start_utc_ms == start)
                    })
                    .map(|item| item.duration_ms)
            };
            return Some((candidate, occurrence_start.unwrap_or_else(now_ms), duration));
        }
        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (item, _) = guard.item_at(now_ms())?;
        Some((item.candidate_id.clone(), item.start_utc_ms, Some(item.duration_ms)))
    }

    pub(super) async fn now_playing(
        &self,
        registry: &RadioRegistry,
        state: &AppState,
    ) -> Option<MusicRadioNowPlayingDto> {
        for _attempt in 0..3 {
            let (station_config, generation) = {
                let inner = self.inner.lock().await;
                (inner.station.clone(), inner.config_generation)
            };
            let filtered = self.filtered_tracks(registry, state, &station_config).await;
            let mut inner = self.inner.lock().await;
            if inner.stopped || inner.config_generation != generation {
                if inner.stopped {
                    return None;
                }
                continue;
            }
            // While playback runs, the poll only reads the active
            // schedule and its published snapshot: rebuilding the
            // playout here (order mismatch, removed current track)
            // would swap the object the feeder holds and desync it
            // from its track map. A pending config applies at the
            // next boundary handoff, never in a poll.
            let running = match inner.runtime.as_ref() {
                Some(runtime) => runtime.is_running().await || runtime.is_starting().await,
                None => false,
            };
            if running {
                let playout = inner.playout.clone()?;
                let (candidate_id, started_at, live_duration) =
                    self.running_now_playing_candidate(&inner, &playout).await?;
                let catalog = registry.catalog(&state.app_config).await;
                let dto = catalog.iter().chain(filtered.iter()).find(|track| track.candidate_id == candidate_id).map(
                    |track| MusicRadioNowPlayingDto {
                        artist: track.artist.clone(),
                        title: track.title.clone(),
                        cover_url: track.cover_url.clone(),
                        started_at: i64::try_from(started_at).unwrap_or(i64::MAX),
                        duration: live_duration.unwrap_or(track.duration_ms),
                    },
                );
                if let Some(dto) = dto {
                    return Some(dto);
                }
                // The track left the catalog after the edit but is
                // still the active snapshot's item: report it from
                // the published track info (formatted title).
                let info = inner
                    .shared_tracks
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&candidate_id)
                    .cloned();
                return info.map(|info| {
                    let (artist, title) = match info.title.split_once(" - ") {
                        Some((artist, title)) => (artist.to_string(), title.to_string()),
                        None => (String::new(), info.title.clone()),
                    };
                    MusicRadioNowPlayingDto {
                        artist,
                        title,
                        cover_url: None,
                        started_at: i64::try_from(started_at).unwrap_or(i64::MAX),
                        duration: live_duration.unwrap_or(info.duration_ms),
                    }
                });
            }
            // No active runtime supplied the track above: an empty
            // pending collection has nothing to report or rebuild.
            if filtered.is_empty() {
                return None;
            }
            let storage_dir = state.app_config.config.load().storage_dir.clone();
            let paused_start = match inner.runtime.as_ref() {
                Some(runtime) => runtime.paused_position().await.and_then(|(_, _, start)| start),
                None => inner.paused_cursor.as_ref().and_then(|(_, _, start)| *start),
            };
            let (current, _rebuilt) =
                self.ensure_playout(&mut inner, &storage_dir, &filtered, false, paused_start).await;
            current?;
            let playout = inner.playout.as_ref()?;
            let (candidate_id, started_at, duration) = {
                let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let (item, _) = guard.item_at(now_ms())?;
                (item.candidate_id.clone(), item.start_utc_ms, item.duration_ms)
            };
            let track = filtered.iter().find(|track| track.candidate_id == candidate_id)?;
            return Some(MusicRadioNowPlayingDto {
                artist: track.artist.clone(),
                title: track.title.clone(),
                cover_url: track.cover_url.clone(),
                started_at: i64::try_from(started_at).unwrap_or(i64::MAX),
                duration,
            });
        }
        None
    }
}
