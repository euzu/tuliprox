use super::{
    admission::RemovedStreamKey, connections::tp_id_in_token, decide_connection_kind,
    observability::DivergenceSnapshot, url_host_key, ActiveUserManager, CreateUserSessionParams, DeferredWakes,
    GraceResolutionFence, PendingProviderReason, PendingProviderState, PendingProviderWakeSource, PlaybackLifecycle,
    PromotionAction, SessionChangeSignal, SessionIdentity, SocketRegistration, UserConnectionData, UserConnections,
    UserSession, ARCHIVE_REOPEN_GRACE_SECS, NEXT_SESSION_INCARNATION,
};
use crate::active_provider_manager::ConnectionKind;
use log::{debug, warn};
use shared::{
    defaults::{default_hls_session_ttl_secs, DASH_EXT, HLS_EXT},
    model::{
        ActiveUserConnectionChange, EventMessage, PlaylistItemType, StreamInfo, StreamMemberInfo,
        UserConnectionPermission,
    },
    utils::{
        current_time_secs, extract_extension_from_url, is_catchup_session_token, sanitize_sensitive_info, strip_port,
    },
};
use std::{
    borrow::Cow,
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::Notify;
use tuliprox_core::{
    model::{Config, Fingerprint},
    utils::debug_if_enabled,
};

pub(super) fn get_adaptive_session_ttl_secs(config: &Config) -> u64 {
    config
        .reverse_proxy
        .as_ref()
        .and_then(|r| r.stream.as_ref())
        .map_or_else(default_hls_session_ttl_secs, |s| s.hls_session_ttl_secs)
}

pub(super) fn stream_history_session_id(ts: u64, uid: u32) -> u64 { (ts << 32) | u64::from(uid) }

pub fn next_session_incarnation() -> u64 { NEXT_SESSION_INCARNATION.fetch_add(1, Ordering::Relaxed) }

/// Effects of a session removal committed under the write lock, published
/// after the lock drops.
#[derive(Default)]
pub(super) struct SessionRemovalPublish {
    pub(super) connection_changed: bool,
    pub(super) removed_streams: Vec<RemovedStreamKey>,
    pub(super) promotions: Vec<PromotionAction>,
    pub(super) divergence: Option<DivergenceSnapshot>,
}

impl Default for SessionChangeSignal {
    fn default() -> Self { Self { notify: Arc::new(Notify::new()), deferred: None, owner: true } }
}

impl Clone for SessionChangeSignal {
    fn clone(&self) -> Self { Self { notify: Arc::clone(&self.notify), deferred: self.deferred.clone(), owner: false } }
}

impl Drop for SessionChangeSignal {
    fn drop(&mut self) {
        if self.owner {
            self.signal();
        }
    }
}

impl std::fmt::Debug for SessionChangeSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionChangeSignal").field("owner", &self.owner).finish_non_exhaustive()
    }
}

/// A detached session with a fresh incarnation, for fixtures and struct-update construction.
/// Sessions in the connection table come from `create_user_session`.
impl Default for UserSession {
    fn default() -> Self {
        Self {
            token: String::new(),
            playback_id: None,
            transition_version: 1,
            virtual_id: 0,
            provider: Arc::from(""),
            stream_url: Arc::from(""),
            provider_session_headers: HashMap::new(),
            provider_session_headers_host: None,
            provider_session_cookies: Arc::default(),
            incarnation: next_session_incarnation(),
            binding_generation: 0,
            change_signal: SessionChangeSignal::default(),
            media_started: Arc::new(AtomicBool::new(false)),
            direct_archive: false,
            archive_reopened_at: None,
            user_agent_stream_index: None,
            addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            client_ip: String::new(),
            socket_bound: false,
            active_addrs: Vec::new(),
            ts: 0,
            started_at: 0,
            permission: UserConnectionPermission::Allowed,
            connection_kind: None,
            lifecycle: PlaybackLifecycle::default(),
            member_binding: None,
            legacy_rebase: None,
            legacy_failover_budget: None,
            member_failed_on_segment: false,
            member_failure_generation: 0,
            legacy_switch_in_flight: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl UserSession {
    pub(super) fn clear_provider_session_cookies(&mut self) {
        if !self.provider_session_cookies.is_empty() {
            self.provider_session_cookies = Arc::default();
        }
    }

    /// Provider session headers that may be sent to `target_url`: only to the origin (scheme,
    /// host and port) that set them, or unconditionally when that origin is unknown.
    pub fn provider_session_headers_for(&self, target_url: &str) -> Option<Cow<'_, HashMap<String, String>>> {
        if !self.provider_session_cookies.is_empty() {
            return self.provider_session_cookies.headers_for(target_url);
        }
        if self.provider_session_headers.is_empty() {
            return None;
        }
        match self.provider_session_headers_host.as_deref() {
            Some(host) => (url_host_key(target_url).as_deref() == Some(host))
                .then_some(Cow::Borrowed(&self.provider_session_headers)),
            None => Some(Cow::Borrowed(&self.provider_session_headers)),
        }
    }
}

impl UserConnectionData {
    pub(super) fn has_session_addr(&self, addr: &SocketAddr) -> bool {
        self.sessions.iter().any(|session| session.addr == *addr || session.active_addrs.contains(addr))
    }
}

pub(super) fn is_stable_session_stream(stream: &StreamInfo) -> bool {
    // Catchup-token Live/.ts segment sockets must preserve too; otherwise archive panel rows
    // hard-remove every HLS chunk and Streams blinks even when frontend soft-preserve is present.
    stream.channel.item_type == PlaylistItemType::Catchup
        || stream.channel.item_type.is_live_adaptive()
        || stream.session_token.as_deref().is_some_and(is_catchup_session_token)
        || matches!(
            extract_extension_from_url(stream.channel.url.as_ref()),
            Some(ext) if ext == HLS_EXT || ext == DASH_EXT
        )
}

pub(super) fn uses_session_reentry_guard(stream: &StreamInfo) -> bool {
    stream.channel.item_type.requires_provider_affinity()
        || matches!(
            extract_extension_from_url(stream.channel.url.as_ref()),
            Some(ext) if ext == HLS_EXT || ext == DASH_EXT
        )
}

pub(super) fn remember_session_addr(session: &mut UserSession, addr: SocketAddr) {
    if session.socket_bound {
        session.active_addrs.clear();
    } else if let Some(position) = session.active_addrs.iter().position(|active_addr| *active_addr == addr) {
        session.active_addrs.remove(position);
    }
    session.active_addrs.push(addr);
    session.addr = addr;
}

pub(super) fn release_session_addr(session: &mut UserSession, addr: &SocketAddr) -> Option<SocketAddr> {
    if let Some(position) = session.active_addrs.iter().position(|active_addr| active_addr == addr) {
        session.active_addrs.remove(position);
    } else if session.addr != *addr {
        return None;
    }

    if session.addr == *addr {
        if let Some(next_addr) = session.active_addrs.last().copied() {
            session.addr = next_addr;
            return Some(next_addr);
        }
    }

    None
}

pub(super) fn clear_session_addr(session: &mut UserSession, addr: &SocketAddr) -> bool {
    let mut changed = false;
    if let Some(position) = session.active_addrs.iter().position(|active_addr| active_addr == addr) {
        session.active_addrs.remove(position);
        changed = true;
    }

    if session.addr == *addr {
        if let Some(next_addr) = session.active_addrs.last().copied() {
            session.addr = next_addr;
        } else {
            session.addr = SocketAddr::from(([0, 0, 0, 0], 0));
        }
        changed = true;
    }

    changed
}

pub(super) struct UserSessionParams<'a> {
    pub(super) change_wakes: &'a Arc<DeferredWakes>,
    pub(super) session_token: &'a str,
    pub(super) playback_id: Option<&'a str>,
    pub(super) virtual_id: u32,
    pub(super) provider: &'a str,
    pub(super) stream_url: &'a str,
    pub(super) addr: &'a SocketAddr,
    pub(super) client_ip: &'a str,
    pub(super) connection_permission: UserConnectionPermission,
    pub(super) connection_kind: Option<ConnectionKind>,
    pub(super) socket_bound: bool,
}

/// How a terminate may remove a pending member binding when
/// the session it names is already gone.
#[derive(Clone, Copy)]
enum PendingBindingFence {
    /// An unfenced terminate owns the token: the binding goes.
    Unconditional,
    /// A fenced terminate without a captured generation
    /// preserves the standing binding: it may belong to a
    /// newer same-token request and expires on its own.
    Preserve,
    /// Only the captured pending generation may go.
    Generation(u64),
    /// No binding stood at capture: only an absent binding
    /// may go (a newer staging is preserved).
    GenerationNone,
}

/// Ends one placeholder session on drop unless ownership passed
/// to the caller with [`PlaceholderCleanupGuard::disarm`]. Arm it
/// synchronously with the identity and transition version a
/// creation call returned, before the next await: a cancelled
/// caller then removes exactly the placeholder it created. The
/// version fence scopes the cleanup to that call: a same-token
/// retry that adopts the placeholder advances only the
/// transition version (identity unchanged), and the retry's
/// session must survive this call's late cleanup.
pub struct PlaceholderCleanupGuard {
    users: Arc<ActiveUserManager>,
    username: String,
    session_token: String,
    // The pending binding fence is captured under the same
    // write lock that inserted the placeholder; an uncaptured
    // guard preserves whatever binding stands at cleanup time.
    armed: Option<(SessionIdentity, u64, PendingBindingFence)>,
    handle: Option<tokio::runtime::Handle>,
}

impl PlaceholderCleanupGuard {
    pub fn new(users: Arc<ActiveUserManager>, username: &str, session_token: &str) -> Self {
        Self {
            users,
            username: username.to_string(),
            session_token: session_token.to_string(),
            armed: None,
            handle: tokio::runtime::Handle::try_current().ok(),
        }
    }

    pub fn arm(&mut self, identity: SessionIdentity, transition_version: u64) {
        self.armed = Some((identity, transition_version, PendingBindingFence::Preserve));
    }

    /// Arms with the pending binding generation captured at
    /// insertion, so the missing-session cleanup removes only
    /// that binding and preserves a newer same-token staging.
    pub fn arm_with_pending_generation(
        &mut self,
        identity: SessionIdentity,
        transition_version: u64,
        pending_generation: Option<u64>,
    ) {
        let fence = pending_generation.map_or(PendingBindingFence::GenerationNone, PendingBindingFence::Generation);
        self.armed = Some((identity, transition_version, fence));
    }

    /// Follows a transition this guard's own activation made:
    /// updates the fenced version while armed, so a later cancel
    /// still ends the placeholder. A disarmed guard stays disarmed.
    pub fn rearm_version(&mut self, transition_version: u64) {
        if let Some((_, version, _)) = &mut self.armed {
            *version = transition_version;
        }
    }

    pub fn disarm(&mut self) { self.armed = None; }
}

impl Drop for PlaceholderCleanupGuard {
    fn drop(&mut self) {
        let Some((identity, transition_version, pending_fence)) = self.armed else { return };
        // The handle captured at creation covers a drop on a thread
        // without a runtime context; without any runtime the armed
        // placeholder stays until expiry, so say so instead of
        // dropping the cleanup silently.
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        match handle {
            Some(handle) => {
                let users = Arc::clone(&self.users);
                let username = self.username.clone();
                let session_token = self.session_token.clone();
                handle.spawn(async move {
                    match pending_fence {
                        PendingBindingFence::Generation(generation) => {
                            users
                                .terminate_session_if_identity_and_version_with_pending_generation(
                                    &username,
                                    &session_token,
                                    identity,
                                    transition_version,
                                    Some(generation),
                                )
                                .await;
                        }
                        PendingBindingFence::GenerationNone => {
                            users
                                .terminate_session_if_identity_and_version_with_pending_generation(
                                    &username,
                                    &session_token,
                                    identity,
                                    transition_version,
                                    None,
                                )
                                .await;
                        }
                        PendingBindingFence::Unconditional | PendingBindingFence::Preserve => {
                            users
                                .terminate_session_if_identity_and_version(
                                    &username,
                                    &session_token,
                                    identity,
                                    transition_version,
                                )
                                .await;
                        }
                    }
                });
            }
            None => {
                warn!(
                    "placeholder cleanup guard for user {} dropped without a runtime: placeholder stays until expiry",
                    self.username
                );
            }
        }
    }
}

impl ActiveUserManager {
    pub async fn refresh_session_connection_kind_for_origin_policy(
        &self,
        username: &str,
        max_connections: u32,
        soft_connections: u16,
        session_token: &str,
    ) -> Option<ConnectionKind> {
        if max_connections == 0 && soft_connections == 0 {
            return Some(ConnectionKind::Normal);
        }

        let (connection_kind, promotions, divergence_snapshot) = {
            let mut connections = self.write_connections().await;
            let connection_data = connections.by_key.get_mut(username)?;
            connection_data.max_connections = max_connections;
            connection_data.soft_connections = soft_connections;

            let session_index = connection_data.sessions.iter().position(|session| session.token == session_token)?;

            let promotions = Self::promote_counted_soft_session_to_normal_if_available(connection_data, session_token);
            let connection_kind = if connection_data.sessions[session_index].lifecycle.is_counted()
                || Self::session_has_stream(connection_data, session_token)
            {
                Some(connection_data.sessions[session_index].connection_kind.unwrap_or(ConnectionKind::Normal))
            } else {
                let admission = self.check_connection_admission_with_counts(
                    username,
                    connection_data,
                    connection_data.effective_counts_for_admission(Some(session_token)),
                );
                if admission.permission() == UserConnectionPermission::Allowed {
                    if let Some(kind) = admission.kind() {
                        Self::update_session_admission(
                            &mut connection_data.sessions[session_index],
                            admission.permission(),
                            Some(kind),
                        );
                    }
                    admission.kind()
                } else {
                    None
                }
            };
            let divergence_snapshot = Self::collect_divergence_snapshot(connection_data, username);

            (connection_kind, promotions, divergence_snapshot)
        };

        self.log_divergence_snapshot(divergence_snapshot).await;
        for action in promotions {
            self.emit_promotion_update(username, action).await;
        }

        connection_kind
    }

    pub(super) fn bump_session_transition_version(session: &mut UserSession) -> u64 {
        session.transition_version = session.transition_version.saturating_add(1);
        session.transition_version
    }

    pub(super) fn mark_session_committed(session: &mut UserSession, kind: ConnectionKind) {
        session.connection_kind = Some(kind);
        session.lifecycle = PlaybackLifecycle::Active;
        Self::bump_session_transition_version(session);
    }

    pub(super) fn session_has_stream(connection_data: &UserConnectionData, session_token: &str) -> bool {
        connection_data.streams.iter().any(|stream| stream.session_token.as_deref() == Some(session_token))
    }

    pub async fn ensure_user_session_placeholder(&self, request: CreateUserSessionParams<'_>) -> u64 {
        self.ensure_user_session_placeholder_with_playback_id(request, None).await
    }

    pub async fn ensure_user_session_placeholder_with_playback_id(
        &self,
        request: CreateUserSessionParams<'_>,
        playback_id: Option<&str>,
    ) -> u64 {
        self.ensure_user_session_placeholder_impl(None, &request, playback_id, false).await.0
    }

    /// Returns the transition version, the session identity, and
    /// whether this call inserted the session. The insertion bit is
    /// decided under the write lock, so only the inserting call may
    /// arm cleanup for the placeholder; an adopter that found the
    /// session already standing must not end another call's work.
    pub async fn ensure_user_session_placeholder_with_identity(
        self: &Arc<Self>,
        request: CreateUserSessionParams<'_>,
        playback_id: Option<&str>,
        clear_ended: bool,
    ) -> (u64, SessionIdentity, bool) {
        self.ensure_user_session_placeholder_impl(Some(Arc::clone(self)), &request, playback_id, clear_ended).await
    }

    async fn ensure_user_session_placeholder_impl(
        &self,
        owner: Option<Arc<ActiveUserManager>>,
        request: &CreateUserSessionParams<'_>,
        playback_id: Option<&str>,
        clear_ended: bool,
    ) -> (u64, SessionIdentity, bool) {
        self.gc();

        let mut user_connections = self.write_connections().await;
        let (version, identity, divergence_snapshot, created, pending_generation) =
            self.ensure_user_session_placeholder_in_data(&mut user_connections, request, playback_id, clear_ended);
        drop(user_connections);
        // Guard the committed placeholder across the log await: a
        // cancel there must not strand a session whose identity the
        // caller never received. The plain &self entries above pass
        // no owner and cannot spawn that cleanup.
        let mut cleanup_guard =
            owner.map(|users| PlaceholderCleanupGuard::new(users, &request.user.username, request.session_token));
        if created {
            if let Some(guard) = cleanup_guard.as_mut() {
                guard.arm_with_pending_generation(identity, version, pending_generation);
            }
        }
        self.log_divergence_snapshot(divergence_snapshot).await;
        if let Some(guard) = cleanup_guard.as_mut() {
            guard.disarm();
        }
        (version, identity, created)
    }

    pub(super) fn ensure_user_session_placeholder_in_data(
        &self,
        user_connections: &mut UserConnections,
        request: &CreateUserSessionParams<'_>,
        playback_id: Option<&str>,
        clear_ended: bool,
    ) -> (u64, SessionIdentity, Option<DivergenceSnapshot>, bool, Option<u64>) {
        let CreateUserSessionParams {
            user,
            session_token,
            virtual_id,
            provider,
            stream_url,
            addr,
            client_ip,
            connection_permission,
            connection_kind,
            socket_bound,
        } = *request;
        if clear_ended {
            user_connections.ended_sessions.remove(session_token);
        }
        let username = &user.username;
        let connection_data = user_connections
            .by_key
            .entry(username.clone())
            .or_insert_with(|| UserConnectionData::new(0, user.max_connections, user.soft_connections));

        if let Some(session) = connection_data.sessions.iter_mut().find(|session| session.token == session_token) {
            session.ts = current_time_secs();
            session.socket_bound = socket_bound;
            if !client_ip.is_empty() {
                session.client_ip = client_ip.to_string();
            }
            remember_session_addr(session, *addr);
            if session.connection_kind.is_none() {
                session.connection_kind = connection_kind;
            }
            if let Some(playback_id) = playback_id {
                session.playback_id = Some(Arc::from(playback_id));
            }
            if session.permission == UserConnectionPermission::Exhausted {
                Self::update_session_admission(session, connection_permission, None);
            }
            let version = Self::bump_session_transition_version(session);
            let identity = session.identity();
            let divergence_snapshot = Self::collect_divergence_snapshot(connection_data, username);
            let pending_generation =
                user_connections.pending_member_bindings.get(session_token).map(|(_, _, generation)| *generation);
            return (version, identity, divergence_snapshot, false, pending_generation);
        }

        let session = Self::new_user_session(&UserSessionParams {
            change_wakes: &self.deferred_wakes,
            session_token,
            playback_id,
            virtual_id,
            provider,
            stream_url,
            addr,
            client_ip,
            connection_permission,
            connection_kind,
            socket_bound,
        });
        let version = session.transition_version;
        let identity = session.identity();
        let dropped_tokens = connection_data.add_session(session);
        let divergence_snapshot = Self::collect_divergence_snapshot(connection_data, username);
        user_connections.prune_tp_bindings_for_removed(username, &dropped_tokens, &[]);
        let pending_generation =
            user_connections.pending_member_bindings.get(session_token).map(|(_, _, generation)| *generation);
        (version, identity, divergence_snapshot, true, pending_generation)
    }

    pub async fn clear_ended_session_for_activation(&self, token: &str) {
        self.write_connections().await.ended_sessions.remove(token);
    }

    pub async fn update_session_addr(&self, username: &str, token: &str, addr: &SocketAddr) {
        let now = current_time_secs();
        let mut user_connections = self.write_connections().await;
        if let Some(connection_data) = user_connections.by_key.get_mut(username) {
            let update_result = if let Some(session) = connection_data.sessions.iter_mut().find(|s| s.token == token) {
                let previous_addr = session.addr;
                remember_session_addr(session, *addr);
                session.ts = now;
                Self::bump_session_transition_version(session);
                for stream in &mut connection_data.streams {
                    if stream.addr == previous_addr && stream.session_token.as_deref() == Some(token) {
                        stream.addr = *addr;
                        stream.ts = now;
                    }
                }
                let prune_previous_registration = previous_addr != *addr
                    && !connection_data.has_session_addr(&previous_addr)
                    && !connection_data.streams.iter().any(|stream| stream.addr == previous_addr);
                Some((previous_addr, prune_previous_registration))
            } else {
                None
            };

            if let Some((previous_addr, prune_previous_registration)) = update_result {
                let registration =
                    user_connections.key_by_addr.entry(*addr).or_insert_with(SocketRegistration::anonymous);
                registration.add_user(username, now);
                if prune_previous_registration {
                    let can_remove_previous = user_connections
                        .key_by_addr
                        .get_mut(&previous_addr)
                        .is_some_and(|registration| registration.remove_user(username));
                    if can_remove_previous {
                        user_connections.key_by_addr.remove(&previous_addr);
                    }
                }
                debug_if_enabled!(
                    "Updated session {} for {username} address {} -> {}",
                    tuliprox_core::model::session_token_for_log(token),
                    sanitize_sensitive_info(&previous_addr.to_string()),
                    sanitize_sensitive_info(&addr.to_string())
                );
            }
        }
    }

    pub async fn update_session_provider_binding(
        &self,
        username: &str,
        token: &str,
        provider: Arc<str>,
        stream_url: Arc<str>,
    ) {
        let mut user_connections = self.write_connections().await;
        Self::apply_session_provider_binding(&mut user_connections, username, token, &provider, &stream_url);
    }

    pub(super) fn apply_session_provider_binding(
        user_connections: &mut super::UserConnectionsWriteGuard<'_>,
        username: &str,
        token: &str,
        provider: &Arc<str>,
        stream_url: &Arc<str>,
    ) -> Option<SessionIdentity> {
        let now = current_time_secs();
        let connection_data = user_connections.by_key.get_mut(username)?;
        let session = connection_data.sessions.iter_mut().find(|s| s.token == token)?;
        let previous_provider = session.provider.clone();
        if session.provider != *provider {
            session.switch_provider(Arc::clone(provider));
        }
        session.stream_url = Arc::clone(stream_url);
        session.ts = now;
        Self::bump_session_transition_version(session);
        let identity = session.identity();
        for stream in &mut connection_data.streams {
            if stream.session_token.as_deref() == Some(token) {
                stream.provider = Arc::clone(provider);
                stream.ts = now;
            }
        }
        debug_if_enabled!(
            "Updated session {} for {username} provider binding {} -> {}",
            tuliprox_core::model::session_token_for_log(token),
            sanitize_sensitive_info(&previous_provider),
            sanitize_sensitive_info(provider)
        );
        Some(identity)
    }

    /// After a shared failover group stream switched member: every viewer's stream and session
    /// of the group on `target_id` shows `provider` and the active member.
    pub async fn update_shared_group_provider(
        &self,
        target_id: u16,
        group_vid: u32,
        provider: Arc<str>,
        member_info: Option<StreamMemberInfo>,
    ) {
        let now = current_time_secs();
        let mut user_connections = self.write_connections().await;
        for connection_data in user_connections.by_key.values_mut() {
            let mut tokens = Vec::new();
            for stream in &mut connection_data.streams {
                let channel = &stream.channel;
                if channel.shared && channel.target_id == target_id && channel.client_virtual_id() == group_vid {
                    stream.provider = Arc::clone(&provider);
                    if let Some(info) = &member_info {
                        stream.member_info = Some(info.clone());
                    }
                    stream.ts = now;
                    tokens.extend(stream.session_token.clone());
                    self.event_manager
                        .send_event(EventMessage::ActiveUser(ActiveUserConnectionChange::Updated(stream.clone())));
                }
            }
            for session in connection_data.sessions.iter_mut().filter(|session| tokens.contains(&session.token)) {
                if session.provider != provider {
                    session.switch_provider(Arc::clone(&provider));
                }
            }
        }
    }

    /// The member that the shared stream of a failover group plays now, when a viewer of it is known.
    pub async fn shared_group_member(&self, target_id: u16, group_vid: u32) -> Option<u32> {
        let user_connections = self.connections.read().await;
        user_connections.by_key.values().flat_map(|connection| &connection.streams).find_map(|stream| {
            let channel = &stream.channel;
            let same_group = channel.target_id == target_id && channel.client_virtual_id() == group_vid;
            (channel.shared && same_group && !stream.preserved)
                .then(|| stream.member_info.as_ref().and_then(|member| member.member_vid))
                .flatten()
        })
    }

    pub async fn clear_unbound_session_addr(&self, username: &str, token: &str, addr: &SocketAddr) {
        let now = current_time_secs();
        let mut user_connections = self.write_connections().await;
        let Some(connection_data) = user_connections.by_key.get_mut(username) else {
            return;
        };
        let addr_has_active_stream_for_session = connection_data
            .streams
            .iter()
            .any(|stream| stream.session_token.as_deref() == Some(token) && stream.addr == *addr && !stream.preserved);
        if addr_has_active_stream_for_session {
            return;
        }

        let cleared = if let Some(session) = connection_data.sessions.iter_mut().find(|session| session.token == token)
        {
            let changed = clear_session_addr(session, addr);
            if changed {
                Self::bump_session_transition_version(session);
            }
            changed
        } else {
            false
        };
        let can_remove_registration = !connection_data.has_session_addr(addr)
            && !connection_data.streams.iter().any(|stream| stream.addr == *addr);
        if can_remove_registration {
            let can_remove = user_connections
                .key_by_addr
                .get_mut(addr)
                .is_some_and(|registration| registration.remove_user(username));
            if can_remove {
                user_connections.key_by_addr.remove(addr);
            }
        } else if cleared {
            if let Some(registration) = user_connections.key_by_addr.get_mut(addr) {
                registration.ts = now;
            }
        }
    }

    pub async fn mark_pending_provider(
        &self,
        username: &str,
        token: &str,
        reason_code: PendingProviderReason,
        deadline: u64,
    ) -> Option<u64> {
        self.mark_pending_provider_inner(username, token, reason_code, deadline)
            .await
            .map(|(pending_version, _)| pending_version)
    }

    /// Like [`Self::mark_pending_provider`], additionally
    /// returning the session transition version the mark
    /// committed, so a cleanup guard armed before the mark can
    /// follow its own transition.
    pub async fn mark_pending_provider_with_transition_version(
        &self,
        username: &str,
        token: &str,
        reason_code: PendingProviderReason,
        deadline: u64,
    ) -> Option<(u64, u64)> {
        self.mark_pending_provider_inner(username, token, reason_code, deadline).await
    }

    async fn mark_pending_provider_inner(
        &self,
        username: &str,
        token: &str,
        reason_code: PendingProviderReason,
        deadline: u64,
    ) -> Option<(u64, u64)> {
        let mut user_connections = self.write_connections().await;
        let connection_data = user_connections.by_key.get_mut(username)?;
        let now = current_time_secs();
        if let Some(session) = connection_data.sessions.iter_mut().find(|session| session.token == token) {
            // The pending version follows the transition version this
            // mark bumps, so it stays monotonic across episodes: a
            // later pending episode never reuses version 1 of an
            // earlier one.
            let version = session.transition_version.saturating_add(1);
            // Capture counted status BEFORE lifecycle transition to PendingProvider.
            // is_counted() returns false for PendingProvider, so we must check first.
            let kind = if session.lifecycle.is_counted() {
                Some(session.connection_kind.unwrap_or(ConnectionKind::Normal))
            } else {
                None
            };
            session.ts = now;
            let transition_version = Self::bump_session_transition_version(session);
            Self::update_session_admission(session, UserConnectionPermission::GracePeriod, None);
            session.lifecycle = PlaybackLifecycle::PendingProvider {
                data: PendingProviderState { reason_code, created_at: now, deadline, version, wake_source: None },
            };
            if let Some(kind) = kind {
                connection_data.decrement_kind(kind);
            }
            return Some((version, transition_version));
        }
        None
    }

    pub async fn activate_pending_provider(
        &self,
        username: &str,
        token: &str,
        expected_version: u64,
        expected_transition_version: u64,
        wake_source: PendingProviderWakeSource,
    ) {
        self.activate_pending_provider_inner(
            username,
            token,
            expected_version,
            expected_transition_version,
            wake_source,
        )
        .await;
    }

    /// Activates one pending-provider session in one write. The
    /// kind counter is left to the stream registration that follows
    /// the activation.
    async fn activate_pending_provider_inner(
        &self,
        username: &str,
        token: &str,
        expected_version: u64,
        expected_transition_version: u64,
        wake_source: PendingProviderWakeSource,
    ) {
        let mut user_connections = self.write_connections().await;
        let Some(connection_data) = user_connections.by_key.get_mut(username) else {
            return;
        };
        let Some(session_index) = connection_data.sessions.iter().position(|session| session.token == token) else {
            return;
        };
        let pending_version = match &connection_data.sessions[session_index].lifecycle {
            PlaybackLifecycle::PendingProvider { data } => data.version,
            _ => return,
        };
        if pending_version != expected_version {
            return;
        }
        if connection_data.sessions[session_index].transition_version != expected_transition_version {
            return;
        }
        let session = &mut connection_data.sessions[session_index];
        if let PlaybackLifecycle::PendingProvider { data } = &mut session.lifecycle {
            data.wake_source = Some(wake_source);
        }
        Self::bump_session_transition_version(session);
        session.permission = UserConnectionPermission::Allowed;
        session.lifecycle = PlaybackLifecycle::Active;
    }

    /// Returns the current `transition_version` if the session is in `GraceActive` lifecycle.
    /// Used by the grace task to confirm the session is still in `GraceActive` before committing.
    pub async fn grace_active_version(&self, username: &str, token: &str) -> Option<u64> {
        let connections = self.connections.read().await;
        let connection_data = connections.by_key.get(username)?;
        let session = connection_data.sessions.iter().find(|s| s.token == token)?;
        if session.lifecycle == PlaybackLifecycle::GraceActive {
            Some(session.transition_version)
        } else {
            None
        }
    }

    /// Marks a session as `GraceActive` — the session was granted immediate grace
    /// (`GraceMode::Instant`) and is provisionally active. The session counts against
    /// admission limits in this state.
    ///
    /// This corresponds to `Prepared -> GraceActive` in the playback state machine.
    /// The session remains in `GraceActive` until either:
    /// - `activate_grace_active` confirms it (grace window succeeded -> `GraceActive -> Active`)
    /// - `expire_grace_active` expires it (grace window failed -> `GraceActive -> Expired`)
    pub async fn mark_grace_active(&self, username: &str, token: &str) {
        let _ = self.mark_grace_active_inner(username, token).await;
    }

    /// Like [`Self::mark_grace_active`], additionally returning
    /// the session transition version after the mark (the
    /// current version when already grace active), so a cleanup
    /// guard armed before the mark can follow its own transition.
    /// Returns None when the session does not exist.
    pub async fn mark_grace_active_with_transition_version(&self, username: &str, token: &str) -> Option<u64> {
        self.mark_grace_active_inner(username, token).await
    }

    async fn mark_grace_active_inner(&self, username: &str, token: &str) -> Option<u64> {
        let mut user_connections = self.write_connections().await;
        let connection_data = user_connections.by_key.get_mut(username)?;
        let session_index = connection_data.sessions.iter().position(|session| session.token == token)?;
        if connection_data.sessions[session_index].lifecycle == PlaybackLifecycle::GraceActive {
            return Some(connection_data.sessions[session_index].transition_version);
            // already grace active
        }
        // Collect fields while only borrowing sessions.
        let kind = connection_data.sessions[session_index].connection_kind.unwrap_or(ConnectionKind::Normal);
        let needs_count = !connection_data.sessions[session_index].lifecycle.is_counted();
        let now = current_time_secs();
        // Now mutate. Use index access to avoid nested &mut borrows.
        connection_data.sessions[session_index].ts = now;
        let transition_version = Self::bump_session_transition_version(&mut connection_data.sessions[session_index]);
        if needs_count {
            connection_data.increment_kind(kind);
        }
        connection_data.sessions[session_index].lifecycle = PlaybackLifecycle::GraceActive;
        // The grace was granted to this playback. A refresh at the limit may have re-evaluated the
        // session to `Exhausted` while the evicted playback still counted; a grace-active session
        // carries the grace permission, so it stays live for its stream registration.
        connection_data.sessions[session_index].set_permission(UserConnectionPermission::GracePeriod);
        Some(transition_version)
    }

    /// Activates a `GraceActive` session when the grace window resolves successfully.
    ///
    /// This corresponds to `GraceActive -> Active` in the playback state machine.
    /// The session remains counted and the kind counts are already correct from
    /// the `GraceActive` provisional state.
    pub async fn activate_grace_active(&self, username: &str, token: &str, expected_version: u64) {
        let mut user_connections = self.write_connections().await;
        let Some(connection_data) = user_connections.by_key.get_mut(username) else {
            return;
        };
        if let Some(session) = connection_data.sessions.iter_mut().find(|session| session.token == token) {
            if session.transition_version != expected_version {
                return;
            }
            if session.lifecycle != PlaybackLifecycle::GraceActive {
                return;
            }
            Self::bump_session_transition_version(session);
            session.lifecycle = PlaybackLifecycle::Active;
            session.permission = UserConnectionPermission::Allowed;
        }
    }

    /// Expires a `GraceActive` session when the grace window fails.
    ///
    /// This corresponds to `GraceActive -> Expired` in the playback state machine.
    /// Releases the provisional counted lease.
    pub async fn expire_grace_active(&self, username: &str, token: &str, expected_version: u64) {
        let (connection_changed, removed_streams) = {
            let mut user_connections = self.write_connections().await;
            let Some(connection_data) = user_connections.by_key.get_mut(username) else {
                return;
            };
            let Some(session_index) = connection_data.sessions.iter().position(|session| session.token == token) else {
                return;
            };

            if connection_data.sessions[session_index].transition_version != expected_version {
                return;
            }
            if connection_data.sessions[session_index].lifecycle != PlaybackLifecycle::GraceActive {
                return;
            }

            let counted_kind = connection_data.sessions[session_index]
                .lifecycle
                .is_counted()
                .then(|| connection_data.sessions[session_index].connection_kind)
                .flatten();

            // Expire the session. Lifecycle change alone handles counted state (Expired is not counted).
            connection_data.sessions[session_index].expire();
            connection_data.sessions[session_index].set_permission(UserConnectionPermission::Exhausted);
            Self::bump_session_transition_version(&mut connection_data.sessions[session_index]);

            // Remove only rows owned by this session token (never preserve on expire). The counted
            // lease is released once: through its stream row, or directly when no row holds it.
            let (removed_streams, connection_changed) =
                connection_data.remove_streams_for_session_and_release_counted(token, counted_kind);

            // Reset grace if no connections remain.
            if connection_data.connections == 0 && connection_data.streams.is_empty() {
                connection_data.granted_grace = false;
                connection_data.grace_ts = 0;
            }

            let divergence_snapshot = Self::collect_divergence_snapshot(connection_data, username);
            drop(user_connections);
            self.log_divergence_snapshot(divergence_snapshot).await;

            (connection_changed, removed_streams)
        };

        self.emit_removed_streams(&removed_streams);
        if connection_changed {
            self.log_active_user().await;
        }
        debug!(
            "GraceActive expired for session {} in {username}, released {} streams",
            tuliprox_core::model::session_token_for_log(token),
            removed_streams.len()
        );
    }

    /// Terminates the session and all associated streams for a playback.
    ///
    /// This is the explicit `Terminate` path from the playback state machine:
    /// - Removes all streams associated with this session token (never preserves)
    /// - Releases the counted lease if held
    /// - Sets lifecycle to `Expired`
    /// - Clears pending-provider state
    ///
    /// Unlike `release_unbound_session_reservation`, this terminates regardless of
    /// whether streams are currently active, and always removes associated streams.
    /// Returns `true` only when the session existed and was removed by this call.
    pub async fn terminate_session(&self, username: &str, session_token: &str) -> bool {
        self.terminate_session_inner(username, session_token, None, PendingBindingFence::Unconditional, None).await
    }

    /// Terminates a session only while it still is the incarnation the
    /// caller saw. A stream that ends late must not terminate the
    /// session a reconnect created under the same token.
    pub async fn terminate_session_if_identity(
        &self,
        username: &str,
        session_token: &str,
        identity: SessionIdentity,
    ) -> bool {
        self.terminate_session_inner(
            username,
            session_token,
            Some((identity, None)),
            PendingBindingFence::Preserve,
            None,
        )
        .await
    }

    /// Like [`Self::terminate_session_if_identity`], additionally
    /// requiring the captured transition version. A same-token
    /// retry that adopted the session advances only the version,
    /// so a stale cleanup fenced by the old version leaves the
    /// retry's session untouched.
    pub async fn terminate_session_if_identity_and_version(
        &self,
        username: &str,
        session_token: &str,
        identity: SessionIdentity,
        transition_version: u64,
    ) -> bool {
        self.terminate_session_inner(
            username,
            session_token,
            Some((identity, Some(transition_version))),
            PendingBindingFence::Preserve,
            None,
        )
        .await
    }

    /// Like [`Self::terminate_session_if_identity_and_version`],
    /// additionally fencing the missing-session binding cleanup
    /// by the pending binding generation captured when the
    /// placeholder was inserted: without a session only that
    /// captured binding goes, a newer same-token staging stays.
    pub async fn terminate_session_if_identity_and_version_with_pending_generation(
        &self,
        username: &str,
        session_token: &str,
        identity: SessionIdentity,
        transition_version: u64,
        pending_generation: Option<u64>,
    ) -> bool {
        let pending_fence =
            pending_generation.map_or(PendingBindingFence::GenerationNone, PendingBindingFence::Generation);
        self.terminate_session_inner(
            username,
            session_token,
            Some((identity, Some(transition_version))),
            pending_fence,
            None,
        )
        .await
    }

    /// Removes the session at `session_index` from the locked state and
    /// collects the effects to publish after the lock drops. Callers run
    /// their fence before calling: this owns the token, so the pending
    /// binding goes with the session. Header ids in `preserved_tp_ids` stay
    /// bound for the request that causes the removal.
    pub(super) fn remove_session_locked(
        connections: &mut UserConnections,
        username: &str,
        session_index: usize,
        preserved_tp_ids: &[String],
    ) -> SessionRemovalPublish {
        let Some(connection_data) = connections.by_key.get_mut(username) else {
            return SessionRemovalPublish::default();
        };
        if session_index >= connection_data.sessions.len() {
            return SessionRemovalPublish::default();
        }
        let session_token = connection_data.sessions[session_index].token.clone();
        let counted_kind = connection_data.sessions[session_index]
            .lifecycle
            .is_counted()
            .then(|| connection_data.sessions[session_index].connection_kind.unwrap_or(ConnectionKind::Normal));
        let (removed_streams, connection_changed) =
            connection_data.remove_streams_for_session_and_release_counted(&session_token, counted_kind);

        // Expire and remove the session immediately, so lookups return
        // None for the token from here on.
        connection_data.sessions.swap_remove(session_index);

        // Reset grace if no connections remain.
        if connection_data.connections == 0 && connection_data.streams.is_empty() {
            connection_data.granted_grace = false;
            connection_data.grace_ts = 0;
        }

        let promotions = Self::collect_promotions_after_capacity_release(connection_data);
        let divergence = Self::collect_divergence_snapshot(connection_data, username);
        connections.pending_member_bindings.remove(&session_token);
        connections.prune_tp_bindings_for_removed(username, std::slice::from_ref(&session_token), preserved_tp_ids);
        SessionRemovalPublish { connection_changed, removed_streams, promotions, divergence }
    }

    /// Publishes the effects of a committed session removal. Runs without
    /// the write lock held.
    pub(super) async fn publish_session_removal(
        &self,
        username: &str,
        session_token: &str,
        publish: SessionRemovalPublish,
    ) {
        self.log_divergence_snapshot(publish.divergence).await;
        self.emit_removed_streams(&publish.removed_streams);
        if publish.connection_changed {
            self.log_active_user().await;
        }
        for action in publish.promotions {
            self.emit_promotion_update(username, action).await;
        }
        debug!(
            "Terminated session {} for user {username}, released {} streams",
            tuliprox_core::model::session_token_for_log(session_token),
            publish.removed_streams.len()
        );
    }

    async fn terminate_session_inner(
        &self,
        username: &str,
        session_token: &str,
        expected_identity: Option<(SessionIdentity, Option<u64>)>,
        pending_fence: PendingBindingFence,
        streamless_socket_bound: Option<bool>,
    ) -> bool {
        {
            let mut user_connections = self.write_connections().await;
            // Without the user or the session a fenced cleanup
            // cannot prove the standing binding is its own: only
            // the captured generation (or an unfenced call, which
            // owns the token) may remove it. A stale identity
            // below keeps it, behind the fence.
            let session_missing = user_connections
                .by_key
                .get(username)
                .is_none_or(|data| !data.sessions.iter().any(|session| session.token == session_token));
            if session_missing {
                let standing_generation =
                    user_connections.pending_member_bindings.get(session_token).map(|(_, _, generation)| *generation);
                let remove_binding = match pending_fence {
                    PendingBindingFence::Unconditional => true,
                    PendingBindingFence::Preserve => false,
                    PendingBindingFence::Generation(captured) => standing_generation == Some(captured),
                    PendingBindingFence::GenerationNone => standing_generation.is_none(),
                };
                if remove_binding {
                    user_connections.pending_member_bindings.remove(session_token);
                }
                return false;
            }
            let Some(connection_data) = user_connections.by_key.get_mut(username) else {
                return false;
            };

            let Some(session_index) =
                connection_data.sessions.iter().position(|session| session.token == session_token)
            else {
                return false;
            };
            if expected_identity.is_some_and(|(identity, version)| {
                let session = &connection_data.sessions[session_index];
                session.identity() != identity || version.is_some_and(|version| session.transition_version != version)
            }) {
                return false;
            }
            if let Some(expected_socket_bound) = streamless_socket_bound {
                let stream_attached =
                    connection_data.streams.iter().any(|stream| stream.session_token.as_deref() == Some(session_token));
                if connection_data.sessions[session_index].socket_bound != expected_socket_bound || stream_attached {
                    return false;
                }
            }

            // The fences passed above, so this termination owns the
            // token; a stale incarnation returns earlier and keeps the
            // binding of the session that replaced it.
            let publish = Self::remove_session_locked(&mut user_connections, username, session_index, &[]);
            drop(user_connections);
            self.publish_session_removal(username, session_token, publish).await;
            true
        }
    }

    /// Ends the direct catch-up sessions of this client whose connection is closed, except the one of
    /// `session_token`, and returns their tokens. They only wait for a reconnect, which the client gave up
    /// by starting another playback. Sessions of other clients of the same user keep their wait.
    ///
    /// The session of `session_token` itself is being opened again. A parallel request does not end it for
    /// `ARCHIVE_REOPEN_GRACE_SECS`; after a failed open it counts as closed again.
    pub(crate) async fn end_abandoned_direct_archives(
        &self,
        username: &str,
        fingerprint: &Fingerprint,
        session_token: &str,
    ) -> Vec<String> {
        {
            // Almost every request ends here, without taking the write lock.
            let users = self.connections.read().await;
            if !users.by_key.get(username).is_some_and(|data| data.sessions.iter().any(|s| s.direct_archive)) {
                return Vec::new();
            }
        }
        // The token carries the header id the request was resolved to, also when the header itself is missing.
        let tp_id = tp_id_in_token(session_token).map(str::to_string);
        let client = tp_id.as_ref().map_or_else(|| fingerprint.classic_component(false), |id| format!("tp:{id}"));
        let owners = [format!("catchup|{client}|{username}|"), format!("m3u-catchup|{client}|{username}|")];
        let now = current_time_secs();
        let abandoned = |data: &UserConnectionData, session: &UserSession| {
            session.direct_archive
                && session.archive_reopened_at.is_none_or(|at| now.saturating_sub(at) >= ARCHIVE_REOPEN_GRACE_SECS)
                && session.token != session_token
                && !session.lifecycle.is_counted()
                && owners.iter().any(|owner| session.token.starts_with(owner.as_str()))
                && !data
                    .streams
                    .iter()
                    .any(|stream| !stream.preserved && stream.session_token.as_deref() == Some(session.token.as_str()))
        };
        let preserved_ids: Vec<String> = tp_id.into_iter().collect();
        let mut removed = Vec::new();
        {
            let mut users = self.write_connections().await;
            if let Some(session) = users
                .by_key
                .get_mut(username)
                .and_then(|data| data.sessions.iter_mut().find(|session| session.token == session_token))
            {
                session.archive_reopened_at = session.direct_archive.then_some(now);
            }
            while let Some((index, token)) = users.by_key.get(username).and_then(|data| {
                let index = data.sessions.iter().position(|session| abandoned(data, session))?;
                Some((index, data.sessions[index].token.clone()))
            }) {
                removed.push((token, Self::remove_session_locked(&mut users, username, index, &preserved_ids)));
            }
            if !removed.is_empty() {
                // The removed session kept the binding alive; the one that replaces it is not inserted yet.
                for id in &preserved_ids {
                    users.refresh_tp_binding(username, &fingerprint.key, id, now);
                }
            }
        }
        let mut tokens = Vec::with_capacity(removed.len());
        for (token, publish) in removed {
            self.publish_session_removal(username, &token, publish).await;
            tokens.push(token);
        }
        tokens
    }

    /// Terminates all sessions associated with a given socket address for a user.
    ///
    /// This is used when a connection is explicitly kicked — the session should be
    /// expired and removed immediately rather than waiting for TTL-based GC cleanup.
    ///
    /// Removes all sessions whose `addr` or `active_addrs` contains `kick_addr`.
    pub async fn terminate_sessions_for_addr(&self, username: &str, kick_addr: &SocketAddr) {
        let (connection_changed, removed_count, promotions, removed_streams) = {
            let mut user_connections = self.write_connections().await;
            let Some(connection_data) = user_connections.by_key.get_mut(username) else {
                return;
            };

            // Collect tokens of sessions associated with the kicked addr.
            let tokens_to_remove: Vec<String> = connection_data
                .sessions
                .iter()
                .filter(|session| session.addr == *kick_addr || session.active_addrs.contains(kick_addr))
                .map(|session| session.token.clone())
                .collect();

            if tokens_to_remove.is_empty() {
                return;
            }

            let mut removed_count = 0;
            let mut connection_changed = false;
            let mut removed_streams = Vec::new();

            for token in &tokens_to_remove {
                let Some(session_index) = connection_data.sessions.iter().position(|s| s.token == *token) else {
                    continue;
                };

                let counted_kind = connection_data.sessions[session_index]
                    .lifecycle
                    .is_counted()
                    .then(|| connection_data.sessions[session_index].connection_kind.unwrap_or(ConnectionKind::Normal));

                let (session_removed_streams, session_connection_changed) =
                    connection_data.remove_streams_for_session_and_release_counted(token, counted_kind);
                connection_changed |= session_connection_changed;
                removed_streams.extend(session_removed_streams);

                // Expire and remove the session.
                connection_data.sessions.swap_remove(session_index);
                removed_count += 1;
            }

            // Reset grace if no connections remain.
            if connection_data.connections == 0 && connection_data.streams.is_empty() {
                connection_data.granted_grace = false;
                connection_data.grace_ts = 0;
            }

            let promotions = Self::collect_promotions_after_capacity_release(connection_data);

            let divergence_snapshot = Self::collect_divergence_snapshot(connection_data, username);
            user_connections.prune_tp_bindings_for_removed(username, &tokens_to_remove, &[]);
            user_connections.mark_sessions_ended(tokens_to_remove);
            drop(user_connections);
            self.log_divergence_snapshot(divergence_snapshot).await;

            (connection_changed, removed_count, promotions, removed_streams)
        };

        self.emit_removed_streams(&removed_streams);
        if connection_changed {
            self.log_active_user().await;
        }
        for action in promotions {
            self.emit_promotion_update(username, action).await;
        }
        debug!("Terminated {removed_count} sessions for user {username} at addr {kick_addr}");
    }

    pub async fn expire_pending_provider(
        &self,
        username: &str,
        token: &str,
        expected_version: u64,
        expected_transition_version: u64,
        wake_source: PendingProviderWakeSource,
    ) {
        let mut user_connections = self.write_connections().await;
        let Some(connection_data) = user_connections.by_key.get_mut(username) else {
            return;
        };
        let Some(session_index) = connection_data.sessions.iter().position(|session| session.token == token) else {
            return;
        };
        let pending_version = match &connection_data.sessions[session_index].lifecycle {
            PlaybackLifecycle::PendingProvider { data } => data.version,
            _ => return,
        };
        if pending_version != expected_version {
            return;
        }
        if connection_data.sessions[session_index].transition_version != expected_transition_version {
            return;
        }
        // Capture counted status BEFORE lifecycle changes.
        // PendingProvider is not counted (is_counted() = false), so checking here
        // captures whether there is a previously-counted lease to release.
        let kind_to_release = if connection_data.sessions[session_index].lifecycle.is_counted() {
            Some(connection_data.sessions[session_index].connection_kind.unwrap_or(ConnectionKind::Normal))
        } else {
            None
        };
        let session = &mut connection_data.sessions[session_index];
        Self::clear_session_pending_with_permission(session, UserConnectionPermission::Exhausted, wake_source);
        session.expire();
        if let Some(kind) = kind_to_release {
            connection_data.decrement_kind(kind);
        }
    }

    /// Resolves one grace timeout in a single write-lock section:
    /// the identity and fence check, the capacity decision (normal
    /// and soft slots) and the lifecycle transition commit together,
    /// so a stale timer or a concurrent resolution cannot change a
    /// session it no longer owns. Nothing is written before the
    /// fence matches: a stale timer leaves the stored limits alone,
    /// and a valid timer decides under the limits stored at fire
    /// time, not the values captured when it was armed. The decided
    /// kind replaces the stored admission kind and is the kind the
    /// counters take, so a kind granted by the decision is counted
    /// exactly once.
    fn grace_fence_matches(session: &UserSession, fence: GraceResolutionFence) -> bool {
        match fence {
            GraceResolutionFence::GraceActive(version) => {
                session.lifecycle == PlaybackLifecycle::GraceActive && session.transition_version == version
            }
            GraceResolutionFence::PendingProvider { version, transition_version } => {
                session.transition_version == transition_version
                    && matches!(&session.lifecycle, PlaybackLifecycle::PendingProvider { data } if data.version == version)
            }
        }
    }

    pub async fn resolve_grace_at_timeout(
        &self,
        username: &str,
        token: &str,
        identity: SessionIdentity,
        fence: GraceResolutionFence,
    ) {
        let (connection_changed, removed_streams, divergence) = {
            let mut user_connections = self.write_connections().await;
            let Some(connection_data) = user_connections.by_key.get_mut(username) else {
                return;
            };
            let Some(session_index) = connection_data.sessions.iter().position(|session| session.token == token) else {
                return;
            };
            let session = &connection_data.sessions[session_index];
            if session.identity() != identity {
                return;
            }
            if !Self::grace_fence_matches(session, fence) {
                return;
            }
            let counted = session.lifecycle.is_counted();
            let stored_kind = session.connection_kind.unwrap_or(ConnectionKind::Normal);
            let mut counts = connection_data.effective_counts_for_admission(Some(token));
            if counted {
                match stored_kind {
                    ConnectionKind::Normal => counts.normal = counts.normal.saturating_sub(1),
                    ConnectionKind::Soft => counts.soft = counts.soft.saturating_sub(1),
                }
            }
            let decided =
                decide_connection_kind(counts, connection_data.max_connections, connection_data.soft_connections);

            let mut removed_streams = Vec::new();
            let mut connection_changed = false;
            let mut divergence = None;
            match (fence, decided) {
                (GraceResolutionFence::GraceActive(_), Some(decided_kind)) => {
                    // Move the provisional count to the decided kind
                    // when it differs, so kind, counters and the later
                    // release stay in step.
                    if counted && decided_kind != stored_kind {
                        connection_data.decrement_kind(stored_kind);
                        connection_data.increment_kind(decided_kind);
                    } else if !counted {
                        connection_data.increment_kind(decided_kind);
                    }
                    let session = &mut connection_data.sessions[session_index];
                    session.connection_kind = Some(decided_kind);
                    Self::bump_session_transition_version(session);
                    session.lifecycle = PlaybackLifecycle::Active;
                    session.permission = UserConnectionPermission::Allowed;
                }
                (GraceResolutionFence::GraceActive(_), None) => {
                    let counted_kind = counted.then_some(stored_kind);
                    let session = &mut connection_data.sessions[session_index];
                    session.expire();
                    session.set_permission(UserConnectionPermission::Exhausted);
                    Self::bump_session_transition_version(session);
                    let (removed, changed) =
                        connection_data.remove_streams_for_session_and_release_counted(token, counted_kind);
                    removed_streams = removed;
                    connection_changed = changed;
                    if connection_data.connections == 0 && connection_data.streams.is_empty() {
                        connection_data.granted_grace = false;
                        connection_data.grace_ts = 0;
                    }
                    divergence = Some(Self::collect_divergence_snapshot(connection_data, username));
                }
                (GraceResolutionFence::PendingProvider { .. }, Some(decided_kind)) => {
                    let session = &mut connection_data.sessions[session_index];
                    if let PlaybackLifecycle::PendingProvider { data } = &mut session.lifecycle {
                        data.wake_source = Some(PendingProviderWakeSource::Timeout);
                    }
                    Self::bump_session_transition_version(session);
                    session.connection_kind = Some(decided_kind);
                    session.permission = UserConnectionPermission::Allowed;
                    session.lifecycle = PlaybackLifecycle::Active;
                    connection_data.increment_kind(decided_kind);
                    // The pending slot was uncounted: taking it changes
                    // the published connection total.
                    connection_changed = true;
                }
                (GraceResolutionFence::PendingProvider { .. }, None) => {
                    let session = &mut connection_data.sessions[session_index];
                    Self::clear_session_pending_with_permission(
                        session,
                        UserConnectionPermission::Exhausted,
                        PendingProviderWakeSource::Timeout,
                    );
                    session.expire();
                }
            }
            (connection_changed, removed_streams, divergence)
        };
        if let Some(snapshot) = divergence {
            self.log_divergence_snapshot(snapshot).await;
        }
        self.emit_removed_streams(&removed_streams);
        if connection_changed {
            self.log_active_user().await;
        }
    }

    pub async fn adaptive_session_stream_cleanup_addrs(
        &self,
        username: &str,
        session_token: &str,
        current_addr: &SocketAddr,
    ) -> Vec<SocketAddr> {
        let connections = self.connections.read().await;
        let Some(connection_data) = connections.by_key.get(username) else {
            return Vec::new();
        };

        let mut addrs = Vec::new();
        for stream in
            connection_data.streams.iter().filter(|stream| stream.session_token.as_deref() == Some(session_token))
        {
            if stream.addr != *current_addr && !addrs.contains(&stream.addr) {
                addrs.push(stream.addr);
            }
        }
        let current_addr_string = current_addr.to_string();
        let current_ip = strip_port(&current_addr_string).to_string();
        if let Some(session) = connection_data.sessions.iter().find(|session| session.token == session_token) {
            for addr in &session.active_addrs {
                let addr_string = addr.to_string();
                let addr_ip = strip_port(&addr_string);
                if *addr != *current_addr && addr_ip == current_ip && !addrs.contains(addr) {
                    addrs.push(*addr);
                }
            }
        }
        addrs
    }

    /// The pending-provider fence of one session: its pending data
    /// version and its transition version. Timers capture both so a
    /// same-token adoption, which advances only the transition
    /// version, fences them off.
    pub async fn pending_provider_fence(&self, username: &str, token: &str) -> Option<(u64, u64)> {
        let user_connections = self.connections.read().await;
        let connection_data = user_connections.by_key.get(username)?;
        let session = connection_data.sessions.iter().find(|session| session.token == token)?;
        match &session.lifecycle {
            PlaybackLifecycle::PendingProvider { data } => Some((data.version, session.transition_version)),
            _ => None,
        }
    }

    pub(super) fn should_preserve_session_stream(stream: &StreamInfo) -> bool {
        stream.session_token.is_some() && is_stable_session_stream(stream)
    }
}
