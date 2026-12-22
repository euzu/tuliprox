use super::{
    create_socket_reentry_guard_key, uses_session_reentry_guard, ActiveUserManager, SocketRegistration,
    UserConnections, UserSession,
};

/// Forwarded client IP stored on the session; falls back to the
/// TCP peer IP for sessions created without one.
fn session_client_ip(session: &UserSession) -> String {
    if session.client_ip.is_empty() {
        session.addr.ip().to_string()
    } else {
        session.client_ip.clone()
    }
}

/// Outcome of one guarded eviction attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvictionOutcome {
    /// The guard committed and the target session ended, or the target
    /// held no session.
    Ended,
    /// The target session was already gone before the attempt.
    AlreadyGone,
    /// The fence refused: the session changed since capture and stays
    /// live, with nothing published.
    Survived,
}

/// Collects the reentry guard tokens and socket keys for one address.
/// `None` when no user is present at the address.
fn collect_addr_eviction_guard(connections: &UserConnections, addr: &SocketAddr) -> Option<(Vec<String>, Vec<String>)> {
    let mut usernames = connections.key_by_addr.get(addr).map(SocketRegistration::all_usernames).unwrap_or_default();
    // A session at this address may have no socket registration yet
    // (streamless viewers, grace sessions before stream registration).
    for username in connections
        .by_key
        .iter()
        .filter(|(_, connection_data)| connection_data.has_session_addr(addr))
        .map(|(username, _)| username.clone())
    {
        if !usernames.contains(&username) {
            usernames.push(username);
        }
    }
    if usernames.is_empty() {
        return None;
    }

    let mut session_tokens = Vec::new();
    let mut socket_guard_keys = Vec::new();

    for username in &usernames {
        if let Some(connection_data) = connections.by_key.get(username) {
            for stream in connection_data.streams.iter().filter(|stream| stream.addr == *addr) {
                if uses_session_reentry_guard(stream) && stream.session_token.is_some() {
                    let Some(session_token) = stream.session_token.clone() else {
                        continue;
                    };
                    session_tokens.push(session_token);
                } else {
                    socket_guard_keys.push(create_socket_reentry_guard_key(
                        username,
                        &stream.client_ip,
                        shared::model::VirtualId::new(stream.channel.virtual_id),
                    ));
                }
            }
            // A counted streamless session at this address (a TV
            // viewer) always guards by token; only a socket-bound
            // session also guards by socket, matching the session-only
            // guard rule for non-socket-bound playbacks.
            let stream_tokens: HashSet<&str> =
                connection_data.streams.iter().filter_map(|stream| stream.session_token.as_deref()).collect();
            for session in connection_data.sessions.iter().filter(|session| {
                (session.addr == *addr || session.active_addrs.contains(addr))
                    && session.lifecycle.is_counted()
                    && !stream_tokens.contains(session.token.as_str())
            }) {
                session_tokens.push(session.token.clone());
                if session.socket_bound {
                    socket_guard_keys.push(create_socket_reentry_guard_key(
                        username,
                        &session_client_ip(session),
                        shared::model::VirtualId::new(session.virtual_id),
                    ));
                }
            }
        }
    }

    Some((session_tokens, socket_guard_keys))
}
use shared::{model::VirtualId, utils::current_time_secs};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::{Duration, Instant},
};

impl ActiveUserManager {
    pub async fn get_eviction_candidates(&self, username: &str, _client_ip: &str) -> Vec<crate::EvictionCandidate> {
        let connections = self.connections.read().await;
        let Some(connection_data) = connections.by_key.get(username) else {
            return Vec::new();
        };
        let mut addr_counts = HashMap::new();
        for stream in &connection_data.streams {
            // The stream kind is the charged slot. Session lifecycle may lag behind
            // the stream registration, so it cannot determine eviction eligibility.
            if !stream.preserved && connection_data.stream_kinds.contains_key(&stream.uid) {
                addr_counts
                    .entry(stream.addr)
                    .and_modify(|count: &mut u8| *count = count.saturating_add(1))
                    .or_insert(1_u8);
            }
        }
        // A counted session without a stream row holds its slot on
        // the session alone (a TV viewer). It joins the same
        // per-address counting, so the singleton rule below sees
        // every charged slot at the address.
        let stream_tokens: HashSet<&str> =
            connection_data.streams.iter().filter_map(|stream| stream.session_token.as_deref()).collect();
        let streamless_counted = |session: &super::UserSession| {
            session.lifecycle.is_counted() && !stream_tokens.contains(session.token.as_str())
        };
        for session in connection_data.sessions.iter().filter(|session| streamless_counted(session)) {
            addr_counts
                .entry(session.addr)
                .and_modify(|count: &mut u8| *count = count.saturating_add(1))
                .or_insert(1_u8);
        }
        let mut candidates: Vec<_> = connection_data
            .streams
            .iter()
            .filter(|stream| stream.preserved || connection_data.stream_kinds.contains_key(&stream.uid))
            .filter(|stream| {
                let addr_count = addr_counts.get(&stream.addr).copied().unwrap_or(0);
                if stream.preserved {
                    // Preserved streams are always valid eviction candidates — they hold no counted
                    // slot. addr_count is 0 for preserved-only addresses, 1+ for addresses with
                    // counted competition. Either way they can be evicted.
                    true
                } else {
                    // Non-preserved streams: only on singleton counted addresses.
                    // addr_count 0 = no counted streams at this address (shouldn't happen since
                    // non-preserved streams aren't preserved, but addr_count would be >= 1).
                    // addr_count 1 = single counted stream at address — candidate.
                    // addr_count > 1 = multiple counted streams — not a singleton, not candidate.
                    addr_count == 1
                }
            })
            .map(|s| crate::EvictionCandidate {
                addr: s.addr,
                client_ip: s.client_ip.clone(),
                virtual_id: shared::model::VirtualId::new(s.channel.virtual_id),
                ts: s.ts,
                uid: s.uid,
                session_token: None,
                session_identity: None,
                session_socket_bound: false,
            })
            .collect();
        // Streamless counted sessions on singleton addresses join
        // the same candidate pool, carrying their token and
        // incarnation so the eviction ends exactly this session.
        candidates.extend(
            connection_data
                .sessions
                .iter()
                .filter(|session| streamless_counted(session))
                .filter(|session| addr_counts.get(&session.addr).copied().unwrap_or(0) == 1)
                .map(|session| crate::EvictionCandidate {
                    addr: session.addr,
                    client_ip: session_client_ip(session),
                    virtual_id: shared::model::VirtualId::new(session.virtual_id),
                    ts: session.started_at,
                    uid: u32::try_from(session.incarnation).unwrap_or(u32::MAX),
                    session_token: Some(session.token.clone()),
                    session_identity: Some(session.identity()),
                    session_socket_bound: session.socket_bound,
                }),
        );
        candidates
    }

    /// Guards and ends the session behind an eviction target in one
    /// write-lock section: the fence (incarnation, socket binding,
    /// streamlessness), the reentry guard insertion and the session
    /// removal commit together. A refused eviction publishes no ended
    /// marker and no notification, so the retained session stays live.
    /// A stream-row target holds no session here and only takes the
    /// address guard; the socket release ends the stream itself.
    pub async fn guard_and_terminate_eviction_session(
        &self,
        username: &str,
        target: &crate::EvictionTarget,
        protected_addr: SocketAddr,
        ttl: Duration,
        guard_for_session: bool,
    ) -> EvictionOutcome {
        let session_target = match (target.session_token.as_deref(), target.session_identity) {
            (Some(token), Some(identity)) => Some((token, identity)),
            _ => None,
        };
        let mut publish = None;
        let outcome = {
            let mut connections = self.write_connections().await;
            if let Some((token, identity)) = session_target {
                let found = connections.by_key.get(username).and_then(|data| {
                    data.sessions.iter().position(|session| session.token == token).map(|index| {
                        let session = &data.sessions[index];
                        (
                            index,
                            session.identity(),
                            session.socket_bound,
                            data.streams.iter().any(|stream| stream.session_token.as_deref() == Some(token)),
                        )
                    })
                });
                match found {
                    None => EvictionOutcome::AlreadyGone,
                    Some((_, current_identity, socket_bound, stream_attached))
                        if current_identity != identity
                            || socket_bound != target.session_socket_bound
                            || stream_attached =>
                    {
                        EvictionOutcome::Survived
                    }
                    Some((index, _, socket_bound, _)) => {
                        let (session_tokens, socket_guard_keys) = if guard_for_session {
                            let socket_keys = if socket_bound {
                                connections.by_key.get(username).and_then(|data| data.sessions.get(index)).map_or_else(
                                    Vec::new,
                                    |session| {
                                        vec![create_socket_reentry_guard_key(
                                            username,
                                            &session_client_ip(session),
                                            shared::model::VirtualId::new(session.virtual_id),
                                        )]
                                    },
                                )
                            } else {
                                Vec::new()
                            };
                            (vec![token.to_string()], socket_keys)
                        } else {
                            collect_addr_eviction_guard(&connections, &target.addr).unwrap_or_default()
                        };
                        connections.insert_recent_eviction_guard(
                            session_tokens,
                            socket_guard_keys,
                            protected_addr,
                            ttl,
                        );
                        publish = Some(Self::remove_session_locked(&mut connections, username, index, &[]));
                        EvictionOutcome::Ended
                    }
                }
            } else {
                if !guard_for_session {
                    if let Some((session_tokens, socket_guard_keys)) =
                        collect_addr_eviction_guard(&connections, &target.addr)
                    {
                        connections.insert_recent_eviction_guard(
                            session_tokens,
                            socket_guard_keys,
                            protected_addr,
                            ttl,
                        );
                    }
                }
                EvictionOutcome::Ended
            }
        };
        if let (Some((token, _)), Some(publish)) = (session_target, publish) {
            self.publish_session_removal(username, token, publish).await;
        }
        outcome
    }

    pub async fn is_user_blocked_for_stream(&self, username: &str, virtual_id: VirtualId) -> bool {
        let connections = self.connections.read().await;
        let now = current_time_secs();
        matches!(connections.kicked.get(username), Some((expires_at, vid)) if *vid == virtual_id && *expires_at > now)
    }

    pub async fn recently_evicted_session_protected_addr(&self, session_token: &str) -> Option<SocketAddr> {
        let connections = self.connections.read().await;
        let protection = connections.recently_evicted_sessions.get(session_token)?;
        if protection.expires_at > Instant::now() {
            return Some(protection.protected_addr);
        }

        let username = connections.by_key.iter().find_map(|(username, connection_data)| {
            connection_data.sessions.iter().any(|session| session.token == session_token).then_some(username.as_str())
        })?;
        connections
            .key_by_addr
            .get(&protection.protected_addr)
            .filter(|registration| registration.usernames.contains(username))
            .map(|_| protection.protected_addr)
    }

    pub async fn recent_socket_reentry_protected_addr(
        &self,
        username: &str,
        client_ip: &str,
        virtual_id: VirtualId,
    ) -> Option<SocketAddr> {
        let connections = self.connections.read().await;
        let key = create_socket_reentry_guard_key(username, client_ip, virtual_id);
        let protection = connections.recent_socket_reentry_guards.get(&key)?;
        if protection.expires_at > Instant::now() {
            Some(protection.protected_addr)
        } else {
            None
        }
    }

    pub async fn block_user_for_stream(&self, addr: &SocketAddr, virtual_id: VirtualId, blocked_secs: u64) {
        let block_for_secs = blocked_secs.clamp(0, 86_400); // max 1 day;
        if block_for_secs > 0 {
            let mut connections = self.write_connections().await;
            let now = current_time_secs();
            connections.kicked.retain(|_, (expires_at, _)| *expires_at > now);
            let candidate_usernames: Vec<String> = connections
                .key_by_addr
                .get(addr)
                .map(|reg| reg.usernames.iter().cloned().collect())
                .unwrap_or_default();
            let target_vid = virtual_id.get();
            let expires_at = now + block_for_secs;
            for username in candidate_usernames {
                // Only block users who are actually watching the target channel
                // at this socket address. Behind reverse proxies / NAT, multiple
                // distinct users share the same SocketAddr; blocking all of them
                // would be a multi-tenant isolation violation.
                let is_watching_target = connections.by_key.get(&username).is_some_and(|data| {
                    data.streams.iter().any(|s| s.addr == *addr && s.channel.virtual_id == target_vid)
                });
                if is_watching_target {
                    connections.kicked.insert(username, (expires_at, virtual_id));
                }
            }
        }
    }

    pub async fn block_user_for_stream_uid(&self, uid: u32, virtual_id: VirtualId, blocked_secs: u64) {
        if blocked_secs == 0 {
            return;
        }
        let mut connections = self.write_connections().await;
        let username = connections
            .by_key
            .iter()
            .find_map(|(username, data)| data.streams.iter().any(|stream| stream.uid == uid).then(|| username.clone()));
        if let Some(username) = username {
            connections.kicked.insert(username, (current_time_secs() + blocked_secs.min(86_400), virtual_id));
        }
    }

    pub async fn mark_recent_eviction_guard_for_addr(
        &self,
        addr: &SocketAddr,
        protected_addr: SocketAddr,
        ttl: Duration,
    ) {
        let mut connections = self.write_connections().await;
        if let Some((session_tokens, socket_guard_keys)) = collect_addr_eviction_guard(&connections, addr) {
            connections.insert_recent_eviction_guard(session_tokens, socket_guard_keys, protected_addr, ttl);
        }
    }

    /// Guards and ends only the streamless session behind one eviction
    /// target. Sessions of other users on the same address stay live.
    pub async fn mark_recent_eviction_guard_for_session(
        &self,
        username: &str,
        target: &crate::EvictionTarget,
        protected_addr: SocketAddr,
        ttl: Duration,
    ) {
        let (Some(session_token), Some(session_identity)) = (target.session_token.as_deref(), target.session_identity)
        else {
            return;
        };
        let mut connections = self.write_connections().await;
        let socket_guard_keys = {
            let Some(session) = connections.by_key.get(username).and_then(|data| {
                data.sessions
                    .iter()
                    .find(|session| session.token == session_token && session.identity() == session_identity)
            }) else {
                return;
            };
            if session.socket_bound {
                vec![create_socket_reentry_guard_key(
                    username,
                    &session_client_ip(session),
                    shared::model::VirtualId::new(session.virtual_id),
                )]
            } else {
                Vec::new()
            }
        };
        connections.insert_recent_eviction_guard(
            vec![session_token.to_string()],
            socket_guard_keys,
            protected_addr,
            ttl,
        );
    }
}
