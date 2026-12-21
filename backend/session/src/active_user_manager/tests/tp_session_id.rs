use super::{ActiveUserConnectionParams, ActiveUserManager, CreateUserSessionParams, PlaybackLifecycle};
use arc_swap::ArcSwapOption;
use shared::model::UserConnectionPermission;
use std::{net::SocketAddr, sync::Arc};
use tuliprox_core::model::{Config, ProxyUserCredentials};
use tuliprox_repository::GeoIp;

const USERNAME: &str = "alice";
const CLASSIC: &str = "198.51.100.1|agent-1|alice|42";
const MASTER_ONE: &str = "tp:start-1|alice|42";
const MASTER_TWO: &str = "tp:start-2|alice|42";

fn test_manager() -> ActiveUserManager {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(crate::EventManager::new());
    ActiveUserManager::new(&config, &geoip, &event_manager)
}

fn test_user() -> ProxyUserCredentials {
    let mut user = ProxyUserCredentials::default();
    user.username = USERNAME.to_string();
    user
}

fn addr() -> SocketAddr { "198.51.100.1:5000".parse().unwrap() }

fn params<'a>(
    user: &'a ProxyUserCredentials,
    addr: &'a SocketAddr,
    token: &'a str,
    tp_session_id: Option<Arc<str>>,
) -> CreateUserSessionParams<'a> {
    CreateUserSessionParams {
        user,
        session_token: token,
        virtual_id: 42,
        provider: "provider",
        stream_url: "http://localhost/live.m3u8",
        addr,
        client_ip: "198.51.100.1",
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(crate::ConnectionKind::Normal),
        socket_bound: false,
        tp_session_id,
        classic_fallback_token: Some(CLASSIC.to_string()),
    }
}

async fn session_tokens(manager: &ActiveUserManager) -> Vec<String> {
    let connections = manager.connections.read().await;
    let mut tokens: Vec<String> = connections
        .by_key
        .get(USERNAME)
        .map(|data| data.sessions.iter().map(|session| session.token.clone()).collect())
        .unwrap_or_default();
    tokens.sort();
    tokens
}

async fn bound_tp_id(manager: &ActiveUserManager, token: &str) -> Option<String> {
    let connections = manager.connections.read().await;
    connections
        .by_key
        .get(USERNAME)
        .and_then(|data| data.sessions.iter().find(|session| session.token == token))
        .and_then(|session| session.tp_session_id.as_deref().map(str::to_string))
}

#[tokio::test]
async fn header_then_missing_header_reuses_one_session() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    let created = manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await;
    assert_eq!(created, MASTER_ONE);

    let resolved = manager.resolve_session_token(USERNAME, 42, CLASSIC, CLASSIC, None).await;
    assert_eq!(resolved, MASTER_ONE);

    let reused = manager.create_user_session(params(&user, &addr, CLASSIC, None)).await;
    assert_eq!(reused, MASTER_ONE);
    assert_eq!(session_tokens(&manager).await, vec![MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn missing_then_header_adopts_classic_session_and_binds() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    let created = manager.create_user_session(params(&user, &addr, CLASSIC, None)).await;
    assert_eq!(created, CLASSIC);

    let adopted = manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await;
    assert_eq!(adopted, CLASSIC);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string()]);
    assert_eq!(bound_tp_id(&manager, CLASSIC).await.as_deref(), Some("start-1"));
}

#[tokio::test]
async fn header_less_request_adopts_neither_of_two_header_sessions() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await,
        MASTER_ONE
    );
    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_TWO, Some(Arc::from("start-2")))).await,
        MASTER_TWO
    );

    let resolved = manager.resolve_session_token(USERNAME, 42, CLASSIC, CLASSIC, None).await;
    assert_eq!(resolved, CLASSIC);

    let created = manager.create_user_session(params(&user, &addr, CLASSIC, None)).await;
    assert_eq!(created, CLASSIC);
    assert_eq!(
        session_tokens(&manager).await,
        vec![CLASSIC.to_string(), MASTER_ONE.to_string(), MASTER_TWO.to_string()]
    );
}

#[tokio::test]
async fn header_request_never_adopts_session_bound_to_another_id() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.create_user_session(params(&user, &addr, CLASSIC, None)).await, CLASSIC);
    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await,
        CLASSIC
    );
    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_TWO, Some(Arc::from("start-2")))).await,
        MASTER_TWO
    );
    assert_eq!(bound_tp_id(&manager, CLASSIC).await.as_deref(), Some("start-1"));
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string(), MASTER_TWO.to_string()]);
}

#[tokio::test]
async fn ended_header_session_is_not_adopted_by_header_less_request() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await,
        MASTER_ONE
    );
    manager.mark_session_ended(MASTER_ONE).await;

    let resolved = manager.resolve_session_token(USERNAME, 42, CLASSIC, CLASSIC, None).await;
    assert_eq!(resolved, CLASSIC);

    let created = manager.create_user_session(params(&user, &addr, CLASSIC, None)).await;
    assert_eq!(created, CLASSIC);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string(), MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn expired_header_session_is_not_adopted_by_header_less_request() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await,
        MASTER_ONE
    );
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(USERNAME).unwrap();
        data.sessions[0].lifecycle = PlaybackLifecycle::Expired;
    }

    let resolved = manager.resolve_session_token(USERNAME, 42, CLASSIC, CLASSIC, None).await;
    assert_eq!(resolved, CLASSIC);
}

#[tokio::test]
async fn concurrent_header_and_header_less_admission_creates_one_session() {
    let manager = Arc::new(test_manager());
    let user = Arc::new(test_user());
    let addr = addr();

    let header_manager = Arc::clone(&manager);
    let header_user = Arc::clone(&user);
    let header_join = tokio::spawn(async move {
        header_manager.create_user_session(params(&header_user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await
    });
    let plain_manager = Arc::clone(&manager);
    let plain_user = Arc::clone(&user);
    let plain_join =
        tokio::spawn(async move { plain_manager.create_user_session(params(&plain_user, &addr, CLASSIC, None)).await });

    let header_token = header_join.await.unwrap();
    let plain_token = plain_join.await.unwrap();
    assert_eq!(header_token, plain_token);
    let tokens = session_tokens(&manager).await;
    assert_eq!(tokens.len(), 1, "tokens: {tokens:?}");
    assert!(tokens[0] == MASTER_ONE || tokens[0] == CLASSIC, "tokens: {tokens:?}");
}

#[tokio::test]
async fn placeholder_header_request_adopts_classic_session_and_binds() {
    let manager = Arc::new(test_manager());
    let user = test_user();
    let addr = addr();

    let (_, classic_identity, created, classic_token) =
        manager.ensure_user_session_placeholder_with_identity(params(&user, &addr, CLASSIC, None), None, false).await;
    assert!(created);
    assert_eq!(classic_token, CLASSIC);

    let (_, adopted_identity, created, adopted_token) = manager
        .ensure_user_session_placeholder_with_identity(
            params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1"))),
            None,
            false,
        )
        .await;
    assert!(!created);
    assert_eq!(adopted_token, CLASSIC);
    assert_eq!(adopted_identity, classic_identity);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string()]);
    assert_eq!(bound_tp_id(&manager, CLASSIC).await.as_deref(), Some("start-1"));
}

#[tokio::test]
async fn grace_active_header_session_is_adopted_by_header_less_request() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await,
        MASTER_ONE
    );
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(USERNAME).unwrap();
        data.sessions[0].lifecycle = PlaybackLifecycle::GraceActive;
    }

    let reused = manager.create_user_session(params(&user, &addr, CLASSIC, None)).await;
    assert_eq!(reused, MASTER_ONE);
    assert_eq!(session_tokens(&manager).await, vec![MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn second_header_request_reuses_adopted_classic_session() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.create_user_session(params(&user, &addr, CLASSIC, None)).await, CLASSIC);
    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await,
        CLASSIC
    );

    let second = manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await;
    assert_eq!(second, CLASSIC);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string()]);
}

#[tokio::test]
async fn expired_classic_row_does_not_shadow_live_master_session() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.create_user_session(params(&user, &addr, CLASSIC, None)).await, CLASSIC);
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(USERNAME).unwrap();
        data.sessions[0].lifecycle = PlaybackLifecycle::Expired;
    }
    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await,
        MASTER_ONE
    );

    let resolved = manager.resolve_session_token(USERNAME, 42, CLASSIC, CLASSIC, None).await;
    assert_eq!(resolved, MASTER_ONE);

    let created = manager.create_user_session(params(&user, &addr, CLASSIC, None)).await;
    assert_eq!(created, MASTER_ONE);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string(), MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn ended_master_token_does_not_adopt_live_classic_session() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.create_user_session(params(&user, &addr, CLASSIC, None)).await, CLASSIC);
    manager.mark_session_ended(MASTER_ONE).await;

    let created = manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await;
    assert_eq!(created, MASTER_ONE);
    assert_eq!(bound_tp_id(&manager, CLASSIC).await, None);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string(), MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn playback_replacement_keeps_the_adopted_session() {
    let manager = Arc::new(test_manager());
    let user = test_user();
    let addr = addr();

    manager
        .ensure_user_session_placeholder_with_playback_id(params(&user, &addr, CLASSIC, None), Some("pb-adopt"))
        .await;
    let classic_identity = manager.get_user_session(USERNAME, CLASSIC).await.unwrap().identity();

    let (_, _, placeholder_info, _) = manager
        .replace_playback_id_and_connection_admission_with_placeholder(
            USERNAME,
            2,
            0,
            &addr,
            "pb-adopt",
            true,
            Some(MASTER_ONE),
            true,
            Some(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))),
        )
        .await;
    let (_, identity, _, effective_token) = placeholder_info.expect("placeholder info");
    assert_eq!(identity, classic_identity);
    assert_eq!(effective_token, CLASSIC);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string()]);
    assert_eq!(bound_tp_id(&manager, CLASSIC).await.as_deref(), Some("start-1"));
    assert!(!manager.is_session_ended(CLASSIC).await);
}

struct CaptureLogger;

static CAPTURED_LOGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static CAPTURE_LOGGER: CaptureLogger = CaptureLogger;
static CAPTURE_LOGGER_ONCE: std::sync::Once = std::sync::Once::new();

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool { metadata.level() <= log::Level::Debug }

    fn log(&self, record: &log::Record<'_>) {
        if let Ok(mut captured) = CAPTURED_LOGS.lock() {
            captured.push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

#[tokio::test]
async fn session_token_logs_do_not_contain_raw_tp_id() {
    CAPTURE_LOGGER_ONCE.call_once(|| {
        let _ = log::set_logger(&CAPTURE_LOGGER);
        log::set_max_level(log::LevelFilter::Debug);
    });
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(
        manager.create_user_session(params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1")))).await,
        MASTER_ONE
    );
    if let Ok(mut captured) = CAPTURED_LOGS.lock() {
        captured.clear();
    }
    let other_addr: SocketAddr = "198.51.100.9:5000".parse().unwrap();
    manager.update_session_addr(USERNAME, MASTER_ONE, &other_addr).await;

    let captured = CAPTURED_LOGS.lock().unwrap().clone();
    let session_logs: Vec<&String> = captured.iter().filter(|line| line.contains("Updated session")).collect();
    assert!(!session_logs.is_empty(), "captured logs: {captured:?}");
    for line in &session_logs {
        assert!(!line.contains("start-1"), "log line: {line}");
    }
    assert!(
        session_logs.iter().any(|line| line.contains(&tuliprox_core::model::session_token_for_log(MASTER_ONE))),
        "no hashed token in logs: {session_logs:?}"
    );
}

#[tokio::test]
async fn racing_header_admission_registers_both_requests_on_one_session() {
    use shared::utils::Internable;
    use std::borrow::Cow;

    let manager = Arc::new(test_manager());
    let user = Arc::new(test_user());
    let addr = addr();
    manager.add_connection(&addr).await;

    let header_manager = Arc::clone(&manager);
    let header_user = Arc::clone(&user);
    let header_join = tokio::spawn(async move {
        header_manager
            .replace_playback_id_and_connection_admission_with_placeholder(
                USERNAME,
                2,
                0,
                &addr,
                "pb-race",
                true,
                Some(MASTER_ONE),
                true,
                Some(params(&header_user, &addr, MASTER_ONE, Some(Arc::from("start-1")))),
            )
            .await
    });
    let plain_manager = Arc::clone(&manager);
    let plain_user = Arc::clone(&user);
    let plain_join = tokio::spawn(async move {
        plain_manager
            .replace_playback_id_and_connection_admission_with_placeholder(
                USERNAME,
                2,
                0,
                &addr,
                "pb-race",
                true,
                Some(CLASSIC),
                true,
                Some(params(&plain_user, &addr, CLASSIC, None)),
            )
            .await
    });

    let (_, _, header_info, _) = header_join.await.unwrap();
    let (_, _, plain_info, _) = plain_join.await.unwrap();
    let (_, header_identity, _, header_token) = header_info.expect("header placeholder info");
    let (_, plain_identity, _, plain_token) = plain_info.expect("plain placeholder info");
    assert_eq!(header_token, plain_token);
    assert_eq!(header_identity, plain_identity);
    assert_eq!(session_tokens(&manager).await, vec![header_token.clone()]);

    let fingerprint =
        tuliprox_core::model::Fingerprint::new("198.51.100.1|agent-1".to_string(), "198.51.100.1".to_string(), addr);
    let channel = super::test_channel(42);
    for (uid, token) in [(1u32, &header_token), (2u32, &plain_token)] {
        let info = manager
            .update_connection(ActiveUserConnectionParams {
                uid,
                meter_uid: 0,
                username: USERNAME,
                max_connections: 2,
                soft_connections: 0,
                connection_kind: crate::ConnectionKind::Normal,
                priority: 0,
                soft_priority: 0,
                fingerprint: &fingerprint,
                provider: "provider".intern(),
                stream_channel: &channel,
                user_agent: Cow::Borrowed("agent-1"),
                session_token: Some(token),
            })
            .await
            .expect("stream registration on the shared session");
        assert_eq!(info.session_token.as_deref(), Some(token.as_str()));
    }

    let connections = manager.connections.read().await;
    let data = connections.by_key.get(USERNAME).unwrap();
    assert_eq!(data.sessions.len(), 1);
    assert_eq!(data.streams.len(), 2);
    for stream in &data.streams {
        assert_eq!(stream.session_token.as_deref(), Some(header_token.as_str()));
    }
}
