use super::{
    channel::TvChannel,
    runtime::TvRuntime,
    viewers::{FreshViewerGuard, TsJoinGuard, TvTsGuard, TvTsListener},
    watch_error, TvWatchError, TV_MIN_SEGMENTS,
};
use crate::{
    api::model::AppState,
    model::ProxyUserCredentials,
    processing::parser::hls::{build_hls_resource_uri, create_hls_resource_token, HlsResourceKind},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tuliprox_channels::{
    supervisor::{SupervisorError, SupervisorRuntimeState},
    TranscodeLimiter, TvVideoInfo,
};
use tuliprox_processing::processor::library::TvCatalogEntry;

/// Facts a rewritten playlist needs: the segment route shape and
/// the viewer session the sealed segment tokens bind to.
pub struct TvPlaylistTarget<'a> {
    pub base_url: &'a str,
    pub user: &'a ProxyUserCredentials,
    pub target_id: u16,
    pub input_id: u16,
    pub virtual_id: u32,
    pub session_token: &'a str,
}

/// Rewrites the origin playlist segment names to sealed local
/// segment URIs of the HLS token route. The sealed payload carries
/// the channel id and segment name; the session token binds the
/// segment to the viewer session that fetched the playlist.
pub(super) fn rewrite_playlist_with<F>(text: &str, mut rewrite_segment: F) -> String
where
    F: FnMut(&str) -> String,
{
    text.lines()
        .map(
            |line| {
                if tuliprox_channels::is_valid_segment_name(line) {
                    rewrite_segment(line)
                } else {
                    line.to_string()
                }
            },
        )
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

pub(super) fn rewrite_playlist(
    text: &str,
    run_id: u64,
    app_state: &AppState,
    target: &TvPlaylistTarget<'_>,
    channel_id: &str,
) -> String {
    let secret = app_state.get_encrypt_secret();
    rewrite_playlist_with(text, |line| {
        let bound = tuliprox_channels::bound_segment_name(run_id, line).unwrap_or_else(|| line.to_string());
        let sealed_url = format!("tvchannel://{channel_id}/{bound}");
        let token = create_hls_resource_token(
            &secret,
            Some(target.session_token),
            &sealed_url,
            Some(HlsResourceKind::Media),
            None,
            None,
        );
        build_hls_resource_uri(
            target.base_url,
            target.user,
            target.target_id,
            target.input_id,
            target.virtual_id,
            &token,
        )
    })
}

pub(super) fn rewrite_preview_playlist(text: &str, run_id: u64, segment_base_url: &str, preview_token: &str) -> String {
    rewrite_playlist_with(text, |line| {
        let bound = tuliprox_channels::bound_segment_name(run_id, line).unwrap_or_else(|| line.to_string());
        format!("{segment_base_url}/{bound}?token={preview_token}")
    })
}

/// Facts one watch resolves over: the catalog snapshot, the
/// transcode limiter, the storage directory, the viewer session,
/// its idle timeout, and the segment wait bound.
pub(super) struct TvWatchFacts<'a> {
    pub(super) entries: &'a [TvCatalogEntry],
    pub(super) videos: Arc<HashMap<String, TvVideoInfo>>,
    /// Channel config generation snapshotted before the catalog
    /// fetch. A bump since then (restart or config change) fences
    /// this watch's catalog out of the shared state.
    pub(super) config_generation: u64,
    /// Directory selection of the input the catalog came from. A
    /// commit whose selection differs from the recorded one is
    /// stale and installs nothing.
    pub(super) directories: Vec<String>,
    pub(super) limiter: TranscodeLimiter,
    pub(super) storage_dir: &'a str,
    pub(super) session_token: &'a str,
    pub(super) viewer_ttl: Duration,
    pub(super) wait: Duration,
}

impl TvChannel {
    /// Ensures the playout and runtime for one viewer request and
    /// refuses saturated cold starts before any subscription. A
    /// pending rebuild waits for the next item boundary while the
    /// pipeline runs.
    pub(super) async fn ensure_runtime(
        self: &Arc<Self>,
        facts: &TvWatchFacts<'_>,
    ) -> Result<(Arc<dyn TvRuntime>, String, u64, Option<u64>), TvWatchError> {
        // The gate serializes every runtime replacement: the old
        // runtime stops (and removes its segment directory) before
        // the fresh one is returned for subscribing. The owned
        // guard moves into the detached stop below, so cancelling
        // this watch cannot release it while the stop still runs.
        let gate = Arc::clone(&self.handoff_gate).lock_owned().await;
        let force = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
            inner.limiter = Some(facts.limiter.clone());
            // Placement follows the latest noted root (a reload
            // publishes through note_storage_dir), never the
            // snapshot this watch took before waiting for the
            // gate: writing the snapshot back would undo a
            // root-only reload that landed in between and build
            // the encoder under the retired root.
            if inner.storage_dir.is_empty() {
                inner.storage_dir = facts.storage_dir.to_string();
            }
            // A schedule edit rebuilds the playout on the next watch even
            // when an item boundary already swapped the pipeline. A
            // pending rebuild alone never forces a playout rebuild: it
            // applies at the next boundary instead. The flag clears only
            // when the generation-matched build installs, so a cancelled
            // or superseded build leaves the edit pending.
            (inner.pending_playout, inner.storage_dir.clone())
        };
        let (force, placement_dir) = force;
        let position = self
            .ensure_playout(
                &placement_dir,
                facts.entries,
                &facts.videos,
                force,
                facts.config_generation,
                &facts.directories,
            )
            .await;
        let Some((candidate_id, offset_ms, start_utc_ms)) = position else {
            return Err(TvWatchError::Unavailable("tv playout unavailable".to_string()));
        };
        let (runtime, replaced_old) = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
            let active = match inner.runtime.as_ref() {
                Some(runtime) => {
                    let status = runtime.status().await;
                    matches!(status.state, SupervisorRuntimeState::Running | SupervisorRuntimeState::Starting)
                }
                None => false,
            };
            if inner.runtime.is_none() || (inner.pending_rebuild && !active) {
                let generation = inner.runtime_generation.saturating_add(1);
                // Build under the root noted latest, read here
                // under the gate like the boundary handoff.
                let build_root =
                    if inner.storage_dir.is_empty() { placement_dir.clone() } else { inner.storage_dir.clone() };
                let fresh = Self::build_runtime_for(
                    &Arc::downgrade(self),
                    &self.id,
                    &inner,
                    facts.limiter.clone(),
                    &build_root,
                    generation,
                );
                if let Some(old) = inner.runtime.clone() {
                    // Freeze the old supervisor before sampling, like the
                    // boundary handoff: the sample also carries viewers
                    // whose join is still in flight and counted there.
                    old.mark_stopped().await;
                    let surviving = old.subscriber_count().await;
                    if surviving > 0 {
                        fresh.seed_subscribers(surviving).await;
                    }
                }
                let old = inner.runtime.replace(Arc::clone(&fresh));
                inner.runtime_generation = generation;
                inner.pending_rebuild = false;
                (fresh, old)
            } else {
                let Some(runtime) = inner.runtime.clone() else {
                    return Err(TvWatchError::Unavailable("tv pipeline unavailable".to_string()));
                };
                (runtime, None)
            }
        };
        if let Some(old) = replaced_old {
            // Detached like the restart handoff: cancelling this watch
            // must not orphan the replaced encoder in the shared dir.
            // The gate guard moves with it and releases only when
            // the stop completes.
            let handle = tokio::spawn(async move {
                let _gate = gate;
                old.stop().await;
            });
            // A panicked stop may leave the old encoder writing in
            // the shared directory, so fail the watch for a retry
            // instead of subscribing beside it.
            if handle.await.is_err() {
                return Err(TvWatchError::Unavailable("tv pipeline boundary handoff failed".to_string()));
            }
        }
        // A starting runtime already holds its permit: joining it
        // coalesces on the singleflight start instead of failing.
        if facts.limiter.available() == 0 {
            let status = runtime.status().await;
            if !matches!(status.state, SupervisorRuntimeState::Running | SupervisorRuntimeState::Starting) {
                return Err(TvWatchError::Saturated);
            }
        }
        Ok((runtime, candidate_id, offset_ms, start_utc_ms))
    }

    /// Joins the viewer and reads the raw origin playlist once the
    /// first segments landed, with the run id of the origin that
    /// produced it so served segment URLs bind to that run. A
    /// timeout leaves a fresh viewer again.
    pub(super) async fn watch_raw_playlist(
        self: &Arc<Self>,
        facts: &TvWatchFacts<'_>,
    ) -> Result<(u64, String), TvWatchError> {
        self.prune_viewers(facts.viewer_ttl).await;
        let (runtime, candidate_id, offset_ms, start_utc_ms) = self.ensure_runtime(facts).await?;
        let (inserted, _joined) = self
            .join_viewer(&runtime, facts.session_token, &candidate_id, offset_ms, start_utc_ms, facts.viewer_ttl, false)
            .await?;
        // A cancel while waiting for records must release a
        // viewer this request inserted; the timeout branches
        // below leave explicitly and disarm.
        let mut fresh_guard = FreshViewerGuard {
            channel: Arc::downgrade(self),
            session_token: facts.session_token.to_string(),
            armed: inserted,
            handle: tokio::runtime::Handle::try_current().ok(),
        };

        // The origin of the current runtime: a boundary rebuild may
        // have swapped it while this request waited to join.
        let origin = match self.current_runtime().await {
            Some(current) => current.origin(),
            None => runtime.origin(),
        };
        let deadline = tokio::time::Instant::now() + facts.wait;
        if !origin.wait_records(TV_MIN_SEGMENTS, deadline).await {
            if inserted {
                self.leave_viewer(facts.session_token).await;
                fresh_guard.armed = false;
            }
            return Err(TvWatchError::Timeout);
        }
        let (run_id, _generation, text) = origin.playlist_with_run_id().await;
        let Some(text) = text else {
            if inserted {
                self.leave_viewer(facts.session_token).await;
                fresh_guard.armed = false;
            }
            return Err(TvWatchError::Timeout);
        };
        fresh_guard.armed = false;
        Ok((run_id, text))
    }

    /// Opens one viewer session on the channel over an already
    /// resolved catalog: ensures the playout, builds the runtime
    /// lazily, joins the viewer to the encoder supervisor
    /// (singleflight start), waits for the first segments, and
    /// answers the rewritten media playlist.
    pub(super) async fn watch_on_entries(
        self: &Arc<Self>,
        app_state: &Arc<AppState>,
        facts: &TvWatchFacts<'_>,
        target: &TvPlaylistTarget<'_>,
    ) -> Result<String, TvWatchError> {
        let (run_id, text) = self.watch_raw_playlist(facts).await?;
        Ok(rewrite_playlist(&text, run_id, app_state, target, &self.id))
    }

    /// Ends a failed TS join exactly once. The guard record is
    /// cleared and the guard disarmed in the same synchronous step
    /// that hands the release to a detached task, so a cancel
    /// while the release runs neither drops it (the task owns it)
    /// nor repeats it (the disarmed guard stays out).
    pub(super) async fn release_failed_ts_join(self: &Arc<Self>, guard: &mut TsJoinGuard, session_token: &str) {
        let runtime = guard.runtime.take().filter(|_| guard.subscribed);
        guard.subscribed = false;
        guard.armed = false;
        let channel = Arc::clone(self);
        let token = session_token.to_string();
        let handle = tokio::spawn(async move {
            if let Some(runtime) = runtime {
                runtime.ts_unsubscribe().await;
            }
            channel.release_ts_holder(&token, true).await;
        });
        let _ = handle.await;
    }

    /// Subscribes the remuxer on the joined runtime, retrying on
    /// the replacement when a boundary handoff retired it. The
    /// subscribe runs without the handoff gate: holding the gate
    /// across it blocks every other watch and boundary for the
    /// whole subscribe, and a subscribe parked on a retired
    /// runtime strands the handoff behind it. A successful
    /// subscribe instead verifies under the gate that its runtime
    /// is still current; one that landed on a retired runtime
    /// unsubscribes there and retries on the replacement, like a
    /// subscribe that saw the retired runtime stopped. A
    /// successful subscribe records itself on the guard before
    /// the next await, so a cancel after it drops the remuxer
    /// subscription with the holder.
    pub(super) async fn ts_subscribe_joined(
        self: &Arc<Self>,
        guard: &mut TsJoinGuard,
        joined: Arc<dyn TvRuntime>,
        candidate_id: &str,
        offset_ms: u64,
        session_token: &str,
    ) -> Result<Arc<dyn TvRuntime>, TvWatchError> {
        let mut target = joined;
        let mut attempts = 0;
        loop {
            match target.ts_subscribe(candidate_id, offset_ms).await {
                Ok(()) => {
                    // Record the counted subscription on the guard
                    // before the next await: a cancel while
                    // waiting for the gate must still drop it via
                    // the guard instead of leaking the count.
                    guard.subscribed = true;
                    guard.runtime = Some(Arc::clone(&target));
                    #[cfg(test)]
                    {
                        let gate = self.inner.lock().await.ts_validation_gate.clone();
                        if let Some(gate) = gate {
                            gate.pass_once().await;
                        }
                    }
                    let (current, stopped_now) = {
                        let _gate = self.handoff_gate.lock().await;
                        let inner = self.inner.lock().await;
                        (inner.runtime.clone(), inner.stopped)
                    };
                    if stopped_now {
                        self.release_failed_ts_join(guard, session_token).await;
                        return Err(TvWatchError::UnknownChannel);
                    }
                    match current {
                        Some(current) if Arc::ptr_eq(&current, &target) => {
                            guard.subscribed = true;
                            guard.runtime = Some(Arc::clone(&target));
                            return Ok(target);
                        }
                        Some(current) => {
                            if attempts >= 3 {
                                self.release_failed_ts_join(guard, session_token).await;
                                return Err(TvWatchError::Unavailable(
                                    "tv pipeline boundary handoff in progress".to_string(),
                                ));
                            }
                            target.ts_unsubscribe().await;
                            // The retired subscription is dropped;
                            // clear its record before the next await
                            // so a cancel during the retry cannot
                            // unsubscribe the old runtime again.
                            guard.subscribed = false;
                            guard.runtime = None;
                            attempts += 1;
                            target = current;
                        }
                        None => {
                            self.release_failed_ts_join(guard, session_token).await;
                            return Err(TvWatchError::UnknownChannel);
                        }
                    }
                }
                Err(SupervisorError::Stopped) if attempts < 3 => {
                    attempts += 1;
                    let (current, stopped_now) = {
                        let inner = self.inner.lock().await;
                        (inner.runtime.clone(), inner.stopped)
                    };
                    if stopped_now {
                        self.release_failed_ts_join(guard, session_token).await;
                        return Err(TvWatchError::UnknownChannel);
                    }
                    match current {
                        Some(current) if !Arc::ptr_eq(&current, &target) => {
                            target = current;
                        }
                        _ => {
                            self.release_failed_ts_join(guard, session_token).await;
                            return Err(TvWatchError::UnknownChannel);
                        }
                    }
                }
                Err(error) => {
                    let error = watch_error(error);
                    self.release_failed_ts_join(guard, session_token).await;
                    return Err(error);
                }
            }
        }
    }

    /// Opens one TS viewer on the channel over an already resolved
    /// catalog: ensures the runtime, joins the viewer to the
    /// encoder supervisor (the encoder stays up while TS viewers
    /// exist), subscribes to the remuxer supervisor, and joins the
    /// fan-out with the TS lead. A remuxer failure after a fresh
    /// viewer join leaves the viewer again at once.
    #[allow(clippy::too_many_lines)]
    pub(super) async fn watch_ts_on_entries(
        self: &Arc<Self>,
        facts: &TvWatchFacts<'_>,
    ) -> Result<TvTsListener, TvWatchError> {
        self.prune_viewers(facts.viewer_ttl).await;
        let (runtime, candidate_id, offset_ms, start_utc_ms) = self.ensure_runtime(facts).await?;
        let (inserted, joined) = self
            .join_viewer(&runtime, facts.session_token, &candidate_id, offset_ms, start_utc_ms, facts.viewer_ttl, true)
            .await?;

        #[cfg(test)]
        {
            let gate = self.inner.lock().await.ts_join_gate.clone();
            if let Some(gate) = gate {
                gate.pass_once().await;
            }
        }

        // Register the TS holder before subscribing to the remuxer,
        // merging the inserted flag across concurrent streams of
        // one session, so an HLS join during the subscribe sees the
        // holder and the last drop releases the right owner. An HLS
        // join landing between the TS join and this registration
        // marked the viewer entry, so the stale inserted flag does
        // not claim ownership of a live HLS viewer here. The
        // pending count keeps this startup's encoder subscription
        // past the viewer TTL until it transfers to the listener.
        let stopped = {
            let mut inner = self.inner.lock().await;
            if let Some(viewer) = inner.viewers.get_mut(facts.session_token) {
                viewer.pending_ts = viewer.pending_ts.saturating_add(1);
            }
            if inner.stopped {
                true
            } else {
                let hls_joined = inner.viewers.get(facts.session_token).is_some_and(|viewer| viewer.hls_joined);
                let owns_viewer = inserted && !hls_joined;
                match inner.ts_holders.get_mut(facts.session_token) {
                    Some((holders, inserted_viewer)) => {
                        *holders += 1;
                        *inserted_viewer |= owns_viewer;
                    }
                    None => {
                        inner.ts_holders.insert(facts.session_token.to_string(), (1, owns_viewer));
                    }
                }
                false
            }
        };
        if stopped {
            // Detached like the failed-join release: a cancel
            // during the holder release must not strand the count
            // this registration just added.
            let channel = Arc::clone(self);
            let token = facts.session_token.to_string();
            let handle = tokio::spawn(async move {
                channel.release_ts_holder(&token, true).await;
            });
            let _ = handle.await;
            return Err(TvWatchError::UnknownChannel);
        }
        let mut guard = TsJoinGuard {
            channel: Arc::downgrade(self),
            runtime: None,
            session_token: facts.session_token.to_string(),
            subscribed: false,
            armed: true,
            handle: tokio::runtime::Handle::try_current().ok(),
        };
        let mut target =
            self.ts_subscribe_joined(&mut guard, joined, &candidate_id, offset_ms, facts.session_token).await?;
        // Transfer the subscription to the listener: the pending
        // count drops and the idle clock restarts, so the TTL timer
        // only expires a listener that stays silent from here on.
        #[cfg(test)]
        {
            let gate = self.inner.lock().await.ts_transfer_gate.clone();
            if let Some(gate) = gate {
                gate.pass_once().await;
            }
        }
        // Attach the fan-out reader under the handoff gate with
        // the runtime identity rechecked in the same step: a
        // boundary swap between the subscribe validation and the
        // attach must not hand back a reader of the retired
        // runtime. A changed runtime releases the old
        // subscription and retries the subscribe on the
        // replacement (remuxer startup stays outside the gate).
        let mut attach_attempts = 0u32;
        let reader = loop {
            let (attached, current, _stopped_now) = {
                let _gate = self.handoff_gate.lock().await;
                let mut inner = self.inner.lock().await;
                if inner.stopped {
                    (None, None, true)
                } else if inner.runtime.as_ref().is_some_and(|current| Arc::ptr_eq(current, &target)) {
                    if let Some(viewer) = inner.viewers.get_mut(facts.session_token) {
                        viewer.pending_ts = viewer.pending_ts.saturating_sub(1);
                        viewer.last_seen = tokio::time::Instant::now();
                    }
                    (Some(target.ts_fanout().subscribe(tuliprox_channels::TS_LEAD_CHUNKS)), None, false)
                } else {
                    (None, inner.runtime.clone(), false)
                }
            };
            if let Some(reader) = attached {
                break reader;
            }
            let Some(current) = current else {
                self.release_failed_ts_join(&mut guard, facts.session_token).await;
                return Err(TvWatchError::UnknownChannel);
            };
            if attach_attempts >= 3 {
                self.release_failed_ts_join(&mut guard, facts.session_token).await;
                return Err(TvWatchError::Unavailable("tv pipeline boundary handoff in progress".to_string()));
            }
            target.ts_unsubscribe().await;
            // Clear the retired record before the retry subscribe:
            // a cancel there must not unsubscribe it a second time.
            guard.subscribed = false;
            guard.runtime = None;
            attach_attempts += 1;
            target =
                self.ts_subscribe_joined(&mut guard, current, &candidate_id, offset_ms, facts.session_token).await?;
        };
        guard.armed = false;
        Ok(TvTsListener {
            reader,
            guard: TvTsGuard {
                channel: Arc::downgrade(self),
                runtime: target,
                session_token: facts.session_token.to_string(),
                session_owner: None,
                handle: tokio::runtime::Handle::try_current().ok(),
            },
            last_session_touch: tokio::time::Instant::now(),
        })
    }

    pub(super) async fn wait_and_read_preview_playlist(
        self: &Arc<Self>,
        facts: &TvWatchFacts<'_>,
        segment_base_url: &str,
        preview_token: &str,
    ) -> Result<String, TvWatchError> {
        let (run_id, text) = self.watch_raw_playlist(facts).await?;
        Ok(rewrite_preview_playlist(&text, run_id, segment_base_url, preview_token))
    }
}
