use super::{ActiveUserManager, PendingProviderReason, PlaybackLifecycle, PromotionAction, UserConnectionData};
use crate::{active_provider_manager::ConnectionKind, EventManager};
use log::{debug, info, log_enabled};
use shared::{
    model::{ActiveUserConnectionChange, EventMessage, StreamInfo, StreamTechnicalInfo},
    utils::sanitize_sensitive_info,
};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tuliprox_core::utils::debug_if_enabled;

/// Locks viewer rows before an origin publication, so publication and its UI events have no cancellation gap.
pub struct SharedStreamProviderProjection<'a> {
    connections: super::UserConnectionsWriteGuard<'a>,
    events: &'a EventManager,
    shared_stream_id: u64,
}

impl SharedStreamProviderProjection<'_> {
    /// Changes only display metadata and publishes each full changed row while updates are ordered by the lock.
    pub fn update_provider(&mut self, provider: &Arc<str>) -> usize {
        let mut changed = 0;
        for data in self.connections.by_key.values_mut() {
            for stream in &mut data.streams {
                if stream.channel.shared
                    && stream.channel.shared_stream_id == Some(self.shared_stream_id)
                    && stream.provider != *provider
                {
                    stream.provider.clone_from(provider);
                    self.events
                        .send_event(EventMessage::ActiveUser(ActiveUserConnectionChange::Updated(stream.clone())));
                    changed += 1;
                }
            }
        }
        changed
    }
}

pub(super) struct DivergenceEntry {
    pub(super) last_logged: Instant,
    pub(super) count_since_last_log: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) enum DivergenceKind {
    CountedSessionWithoutStream,
    StreamWithoutCountedSession,
    ConnectionCountMismatch { legacy: u32, counted: u32 },
}

pub(super) fn divergence_key(username: &str, kind: &DivergenceKind) -> String {
    match kind {
        DivergenceKind::CountedSessionWithoutStream => format!("{username}:CountedSessionWithoutStream"),
        DivergenceKind::StreamWithoutCountedSession => format!("{username}:StreamWithoutCountedSession"),
        DivergenceKind::ConnectionCountMismatch { legacy, counted } => {
            format!("{username}:ConnectionCountMismatch:{legacy}+{counted}")
        }
    }
}

pub(crate) struct DivergenceSnapshot {
    pub(crate) username: String,
    pub(crate) connections: u32,
    pub(crate) counted_sessions: usize,
    pub(crate) streams_count: usize,
    pub(crate) kinds: Vec<DivergenceKind>,
}

impl ActiveUserManager {
    /// Acquire before the HLS session write lock; do not call other manager methods while this guard is held.
    pub async fn lock_shared_stream_provider_projection(
        &self,
        shared_stream_id: u64,
    ) -> SharedStreamProviderProjection<'_> {
        SharedStreamProviderProjection {
            connections: self.write_connections().await,
            events: &self.event_manager,
            shared_stream_id,
        }
    }

    pub(super) fn custom_stream_technical_info() -> StreamTechnicalInfo {
        StreamTechnicalInfo {
            container: String::from("mpegts"),
            resolution: String::new(),
            fps: String::from("30"),
            video_codec: String::from("H.264"),
            audio_codec: String::from("AAC"),
            audio_channels: String::from("Stereo"),
        }
    }

    /// The bus this manager publishes on.
    ///
    /// Exposed so the admission path can report a refusal without
    /// `AdmissionCtx` growing a second handle to the same manager.
    #[must_use]
    pub fn events(&self) -> &Arc<EventManager> { &self.event_manager }

    /// Cumulative count of admission requests quietly suppressed by the recent-eviction
    /// reentry guard. A diagnostic counter, not a failure metric.
    pub fn reentry_suppressed_total(&self) -> u64 { self.reentry_suppressed_total.load(Ordering::Relaxed) }

    /// Records one suppressed reentry retry.
    pub fn record_reentry_suppressed(&self) { self.reentry_suppressed_total.fetch_add(1, Ordering::Relaxed); }

    /// Collect a snapshot of all currently active streams for shutdown history recording.
    pub async fn get_all_active_streams(&self) -> Vec<shared::model::StreamInfo> {
        let connections = self.connections.read().await;
        connections
            .by_key
            .values()
            .flat_map(|data| data.streams.iter().filter(|stream| !stream.preserved).cloned())
            .collect()
    }

    /// Collect active session virtual ids for a user.
    pub async fn active_session_vids(&self, username: &str) -> Vec<u32> {
        let connections = self.connections.read().await;
        let Some(data) = connections.by_key.get(username) else {
            return Vec::new();
        };
        if data.sessions.is_empty() {
            data.streams.iter().filter(|s| !s.preserved).map(|s| s.channel.virtual_id).collect()
        } else {
            data.sessions.iter().map(|s| s.virtual_id).collect()
        }
    }

    /// Tokens of the user's sessions that begin with `prefix`. HLS keeps a session while no stream is open.
    pub async fn session_tokens_with_prefix(&self, username: &str, prefix: &str) -> Vec<String> {
        let connections = self.connections.read().await;
        connections.by_key.get(username).map_or_else(Vec::new, |data| {
            data.sessions.iter().filter(|s| s.token.starts_with(prefix)).map(|s| s.token.to_string()).collect()
        })
    }

    /// Read bound member input name for a user session if any.
    pub async fn bound_member_input(&self, username: &str) -> Option<Arc<str>> {
        let connections = self.connections.read().await;
        let data = connections.by_key.get(username)?;
        data.sessions.iter().find_map(|s| s.member_binding.as_ref().map(|b| Arc::clone(&b.input_name)))
    }

    /// Providers of the user's active streams.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn stream_providers(&self, username: &str) -> Vec<Arc<str>> {
        let connections = self.connections.read().await;
        connections.by_key.get(username).map_or_else(Vec::new, |data| {
            data.streams.iter().filter(|s| !s.preserved).map(|s| Arc::clone(&s.provider)).collect()
        })
    }

    /// Provider of the session bound to a failover group member.
    pub async fn bound_member_session_provider(&self, username: &str) -> Option<Arc<str>> {
        let connections = self.connections.read().await;
        let data = connections.by_key.get(username)?;
        data.sessions.iter().find(|s| s.member_binding.is_some()).map(|s| Arc::clone(&s.provider))
    }

    pub(super) async fn log_active_user(&self) {
        let is_log_user_enabled = self.is_log_user_enabled();
        let (user_count, user_connection_count) = { self.active_users_and_connections().await };
        self.event_manager.send_event(EventMessage::ActiveUser(ActiveUserConnectionChange::Connections(
            user_count,
            user_connection_count,
        )));
        if !is_log_user_enabled {
            return;
        }
        let last_user_count = self.last_logged_user_count.load(Ordering::Relaxed);
        let last_connection_count = self.last_logged_user_connection_count.load(Ordering::Relaxed);
        if last_user_count != user_count || last_connection_count != user_connection_count {
            self.last_logged_user_count.store(user_count, Ordering::Relaxed);
            self.last_logged_user_connection_count.store(user_connection_count, Ordering::Relaxed);
            info!("Active Users: {user_count}, Active User Connections: {user_connection_count}");
        }
    }

    /// Panel rows removed outside the socket release path must be announced individually;
    /// a bare `Connections` update leaves the row visible in incremental `WebUI` state.
    pub(super) fn emit_removed_streams(&self, removed_streams: &[super::admission::RemovedStreamKey]) {
        for &(addr, uid) in removed_streams {
            self.event_manager
                .send_event(EventMessage::ActiveUser(ActiveUserConnectionChange::DisconnectedStream { addr, uid }));
        }
    }

    /// Re-read an existing playback row and keep the connection lock through its synchronous event send.
    /// A delayed producer must neither restore an older projection nor recreate a removed playback.
    pub(crate) async fn emit_current_stream_update(&self, snapshot: &StreamInfo) {
        let connections = self.connections.read().await;
        let current = connections.by_key.get(&snapshot.username).and_then(|data| {
            data.streams.iter().find(|stream| {
                stream.uid == snapshot.uid
                    && stream.session_token == snapshot.session_token
                    && stream.channel.shared_stream_id == snapshot.channel.shared_stream_id
            })
        });
        if let Some(current) = current {
            self.event_manager
                .send_event(EventMessage::ActiveUser(ActiveUserConnectionChange::Updated(current.clone())));
        }
    }

    pub(super) async fn emit_promotion_update(&self, username: &str, action: PromotionAction) {
        let maybe_stream = {
            let user_connections = self.connections.read().await;
            user_connections.by_key.get(username).and_then(|connection_data| {
                connection_data.streams.iter().find(|stream| stream.uid == action.uid).cloned()
            })
        };
        if let Some(stream_info) = maybe_stream {
            if let Some(provider_manager) = self.provider_manager.get() {
                if stream_info.channel.shared {
                    provider_manager.reclassify_shared_connection(
                        tuliprox_core::model::SharedSubscriberId::from_stream_uid(action.uid),
                        ConnectionKind::Normal,
                        action.new_priority,
                    );
                } else {
                    provider_manager.reclassify_connection_for_owner(
                        &action.addr,
                        stream_info.session_token.as_deref(),
                        ConnectionKind::Normal,
                        action.new_priority,
                    );
                }
            }
            self.emit_current_stream_update(&stream_info).await;
        }
    }

    pub async fn active_users_and_connections(&self) -> (usize, usize) {
        self.gc();
        let user_connections = self.connections.read().await;
        user_connections
            .by_key
            .values()
            .filter_map(|c| {
                let effective = c.connections as usize;
                if effective > 0 {
                    Some(effective)
                } else {
                    None
                }
            })
            .fold((0usize, 0usize), |(user_count, conn_count), effective| (user_count + 1, conn_count + effective))
    }

    pub async fn playback_resource_counts(&self) -> (usize, usize) {
        self.gc();
        let user_connections = self.connections.read().await;
        user_connections.by_key.values().fold((0, 0), |(requests, sessions), connection| {
            (requests + connection.stream_request_claims.len(), sessions + connection.sessions.len())
        })
    }

    pub(super) fn is_log_user_enabled(&self) -> bool { self.log_active_user.load(Ordering::Relaxed) }

    pub async fn active_streams(&self) -> Vec<StreamInfo> {
        self.gc();
        let user_connections = self.connections.read().await;
        let mut streams = Vec::new();
        for connection_data in user_connections.by_key.values() {
            for stream in &connection_data.streams {
                // Keep active_streams free of preserved rows — shared-HLS join detection and
                // connection accounting must not see stale archive segment leases (v3.3.81).
                if !stream.preserved {
                    streams.push(stream.clone());
                }
            }
        }
        streams
    }

    fn is_panel_visible_stream(stream: &StreamInfo) -> bool {
        !stream.preserved || Self::should_preserve_session_stream(stream)
    }

    /// Streams for the `WebUI` / `StatusCheck` snapshot.
    ///
    /// Includes preserved Catchup/HLS/DASH session rows so the panel keeps showing archive
    /// playback between short segment sockets. Do not use this for shared-HLS accounting.
    pub async fn panel_streams(&self) -> Vec<StreamInfo> {
        self.gc();
        let user_connections = self.connections.read().await;
        let mut streams = Vec::new();
        for connection_data in user_connections.by_key.values() {
            for stream in &connection_data.streams {
                if Self::is_panel_visible_stream(stream) {
                    streams.push(stream.clone());
                }
            }
        }
        streams
    }

    /// Active streams belonging to a specific user, including preserved session rows.
    pub async fn user_streams(&self, username: &str) -> Vec<StreamInfo> {
        self.gc();
        let user_connections = self.connections.read().await;
        user_connections.by_key.get(username).map_or_else(Vec::new, |data| {
            data.streams.iter().filter(|stream| Self::is_panel_visible_stream(stream)).cloned().collect()
        })
    }

    /// Tests whether any active, panel-visible stream of a specific user matches `predicate`.
    pub async fn user_has_stream(&self, username: &str, predicate: impl Fn(&StreamInfo) -> bool) -> bool {
        self.gc();
        let user_connections = self.connections.read().await;
        user_connections.by_key.get(username).is_some_and(|data| {
            data.streams.iter().any(|stream| Self::is_panel_visible_stream(stream) && predicate(stream))
        })
    }

    /// Counts active streams belonging to a specific user where `shared_joined_existing == Some(true)`.
    pub async fn user_shared_joins(&self, username: &str) -> u32 {
        self.gc();
        let user_connections = self.connections.read().await;
        user_connections.by_key.get(username).map_or(0, |data| {
            let count = data
                .streams
                .iter()
                .filter(|stream| {
                    Self::is_panel_visible_stream(stream) && stream.channel.shared_joined_existing == Some(true)
                })
                .count();
            u32::try_from(count).unwrap_or(u32::MAX)
        })
    }

    /// Finds a single stream by UID for status / control endpoints without cloning all active streams.
    pub async fn find_panel_stream_by_uid(&self, uid: u32) -> Option<StreamInfo> {
        self.find_panel_stream(|stream| stream.uid == uid).await
    }

    /// Finds a single stream by (addr, `virtual_id`) for status / control endpoints without cloning all active streams.
    pub async fn find_panel_stream_by_addr_and_virtual_id(
        &self,
        addr: &SocketAddr,
        virtual_id: u32,
    ) -> Option<StreamInfo> {
        self.find_panel_stream(|stream| stream.addr == *addr && stream.channel.virtual_id == virtual_id).await
    }

    /// First panel-visible stream (see [`Self::panel_streams`]) that matches `predicate`.
    async fn find_panel_stream(&self, predicate: impl Fn(&StreamInfo) -> bool) -> Option<StreamInfo> {
        self.gc();
        let user_connections = self.connections.read().await;
        user_connections
            .by_key
            .values()
            .flat_map(|connection_data| connection_data.streams.iter())
            .find(|stream| Self::is_panel_visible_stream(stream) && predicate(stream))
            .cloned()
    }

    pub(super) fn log_connection_added(
        username: &str,
        addr: &SocketAddr,
        connection_data: &UserConnectionData,
        tracked_socket_count: usize,
    ) {
        if log::log_enabled!(log::Level::Debug) {
            let active_for_user = connection_data.connections;
            if connection_data.max_connections > 0 && active_for_user > connection_data.max_connections {
                let recent_sockets = connection_data
                    .streams
                    .iter()
                    .rev()
                    .take(3)
                    .map(|stream| stream.addr.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let recent_sockets = if recent_sockets.is_empty() { String::from("n/a") } else { recent_sockets };
                let unique_clients =
                    connection_data.streams.iter().map(|stream| &stream.client_ip).collect::<HashSet<_>>().len();
                debug!(
                    "User {username} exceeded configured max connections ({}/{}). Unique clients: {}, recent sockets [{}]",
                    active_for_user,
                    connection_data.max_connections,
                    unique_clients,
                    recent_sockets
                );
            } else {
                debug_if_enabled!(
                    "Added new connection for {username} at {} (active user connections={active_for_user}, tracked sockets={tracked_socket_count})",
                    sanitize_sensitive_info(&addr.to_string())
                );
            }
        }
    }

    pub(super) fn collect_divergence_snapshot(
        connection_data: &UserConnectionData,
        username: &str,
    ) -> Option<DivergenceSnapshot> {
        // Tests always build the snapshot so lock-ordering fixtures
        // exercise the cache lock even with Debug logging compiled
        // or filtered out; the debug! output stays level-gated.
        (log_enabled!(log::Level::Debug) || cfg!(test))
            .then(|| Self::build_divergence_snapshot(connection_data, username))
    }

    pub(super) fn build_divergence_snapshot(
        connection_data: &UserConnectionData,
        username: &str,
    ) -> DivergenceSnapshot {
        let connections = connection_data.connections;
        let counted_sessions = connection_data.sessions.iter().filter(|s| s.lifecycle.is_counted()).count();
        let streams_count = connection_data.streams.len();
        let mut kinds = Vec::new();

        for session in &connection_data.sessions {
            if !session.lifecycle.is_counted() {
                continue;
            }
            if matches!(session.lifecycle, PlaybackLifecycle::PendingProvider { ref data } if data.reason_code == PendingProviderReason::GraceHold)
            {
                continue;
            }
            let has_active_stream = connection_data
                .streams
                .iter()
                .any(|s| s.session_token.as_deref() == Some(&session.token) && !s.preserved);
            if !has_active_stream {
                kinds.push(DivergenceKind::CountedSessionWithoutStream);
            }
        }

        for stream in &connection_data.streams {
            if stream.preserved {
                continue;
            }
            let Some(token) = stream.session_token.as_deref() else {
                continue;
            };
            let has_counted_session =
                connection_data.sessions.iter().any(|s| s.token == token && s.lifecycle.is_counted());
            if !has_counted_session {
                kinds.push(DivergenceKind::StreamWithoutCountedSession);
            }
        }

        #[allow(clippy::cast_possible_truncation)]
        let counted_sessions_u32 = counted_sessions as u32;
        if connections != counted_sessions_u32 {
            kinds.push(DivergenceKind::ConnectionCountMismatch { legacy: connections, counted: counted_sessions_u32 });
        }

        DivergenceSnapshot { username: username.to_string(), connections, counted_sessions, streams_count, kinds }
    }

    pub(super) async fn log_divergence_snapshot(&self, snapshot: Option<DivergenceSnapshot>) {
        let Some(snapshot) = snapshot else {
            return;
        };
        let cooldown = Duration::from_secs(self.divergence_cooldown_secs);
        for kind in &snapshot.kinds {
            let key = divergence_key(&snapshot.username, kind);
            let should_log = {
                let mut cache = self.divergence_cache.lock().await;
                if let Some(entry) = cache.get_mut(&key) {
                    if entry.last_logged.elapsed() >= cooldown {
                        entry.last_logged = Instant::now();
                        entry.count_since_last_log = 0;
                        true
                    } else {
                        entry.count_since_last_log = entry.count_since_last_log.saturating_add(1);
                        false
                    }
                } else {
                    cache.push(key, DivergenceEntry { last_logged: Instant::now(), count_since_last_log: 0 });
                    true
                }
            };

            if should_log {
                debug!(
                    "ADMISSION DIVERGENCE user={} kind={kind:?} connections={} counted_sessions={} streams={}",
                    snapshot.username, snapshot.connections, snapshot.counted_sessions, snapshot.streams_count,
                );
            }
        }
    }

    pub(super) async fn check_and_log_divergence_for_user(&self, username: &str) {
        let snapshot = {
            let connections = self.connections.read().await;
            let Some(data) = connections.by_key.get(username) else {
                return;
            };
            Self::collect_divergence_snapshot(data, username)
        };
        self.log_divergence_snapshot(snapshot).await;
    }
}
