use super::{
    create_provider_header_session, provider_header_test_manager, session_identity, test_adaptive_channel,
    test_channel, test_series_channel, ActiveUserConnectionParams, ActiveUserManager, CreateUserSessionParams,
    GraceResolutionFence, HistoryDecision, PendingProviderReason, PendingProviderState, PendingProviderWakeSource,
    PlaceholderCleanupGuard, PlaybackLifecycle, PlaybackSessionRegistration, UserConnectionData, UserSession,
};
use crate::{active_provider_manager::ConnectionKind, EventManager};
use arc_swap::ArcSwapOption;
use shared::{
    model::{ActiveUserConnectionChange, EventMessage, StreamInfo, UserConnectionPermission},
    utils::{current_time_secs, Internable},
};
use std::{borrow::Cow, collections::HashMap, net::SocketAddr, sync::Arc, task::Poll, time::Duration};
use tuliprox_core::model::{Config, Fingerprint, ProxyUserCredentials};
use tuliprox_repository::GeoIp;

#[tokio::test]
async fn target_scoped_session_lookup_does_not_use_same_virtual_id_from_other_target() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55499".parse().unwrap();
    let mut user = ProxyUserCredentials::default();
    user.username = "target-scoped-user".to_string();
    let mut target_one = test_channel(42);
    target_one.target_id = 1;
    let mut target_two = test_channel(42);
    target_two.target_id = 2;

    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-target-one",
            virtual_id: 42,
            provider: "provider",
            stream_url: "http://localhost/target-one.m3u8",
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
            session_token: "tok-target-two",
            virtual_id: 42,
            provider: "provider",
            stream_url: "http://localhost/target-two.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    {
        let mut connections = manager.connections.write().await;
        assert!(connections.by_key.contains_key(&user.username), "user connection data should exist");
        let Some(data) = connections.by_key.get_mut(&user.username) else {
            return;
        };
        data.streams.push(StreamInfo::new(shared::model::StreamInfoParams {
            uid: 1,
            meter_uid: 1,
            username: &user.username,
            addr: &addr,
            client_ip: "127.0.0.1",
            provider: "provider".intern(),
            stream_channel: target_one,
            user_agent: "ua".to_string(),
            country_code: None,
            session_token: Some("tok-target-one"),
        }));
        data.streams.push(StreamInfo::new(shared::model::StreamInfoParams {
            uid: 2,
            meter_uid: 2,
            username: &user.username,
            addr: &addr,
            client_ip: "127.0.0.1",
            provider: "provider".intern(),
            stream_channel: target_two,
            user_agent: "ua".to_string(),
            country_code: None,
            session_token: Some("tok-target-two"),
        }));
    }

    let session = manager.find_latest_session_for_target_stream(&user.username, 2, "input", 42, "tok-target-two").await;
    assert!(session.is_some(), "target-scoped session should resolve");
    let Some(session) = session else {
        return;
    };
    assert_eq!(session.token, "tok-target-two");
    assert!(manager
        .find_latest_session_for_target_stream(&user.username, 3, "input", 42, "tok-target-two")
        .await
        .is_none());
    assert!(manager
        .find_latest_session_for_target_stream(&user.username, 1, "input", 42, "tok-target-two")
        .await
        .is_none());
}

/// Session refresh normalizes Expired -> Prepared.
/// When a new request arrives on an expired session, the lifecycle should be
/// reset to Prepared so that full activation evaluation happens.
#[tokio::test]
async fn create_user_session_normalizes_expired_lifecycle() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55400".parse().unwrap();
    let mut user = ProxyUserCredentials::default();
    user.username = "user-lifecycle-refresh".to_string();

    // Create a session in Expired state directly via session manipulation
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.entry(user.username.clone()).or_insert_with(|| UserConnectionData::new(0, 1, 0));
        data.add_session(UserSession {
            token: "tok-refresh-expired".to_string(),
            transition_version: 1,
            virtual_id: 7001,
            provider: "provider-a".intern(),
            stream_url: "http://localhost/live.m3u8".intern(),
            provider_session_headers: HashMap::new(),
            provider_session_headers_host: None,
            media_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            user_agent_stream_index: None,
            addr,
            socket_bound: false,
            active_addrs: vec![addr],
            ts: current_time_secs(),
            started_at: current_time_secs(),
            permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            lifecycle: PlaybackLifecycle::Expired,
            ..Default::default()
        });
    }

    // Refresh the session via create_user_session
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-refresh-expired",
            virtual_id: 7001,
            provider: "provider-a",
            stream_url: "http://localhost/live.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let sessions = manager.connections.read().await;
    let data = sessions.by_key.get(&user.username).expect("user data should exist");
    let session = data.sessions.iter().find(|s| s.token == "tok-refresh-expired").expect("session");
    assert_eq!(
        session.lifecycle,
        PlaybackLifecycle::Prepared,
        "Expired session should normalize to Prepared on refresh"
    );
}

/// Session refresh does NOT normalize `PendingProvider`.
/// A `PendingProvider` session must not be reset — pending state must continue
/// until explicitly resolved via `activate_pending_provider` or `expire_pending_provider`.
#[tokio::test]
async fn create_user_session_does_not_normalize_pending_provider_lifecycle() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55401".parse().unwrap();
    let mut user = ProxyUserCredentials::default();
    user.username = "user-pending-lifecycle".to_string();

    // Create a session in PendingProvider state
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.entry(user.username.clone()).or_insert_with(|| UserConnectionData::new(0, 1, 0));
        data.add_session(UserSession {
            token: "tok-refresh-pending".to_string(),
            transition_version: 1,
            virtual_id: 7002,
            provider: "provider-a".intern(),
            stream_url: "http://localhost/live.m3u8".intern(),
            provider_session_headers: HashMap::new(),
            provider_session_headers_host: None,
            media_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            user_agent_stream_index: None,
            addr,
            socket_bound: false,
            active_addrs: vec![addr],
            ts: current_time_secs(),
            started_at: current_time_secs(),
            permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            lifecycle: PlaybackLifecycle::PendingProvider {
                data: PendingProviderState {
                    reason_code: PendingProviderReason::GraceHold,
                    created_at: current_time_secs(),
                    deadline: current_time_secs() + 30,
                    version: 1,
                    wake_source: None,
                },
            },
            ..Default::default()
        });
    }

    // Refresh the session via create_user_session
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-refresh-pending",
            virtual_id: 7002,
            provider: "provider-a",
            stream_url: "http://localhost/live.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let sessions = manager.connections.read().await;
    let data = sessions.by_key.get(&user.username).expect("user data should exist");
    let session = data.sessions.iter().find(|s| s.token == "tok-refresh-pending").expect("session");
    assert!(
        matches!(session.lifecycle, PlaybackLifecycle::PendingProvider { .. }),
        "PendingProvider session should NOT be normalized on refresh - pending wait must continue"
    );
}

/// `terminate_session` expires a session and removes it.
#[tokio::test]
async fn terminate_session_expires_and_removes_session() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55410".parse().unwrap();
    let mut user = ProxyUserCredentials::default();
    user.username = "user-terminate".to_string();
    user.max_connections = 2;

    let token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-terminate-test",
            virtual_id: 8001,
            provider: "provider-terminate",
            stream_url: "http://localhost/test.ts",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    // Verify session exists.
    let before = manager.get_and_update_user_session(&user.username, &token).await;
    assert!(before.is_some(), "session should exist before terminate");
    assert_eq!(before.as_ref().unwrap().lifecycle, PlaybackLifecycle::Prepared);

    // Terminate the session.
    manager.terminate_session(&user.username, &token).await;

    // Session should be gone.
    let after = manager.get_and_update_user_session(&user.username, &token).await;
    assert!(after.is_none(), "session should be removed after terminate");
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn terminate_session_promotes_soft_stream_after_releasing_capacity() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let normal_addr: SocketAddr = "127.0.0.1:55413".parse().unwrap();
    let soft_addr: SocketAddr = "127.0.0.1:55414".parse().unwrap();
    let soft_addr_two: SocketAddr = "127.0.0.1:55415".parse().unwrap();
    let normal_fp = Fingerprint::new("fp-terminate-normal".to_string(), "127.0.0.1".to_string(), normal_addr);
    let soft_fp = Fingerprint::new("fp-terminate-soft".to_string(), "127.0.0.1".to_string(), soft_addr);
    let soft_fp_two = Fingerprint::new("fp-terminate-soft-2".to_string(), "127.0.0.1".to_string(), soft_addr_two);
    let mut user = ProxyUserCredentials::default();
    user.username = "user-terminate-promote".to_string();
    user.max_connections = 1;
    user.soft_connections = 2;

    manager.add_connection(&normal_addr).await;
    manager.add_connection(&soft_addr).await;
    manager.add_connection(&soft_addr_two).await;

    let normal_token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-terminate-normal",
            virtual_id: 8101,
            provider: "provider-normal",
            stream_url: "http://localhost/normal.ts",
            addr: &normal_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let soft_token = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-terminate-soft",
            virtual_id: 8102,
            provider: "provider-soft",
            stream_url: "http://localhost/soft.ts",
            addr: &soft_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Soft),
            socket_bound: false,
        })
        .await;
    let soft_token_two = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-terminate-soft-2",
            virtual_id: 8103,
            provider: "provider-soft-2",
            stream_url: "http://localhost/soft-2.ts",
            addr: &soft_addr_two,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Soft),
            socket_bound: false,
        })
        .await;

    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 8101,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &normal_fp,
            provider: "provider-normal".intern(),
            stream_channel: &test_channel(8101),
            user_agent: Cow::Borrowed("ua-normal"),
            session_token: Some(&normal_token),
            history: HistoryDecision::default(),
        })
        .await
        .expect("normal stream should be registered");
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 8102,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Soft,
            priority: -5,
            soft_priority: 9,
            fingerprint: &soft_fp,
            provider: "provider-soft".intern(),
            stream_channel: &test_channel(8102),
            user_agent: Cow::Borrowed("ua-soft"),
            session_token: Some(&soft_token),
            history: HistoryDecision::default(),
        })
        .await
        .expect("soft stream should be registered");
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 8103,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Soft,
            priority: -3,
            soft_priority: 9,
            fingerprint: &soft_fp_two,
            provider: "provider-soft-2".intern(),
            stream_channel: &test_channel(8103),
            user_agent: Cow::Borrowed("ua-soft-2"),
            session_token: Some(&soft_token_two),
            history: HistoryDecision::default(),
        })
        .await
        .expect("second soft stream should be registered");

    {
        let mut connections = manager.connections.write().await;
        let connection_data = connections.by_key.get_mut(&user.username).expect("user data should exist");
        connection_data.soft_connections = 1;
    }

    manager.terminate_session(&user.username, &normal_token).await;

    let connections = manager.connections.read().await;
    let connection_data = connections.by_key.get(&user.username).expect("user data should remain inspectable");
    assert_eq!(connection_data.counts.normal, 1);
    assert_eq!(connection_data.counts.soft, 1);
    let promoted_uid = [8102_u32, 8103_u32]
        .into_iter()
        .find(|uid| connection_data.stream_kinds.get(uid) == Some(&ConnectionKind::Normal))
        .expect("one soft stream should be promoted to normal");
    let promoted_token = if promoted_uid == 8102 { soft_token.as_str() } else { soft_token_two.as_str() };
    let promoted_session = connection_data
        .sessions
        .iter()
        .find(|session| session.token == promoted_token)
        .expect("promoted soft session should remain");
    assert_eq!(promoted_session.connection_kind, Some(ConnectionKind::Normal));
    assert!(matches!(promoted_session.lifecycle, PlaybackLifecycle::Active));
}

#[tokio::test]
async fn mark_pending_provider_tracks_metadata_on_session() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55021".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "pending-user".to_string();

    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-pending",
            virtual_id: 1001,
            provider: "provider-a",
            stream_url: "http://provider/live/1001.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let _ =
        manager.mark_pending_provider(&user.username, "tok-pending", PendingProviderReason::GraceHold, 12_345).await;

    let session =
        manager.get_and_update_user_session(&user.username, "tok-pending").await.expect("session should exist");
    let PlaybackLifecycle::PendingProvider { data: pending } = &session.lifecycle else {
        panic!("pending provider should be tracked")
    };
    assert!(matches!(pending.reason_code, PendingProviderReason::GraceHold));
    assert_eq!(pending.deadline, 12_345);
    assert!(pending.created_at > 0);
    assert_eq!(pending.version, session.transition_version, "pending version follows the transition version");
    assert!(pending.wake_source.is_none());
}

#[tokio::test]
async fn activate_pending_provider_clears_pending_metadata() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55022".parse().unwrap_or_else(|_| unreachable!());
    let fingerprint = Fingerprint::new("fp-pending".to_string(), "127.0.0.1".to_string(), addr);
    let mut user = ProxyUserCredentials::default();
    user.username = "pending-activate".to_string();

    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-pending-activate",
            virtual_id: 1002,
            provider: "provider-a",
            stream_url: "http://provider/live/1002.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let _ = manager
        .mark_pending_provider(
            &user.username,
            "tok-pending-activate",
            PendingProviderReason::GraceHold,
            current_time_secs().saturating_add(30),
        )
        .await;

    let _ = manager
        .update_connection(ActiveUserConnectionParams {
            uid: 12,
            meter_uid: 0,
            username: &user.username,
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(1002),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-pending-activate"),
            history: HistoryDecision::default(),
        })
        .await;
    let transition_version = manager
        .get_user_session(&user.username, "tok-pending-activate")
        .await
        .expect("session should exist")
        .transition_version;
    manager
        .activate_pending_provider(
            &user.username,
            "tok-pending-activate",
            1,
            transition_version,
            PendingProviderWakeSource::Activated,
        )
        .await;

    let session = manager
        .get_and_update_user_session(&user.username, "tok-pending-activate")
        .await
        .expect("session should exist");
    assert!(session.lifecycle.is_counted());
    assert!(
        !matches!(session.lifecycle, PlaybackLifecycle::PendingProvider { .. }),
        "explicit pending resolution must clear pending provider state"
    );
}

#[tokio::test]
async fn activate_pending_provider_ignores_stale_version_after_replacement() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55023".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "pending-stale".to_string();

    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-pending-stale",
            virtual_id: 1003,
            provider: "provider-a",
            stream_url: "http://provider/live/1003.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let first_version = manager
        .mark_pending_provider(&user.username, "tok-pending-stale", PendingProviderReason::GraceHold, 5_000)
        .await
        .expect("first pending version should be created");
    let second_version = manager
        .mark_pending_provider(&user.username, "tok-pending-stale", PendingProviderReason::GraceHold, 6_000)
        .await
        .expect("second pending version should replace the first");
    assert!(second_version > first_version);

    let transition_version = manager
        .get_user_session(&user.username, "tok-pending-stale")
        .await
        .expect("session should exist")
        .transition_version;
    manager
        .activate_pending_provider(
            &user.username,
            "tok-pending-stale",
            first_version,
            transition_version,
            PendingProviderWakeSource::CapacityNotify,
        )
        .await;

    let session = manager
        .get_and_update_user_session(&user.username, "tok-pending-stale")
        .await
        .expect("session should still exist");
    let PlaybackLifecycle::PendingProvider { data: pending_data } = &session.lifecycle else {
        panic!("session should still be in PendingProvider after stale wakeup")
    };
    assert_eq!(pending_data.version, second_version);
    assert!(pending_data.wake_source.is_none());
    assert_eq!(session.permission, UserConnectionPermission::GracePeriod);
}

#[tokio::test]
async fn pending_version_stays_monotonic_across_activation() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55025".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "pending-monotonic".to_string();
    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-pending-monotonic",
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
    let (first_version, first_transition) = manager
        .mark_pending_provider_with_transition_version(
            &user.username,
            "tok-pending-monotonic",
            PendingProviderReason::GraceHold,
            5_000,
        )
        .await
        .expect("first mark");
    assert_eq!(first_version, first_transition, "pending version follows the transition version");
    manager
        .activate_pending_provider(
            &user.username,
            "tok-pending-monotonic",
            first_version,
            first_transition,
            PendingProviderWakeSource::CapacityNotify,
        )
        .await;
    let (second_version, second_transition) = manager
        .mark_pending_provider_with_transition_version(
            &user.username,
            "tok-pending-monotonic",
            PendingProviderReason::GraceHold,
            6_000,
        )
        .await
        .expect("second mark");
    assert_eq!(second_version, second_transition, "the second episode does not restart the pending version at 1");
    assert!(second_version > first_version, "pending versions increase across episodes");
    // A stale activation fenced by the first episode leaves the second pending.
    manager
        .activate_pending_provider(
            &user.username,
            "tok-pending-monotonic",
            first_version,
            second_transition,
            PendingProviderWakeSource::Timeout,
        )
        .await;
    let session = manager
        .get_and_update_user_session(&user.username, "tok-pending-monotonic")
        .await
        .expect("session should still exist");
    assert!(
        matches!(&session.lifecycle, PlaybackLifecycle::PendingProvider { data } if data.version == second_version),
        "stale first-episode fence must not activate the second episode"
    );
}

#[tokio::test]
async fn expire_pending_provider_marks_session_exhausted() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55024".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "pending-expire".to_string();

    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-pending-expire",
            virtual_id: 1004,
            provider: "provider-a",
            stream_url: "http://provider/live/1004.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let version = manager
        .mark_pending_provider(&user.username, "tok-pending-expire", PendingProviderReason::GraceHold, 6_000)
        .await
        .expect("pending version should be created");

    let transition_version = manager
        .get_user_session(&user.username, "tok-pending-expire")
        .await
        .expect("session should exist")
        .transition_version;
    manager
        .expire_pending_provider(
            &user.username,
            "tok-pending-expire",
            version,
            transition_version,
            PendingProviderWakeSource::Timeout,
        )
        .await;

    let session = manager
        .get_and_update_user_session(&user.username, "tok-pending-expire")
        .await
        .expect("session should still exist");
    assert_eq!(session.permission, UserConnectionPermission::Exhausted);
    assert!(!matches!(session.lifecycle, PlaybackLifecycle::PendingProvider { .. }));
    assert!(!session.lifecycle.is_counted());
}

#[tokio::test]
async fn resolve_grace_at_timeout_activates_only_one_of_two_pending_sessions() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
    let addr: SocketAddr = "127.0.0.1:55025".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "grace-timeout-race".to_string();
    user.max_connections = 1;

    let mut fences = Vec::new();
    for token in ["tok-grace-a", "tok-grace-b"] {
        let _ = manager
            .create_user_session(CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: 1005,
                provider: "provider-a",
                stream_url: "http://provider/live/1005.m3u8",
                addr: &addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::GracePeriod,
                connection_kind: Some(ConnectionKind::Normal),
                socket_bound: false,
            })
            .await;
        let version = manager
            .mark_pending_provider(&user.username, token, PendingProviderReason::GraceHold, 6_000)
            .await
            .expect("pending version should be created");
        let session =
            manager.get_and_update_user_session(&user.username, token).await.expect("pending session should exist");
        let identity = session.identity();
        let transition_version = session.transition_version;
        fences.push((token, identity, version, transition_version));
    }

    // A stale fence leaves the session untouched.
    let (token_a, identity_a, version_a, transition_a) = fences[0];
    manager
        .resolve_grace_at_timeout(
            &user.username,
            token_a,
            identity_a,
            GraceResolutionFence::PendingProvider { version: version_a + 99, transition_version: transition_a },
        )
        .await;
    let session = manager.get_and_update_user_session(&user.username, token_a).await.expect("session exists");
    assert!(matches!(session.lifecycle, PlaybackLifecycle::PendingProvider { .. }), "stale fence must not resolve");

    let resolve = |token: &'static str, identity: crate::SessionIdentity, version: u64, transition_version: u64| {
        let manager = Arc::clone(&manager);
        let username = user.username.clone();
        async move {
            manager
                .resolve_grace_at_timeout(
                    &username,
                    token,
                    identity,
                    GraceResolutionFence::PendingProvider { version, transition_version },
                )
                .await;
        }
    };
    let (first, _, _, _) = fences[0];
    let (second, identity_b, version_b, transition_b) = fences[1];
    tokio::join!(
        resolve(first, identity_a, version_a, transition_a),
        resolve(second, identity_b, version_b, transition_b)
    );

    let mut active = 0;
    let mut exhausted = 0;
    for token in ["tok-grace-a", "tok-grace-b"] {
        let session = manager.get_and_update_user_session(&user.username, token).await.expect("session exists");
        if session.lifecycle == PlaybackLifecycle::Active {
            active += 1;
        } else {
            assert_eq!(session.permission, UserConnectionPermission::Exhausted);
            exhausted += 1;
        }
    }
    assert_eq!(active, 1, "exactly one pending session may take the single slot");
    assert_eq!(exhausted, 1);
    assert_eq!(manager.user_connections(&user.username).await, 1);
}

#[tokio::test]
async fn resolve_grace_at_timeout_pending_activation_publishes_connection_count() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
    let mut user = ProxyUserCredentials::default();
    user.username = "grace-timeout-publish".to_string();
    user.max_connections = 1;
    let (identity, version, transition_version) =
        grace_pending_session(&manager, &user, "tok-grace-publish", ConnectionKind::Normal).await;
    let mut events = manager.events().get_event_channel();
    while events.try_recv().is_ok() {}

    // A stale timer publishes nothing.
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-publish",
            identity,
            GraceResolutionFence::PendingProvider { version: version + 99, transition_version },
        )
        .await;
    let mut stale_counts = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EventMessage::ActiveUser(ActiveUserConnectionChange::Connections(users, connections)) = event {
            stale_counts.push((users, connections));
        }
    }
    assert_eq!(stale_counts, Vec::<(usize, usize)>::new(), "a stale timer must not publish a count change");

    // The timeout taking the previously uncounted slot publishes it once.
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-publish",
            identity,
            GraceResolutionFence::PendingProvider { version, transition_version },
        )
        .await;
    let mut counts = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EventMessage::ActiveUser(ActiveUserConnectionChange::Connections(users, connections)) = event {
            counts.push((users, connections));
        }
    }
    assert_eq!(counts, vec![(1, 1)], "activating a pending session publishes the new connection count");
    assert_eq!(manager.user_connections(&user.username).await, 1);
}

async fn grace_pending_session(
    manager: &ActiveUserManager,
    user: &ProxyUserCredentials,
    token: &str,
    kind: ConnectionKind,
) -> (crate::SessionIdentity, u64, u64) {
    let addr: SocketAddr = "127.0.0.1:55026".parse().unwrap_or_else(|_| unreachable!());
    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user,
            session_token: token,
            virtual_id: 1006,
            provider: "provider-a",
            stream_url: "http://provider/live/1006.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::GracePeriod,
            connection_kind: Some(kind),
            socket_bound: false,
        })
        .await;
    let version = manager
        .mark_pending_provider(&user.username, token, PendingProviderReason::GraceHold, 6_000)
        .await
        .expect("pending version should be created");
    let session =
        manager.get_and_update_user_session(&user.username, token).await.expect("pending session should exist");
    let identity = session.identity();
    let transition_version = session.transition_version;
    (identity, version, transition_version)
}

/// Creates the counted Normal holder filling the single normal slot.
async fn grace_holder(manager: &ActiveUserManager, user: &ProxyUserCredentials) -> String {
    let addr: SocketAddr = "127.0.0.1:55027".parse().unwrap_or_else(|_| unreachable!());
    let token = "tok-grace-holder".to_string();
    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user,
            session_token: &token,
            virtual_id: 1007,
            provider: "provider-a",
            stream_url: "http://provider/live/1007.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::GracePeriod,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    manager.mark_grace_active(&user.username, &token).await;
    token
}

#[tokio::test]
async fn resolve_grace_at_timeout_counts_the_decided_kind_not_the_stored_kind() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
    let mut user = ProxyUserCredentials::default();
    user.username = "grace-decided-kind".to_string();
    user.max_connections = 1;
    user.soft_connections = 1;

    let holder = grace_holder(&manager, &user).await;
    let mut fences = Vec::new();
    for token in ["tok-grace-soft-a", "tok-grace-soft-b", "tok-grace-soft-c"] {
        fences.push((token, grace_pending_session(&manager, &user, token, ConnectionKind::Soft).await));
    }
    assert!(manager.terminate_session(&user.username, &holder).await, "holder ends before the timers fire");
    assert_eq!(manager.connection_accounting_for_test(&user.username).await, Some((0, 0, Vec::new())));

    let (
        (identity_a, version_a, transition_a),
        (identity_b, version_b, transition_b),
        (identity_c, version_c, transition_c),
    ) = (fences[0].1, fences[1].1, fences[2].1);

    // The normal slot is free, so the first timer decides Normal even
    // though the session stored a Soft admission kind.
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-soft-a",
            identity_a,
            GraceResolutionFence::PendingProvider { version: version_a, transition_version: transition_a },
        )
        .await;
    let session =
        manager.get_and_update_user_session(&user.username, "tok-grace-soft-a").await.expect("session exists");
    assert_eq!(session.lifecycle, PlaybackLifecycle::Active);
    assert_eq!(session.connection_kind, Some(ConnectionKind::Normal), "the decided kind is stored");
    assert_eq!(
        manager.connection_accounting_for_test(&user.username).await,
        Some((1, 0, Vec::new())),
        "the decided Normal kind is counted"
    );

    // Normal is full now; the second timer decides the single Soft slot.
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-soft-b",
            identity_b,
            GraceResolutionFence::PendingProvider { version: version_b, transition_version: transition_b },
        )
        .await;
    let session =
        manager.get_and_update_user_session(&user.username, "tok-grace-soft-b").await.expect("session exists");
    assert_eq!(session.lifecycle, PlaybackLifecycle::Active);
    assert_eq!(session.connection_kind, Some(ConnectionKind::Soft), "the decided Soft kind is stored");
    assert_eq!(manager.connection_accounting_for_test(&user.username).await, Some((1, 1, Vec::new())));

    // Both slots are taken: the third pending session must not activate.
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-soft-c",
            identity_c,
            GraceResolutionFence::PendingProvider { version: version_c, transition_version: transition_c },
        )
        .await;
    let session =
        manager.get_and_update_user_session(&user.username, "tok-grace-soft-c").await.expect("session exists");
    assert_ne!(session.lifecycle, PlaybackLifecycle::Active, "no slot is left for the third pending session");
    assert_eq!(session.permission, UserConnectionPermission::Exhausted);
    assert_eq!(manager.connection_accounting_for_test(&user.username).await, Some((1, 1, Vec::new())));
}

#[tokio::test]
async fn resolve_grace_at_timeout_stale_timer_does_not_rewrite_stored_limits() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
    let mut user = ProxyUserCredentials::default();
    user.username = "grace-stale-limits".to_string();
    user.max_connections = 1;
    user.soft_connections = 0;

    let _holder = grace_holder(&manager, &user).await;
    let (identity, version, transition_version) =
        grace_pending_session(&manager, &user, "tok-grace-stale", ConnectionKind::Normal).await;

    // A stale timer (wrong fence) must leave the live user's stored
    // limits untouched.
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-stale",
            identity,
            GraceResolutionFence::PendingProvider { version: version + 99, transition_version },
        )
        .await;

    let connections = manager.connections.read().await;
    let data = connections.by_key.get(&user.username).expect("user connections exist");
    assert_eq!(data.max_connections, 1, "a stale timer must not rewrite the stored max connections");
    assert_eq!(data.soft_connections, 0, "a stale timer must not rewrite the stored soft connections");
    let session = data.sessions.iter().find(|session| session.token == "tok-grace-stale").expect("session exists");
    assert!(
        matches!(session.lifecycle, PlaybackLifecycle::PendingProvider { .. }),
        "a stale timer must not resolve the session"
    );
}

#[tokio::test]
async fn resolve_grace_at_timeout_decides_with_stored_limits_not_arm_time_values() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
    let mut user = ProxyUserCredentials::default();
    user.username = "grace-stored-limits".to_string();
    user.max_connections = 1;
    user.soft_connections = 0;

    // The holder fills the single stored normal slot.
    let _holder = grace_holder(&manager, &user).await;
    let (identity, version, transition_version) =
        grace_pending_session(&manager, &user, "tok-grace-stored", ConnectionKind::Normal).await;

    // The decision runs under the stored limits (max 1, already
    // taken), so the pending session exhausts instead of activating
    // over the limit.
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-stored",
            identity,
            GraceResolutionFence::PendingProvider { version, transition_version },
        )
        .await;

    let session =
        manager.get_and_update_user_session(&user.username, "tok-grace-stored").await.expect("session exists");
    assert_ne!(session.lifecycle, PlaybackLifecycle::Active, "stored max 1 is already taken by the holder");
    assert_eq!(session.permission, UserConnectionPermission::Exhausted);
    assert_eq!(manager.connection_accounting_for_test(&user.username).await, Some((1, 0, Vec::new())));
}

#[tokio::test]
async fn resolve_grace_at_timeout_pending_fence_ignores_same_token_adoption() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
    let mut user = ProxyUserCredentials::default();
    user.username = "grace-adoption".to_string();
    user.max_connections = 1;

    let (identity, version, transition_version) =
        grace_pending_session(&manager, &user, "tok-grace-adopt", ConnectionKind::Normal).await;

    // A same-token retry adopts the standing pending session: the
    // identity and pending data version stay, only the transition
    // version advances.
    let addr: SocketAddr = "127.0.0.1:55028".parse().unwrap_or_else(|_| unreachable!());
    let _ = manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-grace-adopt",
            virtual_id: 1008,
            provider: "provider-a",
            stream_url: "http://provider/live/1008.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::GracePeriod,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    // The timer armed before the adoption must not resolve the retry.
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-adopt",
            identity,
            GraceResolutionFence::PendingProvider { version, transition_version },
        )
        .await;
    let session = manager.get_and_update_user_session(&user.username, "tok-grace-adopt").await.expect("session exists");
    assert!(
        matches!(session.lifecycle, PlaybackLifecycle::PendingProvider { .. }),
        "a pre-adoption timer must not resolve the adopted session"
    );

    // A fence captured after the adoption resolves normally.
    let fresh_transition = session.transition_version;
    assert_ne!(fresh_transition, transition_version, "adoption advanced the transition version");
    manager
        .resolve_grace_at_timeout(
            &user.username,
            "tok-grace-adopt",
            identity,
            GraceResolutionFence::PendingProvider { version, transition_version: fresh_transition },
        )
        .await;
    let session = manager.get_and_update_user_session(&user.username, "tok-grace-adopt").await.expect("session exists");
    assert_eq!(session.lifecycle, PlaybackLifecycle::Active, "the post-adoption fence resolves the session");
}

#[tokio::test]
async fn test_kicked_release_invalidates_removed_session_tokens() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let kicked_addr: SocketAddr = "127.0.0.1:55015".parse().unwrap();
    let survivor_addr: SocketAddr = "127.0.0.1:55016".parse().unwrap();
    let kicked_fingerprint = Fingerprint::new("fp-kicked".to_string(), "127.0.0.1".to_string(), kicked_addr);
    let survivor_fingerprint = Fingerprint::new("fp-survivor".to_string(), "127.0.0.1".to_string(), survivor_addr);
    let mut user = ProxyUserCredentials::default();
    user.username = String::from("kicked-user");
    user.max_connections = 1;

    manager.add_connection(&kicked_addr).await;
    manager.add_connection(&survivor_addr).await;

    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-kicked",
            virtual_id: 2015,
            provider: "provider-a",
            stream_url: "http://localhost/live-1.ts",
            addr: &kicked_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: true,
        })
        .await;
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-survivor",
            virtual_id: 2016,
            provider: "provider-a",
            stream_url: "http://localhost/live-2.ts",
            addr: &survivor_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: true,
        })
        .await;

    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 15,
            meter_uid: 0,
            username: &user.username,
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &kicked_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(2015),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-kicked"),
            history: HistoryDecision::default(),
        })
        .await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 16,
            meter_uid: 0,
            username: &user.username,
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &survivor_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_channel(2016),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-survivor"),
            history: HistoryDecision::default(),
        })
        .await;

    let removed = manager.release_connection_as_kicked(&kicked_addr).await;
    assert!(removed.addr_removed);
    assert_eq!(removed.removed_streams.len(), 1);
    assert_eq!(
        manager.connection_admission_for_session(&user.username, 1, 0, "tok-kicked").await.permission,
        UserConnectionPermission::Exhausted
    );
    assert_eq!(
        manager.connection_admission_for_session(&user.username, 1, 0, "tok-survivor").await.permission,
        UserConnectionPermission::Allowed
    );
}

#[tokio::test]
async fn test_same_session_token_refreshes_meter_metadata_on_reuse() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55031".parse().unwrap();
    let fingerprint = Fingerprint::new("fp-key-3".to_string(), "127.0.0.1".to_string(), addr);

    manager.add_connection(&addr).await;
    let first = manager
        .update_connection(ActiveUserConnectionParams {
            uid: 11,
            meter_uid: 101,
            username: "user1",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(3001),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-meter"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("initial stream should register");
    assert_eq!(first.uid, 11);
    assert_eq!(first.meter_uid, 101);

    let second = manager
        .update_connection(ActiveUserConnectionParams {
            uid: 22,
            meter_uid: 202,
            username: "user1",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-b".intern(),
            stream_channel: &test_adaptive_channel(3002),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-meter"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("reused stream should register");

    assert_eq!(second.uid, 11, "logical stream identity should stay stable on session reuse");
    assert_eq!(second.meter_uid, 202, "reused stream must refresh its meter mapping");

    let streams = manager.active_streams().await;
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].uid, 11);
    assert_eq!(streams[0].meter_uid, 202);
    assert_eq!(streams[0].provider.as_ref(), "provider-b");
    assert_eq!(streams[0].channel.virtual_id, 3002);
}

#[tokio::test]
async fn unlimited_user_can_open_same_and_different_live_streams_from_same_ip() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let username = "unlimited-same-ip";
    let client_ip = "10.9.0.1";
    let addrs = [
        "10.9.0.1:55101".parse::<SocketAddr>().unwrap(),
        "10.9.0.1:55102".parse::<SocketAddr>().unwrap(),
        "10.9.0.1:55103".parse::<SocketAddr>().unwrap(),
    ];
    let fingerprints = [
        Fingerprint::new("fp-unlimited-1".to_string(), client_ip.to_string(), addrs[0]),
        Fingerprint::new("fp-unlimited-2".to_string(), client_ip.to_string(), addrs[1]),
        Fingerprint::new("fp-unlimited-3".to_string(), client_ip.to_string(), addrs[2]),
    ];

    for addr in addrs {
        manager.add_connection(&addr).await;
    }

    for (idx, (fingerprint, virtual_id)) in fingerprints.iter().zip([4100, 4100, 4101]).enumerate() {
        let token = format!("tok-unlimited-{idx}");
        manager
            .update_connection(ActiveUserConnectionParams {
                uid: 410 + u32::try_from(idx).unwrap_or_default(),
                meter_uid: 0,
                username,
                max_connections: 0,
                soft_connections: 0,
                connection_kind: ConnectionKind::Normal,
                priority: 0,
                soft_priority: 0,
                fingerprint,
                provider: "provider-a".intern(),
                stream_channel: &test_channel(virtual_id),
                user_agent: Cow::Borrowed("ua"),
                session_token: Some(&token),
                history: HistoryDecision::default(),
            })
            .await
            .expect("unlimited stream should register");
    }

    assert_eq!(manager.user_connections(username).await, 3);
    assert_eq!(manager.active_streams().await.len(), 3);
    assert_eq!(manager.connection_admission(username, 0, 0).await.permission, UserConnectionPermission::Allowed);
    assert_eq!(
        manager.connection_admission_for_session(username, 0, 0, "tok-unlimited-new").await.permission,
        UserConnectionPermission::Allowed
    );
}

/// PR1 regression: two bodies with distinct request UIDs that map to the same
/// display stream must both clean up correctly. The current body path passes the
/// *display* UID (`stream_info.uid`) to cleanup, not the request UID. This test
/// asserts that the cleanup is request-affine — releasing the display UID twice
/// must drain both claims, and the second release must find the stream.
#[tokio::test]
async fn pr1_two_bodies_same_display_uid_both_cleanups_must_succeed() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55035".parse().unwrap();
    let fingerprint = Fingerprint::new("fp-pr1-display-vs-request".to_string(), "127.0.0.1".to_string(), addr);
    manager.add_connection(&addr).await;

    // Request 41 creates the display stream.
    let first = manager
        .update_connection(ActiveUserConnectionParams {
            uid: 41,
            meter_uid: 301,
            username: "user1",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(3006),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-pr1"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("first body should register");

    // Request 42 reuses the same playback (same session token, same channel).
    let second = manager
        .update_connection(ActiveUserConnectionParams {
            uid: 42,
            meter_uid: 302,
            username: "user1",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(3006),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-pr1"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("second body should register");

    // Both return the same display UID.
    assert_eq!(first.uid, second.uid, "display UID must be stable across requests");
    let display_uid = first.uid;

    // Fixed behavior: the body passes its own request UID to cleanup, not the display UID.
    // First body (request 41) finishes → should NOT remove the stream (request 42 still active).
    let removed_first = manager.release_stream_by_uid(&addr, 41).await;
    assert!(removed_first.is_none(), "first body cleanup must keep stream alive for second body");

    assert_eq!(manager.active_streams().await.len(), 1, "stream must survive first body cleanup");

    // Second body (request 42) finishes → should remove the stream (no more claims).
    let removed_second = manager.release_stream_by_uid(&addr, 42).await;
    assert!(removed_second.is_some(), "second body cleanup must find and remove the stream");
    assert_eq!(removed_second.unwrap().uid, display_uid);

    assert!(manager.active_streams().await.is_empty(), "no streams left after all bodies finish");
    assert_eq!(manager.active_users_and_connections().await, (0, 0));
}

#[tokio::test]
async fn connection_counts_are_broadcast_when_active_user_logging_is_disabled() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let mut events = event_manager.get_event_channel();
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55037".parse().unwrap();
    let fingerprint = Fingerprint::new("fp-count-events".to_string(), "127.0.0.1".to_string(), addr);
    manager.add_connection(&addr).await;
    manager.release_connection(&addr).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), events.recv()).await.is_err(),
        "closing an unowned socket must not broadcast unchanged connection counts"
    );
    manager.add_connection(&addr).await;
    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 48,
            meter_uid: 0,
            username: "event-user",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_series_channel(3048),
            user_agent: Cow::Borrowed("ua"),
            session_token: None,
            history: HistoryDecision::default(),
        })
        .await
        .expect("direct Series stream should register");

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("connection count update should be broadcast")
            .expect("event channel should remain open"),
        EventMessage::ActiveUser(ActiveUserConnectionChange::Connections(1, 1))
    );

    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 48,
            meter_uid: 0,
            username: "event-user",
            max_connections: 1,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_series_channel(3048),
            user_agent: Cow::Borrowed("ua"),
            session_token: None,
            history: HistoryDecision::default(),
        })
        .await
        .expect("same direct Series stream should be reused");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), events.recv()).await.is_err(),
        "unchanged connection counts must not broadcast another full snapshot"
    );

    manager.release_stream_by_uid(&addr, 48).await.expect("direct Series stream should release");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("released count update should be broadcast")
            .expect("event channel should remain open"),
        EventMessage::ActiveUser(ActiveUserConnectionChange::Connections(0, 0))
    );
}

#[tokio::test]
async fn update_session_provider_binding_updates_session_and_streams() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let addr: SocketAddr = "127.0.0.1:55140".parse().unwrap();
    let mut user = ProxyUserCredentials::default();
    user.username = String::from("user1");
    user.max_connections = 1;

    manager.add_connection(&addr).await;
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-binding",
            virtual_id: 100,
            provider: "account-b",
            stream_url: "http://example.com/vod/movie.mkv?token=account-b",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut("user1").expect("user connection data");
        data.streams.push(StreamInfo::new(shared::model::StreamInfoParams {
            uid: 1,
            meter_uid: 1,
            username: &user.username,
            addr: &addr,
            client_ip: "127.0.0.1",
            provider: "account-b".intern(),
            stream_channel: test_channel(100),
            user_agent: "ua".to_string(),
            country_code: None,
            session_token: Some("tok-binding"),
        }));
    }

    manager
        .update_session_provider_binding(
            "user1",
            "tok-binding",
            "account-a".intern(),
            "http://example.com/vod/movie.mkv?token=account-a".into(),
        )
        .await;

    let connections = manager.connections.read().await;
    let connection_data = connections.by_key.get("user1").expect("user connection data");
    assert_eq!(connection_data.sessions[0].provider.as_ref(), "account-a");
    assert_eq!(connection_data.sessions[0].stream_url.as_ref(), "http://example.com/vod/movie.mkv?token=account-a");
    assert_eq!(connection_data.streams[0].provider.as_ref(), "account-a");
}

#[tokio::test]
async fn session_activation_keeps_first_hls_slot_uncommitted_before_stream_registration() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let mut user = ProxyUserCredentials::default();
    user.username = String::from("user-hls-reserve");
    user.max_connections = 1;

    let first_addr: SocketAddr = "127.0.0.1:55180".parse().unwrap();
    let second_addr: SocketAddr = "127.0.0.1:55181".parse().unwrap();

    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-first",
            virtual_id: 9201,
            provider: "provider-a",
            stream_url: "http://localhost/live-a.m3u8",
            addr: &first_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-second",
            virtual_id: 9202,
            provider: "provider-a",
            stream_url: "http://localhost/live-b.m3u8",
            addr: &second_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let first_admission =
        manager.connection_admission_for_session_activation(&user.username, user.max_connections, 0, "tok-first").await;
    let second_admission = manager
        .connection_admission_for_session_activation(&user.username, user.max_connections, 0, "tok-second")
        .await;

    assert_eq!(first_admission.permission(), UserConnectionPermission::Allowed);
    assert_eq!(first_admission.kind(), Some(ConnectionKind::Normal));
    assert_eq!(second_admission.permission(), UserConnectionPermission::Allowed);

    let connections = manager.connections.read().await;
    let connection_data = connections.by_key.get(&user.username).expect("user connection data");
    assert_eq!(connection_data.connections, 0);
    assert_eq!(connection_data.counts.normal, 0);
    assert_eq!(connection_data.streams.len(), 0);
    assert!(connection_data
        .sessions
        .iter()
        .find(|session| session.token == "tok-first")
        .is_some_and(|session| !session.lifecycle.is_counted()));
    assert!(connection_data
        .sessions
        .iter()
        .find(|session| session.token == "tok-second")
        .is_some_and(|session| !session.lifecycle.is_counted()));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn binding_reserved_sessions_keeps_hard_and_soft_counts_stable() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let mut user = ProxyUserCredentials::default();
    user.username = String::from("user-hls-soft");
    user.max_connections = 1;
    user.soft_connections = 1;

    let first_addr: SocketAddr = "127.0.0.1:55182".parse().unwrap();
    let second_addr: SocketAddr = "127.0.0.1:55183".parse().unwrap();
    let first_fingerprint = Fingerprint::new("fp-hls-1".to_string(), "127.0.0.1".to_string(), first_addr);
    let second_fingerprint = Fingerprint::new("fp-hls-2".to_string(), "127.0.0.1".to_string(), second_addr);

    manager.add_connection(&first_addr).await;
    manager.add_connection(&second_addr).await;

    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-normal",
            virtual_id: 9203,
            provider: "provider-a",
            stream_url: "http://localhost/live-normal.m3u8",
            addr: &first_addr,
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
            virtual_id: 9204,
            provider: "provider-a",
            stream_url: "http://localhost/live-soft.m3u8",
            addr: &second_addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let first_admission = manager
        .connection_admission_for_session_activation(
            &user.username,
            user.max_connections,
            user.soft_connections,
            "tok-normal",
        )
        .await;
    assert_eq!(first_admission.permission(), UserConnectionPermission::Allowed);
    assert_eq!(first_admission.kind(), Some(ConnectionKind::Normal));

    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 401,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &first_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(9203),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-normal"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("reserved normal session should bind");

    let second_admission = manager
        .connection_admission_for_session_activation(
            &user.username,
            user.max_connections,
            user.soft_connections,
            "tok-soft",
        )
        .await;
    assert_eq!(second_admission.permission(), UserConnectionPermission::Allowed);
    assert_eq!(second_admission.kind(), Some(ConnectionKind::Soft));

    manager
        .update_connection(ActiveUserConnectionParams {
            uid: 402,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Soft,
            priority: 0,
            soft_priority: 0,
            fingerprint: &second_fingerprint,
            provider: "provider-a".intern(),
            stream_channel: &test_adaptive_channel(9204),
            user_agent: Cow::Borrowed("ua"),
            session_token: Some("tok-soft"),
            history: HistoryDecision::default(),
        })
        .await
        .expect("reserved soft session should bind");

    let connections = manager.connections.read().await;
    let connection_data = connections.by_key.get(&user.username).expect("user connection data");
    assert_eq!(connection_data.connections, 2);
    assert_eq!(connection_data.counts.normal, 1);
    assert_eq!(connection_data.counts.soft, 1);
    assert_eq!(connection_data.streams.len(), 2);
    assert_eq!(
        connection_data.stream_kinds.get(&401),
        Some(&ConnectionKind::Normal),
        "binding a reserved normal session must not increment counts twice"
    );
    assert_eq!(
        connection_data.stream_kinds.get(&402),
        Some(&ConnectionKind::Soft),
        "binding a reserved soft session must keep the soft classification"
    );
}

#[tokio::test]
async fn playback_transition_gate_serializes_same_session() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));

    let first_guard = manager.acquire_playback_transition("user-gated", "tok-gated").await;
    let second_manager = Arc::clone(&manager);
    let waiting = tokio::spawn(async move {
        let _second_guard = second_manager.acquire_playback_transition("user-gated", "tok-gated").await;
    });

    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        !waiting.is_finished(),
        "same-session transition gate should block a concurrent transition until the first completes"
    );

    drop(first_guard);
    tokio::time::timeout(Duration::from_millis(100), waiting)
        .await
        .expect("second transition should proceed once the first guard is released")
        .expect("second transition task should complete");
}

#[tokio::test]
async fn playback_transition_gate_cleanup_removes_idle_gates_on_next_acquire() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    let first_guard = manager.acquire_playback_transition("user-gated-cleanup", "tok-first").await;
    assert_eq!(manager.transition_gates.lock().await.len(), 1);
    drop(first_guard);

    let second_guard = manager.acquire_playback_transition("user-gated-cleanup", "tok-second").await;
    assert_eq!(manager.transition_gates.lock().await.len(), 1);
    drop(second_guard);
}

/// Kicked and evicted sessions are marked ended, also with the reentry guard disabled.
#[tokio::test]
async fn kicked_and_evicted_sessions_are_marked_ended() {
    let manager = provider_header_test_manager();
    let mut user = ProxyUserCredentials::default();
    user.username = "user-ended".to_string();
    create_provider_header_session(&manager, &user, "http://cdn.example/a/video.m3u8").await;
    let addr: SocketAddr = "127.0.0.1:55420".parse().unwrap_or_else(|_| unreachable!());

    assert!(!manager.is_session_ended("tok-host").await);
    assert!(manager.terminate_session(&user.username, "tok-host").await);
    assert!(!manager.is_session_ended("tok-host").await, "a plain terminate (e.g. manifest failure) is not an end");

    create_provider_header_session(&manager, &user, "http://cdn.example/a/video.m3u8").await;
    manager.terminate_sessions_for_addr(&user.username, &addr).await;
    assert!(manager.is_session_ended("tok-host").await);

    manager.mark_session_ended("tok-explicit").await;
    assert!(manager.is_session_ended("tok-explicit").await);
}

pub(in crate::active_user_manager::tests) async fn register_guarded_resource(
    manager: &ActiveUserManager,
    user: &ProxyUserCredentials,
    token: &str,
    uid: u32,
    requirement: &PlaybackSessionRegistration,
) -> Option<StreamInfo> {
    let addr = SocketAddr::from(([127, 0, 0, 1], 55500 + u16::try_from(uid).ok()?));
    let fingerprint = Fingerprint::new("guarded-player".to_string(), "127.0.0.1".to_string(), addr);
    manager
        .update_connection_with_session_registration(
            ActiveUserConnectionParams {
                uid,
                meter_uid: 0,
                username: &user.username,
                max_connections: user.max_connections,
                soft_connections: user.soft_connections,
                connection_kind: ConnectionKind::Normal,
                priority: user.priority,
                soft_priority: user.soft_priority,
                fingerprint: &fingerprint,
                provider: "provider-a".intern(),
                stream_channel: &test_adaptive_channel(7010),
                user_agent: Cow::Borrowed("guarded-player"),
                session_token: Some(token),
                history: HistoryDecision::default(),
            },
            Some(requirement),
        )
        .await
}

#[tokio::test]
async fn guarded_resource_registration_rejects_removed_and_replaced_sessions() -> Result<(), Box<dyn std::error::Error>>
{
    let manager = provider_header_test_manager();
    let mut user = ProxyUserCredentials::default();
    user.username = "registration-identity".to_string();
    user.max_connections = 1;
    create_provider_header_session(&manager, &user, "http://provider.example/index.m3u8").await;
    let identity = session_identity(&manager, &user.username, "tok-host").await.ok_or("session missing")?;
    let requirement = PlaybackSessionRegistration { identity, enforce_limits: true, grace_admitted: false };
    assert!(manager.terminate_session(&user.username, "tok-host").await);
    assert!(register_guarded_resource(&manager, &user, "tok-host", 1, &requirement).await.is_none());
    assert_eq!(manager.user_connections(&user.username).await, 0);
    assert!(manager.connections.read().await.key_by_addr.is_empty(), "rejection must not mutate socket registrations");
    create_provider_header_session(&manager, &user, "http://provider.example/index.m3u8").await;
    assert!(register_guarded_resource(&manager, &user, "tok-host", 2, &requirement).await.is_none());
    let current = PlaybackSessionRegistration {
        identity: session_identity(&manager, &user.username, "tok-host").await.ok_or("replacement missing")?,
        ..requirement
    };
    assert!(register_guarded_resource(&manager, &user, "tok-host", 3, &current).await.is_some());
    assert!(register_guarded_resource(&manager, &user, "tok-host", 4, &current).await.is_some());
    assert_eq!(manager.user_connections(&user.username).await, 1, "parallel resources share one user admission");
    Ok(())
}

#[tokio::test]
async fn session_end_wakes_waiters_without_polling() -> Result<(), Box<dyn std::error::Error>> {
    let manager = Arc::new(provider_header_test_manager());
    let mut user = ProxyUserCredentials::default();
    user.username = "session-end-waiter".to_string();
    create_provider_header_session(&manager, &user, "http://provider.example/index.m3u8").await;
    let identity = session_identity(&manager, &user.username, "tok-host").await.ok_or("session missing")?;
    let waiter = {
        let manager = Arc::clone(&manager);
        let username = user.username.clone();
        tokio::spawn(async move { manager.wait_for_playback_session_end(&username, "tok-host", identity).await })
    };
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished(), "a current session must keep the waiter pending");
    assert!(manager.terminate_session(&user.username, "tok-host").await);
    tokio::time::timeout(Duration::from_secs(1), waiter).await??;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn member_binding_change_wakes_session_end_waiters_but_rewrite_does_not() -> Result<(), Box<dyn std::error::Error>>
{
    let manager = Arc::new(provider_header_test_manager());
    let mut user = ProxyUserCredentials::default();
    user.username = "member-binding-waiter".to_string();
    create_provider_header_session(&manager, &user, "http://provider.example/index.m3u8").await;
    let binding_a = crate::MemberBinding {
        group_vid: 50,
        member_vid: 501,
        member_index: 0,
        input_name: "provider-input".intern(),
        member_title: "Member 1".intern(),
        provider: "provider-a".intern(),
    };
    manager.bind_member(&user.username, "tok-host", binding_a.clone()).await;
    let identity = session_identity(&manager, &user.username, "tok-host").await.ok_or("session missing")?;

    let waiter = manager.wait_for_playback_session_end(&user.username, "tok-host", identity);
    tokio::pin!(waiter);
    assert_eq!(futures::poll!(waiter.as_mut()), Poll::Pending);

    // Identical rewrite must signal nothing: waiter stays pending
    manager.bind_member(&user.username, "tok-host", binding_a).await;
    assert_eq!(futures::poll!(waiter.as_mut()), Poll::Pending);

    // Changing member binding advances generation and must wake waiter
    let binding_b = crate::MemberBinding {
        group_vid: 50,
        member_vid: 502,
        member_index: 1,
        input_name: "provider-input-b".intern(),
        member_title: "Member 2".intern(),
        provider: "provider-b".intern(),
    };
    manager.bind_member(&user.username, "tok-host", binding_b).await;
    assert_eq!(tokio::time::timeout(Duration::from_millis(50), waiter).await, Ok(()));
    Ok(())
}

#[tokio::test]
async fn guarded_resource_registration_rechecks_user_capacity_at_commit() -> Result<(), Box<dyn std::error::Error>> {
    let manager = provider_header_test_manager();
    let mut user = ProxyUserCredentials::default();
    user.username = "registration-capacity".to_string();
    user.max_connections = 1;
    create_provider_header_session(&manager, &user, "http://provider.example/index.m3u8").await;
    let first = PlaybackSessionRegistration {
        identity: session_identity(&manager, &user.username, "tok-host").await.ok_or("session missing")?,
        enforce_limits: true,
        grace_admitted: false,
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], 55421));
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "second-session",
            virtual_id: 7011,
            provider: "provider-a",
            stream_url: "http://provider.example/other.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let second = PlaybackSessionRegistration {
        identity: session_identity(&manager, &user.username, "second-session").await.ok_or("second session missing")?,
        enforce_limits: true,
        grace_admitted: false,
    };
    assert!(register_guarded_resource(&manager, &user, "tok-host", 5, &first).await.is_some());
    assert!(register_guarded_resource(&manager, &user, "second-session", 6, &second).await.is_none());
    assert_eq!(manager.user_connections(&user.username).await, 1);
    assert!(
        manager.playback_session_is_current(&user.username, "second-session", second.identity).await,
        "capacity rejection does not terminate an otherwise valid session"
    );
    Ok(())
}

#[tokio::test]
async fn bind_member_sessionless_stream_reaches_stream_info() {
    let manager = provider_header_test_manager();
    let user = super::test_user_credentials("alice", 2, 0);

    let session_token = "tok-sessionless-ts";
    manager
        .bind_member(
            &user.username,
            session_token,
            crate::MemberBinding {
                group_vid: 100,
                member_vid: 200,
                member_index: 0,
                input_name: "member-input".into(),
                member_title: "Member 1".into(),
                provider: "provider-1".into(),
            },
        )
        .await;

    let addr: SocketAddr = "127.0.0.1:55422".parse().unwrap();
    let fingerprint = Fingerprint::new("fp-1".to_string(), "127.0.0.1".to_string(), addr);
    manager.add_connection(&addr).await;

    let mut channel = test_channel(100);
    channel.group_virtual_id = Some(100);

    let stream_info = manager
        .update_connection(ActiveUserConnectionParams {
            uid: 1,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Normal,
            priority: user.priority,
            soft_priority: user.soft_priority,
            fingerprint: &fingerprint,
            provider: "provider-1".intern(),
            stream_channel: &channel,
            user_agent: Cow::Borrowed("ua"),
            session_token: Some(session_token),
            history: HistoryDecision::default(),
        })
        .await
        .expect("stream should register");

    let member_info = stream_info
        .member_info
        .expect("member_info should be present for sessionless stream bound before registration");
    assert_eq!(member_info.member_vid, Some(200));
    assert_eq!(member_info.provider.as_ref(), "provider-1");
    assert_eq!(member_info.title.as_ref(), "Member 1");
    assert_eq!(member_info.input_name.as_ref(), "member-input");
}

#[tokio::test]
async fn a_joining_viewer_keeps_the_member_of_the_shared_group_stream_known() {
    let manager = provider_header_test_manager();
    let mut channel = test_channel(100);
    channel.group_virtual_id = Some(100);
    channel.shared = true;
    let target_id = channel.target_id;
    let binding = crate::MemberBinding {
        group_vid: 100,
        member_vid: 200,
        member_index: 0,
        input_name: "member-input".into(),
        member_title: "Member 1".into(),
        provider: "provider-1".into(),
    };
    manager.bind_member("alice", "tok-alice", binding).await;

    let mut addrs = Vec::new();
    let hls = shared::model::StreamChannel { item_type: shared::model::PlaylistItemType::LiveHls, ..channel.clone() };
    for (uid, name, token, channel, member) in [
        (1, "alice", "tok-alice", &channel, Some(200)),
        (2, "bob", "tok-bob", &channel, Some(200)),
        (3, "carol", "tok-carol", &hls, None),
        (4, "alice", "tok-alice-hls", &hls, None),
    ] {
        let user = super::test_user_credentials(name, 2, 0);
        let addr: SocketAddr = format!("127.0.0.1:{}", 55430 + uid).parse().unwrap();
        let fingerprint = Fingerprint::new(format!("fp-{uid}"), "127.0.0.1".to_string(), addr);
        manager.add_connection(&addr).await;
        let stream = manager
            .update_connection(ActiveUserConnectionParams {
                uid,
                meter_uid: 0,
                username: name,
                max_connections: user.max_connections,
                soft_connections: user.soft_connections,
                connection_kind: ConnectionKind::Normal,
                priority: user.priority,
                soft_priority: user.soft_priority,
                fingerprint: &fingerprint,
                provider: "provider-1".intern(),
                stream_channel: channel,
                user_agent: Cow::Borrowed("ua"),
                session_token: Some(token),
                history: HistoryDecision::default(),
            })
            .await
            .expect("stream should register");
        assert_eq!(stream.member_info.and_then(|member| member.member_vid), member, "{token}");
        addrs.push(addr);
    }

    let moved = shared::model::StreamMemberInfo {
        title: "Member 2".into(),
        input_name: "member-input".into(),
        provider: "provider-2".into(),
        member_vid: Some(201),
    };
    manager.update_shared_group_provider(target_id, 100, "provider-2".into(), Some(moved)).await;
    let mut members: Vec<_> = manager
        .active_streams()
        .await
        .into_iter()
        .map(|stream| (stream.uid, stream.member_info.and_then(|member| member.member_vid)))
        .collect();
    members.sort_unstable();
    assert_eq!(members.iter().map(|(_, member)| *member).collect::<Vec<_>>(), [Some(201), Some(201), None, None]);

    manager.release_connection(&addrs[0]).await;
    assert_eq!(manager.shared_group_member(target_id, 100).await, Some(201));
    manager.release_connection(&addrs[1]).await;
    assert_eq!(manager.shared_group_member(target_id, 100).await, None);
}

#[tokio::test]
async fn bind_member_and_provider_with_identity_rejects_stale_binding_generation_and_preserves_state() {
    let manager = Arc::new(provider_header_test_manager());
    let user = super::test_user_credentials("alice", 2, 0);
    let addr: SocketAddr = "127.0.0.1:55423".parse().unwrap();
    let token = "tok-group-bind-stale";
    let initial_url = "http://provider-rep.example/live/1.ts";

    let (_, snapshot_identity, _) = manager
        .ensure_user_session_placeholder_with_identity(
            CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: 100,
                provider: "provider-rep",
                stream_url: initial_url,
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

    let winning_binding = crate::MemberBinding {
        group_vid: 100,
        member_vid: 201,
        member_index: 0,
        input_name: "provider-a".intern(),
        member_title: "Member A".intern(),
        provider: "provider-a".intern(),
    };
    let winning_url: Arc<str> = "http://provider-a.example/live/201.ts".into();
    let (winning_identity, winning_version) = manager
        .bind_member_and_provider_with_identity(
            &user.username,
            token,
            winning_binding.clone(),
            "provider-a".intern(),
            Arc::clone(&winning_url),
            snapshot_identity,
        )
        .await
        .expect("current identity must bind both member and provider");
    assert_eq!(winning_identity.incarnation, snapshot_identity.incarnation);
    assert!(winning_identity.binding_generation > snapshot_identity.binding_generation);
    assert_eq!(winning_version, 2);

    // Concurrent request still holds snapshot_identity (same incarnation, older binding_generation).
    let stale_binding = crate::MemberBinding {
        group_vid: 100,
        member_vid: 202,
        member_index: 1,
        input_name: "provider-b".intern(),
        member_title: "Member B".intern(),
        provider: "provider-b".intern(),
    };
    let stale_result = manager
        .bind_member_and_provider_with_identity(
            &user.username,
            token,
            stale_binding,
            "provider-b".intern(),
            "http://provider-b.example/live/202.ts".into(),
            snapshot_identity,
        )
        .await;
    assert_eq!(stale_result, None, "stale binding_generation must be rejected");

    let session = manager.get_user_session(&user.username, token).await.expect("session must remain");
    assert_eq!(session.member_binding, Some(winning_binding));
    assert_eq!(session.provider.as_ref(), "provider-a");
    assert_eq!(session.stream_url.as_ref(), winning_url.as_ref());
    assert_eq!(session.identity(), winning_identity);
}

#[tokio::test]
async fn bind_member_and_provider_with_identity_updates_both_fields_and_advances_binding_generation() {
    let manager = Arc::new(provider_header_test_manager());
    let user = super::test_user_credentials("bob", 2, 0);
    let addr: SocketAddr = "127.0.0.1:55424".parse().unwrap();
    let token = "tok-group-bind-ok";

    let (_, snapshot_identity, _) = manager
        .ensure_user_session_placeholder_with_identity(
            CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: 101,
                provider: "provider-rep",
                stream_url: "http://provider-rep.example/live/1.ts",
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

    let binding = crate::MemberBinding {
        group_vid: 101,
        member_vid: 301,
        member_index: 0,
        input_name: "provider-x".intern(),
        member_title: "Member X".intern(),
        provider: "provider-x".intern(),
    };
    let member_url: Arc<str> = "http://provider-x.example/live/301.ts".into();

    let (updated_identity, updated_version) = manager
        .bind_member_and_provider_with_identity(
            &user.username,
            token,
            binding.clone(),
            "provider-x".intern(),
            Arc::clone(&member_url),
            snapshot_identity,
        )
        .await
        .expect("current identity must succeed");

    assert_eq!(updated_identity.incarnation, snapshot_identity.incarnation);
    assert!(updated_identity.binding_generation > snapshot_identity.binding_generation);
    assert_eq!(updated_version, 2);

    let session = manager.get_user_session(&user.username, token).await.expect("session exists");
    assert_eq!(session.member_binding, Some(binding));
    assert_eq!(session.provider.as_ref(), "provider-x");
    assert_eq!(session.stream_url.as_ref(), member_url.as_ref());
    assert_eq!(session.identity(), updated_identity);
    assert_eq!(session.transition_version, updated_version);
}

#[tokio::test]
async fn instant_grace_session_stays_registrable_after_refresh_at_the_limit() -> Result<(), Box<dyn std::error::Error>>
{
    let manager = Arc::new(provider_header_test_manager());
    let mut user = ProxyUserCredentials::default();
    user.username = "instant-grace-registration".to_string();
    user.max_connections = 1;
    let addr = SocketAddr::from(([127, 0, 0, 1], 55_480));
    let session_params = |token: &'static str, permission| CreateUserSessionParams {
        user: &user,
        session_token: token,
        virtual_id: 7010,
        provider: "provider-a",
        stream_url: "http://provider.example/live/1.ts",
        addr: &addr,
        client_ip: "",
        connection_permission: permission,
        connection_kind: Some(ConnectionKind::Normal),
        socket_bound: false,
    };

    // The running playback holds the only slot.
    manager.create_user_session(session_params("tok-running", UserConnectionPermission::Allowed)).await;
    let running = PlaybackSessionRegistration {
        identity: session_identity(&manager, &user.username, "tok-running").await.ok_or("running session missing")?,
        enforce_limits: true,
        grace_admitted: false,
    };
    assert!(register_guarded_resource(&manager, &user, "tok-running", 1, &running).await.is_some());
    assert_eq!(manager.user_connections(&user.username).await, 1);

    // The switch is admitted through an instant grace grant.
    assert!(manager.grant_grace(&user.username).await);
    let (_, identity, _) = manager
        .ensure_user_session_placeholder_with_identity(
            session_params("tok-switch", UserConnectionPermission::GracePeriod),
            None,
            true,
        )
        .await;
    // Refreshing the grace session while the old playback still counts re-evaluates it at the limit.
    let refreshed =
        manager.get_and_update_user_session(&user.username, "tok-switch").await.ok_or("refresh: switch missing")?;
    assert_eq!(refreshed.permission, UserConnectionPermission::Exhausted);
    manager.mark_grace_active(&user.username, "tok-switch").await;
    // A later refresh while the grace window runs must not re-evaluate the grace session either.
    let refreshed_again = manager
        .get_and_update_user_session(&user.username, "tok-switch")
        .await
        .ok_or("second refresh: switch missing")?;
    assert_eq!(refreshed_again.permission, UserConnectionPermission::GracePeriod);

    let session = manager
        .get_user_session(&user.username, "tok-switch")
        .await
        .ok_or("the grace-active switch must stay a live session")?;
    assert_eq!(session.lifecycle, PlaybackLifecycle::GraceActive);
    assert_eq!(session.permission, UserConnectionPermission::GracePeriod);
    let switch = PlaybackSessionRegistration { identity, enforce_limits: true, grace_admitted: true };
    assert!(
        register_guarded_resource(&manager, &user, "tok-switch", 2, &switch).await.is_some(),
        "the grace-admitted switch must register its stream"
    );
    Ok(())
}

#[tokio::test]
async fn stale_identity_termination_keeps_pending_binding_and_session() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55501".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "stale-binding-user".to_string();
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-stale-binding",
            virtual_id: 7001,
            provider: "provider-a",
            stream_url: "http://provider/live/7001.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let stale_identity =
        session_identity(&manager, &user.username, "tok-stale-binding").await.expect("session identity before binding");
    let binding = crate::MemberBinding {
        group_vid: 70,
        member_vid: 701,
        member_index: 0,
        input_name: "provider-input".intern(),
        member_title: "Member 1".intern(),
        provider: "provider-a".intern(),
    };
    manager.bind_member(&user.username, "tok-stale-binding", binding.clone()).await;
    let current_identity =
        session_identity(&manager, &user.username, "tok-stale-binding").await.expect("session identity after binding");
    assert!(current_identity.binding_generation > stale_identity.binding_generation);
    {
        let connections = manager.connections.read().await;
        let (_, pending, _) = connections
            .pending_member_bindings
            .get("tok-stale-binding")
            .expect("pending binding stored for the new incarnation");
        assert_eq!(*pending, binding);
    }

    let terminated = manager.terminate_session_if_identity(&user.username, "tok-stale-binding", stale_identity).await;
    assert!(!terminated, "stale incarnation must not terminate the current session");
    {
        let connections = manager.connections.read().await;
        let (_, pending, _) = connections
            .pending_member_bindings
            .get("tok-stale-binding")
            .expect("stale termination must keep the pending binding");
        assert_eq!(*pending, binding);
    }
    assert_eq!(
        session_identity(&manager, &user.username, "tok-stale-binding").await,
        Some(current_identity),
        "session stays unchanged after stale termination"
    );

    assert!(manager.terminate_session_if_identity(&user.username, "tok-stale-binding", current_identity).await);
    assert_eq!(session_identity(&manager, &user.username, "tok-stale-binding").await, None);
    assert!(!manager.connections.read().await.pending_member_bindings.contains_key("tok-stale-binding"));
}

#[tokio::test]
async fn stale_version_release_keeps_pending_binding() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);
    let addr: SocketAddr = "127.0.0.1:55502".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "stale-release-user".to_string();
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-stale-release",
            virtual_id: 7002,
            provider: "provider-a",
            stream_url: "http://provider/live/7002.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let binding = crate::MemberBinding {
        group_vid: 70,
        member_vid: 702,
        member_index: 0,
        input_name: "provider-input".intern(),
        member_title: "Member 2".intern(),
        provider: "provider-a".intern(),
    };
    manager.bind_member(&user.username, "tok-stale-release", binding.clone()).await;
    let session = manager.get_user_session(&user.username, "tok-stale-release").await.expect("session exists");
    let current_version = session.transition_version;

    manager
        .release_unbound_session_reservation(&user.username, "tok-stale-release", Some(current_version + 999), false)
        .await;
    {
        let connections = manager.connections.read().await;
        let (_, pending, _) = connections
            .pending_member_bindings
            .get("tok-stale-release")
            .expect("stale release must keep the pending binding");
        assert_eq!(*pending, binding);
    }
    let session = manager.get_user_session(&user.username, "tok-stale-release").await.expect("session stays");
    assert_eq!(session.transition_version, current_version, "stale release changed no session state");

    manager
        .release_unbound_session_reservation(&user.username, "tok-stale-release", Some(current_version), false)
        .await;
    assert!(
        !manager.connections.read().await.pending_member_bindings.contains_key("tok-stale-release"),
        "current release clears the pending binding"
    );
}

fn pending_binding() -> crate::MemberBinding {
    crate::MemberBinding {
        group_vid: 70,
        member_vid: 703,
        member_index: 0,
        input_name: "provider-input".intern(),
        member_title: "Member 3".intern(),
        provider: "provider-a".intern(),
    }
}

async fn insert_pending_binding(manager: &ActiveUserManager, token: &str) {
    manager
        .connections
        .write()
        .await
        .pending_member_bindings
        .insert(token.to_string(), (std::time::Instant::now() + Duration::from_secs(60), pending_binding(), 0));
}

#[tokio::test]
async fn release_unbound_reservation_removes_binding_without_session() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    insert_pending_binding(&manager, "tok-no-user-release").await;
    manager.release_unbound_session_reservation("no-such-user", "tok-no-user-release", None, false).await;
    assert!(
        !manager.connections.read().await.pending_member_bindings.contains_key("tok-no-user-release"),
        "a missing user leaves no owner for the binding"
    );

    let addr: SocketAddr = "127.0.0.1:55503".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "release-missing-user".to_string();
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-present-release",
            virtual_id: 7003,
            provider: "provider-a",
            stream_url: "http://provider/live/7003.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    insert_pending_binding(&manager, "tok-absent-release").await;
    manager.release_unbound_session_reservation(&user.username, "tok-absent-release", None, false).await;
    assert!(
        !manager.connections.read().await.pending_member_bindings.contains_key("tok-absent-release"),
        "a missing session leaves no owner for the binding"
    );
    assert!(
        manager.get_user_session(&user.username, "tok-present-release").await.is_some(),
        "the present session stays untouched"
    );
}

#[tokio::test]
async fn terminate_session_removes_binding_without_session() {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(EventManager::new());
    let manager = ActiveUserManager::new(&config, &geoip, &event_manager);

    insert_pending_binding(&manager, "tok-no-user-terminate").await;
    assert!(!manager.terminate_session("no-such-user", "tok-no-user-terminate").await);
    assert!(
        !manager.connections.read().await.pending_member_bindings.contains_key("tok-no-user-terminate"),
        "a missing user leaves no owner for the binding"
    );

    let addr: SocketAddr = "127.0.0.1:55504".parse().unwrap_or_else(|_| unreachable!());
    let mut user = ProxyUserCredentials::default();
    user.username = "terminate-missing-user".to_string();
    manager
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: "tok-present-terminate",
            virtual_id: 7004,
            provider: "provider-a",
            stream_url: "http://provider/live/7004.m3u8",
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    insert_pending_binding(&manager, "tok-absent-terminate").await;
    assert!(!manager.terminate_session(&user.username, "tok-absent-terminate").await);
    assert!(
        !manager.connections.read().await.pending_member_bindings.contains_key("tok-absent-terminate"),
        "a missing session leaves no owner for the binding"
    );
    assert!(
        manager.get_user_session(&user.username, "tok-present-terminate").await.is_some(),
        "the present session stays untouched"
    );
}

#[tokio::test]
async fn placeholder_cleanup_guard_drop_ends_armed_session_only() {
    let manager = Arc::new(provider_header_test_manager());
    let mut user = ProxyUserCredentials::default();
    user.username = "guard-user".to_string();
    create_provider_header_session(&manager, &user, "http://cdn.example/a/video.m3u8").await;
    let identity = session_identity(&manager, &user.username, "tok-host").await.expect("session identity");
    let version =
        manager.get_user_session(&user.username, "tok-host").await.expect("session present").transition_version;

    let mut guard = PlaceholderCleanupGuard::new(Arc::clone(&manager), &user.username, "tok-host");
    guard.arm(identity, version);
    drop(guard);
    for _ in 0..200 {
        if session_identity(&manager, &user.username, "tok-host").await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        session_identity(&manager, &user.username, "tok-host").await,
        None,
        "dropping an armed guard ends exactly its incarnation"
    );

    create_provider_header_session(&manager, &user, "http://cdn.example/a/video.m3u8").await;
    let retry_identity = session_identity(&manager, &user.username, "tok-host").await.expect("retry session");
    assert_ne!(retry_identity, identity, "the retry is a new incarnation");
    let retry_version =
        manager.get_user_session(&user.username, "tok-host").await.expect("retry session present").transition_version;
    let mut guard = PlaceholderCleanupGuard::new(Arc::clone(&manager), &user.username, "tok-host");
    guard.arm(retry_identity, retry_version);
    guard.disarm();
    drop(guard);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        session_identity(&manager, &user.username, "tok-host").await,
        Some(retry_identity),
        "a disarmed guard never ends the session it handed over"
    );
}

#[tokio::test]
async fn placeholder_guard_cleanup_spares_session_adopted_by_a_retry() {
    let manager = Arc::new(provider_header_test_manager());
    let mut user = ProxyUserCredentials::default();
    user.username = "guard-retry-user".to_string();
    create_provider_header_session(&manager, &user, "http://cdn.example/a/video.m3u8").await;
    let identity = session_identity(&manager, &user.username, "tok-host").await.expect("session identity");
    let version =
        manager.get_user_session(&user.username, "tok-host").await.expect("session present").transition_version;

    let mut guard = PlaceholderCleanupGuard::new(Arc::clone(&manager), &user.username, "tok-host");
    guard.arm(identity, version);
    // A same-token retry adopts the placeholder before the
    // dropped guard's cleanup task runs: adoption preserves the
    // identity and advances only the transition version.
    let addr: std::net::SocketAddr = "127.0.0.1:55421".parse().unwrap_or_else(|_| unreachable!());
    manager.update_session_addr(&user.username, "tok-host", &addr).await;
    assert_eq!(
        session_identity(&manager, &user.username, "tok-host").await,
        Some(identity),
        "adoption keeps the incarnation"
    );
    drop(guard);
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        session_identity(&manager, &user.username, "tok-host").await,
        Some(identity),
        "the stale cleanup must not terminate the adopted retry session"
    );

    // The fence itself: the stale version is refused, the
    // current version terminates exactly this incarnation.
    assert!(
        !manager.terminate_session_if_identity_and_version(&user.username, "tok-host", identity, version).await,
        "a stale transition version must not terminate"
    );
    let current_version =
        manager.get_user_session(&user.username, "tok-host").await.expect("session still present").transition_version;
    assert!(current_version > version, "adoption advanced the version: {current_version} <= {version}");
    assert!(
        manager.terminate_session_if_identity_and_version(&user.username, "tok-host", identity, current_version).await,
        "the current version terminates the incarnation"
    );
    assert_eq!(session_identity(&manager, &user.username, "tok-host").await, None);
}

#[tokio::test]
async fn placeholder_guard_rearmed_after_own_pending_mark_removes_the_session() {
    let manager = Arc::new(provider_header_test_manager());
    let mut user = ProxyUserCredentials::default();
    user.username = "guard-rearm-user".to_string();
    create_provider_header_session(&manager, &user, "http://cdn.example/a/video.m3u8").await;
    let identity = session_identity(&manager, &user.username, "tok-host").await.expect("session identity");
    let version =
        manager.get_user_session(&user.username, "tok-host").await.expect("session present").transition_version;

    let mut guard = PlaceholderCleanupGuard::new(Arc::clone(&manager), &user.username, "tok-host");
    guard.arm(identity, version);
    // The activation's own grace materialization advances the
    // transition version; the guard must follow it so a cancel
    // after the mark still ends the placeholder it created.
    let (_, transition_version) = manager
        .mark_pending_provider_with_transition_version(
            &user.username,
            "tok-host",
            PendingProviderReason::GraceHold,
            current_time_secs() + 60,
        )
        .await
        .expect("pending mark applies");
    assert!(transition_version > version, "the own mark advanced the version");
    guard.rearm_version(transition_version);
    drop(guard);
    for _ in 0..200 {
        if manager.get_user_session(&user.username, "tok-host").await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        manager.get_user_session(&user.username, "tok-host").await.is_none(),
        "a guard rearmed after its own mark ends the counted placeholder"
    );
}

#[tokio::test]
async fn stale_fenced_terminate_keeps_newer_pending_binding_without_session() {
    let manager = Arc::new(provider_header_test_manager());
    let mut user = ProxyUserCredentials::default();
    user.username = "guard-binding-user".to_string();
    create_provider_header_session(&manager, &user, "http://cdn.example/a/video.m3u8").await;
    let identity = session_identity(&manager, &user.username, "tok-host").await.expect("session identity");
    let version =
        manager.get_user_session(&user.username, "tok-host").await.expect("session present").transition_version;

    // The placeholder goes away through another path, then a
    // newer same-token request stages its member binding before
    // any session exists again.
    assert!(manager.terminate_session(&user.username, "tok-host").await, "first session ends");
    let binding = pending_binding();
    manager.bind_member(&user.username, "tok-host", binding.clone()).await;
    assert!(
        manager.connections.read().await.pending_member_bindings.contains_key("tok-host"),
        "newer binding staged without a session"
    );

    // The stale fenced cleanup finds no session: it must not
    // delete the newer binding it never owned.
    assert!(
        !manager.terminate_session_if_identity_and_version(&user.username, "tok-host", identity, version).await,
        "stale cleanup terminates nothing"
    );
    let connections = manager.connections.read().await;
    let (_, pending, _) = connections
        .pending_member_bindings
        .get("tok-host")
        .expect("newer pending binding survives stale cleanup without a session");
    assert_eq!(*pending, binding);
}

#[tokio::test]
async fn placeholder_guard_dropped_without_runtime_context_still_cleans_up() {
    let manager = Arc::new(provider_header_test_manager());
    let mut user = ProxyUserCredentials::default();
    user.username = "guard-off-runtime-user".to_string();
    create_provider_header_session(&manager, &user, "http://cdn.example/a/video.m3u8").await;
    let identity = session_identity(&manager, &user.username, "tok-host").await.expect("session identity");
    let version =
        manager.get_user_session(&user.username, "tok-host").await.expect("session present").transition_version;

    let mut guard = PlaceholderCleanupGuard::new(Arc::clone(&manager), &user.username, "tok-host");
    guard.arm(identity, version);
    // Drop on a plain thread with no Tokio runtime context: the
    // guard must fall back to the handle captured at creation.
    std::thread::spawn(move || drop(guard)).join().expect("drop thread");
    for _ in 0..200 {
        if session_identity(&manager, &user.username, "tok-host").await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        session_identity(&manager, &user.username, "tok-host").await,
        None,
        "an armed guard dropped off-runtime still ends its placeholder"
    );
}

#[tokio::test]
async fn ensure_placeholder_reports_created_only_for_the_inserting_call() {
    let manager = Arc::new(provider_header_test_manager());
    let user = super::test_user_credentials("alice", 2, 0);
    let addr: SocketAddr = "127.0.0.1:55425".parse().unwrap();
    let params = CreateUserSessionParams {
        user: &user,
        session_token: "tok-created-flag",
        virtual_id: 102,
        provider: "provider-rep",
        stream_url: "http://provider-rep.example/live/1.ts",
        addr: &addr,
        client_ip: "",
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        socket_bound: false,
    };

    let (first_version, first_identity, first_created) =
        manager.ensure_user_session_placeholder_with_identity(params, None, false).await;
    assert_eq!((first_version, first_created), (1, true), "the inserting call reports created");

    let params = CreateUserSessionParams {
        user: &user,
        session_token: "tok-created-flag",
        virtual_id: 102,
        provider: "provider-rep",
        stream_url: "http://provider-rep.example/live/1.ts",
        addr: &addr,
        client_ip: "",
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        socket_bound: false,
    };
    let (second_version, second_identity, second_created) =
        manager.ensure_user_session_placeholder_with_identity(params, None, false).await;
    assert_eq!((second_version, second_created), (2, false), "the adopting call reports not created");
    assert_eq!(second_identity, first_identity, "adoption keeps the same incarnation");
}
