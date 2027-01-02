use super::{
    channel::TvChannel, playout::TvScheduleFacts, runtime::TvRuntime, watch_error, TvWatchError, IDLE_RELEASE_AFTER,
};
use crate::api::model::AppState;
use bytes::Bytes;
use shared::model::TvIdle;
use std::{sync::Arc, time::Duration};
use tuliprox_channels::{
    supervisor::{SupervisorError, SupervisorRuntimeState},
    FanoutReader,
};

/// Releases one TS stream on drop: the remuxer subscription ends
/// at once, and the shared encoder viewer leaves when the last TS
/// holder of an inserted session closes.
pub struct TvTsGuard {
    pub(super) channel: std::sync::Weak<TvChannel>,
    pub(super) runtime: Arc<dyn TvRuntime>,
    pub(super) session_token: String,
    pub(super) session_owner:
        Option<(Arc<AppState>, String, std::net::SocketAddr, Option<tuliprox_session::SessionIdentity>)>,
    /// Runtime captured at creation, so the release still runs when the
    /// listener drops on a plain thread outside any runtime.
    pub(super) handle: Option<tokio::runtime::Handle>,
}

impl Drop for TvTsGuard {
    fn drop(&mut self) {
        let channel = self.channel.clone();
        let runtime = Arc::clone(&self.runtime);
        let session_token = self.session_token.clone();
        let session_owner = self.session_owner.take();
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(async move {
                runtime.ts_unsubscribe().await;
                let should_terminate = match channel.upgrade() {
                    Some(channel) => channel.release_ts_holder(&session_token, false).await,
                    None => true,
                };
                if should_terminate {
                    if let Some((state, username, _addr, Some(identity))) = session_owner {
                        state.active_users.terminate_session_if_identity(&username, &session_token, identity).await;
                    }
                }
            });
        }
    }
}

/// Releases a viewer subscription that was counted but whose join
/// future was cancelled before the viewer entry landed. Disarmed
/// under the inner lock the moment the entry is inserted.
pub(super) struct JoinGuard {
    pub(super) channel: std::sync::Weak<TvChannel>,
    pub(super) runtime: Arc<dyn TvRuntime>,
    pub(super) armed: bool,
    pub(super) handle: Option<tokio::runtime::Handle>,
}

impl Drop for JoinGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let channel = self.channel.clone();
        let runtime = Arc::clone(&self.runtime);
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(async move {
                if let Some(channel) = channel.upgrade() {
                    let inner = channel.inner.lock().await;
                    let target = inner.runtime.clone().unwrap_or(runtime);
                    target.unsubscribe().await;
                }
            });
        }
    }
}

/// Releases a viewer this request inserted when the request is
/// cancelled before its playlist answers. The explicit timeout
/// branches leave the viewer themselves and disarm the guard, so
/// the release stays exactly once. A viewer that already stood
/// is never armed.
pub(super) struct FreshViewerGuard {
    pub(super) channel: std::sync::Weak<TvChannel>,
    pub(super) session_token: String,
    pub(super) armed: bool,
    pub(super) handle: Option<tokio::runtime::Handle>,
}

impl Drop for FreshViewerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let channel = self.channel.clone();
        let session_token = self.session_token.clone();
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(async move {
                if let Some(channel) = channel.upgrade() {
                    channel.leave_viewer(&session_token).await;
                }
            });
        }
    }
}

/// Releases the TS holder placeholder when a TS watch future is
/// cancelled before its listener exists. `subscribed` flips in the
/// same synchronous step that observes the successful subscribe,
/// before the next await, so a cancel after that point also drops
/// the remuxer subscription the subscribe counted.
pub(super) struct TsJoinGuard {
    pub(super) channel: std::sync::Weak<TvChannel>,
    pub(super) runtime: Option<Arc<dyn TvRuntime>>,
    pub(super) session_token: String,
    pub(super) subscribed: bool,
    pub(super) armed: bool,
    pub(super) handle: Option<tokio::runtime::Handle>,
}

impl Drop for TsJoinGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let channel = self.channel.clone();
        let runtime = self.runtime.clone();
        let session_token = self.session_token.clone();
        let subscribed = self.subscribed;
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(async move {
                if subscribed {
                    if let Some(runtime) = runtime {
                        runtime.ts_unsubscribe().await;
                    }
                }
                if let Some(channel) = channel.upgrade() {
                    channel.release_ts_holder(&session_token, true).await;
                }
            });
        }
    }
}

/// One opened TS stream: the fan-out reader and its release guard.
pub struct TvTsListener {
    pub reader: FanoutReader<Bytes>,
    pub(super) guard: TvTsGuard,
    pub(super) last_session_touch: tokio::time::Instant,
}

impl TvTsListener {
    /// Binds the counted user session (with its incarnation identity)
    /// so long TS playback keeps it alive, an evicted session ends
    /// the stream, and disconnect releases only that incarnation.
    pub async fn set_session_owner(&mut self, state: Arc<AppState>, username: String, addr: std::net::SocketAddr) {
        let identity = state.active_users.session_identity(&username, &self.guard.session_token).await;
        self.guard.session_owner = Some((state, username, addr, identity));
    }

    /// Refreshes the viewer last-seen time and reports whether the
    /// bound user session is still the live incarnation. The stream
    /// body calls this per chunk so a long TS play never reaches
    /// idle expiry, and stops at once when the session was evicted,
    /// kicked, or replaced under the same token.
    pub async fn touch(&mut self) -> bool {
        if let Some(channel) = self.guard.channel.upgrade() {
            channel.touch_viewer(&self.guard.session_token).await;
        }
        let owner = self.guard.session_owner.clone();
        if let Some((state, username, addr, identity)) = owner {
            let Some(expected) = identity else {
                return false;
            };
            if !state.active_users.playback_session_is_current(&username, &self.guard.session_token, expected).await {
                return false;
            }
            if self.last_session_touch.elapsed() >= Duration::from_secs(2) {
                let alive = state
                    .active_users
                    .get_and_update_user_session(&username, &self.guard.session_token)
                    .await
                    .is_some_and(|session| session.permission != shared::model::UserConnectionPermission::Exhausted);
                if !alive {
                    return false;
                }
                state.connection_manager.touch_http_activity(&username, &self.guard.session_token, &addr).await;
                self.last_session_touch = tokio::time::Instant::now();
            }
        }
        true
    }
}

/// One joined viewer session. `hls_joined` records on the entry
/// itself that a non-TS join used it, so a TS holder registering
/// after an HLS join cannot claim ownership of the entry and
/// evict the live HLS viewer when its stream closes.
pub(super) struct TvViewer {
    pub(super) last_seen: tokio::time::Instant,
    pub(super) hls_joined: bool,
    /// TS joins of this session still in startup. While one runs,
    /// the pending join owns the encoder subscription, so neither
    /// the idle timer nor a prune expires the viewer under it.
    pub(super) pending_ts: u32,
}

impl TvChannel {
    pub async fn viewer_count(&self) -> usize { self.inner.lock().await.viewers.len() }

    /// Releases the playout, the schedule facts and the runtime of
    /// a channel nobody used for a while. The next request loads
    /// the playout from disk like after a restart, which also
    /// resolves the schedule facts again. A playout that is not on
    /// disk stays, and so does everything of a `KeepRunning`
    /// channel. The runtime goes with the playout it reads from.
    pub(super) async fn release_idle(&self) {
        // A held gate is a watch or a handoff in progress.
        let Ok(_gate) = self.handoff_gate.try_lock() else { return };
        let runtime = {
            let mut inner = self.inner.lock().await;
            // The idle time starts when the last viewer is gone.
            if !inner.viewers.is_empty() || !inner.ts_holders.is_empty() {
                inner.last_used = tokio::time::Instant::now();
                return;
            }
            if inner.last_used.elapsed() < IDLE_RELEASE_AFTER
                || inner.stopped
                || inner.storage_dir.is_empty()
                || inner.channel.idle == TvIdle::KeepRunning
            {
                return;
            }
            if inner
                .playout
                .as_ref()
                .is_some_and(|playout| playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty())
            {
                return;
            }
            if let Some(runtime) = inner.runtime.as_ref() {
                let state = runtime.status().await.state;
                if !matches!(state, SupervisorRuntimeState::Idle | SupervisorRuntimeState::Error) {
                    return;
                }
            }
            inner.playout = None;
            *inner.shared_videos.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::default();
            *inner.shared_schedule.write().unwrap_or_else(std::sync::PoisonError::into_inner) =
                TvScheduleFacts::default();
            inner.runtime_generation = inner.runtime_generation.saturating_add(1);
            inner.runtime.take()
        };
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
    }

    /// Drops every viewer idle longer than `ttl` and unsubscribes
    /// it from the current runtime.
    pub(super) async fn prune_viewers(&self, ttl: Duration) {
        // Unsubscribe under the inner lock: a boundary handoff takes
        // the same lock before sampling, so its sample always sees
        // the counts after these unsubscribes landed.
        let mut inner = self.inner.lock().await;
        let expired: Vec<String> = inner
            .viewers
            .iter()
            .filter(|(token, viewer)| {
                viewer.pending_ts == 0 && !inner.ts_holders.contains_key(*token) && viewer.last_seen.elapsed() >= ttl
            })
            .map(|(token, _)| token.clone())
            .collect();
        for token in &expired {
            inner.viewers.remove(token);
            if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(token) {
                *inserted_viewer = false;
            }
        }
        if let Some(runtime) = inner.runtime.clone() {
            for _ in expired {
                runtime.unsubscribe().await;
            }
        }
    }

    /// Refreshes one viewer last-seen time without subscribing:
    /// segment fetches of a known viewer land here.
    pub async fn touch_viewer(&self, session_token: &str) {
        let mut inner = self.inner.lock().await;
        if let Some(viewer) = inner.viewers.get_mut(session_token) {
            viewer.last_seen = tokio::time::Instant::now();
        }
    }

    /// Expiry outcome of one viewer timer wakeup.
    pub(super) async fn expire_viewer(&self, session_token: &str, ttl: Duration) -> Option<Duration> {
        let mut inner = self.inner.lock().await;
        if inner.stopped {
            return None;
        }
        let (last_seen, pending_ts) =
            inner.viewers.get(session_token).map(|viewer| (viewer.last_seen, viewer.pending_ts))?;
        if pending_ts > 0 {
            // A TS join still in startup owns the subscription:
            // wake again after the TTL instead of expiring under it.
            return Some(ttl);
        }
        if inner.ts_holders.contains_key(session_token) {
            // An open TS response owns the viewer until it drops:
            // wake again after the TTL instead of expiring under it.
            return Some(ttl);
        }
        let elapsed = last_seen.elapsed();
        if elapsed >= ttl {
            inner.viewers.remove(session_token);
            if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                *inserted_viewer = false;
            }
            if let Some(runtime) = inner.runtime.clone() {
                runtime.unsubscribe().await;
            }
            None
        } else {
            Some(ttl.checked_sub(elapsed).unwrap_or(Duration::ZERO))
        }
    }

    /// Joins one viewer session to the supervisor. A session that
    /// already joined only refreshes its last-seen time, so the
    /// subscriber count follows active viewer sessions exactly.
    /// Subscribes on `runtime`, or on its replacement when a
    /// boundary handoff retired it before the subscribe ran: the
    /// handoff samples the viewer count once, so a late subscribe
    /// must land on the runtime that carries the count forward.
    pub(super) async fn subscribe_current(
        &self,
        runtime: &Arc<dyn TvRuntime>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<Arc<dyn TvRuntime>, TvWatchError> {
        let mut target = Arc::clone(runtime);
        for _ in 0..3 {
            // The handoff gate keeps a boundary swap out of the
            // subscribe: the swap samples subscribers only between
            // whole subscribes, never in the middle of one.
            let result = {
                let _gate = self.handoff_gate.lock().await;
                target.subscribe_at(candidate_id, offset_ms, start_utc_ms).await
            };
            match result {
                Ok(()) => return Ok(target),
                Err(SupervisorError::Stopped) => {
                    let inner = self.inner.lock().await;
                    if inner.stopped {
                        return Err(TvWatchError::UnknownChannel);
                    }
                    match inner.runtime.as_ref() {
                        Some(current) if !Arc::ptr_eq(current, &target) => target = Arc::clone(current),
                        _ => return Err(TvWatchError::UnknownChannel),
                    }
                }
                Err(err) => return Err(watch_error(err)),
            }
        }
        Err(TvWatchError::Unavailable("tv pipeline boundary handoff in progress".to_string()))
    }

    /// Restarts the pipeline of a viewer session that already
    /// joined, when it died meanwhile. The restart runs under the
    /// handoff gate with the subscribe retry shape: a boundary
    /// swap in flight finishes its old stop before this start, and
    /// a runtime retired meanwhile retries on its replacement.
    pub(super) async fn restart_existing_viewer(
        &self,
        existing: Arc<dyn TvRuntime>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<Arc<dyn TvRuntime>, TvWatchError> {
        let mut target = existing;
        for _ in 0..3 {
            let result = {
                let _gate = self.handoff_gate.lock().await;
                let (current, stopped) = {
                    let inner = self.inner.lock().await;
                    (inner.runtime.clone(), inner.stopped)
                };
                if stopped {
                    return Err(TvWatchError::UnknownChannel);
                }
                let current = current.unwrap_or_else(|| Arc::clone(&target));
                let status = current.status().await;
                if matches!(status.state, SupervisorRuntimeState::Idle | SupervisorRuntimeState::Error) {
                    match current.start_boundary_at(candidate_id, offset_ms, start_utc_ms).await {
                        Ok(()) => Ok(Arc::clone(&current)),
                        Err(err) => Err(err),
                    }
                } else {
                    Ok(current)
                }
            };
            match result {
                Ok(current) => return Ok(current),
                Err(SupervisorError::Stopped) => {
                    let inner = self.inner.lock().await;
                    if inner.stopped {
                        return Err(TvWatchError::UnknownChannel);
                    }
                    match inner.runtime.as_ref() {
                        Some(current) if !Arc::ptr_eq(current, &target) => target = Arc::clone(current),
                        _ => return Err(TvWatchError::UnknownChannel),
                    }
                }
                Err(err) => return Err(watch_error(err)),
            }
        }
        Err(TvWatchError::Unavailable("tv pipeline boundary handoff in progress".to_string()))
    }

    /// Joins one viewer session and returns whether this call
    /// inserted the viewer entry plus the runtime the viewer landed
    /// on. A session that already joined only refreshes its
    /// last-seen time; when its pipeline died meanwhile, the poll
    /// restarts it (respecting supervisor backoff) instead of
    /// stranding the connected viewer on a dead origin.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn join_viewer(
        self: &Arc<Self>,
        runtime: &Arc<dyn TvRuntime>,
        session_token: &str,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
        ttl: Duration,
        is_ts: bool,
    ) -> Result<(bool, Arc<dyn TvRuntime>), TvWatchError> {
        let existing = {
            let mut inner = self.inner.lock().await;
            if let Some(viewer) = inner.viewers.get_mut(session_token) {
                viewer.last_seen = tokio::time::Instant::now();
                if !is_ts {
                    viewer.hls_joined = true;
                    if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                        *inserted_viewer = false;
                    }
                }
                if inner.stopped {
                    return Err(TvWatchError::UnknownChannel);
                }
                inner.runtime.clone()
            } else {
                None
            }
        };
        if let Some(existing_runtime) = existing {
            let current = self.restart_existing_viewer(existing_runtime, candidate_id, offset_ms, start_utc_ms).await?;
            return Ok((false, current));
        }
        {
            let inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
        }
        let joined = self.subscribe_current(runtime, candidate_id, offset_ms, start_utc_ms).await?;
        let mut guard = JoinGuard {
            channel: Arc::downgrade(self),
            runtime: Arc::clone(&joined),
            armed: true,
            handle: tokio::runtime::Handle::try_current().ok(),
        };
        let already_joined = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                let target = inner.runtime.clone().unwrap_or_else(|| Arc::clone(&joined));
                target.unsubscribe().await;
                guard.armed = false;
                return Err(TvWatchError::UnknownChannel);
            }
            if inner.viewers.contains_key(session_token) {
                if let Some(viewer) = inner.viewers.get_mut(session_token) {
                    viewer.last_seen = tokio::time::Instant::now();
                    if !is_ts {
                        viewer.hls_joined = true;
                    }
                }
                if !is_ts {
                    if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                        *inserted_viewer = false;
                    }
                }
                // Unsubscribe under the lock on the current runtime:
                // a handoff may have seeded this subscribe onto the
                // replacement, and the seeded count must drop here.
                let target = inner.runtime.clone().unwrap_or_else(|| Arc::clone(&joined));
                target.unsubscribe().await;
                guard.armed = false;
                return Ok((false, target));
            }
            inner.viewers.insert(
                session_token.to_string(),
                TvViewer { last_seen: tokio::time::Instant::now(), hls_joined: !is_ts, pending_ts: 0 },
            );
            if !is_ts {
                if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                    *inserted_viewer = false;
                }
            }
            guard.armed = false;
            false
        };
        debug_assert!(!already_joined);
        // The expiry timer drops the subscription when the viewer
        // stays silent past the HLS session idle timeout.
        let channel = Arc::downgrade(self);
        let token = session_token.to_string();
        tokio::spawn(async move {
            let mut remaining = ttl;
            loop {
                tokio::time::sleep(remaining).await;
                let Some(channel) = channel.upgrade() else { return };
                match channel.expire_viewer(&token, ttl).await {
                    Some(next) => remaining = next,
                    None => return,
                }
            }
        });
        Ok((true, joined))
    }

    /// Removes one viewer entry and unsubscribes it from the
    /// encoder supervisor. A missing entry unsubscribes nothing,
    /// so release stays exactly once across drop and expiry.
    pub(super) async fn leave_viewer(&self, session_token: &str) {
        // Unsubscribe under the inner lock, like prune and expiry,
        // so a concurrent handoff sample never seeds a ghost count.
        // An open TS holder owns the entry now: its own release
        // removes it, so an HLS-side leave must not evict it. The
        // leave still transfers ownership to the holder, so the
        // last TS release removes the entry instead of stranding
        // it until the TTL expiry.
        let mut inner = self.inner.lock().await;
        if inner.ts_holders.contains_key(session_token) {
            if let Some(viewer) = inner.viewers.get_mut(session_token) {
                viewer.hls_joined = false;
            }
            if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                *inserted_viewer = true;
            }
            return;
        }
        if inner.viewers.remove(session_token).is_some() {
            if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                *inserted_viewer = false;
            }
            if let Some(runtime) = inner.runtime.clone() {
                runtime.unsubscribe().await;
            }
        }
    }

    /// Drops one TS stream holder of a session. The viewer entry
    /// leaves only when the last holder of a session that inserted
    /// it closes; returns true when the session itself ended. A
    /// startup release (`startup`) also hands the pending-join
    /// count back; a listener drop passes false because the count
    /// transferred to the listener at startup completion.
    ///
    /// The ownership check and the viewer removal commit in one
    /// lock section: an HLS join landing after the count decision
    /// re-reads here as `hls_joined` and keeps its viewer entry
    /// and subscription instead of losing them to this release.
    pub(super) async fn release_ts_holder(&self, session_token: &str, startup: bool) -> bool {
        {
            let mut inner = self.inner.lock().await;
            if startup {
                if let Some(viewer) = inner.viewers.get_mut(session_token) {
                    viewer.pending_ts = viewer.pending_ts.saturating_sub(1);
                }
            }
            if let Some((holders, _)) = inner.ts_holders.get_mut(session_token) {
                if *holders > 1 {
                    *holders -= 1;
                    return inner.stopped;
                }
            }
        }
        #[cfg(test)]
        {
            let gate = self.inner.lock().await.ts_release_gate.clone();
            if let Some(gate) = gate {
                gate.pass_once().await;
            }
        }
        let mut inner = self.inner.lock().await;
        let stopped = inner.stopped;
        let Some((holders, inserted_viewer)) = inner.ts_holders.get(session_token).copied() else {
            return stopped;
        };
        if holders != 1 {
            // A new holder registered in the gap: account this
            // release against the count and keep the entry.
            if let Some((count, _)) = inner.ts_holders.get_mut(session_token) {
                *count -= 1;
            }
            return stopped;
        }
        inner.ts_holders.remove(session_token);
        let should_leave = inserted_viewer && inner.viewers.get(session_token).is_none_or(|viewer| !viewer.hls_joined);
        if should_leave && inner.viewers.remove(session_token).is_some() {
            if let Some(runtime) = inner.runtime.clone() {
                runtime.unsubscribe().await;
            }
        }
        should_leave || stopped
    }
}
