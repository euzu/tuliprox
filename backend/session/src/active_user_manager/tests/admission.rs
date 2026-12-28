use super::{
    session_identity, test_adaptive_channel, test_channel, test_user_credentials, ActiveUserConnectionParams,
    ActiveUserManager, CreateUserSessionParams, HistoryDecision, PendingProviderReason, PendingProviderWakeSource,
    PlaceholderCleanupGuard, PlaybackLifecycle,
};
use crate::{active_provider_manager::ConnectionKind, EventManager};
use arc_swap::ArcSwapOption;
use shared::{
    model::UserConnectionPermission,
    utils::{current_time_secs, Internable},
};
use std::{borrow::Cow, net::SocketAddr, sync::Arc, time::Duration};
use tuliprox_core::model::{Config, Fingerprint, ProxyUserCredentials};
use tuliprox_repository::GeoIp;

/// `terminate_session` releases counted lease.
#[tokio::test]
async fn terminate_session_releases_counted_lease() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55411".parse().unwrap();
    let mut user = ProxyUserCredentials::default();
    user.username = "user-terminate-counted".to_string();
    user.max_connections = 2;

    let token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-terminate-counted",
            virtual_id: 8002,
            provider: "provider-terminate-counted",
            stream_url: "http://localhost/test.ts",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    // Mark the session as counted and active (simulating post-admission state).
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(&user.username).unwrap();
        let session = data.sessions.iter_mut().find(|s| s.token == token).unwrap();
        // Simulate counted state by setting lifecycle to Active.
        session.lifecycle = PlaybackLifecycle::Active;
        data.increment_kind(ConnectionKind::Normal);
    }

    // Verify counted before terminate.
    {
        let before = manager.get_and_update_user_session(&user.username, &token).await.unwrap();
        assert!(before.lifecycle.is_counted(), "session should be counted before terminate");
    }

    // Terminate.
    manager.terminate_session(&user.username, &token).await;

    // Session should be gone.
    let after = manager.get_and_update_user_session(&user.username, &token).await;
    assert!(after.is_none(), "session should be removed after terminate");
}

#[tokio::test]
async fn expire_pending_provider_releases_counted_slot_for_pending_session() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55025".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "pending-expire-counted".to_string();
    user.max_connections = 1;

    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-pending-expire-counted",
            virtual_id: 1005,
            provider: "provider-a",
            stream_url: "http://provider/live/1005.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    {
        let mut connections = manager.connections.write().await;
        let connection_data =
            connections.by_key.get_mut(&user.username).expect("session should have created connection data");
        connection_data.increment_kind(ConnectionKind::Normal);
        let session = connection_data
            .sessions
            .iter_mut()
            .find(|session| session.token == "tok-pending-expire-counted")
            .expect("session should exist");
        // Simulate a previously-counted session transitioning to PendingProvider.
        // Set lifecycle to Active (is_counted() = true). The kind count is already
        // incremented above via connection_data.increment_kind().
        session.lifecycle = PlaybackLifecycle::Active;
    }

    assert_eq!(manager.user_connections(&user.username).await, 1);

    let version = manager
        .mark_pending_provider(&user.username, "tok-pending-expire-counted", PendingProviderReason::GraceHold, 6_500)
        .await
        .expect("pending version should be created");

    let transition_version = manager
        .get_user_session(&user.username, "tok-pending-expire-counted")
        .await
        .expect("session should exist")
        .transition_version;
    manager
        .expire_pending_provider(
            &user.username,
            "tok-pending-expire-counted",
            version,
            transition_version,
            PendingProviderWakeSource::Timeout,
        )
        .await;

    let session = manager
        .get_and_update_user_session(&user.username, "tok-pending-expire-counted")
        .await
        .expect("session should still exist");
    assert_eq!(session.permission, UserConnectionPermission::Exhausted);
    assert!(!matches!(session.lifecycle, PlaybackLifecycle::PendingProvider { .. }));
    assert!(!session.lifecycle.is_counted());
    assert_eq!(manager.user_connections(&user.username).await, 0);
}

#[tokio::test]
async fn test_grant_grace_succeeds_at_and_above_limit_without_prior_grace() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let at_limit_addr: SocketAddr = "127.0.0.1:55011".parse().unwrap();
    let at_limit_fingerprint = Fingerprint::new("fp-limit".to_string(), "127.0.0.1".to_string(), at_limit_addr);
    let over_limit_addr: SocketAddr = "127.0.0.1:55012".parse().unwrap();
    let over_limit_fingerprint = Fingerprint::new("fp-over".to_string(), "127.0.0.1".to_string(), over_limit_addr);

    manager.add_connection(&at_limit_addr).await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 10,
            meter_uid: 0,
            username: "at-limit",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &at_limit_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(1010),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-limit"),
            history: HistoryDecision::default(),
        })
        .await;

    assert!(manager.grant_grace("at-limit").await);

    manager.add_connection(&over_limit_addr).await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 11,
            meter_uid: 0,
            username: "over-limit",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &over_limit_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(1011),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-over-1"),
            history: HistoryDecision::default(),
        })
        .await;
    manager.add_connection(&"127.0.0.1:55013".parse().unwrap()).await;
    let second_fingerprint =
        Fingerprint::new("fp-over-2".to_string(), "127.0.0.1".to_string(), "127.0.0.1:55013".parse().unwrap());
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 12,
            meter_uid: 0,
            username: "over-limit",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &second_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(1012),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-over-2"),
            history: HistoryDecision::default(),
        })
        .await;

    assert!(manager.grant_grace("over-limit").await);
}

#[tokio::test]
async fn eviction_candidates_include_charged_stream_with_uncounted_session() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55034".parse().unwrap();
    let fingerprint = Fingerprint::new("fp-switch".to_string(), "10.41.41.170".to_string(), addr);
    let username = "switch-user";
    manager.add_connection(&addr).await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 34,
            meter_uid: 0,
            username,
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(1034),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("missing-session"),
            history: HistoryDecision::default(),
        })
        .await;

    assert_eq!(manager.user_connections(username).await, 1);
    assert_eq!(manager.connection_permission(username, 1, 0).await, UserConnectionPermission::Exhausted);

    let candidates = manager.get_eviction_candidates(username, &fingerprint.client_ip).await;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].addr, addr);
    assert_eq!(candidates[0].client_ip, fingerprint.client_ip);

    manager.release_connection_as_kicked(&addr).await;
    assert_eq!(manager.connection_permission(username, 1, 0).await, UserConnectionPermission::Allowed);
}

#[tokio::test]
async fn eviction_candidates_include_other_ips_for_user_wide_rules() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let first_addr: SocketAddr = "127.0.0.1:55041".parse().unwrap();
    let second_addr: SocketAddr = "127.0.0.1:55042".parse().unwrap();
    let first_fp = Fingerprint::new("fp-user-wide-1".to_string(), "10.0.0.1".to_string(), first_addr);
    let second_fp = Fingerprint::new("fp-user-wide-2".to_string(), "10.0.0.2".to_string(), second_addr);

    manager.add_connection(&first_addr).await;
    manager.add_connection(&second_addr).await;

    let user = test_user_credentials("same-user", 2, 0);
    for (token, addr, channel_id) in [("tok-41", first_addr, 1041u32), ("tok-42", second_addr, 1042)] {
        manager
            .create_user_session(crate::CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: channel_id,
                provider: "provider-a",
                stream_url: "",
                addr: &addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(ConnectionKind::Normal),
                socket_bound: false,
            })
            .await;
    }

    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 41,
            meter_uid: 0,
            username: "same-user",
            max_connections: 2,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &first_fp,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(1041),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-41"),
            history: HistoryDecision::default(),
        })
        .await;

    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 42,
            meter_uid: 0,
            username: "same-user",
            max_connections: 2,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &second_fp,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(1042),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-42"),
            history: HistoryDecision::default(),
        })
        .await;

    let candidates = manager.get_eviction_candidates("same-user", "10.0.0.1").await;
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().any(|candidate| candidate.addr == first_addr));
    assert!(candidates.iter().any(|candidate| candidate.addr == second_addr));
}

#[tokio::test]
async fn test_grace_at_limit_remains_active_until_connections_drop_below_limit() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55017".parse().unwrap();
    let fingerprint = Fingerprint::new("fp-grace".to_string(), "127.0.0.1".to_string(), addr);

    manager.add_connection(&addr).await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 17,
            meter_uid: 0,
            username: "grace-at-limit",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(2017),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-grace"),
            history: HistoryDecision::default(),
        })
        .await;

    assert!(manager.grant_grace("grace-at-limit").await);
    assert_eq!(
        manager.connection_admission("grace-at-limit", 1, 0).await.permission,
        UserConnectionPermission::Exhausted
    );
    assert!(!manager.grant_grace("grace-at-limit").await);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn origin_policy_refresh_promotes_counted_soft_session_when_hard_slot_is_available() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let mut user = ProxyUserCredentials::default();
    user.username = String::from("user-hls-policy-refresh");
    user.max_connections = 1;
    user.soft_connections = 1;

    let normal_addr: SocketAddr = "127.0.0.1:55185".parse().unwrap();
    let soft_addr: SocketAddr = "127.0.0.1:55186".parse().unwrap();
    let normal_fingerprint = Fingerprint::new("fp-hls-policy-1".to_string(), "127.0.0.1".to_string(), normal_addr);
    let soft_fingerprint = Fingerprint::new("fp-hls-policy-2".to_string(), "127.0.0.1".to_string(), soft_addr);

    manager.add_connection(&normal_addr).await;
    manager.add_connection(&soft_addr).await;
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-normal",
            virtual_id: 9210,
            provider: "provider-a",
            stream_url: "http://localhost/live-normal.m3u8",
            addr: &normal_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-soft",
            virtual_id: 9211,
            provider: "provider-a",
            stream_url: "http://localhost/live-soft.m3u8",
            addr: &soft_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let normal_admission = manager
        .connection_admission_for_session_activation(
            &user.username,
            user.max_connections,
            user.soft_connections,
            "tok-normal",
        )
        .await;
    assert_eq!(normal_admission.permission(), UserConnectionPermission::Allowed);
    assert_eq!(normal_admission.kind(), Some(ConnectionKind::Normal));
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 411,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &normal_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(9210),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-normal"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("normal stream should bind");

    let soft_admission = manager
        .connection_admission_for_session_activation(
            &user.username,
            user.max_connections,
            user.soft_connections,
            "tok-soft",
        )
        .await;
    assert_eq!(soft_admission.permission(), UserConnectionPermission::Allowed);
    assert_eq!(soft_admission.kind(), Some(ConnectionKind::Soft));
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 412,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Soft,
            priority: 0,
            soft_priority: 0,
            fingerprint: &soft_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(9211),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-soft"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("soft stream should bind");

    assert!(manager.release_session_streams_and_counted_reservation(&user.username, "tok-normal").await);
    {
        let connections = manager.connections.read().await;
        let connection_data = connections.by_key.get(&user.username).expect("user connection data");
        assert_eq!(connection_data.connections, 1);
        assert_eq!(connection_data.counts.normal, 0);
        assert_eq!(connection_data.counts.soft, 1);
        assert_eq!(
            connection_data
                .sessions
                .iter()
                .find(|session| session.token == "tok-soft")
                .and_then(|session| session.connection_kind),
            Some(ConnectionKind::Soft)
        );
    }

    let refreshed_kind = manager
        .refresh_session_connection_kind_for_origin_policy(
            &user.username,
            user.max_connections,
            user.soft_connections,
            "tok-soft",
        )
        .await;
    assert_eq!(refreshed_kind, Some(ConnectionKind::Normal));

    let connections = manager.connections.read().await;
    let connection_data = connections.by_key.get(&user.username).expect("user connection data");
    assert_eq!(connection_data.connections, 1);
    assert_eq!(connection_data.counts.normal, 1);
    assert_eq!(connection_data.counts.soft, 0);
    assert_eq!(
        connection_data
            .sessions
            .iter()
            .find(|session| session.token == "tok-soft")
            .and_then(|session| session.connection_kind),
        Some(ConnectionKind::Normal)
    );
    assert_eq!(connection_data.stream_kinds.get(&412), Some(&ConnectionKind::Normal));
}

#[tokio::test]
async fn origin_policy_refresh_returns_none_for_pending_grace_without_available_slot() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let mut user = ProxyUserCredentials::default();
    user.username = String::from("user-pending-grace-origin-policy");
    user.max_connections = 1;

    let active_addr: SocketAddr = "127.0.0.1:55195".parse().unwrap();
    let pending_addr: SocketAddr = "127.0.0.1:55196".parse().unwrap();
    let active_fingerprint = Fingerprint::new("active".to_string(), "127.0.0.1".to_string(), active_addr);

    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-active",
            virtual_id: 9301,
            provider: "provider-a",
            stream_url: "http://localhost/live-active.m3u8",
            addr: &active_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 9301,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &active_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(9301),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-active"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("active stream should bind the only normal slot");

    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-pending",
            virtual_id: 9302,
            provider: "provider-a",
            stream_url: "http://localhost/live-pending.m3u8",
            addr: &pending_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::GracePeriod,
            connection_kind: None,
            socket_bound: false,
        })
        .await;
    manager
        .mark_pending_provider(
            &user.username,
            "tok-pending",
            PendingProviderReason::GraceHold,
            current_time_secs() + 30,
        )
        .await
        .expect("pending session should be marked");

    let refreshed_kind = manager
        .refresh_session_connection_kind_for_origin_policy(
            &user.username,
            user.max_connections,
            user.soft_connections,
            "tok-pending",
        )
        .await;

    assert_eq!(refreshed_kind, None);
}

#[tokio::test]
async fn release_unbound_session_reservation_frees_reserved_slot() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let mut user = ProxyUserCredentials::default();
    user.username = String::from("user-release-reservation");
    user.max_connections = 1;

    let addr: SocketAddr = "127.0.0.1:55184".parse().unwrap();
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-release",
            virtual_id: 9205,
            provider: "provider-a",
            stream_url: "http://localhost/live-release.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let admission = manager
        .connection_admission_for_session_activation(&user.username, user.max_connections, 0, "tok-release")
        .await;
    assert_eq!(admission.permission(), UserConnectionPermission::Allowed);

    manager.release_unbound_session_reservation(&user.username, "tok-release", None, false).await;

    let connections = manager.connections.read().await;
    let connection_data = connections.by_key.get(&user.username).expect("user connection data");
    assert_eq!(connection_data.connections, 0);
    assert_eq!(connection_data.counts.normal, 0);
    assert_eq!(connection_data.streams.len(), 0);
    assert!(connection_data
        .sessions
        .iter()
        .find(|session| session.token == "tok-release")
        .is_some_and(|session| !session.lifecycle.is_counted()));
}

#[tokio::test]
async fn release_unbound_session_reservation_ignores_stale_transition_version() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let mut user = ProxyUserCredentials::default();
    user.username = String::from("user-stale-release");

    let addr: SocketAddr = "127.0.0.1:55194".parse().unwrap();
    let stale_version = manager
        .ensure_user_session_placeholder(CreateUserSessionParams {
            user: &user,
            session_token: "tok-stale-release",
            virtual_id: 9206,
            provider: "provider-a",
            stream_url: "http://localhost/live-stale.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-stale-release",
            virtual_id: 9206,
            provider: "provider-b",
            stream_url: "http://localhost/live-stale-updated.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    manager.release_unbound_session_reservation(&user.username, "tok-stale-release", Some(stale_version), true).await;

    let session = manager
        .get_and_update_user_session(&user.username, "tok-stale-release")
        .await
        .expect("stale rollback must not remove the newer session");
    assert!(session.transition_version > stale_version);
    assert_eq!(session.provider.as_ref(), "provider-b");
    assert_eq!(session.stream_url.as_ref(), "http://localhost/live-stale-updated.m3u8");
}

#[tokio::test]
async fn release_unbound_session_reservation_with_identity_requires_matching_identity_and_version() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));

    let mut user = ProxyUserCredentials::default();
    user.username = String::from("user-identity-release");
    user.max_connections = 1;

    let addr: SocketAddr = "127.0.0.1:55195".parse().unwrap();
    let token = "tok-identity-release";
    let (initial_version, stale_identity, created) = manager
        .ensure_user_session_placeholder_with_identity(
            CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: 9207,
                provider: "provider-a",
                stream_url: "http://localhost/live-a.ts",
                addr: &addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(ConnectionKind::Normal),
                socket_bound: false,
            },
            None,
            false,
        )
        .await;
    assert!(created);
    let stale_version =
        manager.mark_grace_active_with_transition_version(&user.username, token).await.expect("mark grace active");
    assert!(stale_version > initial_version);
    assert_eq!(manager.user_connections(&user.username).await, 1);

    // Session ends and a new one with the same token reaches the same transition_version.
    assert!(manager.terminate_session(&user.username, token).await);
    assert_eq!(manager.user_connections(&user.username).await, 0);
    let (_, new_identity, new_created) = manager
        .ensure_user_session_placeholder_with_identity(
            CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: 9207,
                provider: "provider-b",
                stream_url: "http://localhost/live-b.ts",
                addr: &addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(ConnectionKind::Normal),
                socket_bound: false,
            },
            None,
            true,
        )
        .await;
    assert!(new_created);
    let new_version =
        manager.mark_grace_active_with_transition_version(&user.username, token).await.expect("mark new grace active");
    assert_eq!(new_version, stale_version);
    assert_ne!(new_identity, stale_identity);
    assert_eq!(manager.user_connections(&user.username).await, 1);

    manager
        .release_unbound_session_reservation_with_identity(
            &user.username,
            token,
            Some(stale_identity),
            Some(stale_version),
            true,
        )
        .await;

    let surviving = manager.get_user_session(&user.username, token).await.expect("new session stays");
    assert_eq!(surviving.identity(), new_identity);
    assert_eq!(manager.user_connections(&user.username).await, 1);

    manager
        .release_unbound_session_reservation_with_identity(
            &user.username,
            token,
            Some(new_identity),
            Some(new_version),
            true,
        )
        .await;

    assert!(manager.get_user_session(&user.username, token).await.is_none());
    assert_eq!(manager.user_connections(&user.username).await, 0);
}

#[tokio::test]
async fn connection_admission_for_session_evaluates_admission_for_uncounted_session() {
    // Bug: connection_admission_for_session returns Allowed for any existing session,
    // even if it's uncounted (preserved). This causes strategy evaluation to be skipped.
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55310".parse().unwrap();
    let username = "user-uncounted-admission";
    let mut user = ProxyUserCredentials::default();
    user.username = username.to_string();
    user.max_connections = 1;
    user.soft_connections = 0;

    // Create session + counted stream (HLS type = preserved after release)
    manager.add_connection(&addr).await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 1,
            meter_uid: 0,
            username,
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &Fingerprint::new("fp".to_string(), "192.168.1.50".to_string(), addr),
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(6001),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-uncounted"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("first stream");

    // Release to preserve (uncounted session, but counts.normal still = 1 from the stream)
    manager.release_stream(&addr).await;
    // After preserve: session is uncounted, stream is preserved, connections=0
    // BUT the stream was removed, so counts.normal is decremented -> counts=0
    assert_eq!(manager.user_connections(username).await, 0);

    // Add a second stream first - this uses a different session token and consumes the slot
    let second_addr: SocketAddr = "192.168.1.100:55311".parse().unwrap();
    manager.add_connection(&second_addr).await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 2,
            meter_uid: 0,
            username,
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &Fingerprint::new("fp2".to_string(), "192.168.1.100".to_string(), second_addr),
            provider: "provider-b".intern(),
            stream_channel: &test_channel(6002),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-second"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("second stream");
    // Now user is at limit: connections=1, counts.normal=1, max_connections=1
    assert_eq!(manager.user_connections(username).await, 1);

    // connection_admission_for_session for the PRESERVED session token should return
    // Exhausted so that eviction strategies can run and evict the preserved stream,
    // freeing a slot for the uncounted session to reactivate
    let admission = manager.connection_admission_for_session(username, 1, 0, "tok-uncounted").await;
    assert_eq!(
        admission.permission(),
        UserConnectionPermission::Exhausted,
        "uncounted session should not bypass admission when user is at limit; \
             bug: session exists -> Allowed -> strategy evaluation skipped"
    );
}

/// A cancel after the replacement commit returns must remove the
/// placeholder that call created through the caller-side guard:
/// the commit returns the effect and placeholder info before any
/// post-commit await, so ownership (and its guard) sits with the
/// caller from that return on.
#[tokio::test]
async fn replace_placeholder_cancel_after_return_removes_placeholder_via_caller_guard() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));

    let mut user = ProxyUserCredentials::default();
    user.username = "user-replace-cancel".to_string();
    user.max_connections = 2;

    let addr: SocketAddr = "127.0.0.1:55201".parse().unwrap();
    // A counted session without a stream makes the divergence
    // snapshot carry a kind, so the post-commit log would lock the
    // cache if it still ran inside the replacement call.
    let counted_token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-counted-nostream",
            virtual_id: 9301,
            provider: "provider-a",
            stream_url: "http://localhost/counted.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(&user.username).unwrap();
        let session = data.sessions.iter_mut().find(|s| s.token == counted_token).unwrap();
        session.lifecycle = PlaybackLifecycle::Active;
        data.increment_kind(ConnectionKind::Normal);
    }

    // The fixture must produce a nonempty snapshot, or the held
    // cache lock proves nothing about the replacement ordering.
    {
        let connections = manager.connections.read().await;
        let data = connections.by_key.get(&user.username).expect("fixture user");
        let snapshot = ActiveUserManager::collect_divergence_snapshot(data, &user.username)
            .expect("fixture produces a divergence snapshot");
        assert!(!snapshot.kinds.is_empty(), "fixture snapshot carries {} kinds", snapshot.kinds.len());
    }

    let cache_guard = manager.divergence_cache.lock().await;
    let task_manager = Arc::clone(&manager);
    let mut task_user = ProxyUserCredentials::default();
    task_user.username = user.username.clone();
    task_user.max_connections = 2;
    let username = user.username.clone();
    let (_admission, _effect, placeholder_info, post_commit) = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::spawn(async move {
            let addr: SocketAddr = "127.0.0.1:55202".parse().unwrap();
            task_manager
                .replace_playback_id_and_connection_admission_with_placeholder(
                    &task_user.username,
                    2,
                    0,
                    &addr,
                    "pb-replace-cancel",
                    true,
                    Some("tok-new"),
                    true,
                    Some(CreateUserSessionParams {
                        user: &task_user,
                        session_token: "tok-new",
                        virtual_id: 9302,
                        provider: "provider-a",
                        stream_url: "http://localhost/new.m3u8",
                        addr: &addr,
                        client_ip: "",
                        connection_permission: UserConnectionPermission::Allowed,
                        connection_kind: Some(ConnectionKind::Normal),
                        socket_bound: false,
                    }),
                )
                .await
        }),
    )
    .await
    .expect("replacement returns before the locked divergence cache")
    .expect("replacement task joins");
    assert!(
        session_identity(&manager, &username, "tok-new").await.is_some(),
        "the placeholder is committed when ownership passes to the caller"
    );
    let mut guard = PlaceholderCleanupGuard::new(Arc::clone(&manager), &username, "tok-new");
    if let Some((version, identity, true)) = placeholder_info {
        guard.arm_with_pending_generation(identity, version, post_commit.placeholder_pending_generation);
    }
    drop(guard);
    drop(cache_guard);
    for _ in 0..200 {
        if session_identity(&manager, &username, "tok-new").await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        session_identity(&manager, &username, "tok-new").await,
        None,
        "a caller cancel after the return removes the placeholder this call created"
    );
}

/// The replacement effect must reach the caller before any
/// post-commit await: a cancel during the divergence log otherwise
/// drops the effect nobody else can rebuild, because the old
/// session and stream rows are already gone from the table.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn replace_returns_effect_before_divergence_log_awaits() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));

    let mut user = ProxyUserCredentials::default();
    user.username = "user-replace-effect".to_string();
    user.max_connections = 2;

    let addr: SocketAddr = "127.0.0.1:55211".parse().unwrap();
    let counted_token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-effect-old",
            virtual_id: 9311,
            provider: "provider-a",
            stream_url: "http://localhost/old.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(&user.username).unwrap();
        let session = data.sessions.iter_mut().find(|s| s.token == counted_token).unwrap();
        session.lifecycle = PlaybackLifecycle::Active;
        session.playback_id = Some(Arc::from("pb-effect"));
        data.increment_kind(ConnectionKind::Normal);
    }
    // A second counted session without the playback id stays after
    // the replacement, so the collected divergence snapshot carries
    // a kind and the log call locks the cache.
    let other_token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-effect-other",
            virtual_id: 9313,
            provider: "provider-a",
            stream_url: "http://localhost/other.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(&user.username).unwrap();
        let session = data.sessions.iter_mut().find(|s| s.token == other_token).unwrap();
        session.lifecycle = PlaybackLifecycle::Active;
        data.increment_kind(ConnectionKind::Normal);
    }

    // The fixture must produce a nonempty snapshot, or the held
    // cache lock proves nothing about the replacement ordering.
    {
        let connections = manager.connections.read().await;
        let data = connections.by_key.get(&user.username).expect("fixture user");
        let snapshot = ActiveUserManager::collect_divergence_snapshot(data, &user.username)
            .expect("fixture produces a divergence snapshot");
        assert!(!snapshot.kinds.is_empty(), "fixture snapshot carries {} kinds", snapshot.kinds.len());
    }

    let cache_guard = manager.divergence_cache.lock().await;
    let task_manager = Arc::clone(&manager);
    let mut task_user = ProxyUserCredentials::default();
    task_user.username = user.username.clone();
    task_user.max_connections = 2;
    let task = tokio::spawn(async move {
        let addr: SocketAddr = "127.0.0.1:55212".parse().unwrap();
        task_manager
            .replace_playback_id_and_connection_admission_with_placeholder(
                &task_user.username,
                2,
                0,
                &addr,
                "pb-effect",
                true,
                Some("tok-effect-new"),
                true,
                Some(CreateUserSessionParams {
                    user: &task_user,
                    session_token: "tok-effect-new",
                    virtual_id: 9312,
                    provider: "provider-a",
                    stream_url: "http://localhost/new.m3u8",
                    addr: &addr,
                    client_ip: "",
                    connection_permission: UserConnectionPermission::Allowed,
                    connection_kind: Some(ConnectionKind::Normal),
                    socket_bound: false,
                }),
            )
            .await
    });
    let (_admission, effect, _placeholder_info, _post_commit) = tokio::time::timeout(Duration::from_millis(500), task)
        .await
        .expect("replacement effect must be returned before the divergence log parks on the cache lock")
        .expect("replacement task joins");
    drop(cache_guard);
    assert_eq!(effect.ended_session_tokens, vec!["tok-effect-old".to_string()]);
}

#[tokio::test]
async fn counted_mark_serializes_two_placeholders_at_limit() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55941".parse().unwrap();
    let user = test_user_credentials("counted-mark-user", 1, 0);
    for token in ["tok-counted-a", "tok-counted-b"] {
        manager
            .create_user_session(CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: 9042,
                provider: "provider-a",
                stream_url: "",
                addr: &addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(ConnectionKind::Normal),
                socket_bound: false,
            })
            .await;
    }
    // Both placeholders were admitted while uncounted; only the
    // first counted mark may take the single slot.
    assert!(manager.try_mark_grace_active_within_capacity("counted-mark-user", "tok-counted-a", 1, 0).await);
    assert_eq!(manager.user_connections("counted-mark-user").await, 1);
    assert!(!manager.try_mark_grace_active_within_capacity("counted-mark-user", "tok-counted-b", 1, 0).await);
    assert_eq!(manager.user_connections("counted-mark-user").await, 1, "the second mark stays uncounted");
    let second_state = {
        let connections = manager.connections.read().await;
        connections.by_key.get("counted-mark-user").and_then(|data| {
            data.sessions
                .iter()
                .find(|session| session.token == "tok-counted-b")
                .map(|session| (session.lifecycle.clone(), session.permission))
        })
    };
    assert_eq!(second_state, Some((PlaybackLifecycle::Prepared, UserConnectionPermission::Exhausted)));
    // An already counted session reports success without counting again.
    assert!(manager.try_mark_grace_active_within_capacity("counted-mark-user", "tok-counted-a", 1, 0).await);
    assert_eq!(manager.user_connections("counted-mark-user").await, 1);
    // Once the slot frees, the waiting placeholder counts.
    assert!(manager.terminate_session("counted-mark-user", "tok-counted-a").await);
    assert!(manager.try_mark_grace_active_within_capacity("counted-mark-user", "tok-counted-b", 1, 0).await);
    assert_eq!(manager.user_connections("counted-mark-user").await, 1);
    assert_eq!(manager.connection_accounting_for_test("counted-mark-user").await, Some((1, 0, Vec::new())));
}

#[tokio::test]
async fn try_mark_active_within_capacity_commits_counted_activation_once() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55953".parse().unwrap();
    let user = test_user_credentials("activate-mark-user", 1, 0);
    for token in ["tok-activate-a", "tok-activate-b"] {
        manager
            .create_user_session(CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: 9043,
                provider: "provider-a",
                stream_url: "",
                addr: &addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(ConnectionKind::Normal),
                socket_bound: false,
            })
            .await;
    }

    let session_a = manager.get_user_session("activate-mark-user", "tok-activate-a").await.expect("session a exists");
    assert!(
        manager
            .try_mark_active_within_capacity("activate-mark-user", "tok-activate-a", session_a.identity(), 1, 0)
            .await
    );
    let activated = manager.get_user_session("activate-mark-user", "tok-activate-a").await.expect("session a exists");
    assert_eq!(activated.lifecycle, PlaybackLifecycle::Active);
    assert_eq!(activated.permission, UserConnectionPermission::Allowed);
    assert_eq!(manager.user_connections("activate-mark-user").await, 1);
    // Repeating the activation reports success without counting again.
    assert!(
        manager
            .try_mark_active_within_capacity("activate-mark-user", "tok-activate-a", session_a.identity(), 1, 0)
            .await
    );
    assert_eq!(manager.user_connections("activate-mark-user").await, 1);

    // A stale identity commits nothing on the other session.
    let session_b = manager.get_user_session("activate-mark-user", "tok-activate-b").await.expect("session b exists");
    assert!(
        !manager
            .try_mark_active_within_capacity("activate-mark-user", "tok-activate-b", session_a.identity(), 1, 0)
            .await
    );
    let untouched = manager.get_user_session("activate-mark-user", "tok-activate-b").await.expect("session b exists");
    assert_eq!(untouched.lifecycle, PlaybackLifecycle::Prepared);
    // The matching identity still finds no free slot.
    assert!(
        !manager
            .try_mark_active_within_capacity("activate-mark-user", "tok-activate-b", session_b.identity(), 1, 0)
            .await
    );
    assert_eq!(manager.user_connections("activate-mark-user").await, 1);

    // A counted GraceActive session promotes without a second count.
    assert!(manager.terminate_session("activate-mark-user", "tok-activate-a").await);
    manager.mark_grace_active("activate-mark-user", "tok-activate-b").await;
    let grace_b = manager.get_user_session("activate-mark-user", "tok-activate-b").await.expect("session b exists");
    assert!(
        manager.try_mark_active_within_capacity("activate-mark-user", "tok-activate-b", grace_b.identity(), 1, 0).await
    );
    let promoted = manager.get_user_session("activate-mark-user", "tok-activate-b").await.expect("session b exists");
    assert_eq!(promoted.lifecycle, PlaybackLifecycle::Active);
    assert_eq!(promoted.permission, UserConnectionPermission::Allowed);
    assert_eq!(manager.user_connections("activate-mark-user").await, 1);
}

#[tokio::test]
async fn streamless_counted_session_is_eviction_candidate_and_ends_once() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55942".parse().unwrap();
    let user = test_user_credentials("streamless-user", 1, 0);
    let token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-streamless-tv",
            virtual_id: 9040,
            provider: "provider-a",
            stream_url: "",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    // A Prepared (uncounted) session holds no slot and is no candidate.
    assert_eq!(manager.get_eviction_candidates("streamless-user", "127.0.0.1").await.len(), 0);
    manager.mark_grace_active("streamless-user", &token).await;
    assert_eq!(manager.user_connections("streamless-user").await, 1);
    let session = manager.get_user_session("streamless-user", &token).await.expect("session exists");
    let candidates = manager.get_eviction_candidates("streamless-user", "127.0.0.1").await;
    assert_eq!(candidates.len(), 1, "counted streamless session is a candidate");
    assert_eq!(candidates[0].addr, addr);
    assert_eq!(candidates[0].virtual_id.get(), 9040);
    assert_eq!(candidates[0].client_ip, "127.0.0.1");
    assert_eq!(candidates[0].session_token.as_deref(), Some(token.as_str()));
    assert_eq!(candidates[0].session_identity, Some(session.identity()));
    // Ending the candidate releases the slot exactly once.
    assert!(manager.terminate_session_if_identity("streamless-user", &token, session.identity()).await);
    assert_eq!(manager.user_connections("streamless-user").await, 0);
    assert!(manager.get_user_session("streamless-user", &token).await.is_none());
    assert!(!manager.terminate_session_if_identity("streamless-user", &token, session.identity()).await);
    assert_eq!(manager.user_connections("streamless-user").await, 0);
    // Two counted streamless sessions sharing one address are no
    // singleton candidate.
    for shared_token in ["tok-shared-a", "tok-shared-b"] {
        manager
            .create_user_session(CreateUserSessionParams {
                user: &user,
                session_token: shared_token,
                virtual_id: 9040,
                provider: "provider-a",
                stream_url: "",
                addr: &addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(ConnectionKind::Normal),
                socket_bound: false,
            })
            .await;
        manager.mark_grace_active("streamless-user", shared_token).await;
    }
    assert_eq!(manager.get_eviction_candidates("streamless-user", "127.0.0.1").await.len(), 0);
}

#[tokio::test]
async fn streamless_candidate_timestamp_is_session_start_not_last_activity() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55961".parse().unwrap();
    let user = test_user_credentials("streamless-ts-user", 1, 0);
    let token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-streamless-ts",
            virtual_id: 9041,
            provider: "provider-a",
            stream_url: "",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    manager.mark_grace_active("streamless-ts-user", &token).await;
    {
        let mut connections = manager.connections.write().await;
        let session = connections
            .by_key
            .get_mut("streamless-ts-user")
            .unwrap()
            .sessions
            .iter_mut()
            .find(|s| s.token == token)
            .unwrap();
        session.started_at = 1_000;
        session.ts = 2_000;
    }
    let candidates = manager.get_eviction_candidates("streamless-ts-user", "127.0.0.1").await;
    assert_eq!(candidates.len(), 1, "counted streamless session is a candidate");
    assert_eq!(candidates[0].ts, 1_000, "candidate ranks by playback start, not last activity");
}

#[tokio::test]
async fn try_mark_active_stale_identity_keeps_stored_limits() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55962".parse().unwrap();
    let user = test_user_credentials("activate-limits-user", 1, 0);
    let token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-activate-limits",
            virtual_id: 9042,
            provider: "provider-a",
            stream_url: "",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let session = manager.get_user_session("activate-limits-user", &token).await.expect("session exists");
    let stale =
        crate::SessionIdentity { incarnation: session.incarnation + 1, binding_generation: session.binding_generation };
    assert!(!manager.try_mark_active_within_capacity("activate-limits-user", &token, stale, 5, 0).await);
    let stored_max = manager.connections.read().await.by_key.get("activate-limits-user").unwrap().max_connections;
    assert_eq!(stored_max, 1, "a fenced-out activation commits no limit update");
}

#[tokio::test]
async fn streamless_eviction_aborts_when_a_stream_attached_after_capture() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55963".parse().unwrap();
    let user = test_user_credentials("streamless-attach-user", 1, 0);
    let token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-streamless-attach",
            virtual_id: 9044,
            provider: "provider-a",
            stream_url: "",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    manager.mark_grace_active("streamless-attach-user", &token).await;
    let candidate = manager
        .get_eviction_candidates("streamless-attach-user", "127.0.0.1")
        .await
        .into_iter()
        .next()
        .expect("candidate exists");
    let target = crate::EvictionTarget {
        addr: candidate.addr,
        virtual_id: candidate.virtual_id,
        uid: candidate.uid,
        session_token: candidate.session_token.clone(),
        session_identity: candidate.session_identity,
        session_socket_bound: candidate.session_socket_bound,
    };
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut("streamless-attach-user").unwrap();
        data.streams.push(shared::model::StreamInfo::new(shared::model::StreamInfoParams {
            uid: 7,
            meter_uid: 7,
            username: "streamless-attach-user",
            addr: &addr,
            client_ip: "127.0.0.1",
            provider: "provider-a".intern(),
            stream_channel: test_channel(9044),
            user_agent: "ua".to_string(),
            country_code: None,
            session_token: Some(token.as_str()),
        }));
    }
    let outcome = manager
        .guard_and_terminate_eviction_session(
            "streamless-attach-user",
            &target,
            "127.0.0.1:55964".parse().unwrap(),
            Duration::from_secs(10),
            true,
        )
        .await;
    assert_eq!(outcome, crate::active_user_manager::EvictionOutcome::Survived);
    assert!(
        manager.get_user_session("streamless-attach-user", &token).await.is_some(),
        "a session that attached a stream after capture survives the fenced eviction"
    );
    assert!(!manager.is_session_ended(&token).await, "the refused eviction marks nothing ended");
}

/// Builds one counted streamless session and its eviction target.
async fn streamless_eviction_setup(
    manager: &ActiveUserManager,
    username: &str,
    token: &str,
    addr: &SocketAddr,
    virtual_id: u32,
    socket_bound: bool,
) -> crate::EvictionTarget {
    let user = test_user_credentials(username, 1, 0);
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: token,
            virtual_id,
            provider: "provider-a",
            stream_url: "",
            addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound,
        })
        .await;
    manager.mark_grace_active(username, token).await;
    let candidate = manager
        .get_eviction_candidates(username, "127.0.0.1")
        .await
        .into_iter()
        .next()
        .expect("streamless candidate exists");
    crate::EvictionTarget {
        addr: candidate.addr,
        virtual_id: candidate.virtual_id,
        uid: candidate.uid,
        session_token: candidate.session_token.clone(),
        session_identity: candidate.session_identity,
        session_socket_bound: candidate.session_socket_bound,
    }
}

#[tokio::test]
async fn refused_eviction_publishes_no_ended_marker() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55971".parse().unwrap();
    let protected_addr: SocketAddr = "127.0.0.1:55972".parse().unwrap();
    let target =
        streamless_eviction_setup(&manager, "refused-eviction-user", "tok-refused-eviction", &addr, 9045, false).await;
    let token = target.session_token.clone().expect("session token");
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut("refused-eviction-user").unwrap();
        data.streams.push(shared::model::StreamInfo::new(shared::model::StreamInfoParams {
            uid: 7,
            meter_uid: 7,
            username: "refused-eviction-user",
            addr: &addr,
            client_ip: "127.0.0.1",
            provider: "provider-a".intern(),
            stream_channel: test_channel(9045),
            user_agent: "ua".to_string(),
            country_code: None,
            session_token: Some(token.as_str()),
        }));
    }

    let outcome = manager
        .guard_and_terminate_eviction_session(
            "refused-eviction-user",
            &target,
            protected_addr,
            Duration::from_secs(10),
            true,
        )
        .await;
    assert_eq!(outcome, crate::active_user_manager::EvictionOutcome::Survived);
    assert!(
        manager.get_user_session("refused-eviction-user", &token).await.is_some(),
        "the retained session stays visible to live-session lookups"
    );
    assert!(!manager.is_session_ended(&token).await, "a refused eviction marks nothing ended");
    assert_eq!(manager.user_connections("refused-eviction-user").await, 1);
}

#[tokio::test]
async fn eviction_ends_session_guards_it_and_reports_already_gone_on_repeat() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55973".parse().unwrap();
    let protected_addr: SocketAddr = "127.0.0.1:55974".parse().unwrap();
    let target = streamless_eviction_setup(&manager, "evict-user", "tok-evict", &addr, 9046, false).await;
    let token = target.session_token.clone().expect("session token");

    let outcome = manager
        .guard_and_terminate_eviction_session("evict-user", &target, protected_addr, Duration::from_secs(10), true)
        .await;
    assert_eq!(outcome, crate::active_user_manager::EvictionOutcome::Ended);
    assert!(manager.get_user_session("evict-user", &token).await.is_none());
    assert!(manager.is_session_ended(&token).await, "an ended eviction marks the token ended");
    assert_eq!(manager.user_connections("evict-user").await, 0);

    let outcome = manager
        .guard_and_terminate_eviction_session("evict-user", &target, protected_addr, Duration::from_secs(10), true)
        .await;
    assert_eq!(outcome, crate::active_user_manager::EvictionOutcome::AlreadyGone);
}

#[tokio::test]
async fn eviction_after_address_release_reports_already_gone() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55975".parse().unwrap();
    let protected_addr: SocketAddr = "127.0.0.1:55976".parse().unwrap();
    let target = streamless_eviction_setup(&manager, "released-eviction-user", "tok-released", &addr, 9047, true).await;
    assert_eq!(manager.user_connections("released-eviction-user").await, 1);

    // The address release ends the sessions at the address before the
    // session-scoped termination runs.
    manager.terminate_sessions_for_addr("released-eviction-user", &addr).await;
    assert_eq!(manager.user_connections("released-eviction-user").await, 0);

    let outcome = manager
        .guard_and_terminate_eviction_session(
            "released-eviction-user",
            &target,
            protected_addr,
            Duration::from_secs(10),
            false,
        )
        .await;
    assert_eq!(
        outcome,
        crate::active_user_manager::EvictionOutcome::AlreadyGone,
        "a target the release already removed is gone, not surviving"
    );
}

#[tokio::test]
async fn streamless_candidate_uses_stored_client_ip() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "10.9.0.1:55954".parse().unwrap();
    let user = test_user_credentials("forwarded-ip-user", 1, 0);
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-forwarded",
            virtual_id: 9041,
            provider: "provider-a",
            stream_url: "",
            addr: &addr,
            client_ip: "203.0.113.9",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    manager.mark_grace_active("forwarded-ip-user", "tok-forwarded").await;

    let candidates = manager.get_eviction_candidates("forwarded-ip-user", "203.0.113.9").await;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].addr, addr);
    assert_eq!(candidates[0].client_ip, "203.0.113.9");
}

#[tokio::test]
async fn release_by_identity_returns_a_kept_session_to_preserved() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));

    let mut user = ProxyUserCredentials::default();
    user.username = "user-keep-release".to_string();
    user.max_connections = 1;
    let addr: SocketAddr = "127.0.0.1:55196".parse().unwrap();
    for (token, waits_for_provider) in [("tok-keep-grace", false), ("tok-keep-pending", true)] {
        let (_, identity, created) = manager
            .ensure_user_session_placeholder_with_identity(
                CreateUserSessionParams {
                    user: &user,
                    session_token: token,
                    virtual_id: 9208,
                    provider: "provider-a",
                    stream_url: "http://localhost/movie-a.ts",
                    addr: &addr,
                    client_ip: "",
                    connection_permission: UserConnectionPermission::GracePeriod,
                    connection_kind: Some(ConnectionKind::Normal),
                    socket_bound: false,
                },
                None,
                false,
            )
            .await;
        assert!(created);
        manager
            .media_started_flag(&user.username, token)
            .await
            .expect("session flag")
            .store(true, std::sync::atomic::Ordering::Release);
        let version = if waits_for_provider {
            manager
                .mark_pending_provider_with_transition_version(
                    &user.username,
                    token,
                    PendingProviderReason::GraceHold,
                    current_time_secs() + 60,
                )
                .await
                .expect("pending")
                .1
        } else {
            manager.mark_grace_active_with_transition_version(&user.username, token).await.expect("counted")
        };
        assert_eq!(manager.user_connections(&user.username).await, u32::from(!waits_for_provider));

        manager
            .release_unbound_session_reservation_with_identity(
                &user.username,
                token,
                Some(identity),
                Some(version),
                false,
            )
            .await;

        assert_eq!(manager.user_connections(&user.username).await, 0);
        let kept = manager.get_user_session(&user.username, token).await.expect("kept session stays live");
        assert_eq!(kept.lifecycle, PlaybackLifecycle::Preserved);
        assert_eq!(kept.permission, UserConnectionPermission::Allowed);
        assert!(kept.media_started.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(kept.provider.as_ref(), "provider-a");
    }
}
