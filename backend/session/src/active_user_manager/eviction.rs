use super::{
    create_socket_reentry_guard_key, uses_session_reentry_guard, ActiveUserManager, SocketRegistration, UserSession,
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

    /// Ends the streamless counted session behind an eviction
    /// target, fenced by incarnation, streamlessness and the captured
    /// socket binding. A stream-row target holds no session here: the
    /// socket release already ended it. Returns false when the session
    /// changed since capture and survives.
    pub async fn terminate_eviction_session(&self, username: &str, target: &crate::EvictionTarget) -> bool {
        if let (Some(session_token), Some(session_identity)) =
            (target.session_token.as_deref(), target.session_identity)
        {
            return self
                .terminate_eviction_session_if_streamless(
                    username,
                    session_token,
                    session_identity,
                    target.session_socket_bound,
                )
                .await;
        }
        true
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

        let mut usernames =
            connections.key_by_addr.get(addr).map(SocketRegistration::all_usernames).unwrap_or_default();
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
            return;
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

        connections.insert_recent_eviction_guard(session_tokens, socket_guard_keys, protected_addr, ttl);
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
