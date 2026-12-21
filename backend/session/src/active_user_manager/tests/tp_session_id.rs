use super::{ActiveUserManager, CreateUserSessionParams, PlaybackLifecycle};
use arc_swap::ArcSwapOption;
use shared::model::UserConnectionPermission;
use std::{net::SocketAddr, sync::Arc};
use tuliprox_core::model::{Config, Fingerprint, ProxyUserCredentials};
use tuliprox_repository::GeoIp;

const USERNAME: &str = "alice";
const CLASSIC_KEY: &str = "198.51.100.1|agent-1";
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

fn fingerprint(tp: Option<&str>) -> Fingerprint {
    Fingerprint::new(CLASSIC_KEY.to_string(), "198.51.100.1".to_string(), addr()).with_tp_session_id(tp.map(Arc::from))
}

fn params<'a>(
    user: &'a ProxyUserCredentials,
    addr: &'a SocketAddr,
    token: &'a str,
    socket_bound: bool,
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
        socket_bound,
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

#[tokio::test]
async fn header_then_header_less_same_fingerprint_same_token_one_slot() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    let identity = manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await;
    assert_eq!(identity, "tp:start-1");
    let token = format!("{identity}|{USERNAME}|42");
    assert_eq!(token, MASTER_ONE);
    assert_eq!(manager.create_user_session(params(&user, &addr, &token, false)).await, MASTER_ONE);

    let identity = manager.resolve_identity(USERNAME, &fingerprint(None)).await;
    assert_eq!(identity, "tp:start-1");
    let token = format!("{identity}|{USERNAME}|42");
    assert_eq!(manager.create_user_session(params(&user, &addr, &token, false)).await, MASTER_ONE);
    assert_eq!(session_tokens(&manager).await, vec![MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn two_ids_on_one_fingerprint_header_less_gets_classic_identity() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, "tp:start-1");
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-2"))).await, "tp:start-2");
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_TWO, false)).await, MASTER_TWO);

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, CLASSIC_KEY);
    assert_eq!(manager.create_user_session(params(&user, &addr, CLASSIC, false)).await, CLASSIC);
    assert_eq!(
        session_tokens(&manager).await,
        vec![CLASSIC.to_string(), MASTER_ONE.to_string(), MASTER_TWO.to_string()]
    );
}

#[tokio::test]
async fn header_less_only_classic_token_is_byte_identical() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    let identity = manager.resolve_identity(USERNAME, &fingerprint(None)).await;
    assert_eq!(identity, CLASSIC_KEY);
    let token = format!("{identity}|{USERNAME}|42");
    assert_eq!(token, CLASSIC);
    assert_eq!(manager.create_user_session(params(&user, &addr, &token, false)).await, CLASSIC);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string()]);
}

#[tokio::test]
async fn header_less_session_is_not_merged_into_later_header_session() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, CLASSIC_KEY);
    assert_eq!(manager.create_user_session(params(&user, &addr, CLASSIC, false)).await, CLASSIC);

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, "tp:start-1");
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string(), MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn socket_bound_and_catchup_tokens_keep_scope_with_tp_identity() {
    let manager = test_manager();
    let user = test_user();
    let addr_one: SocketAddr = "198.51.100.1:5000".parse().unwrap();
    let addr_two: SocketAddr = "198.51.100.1:5001".parse().unwrap();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, "tp:start-1");
    let socket_one = "tp:start-1@198.51.100.1:5000|alice|42";
    let socket_two = "tp:start-1@198.51.100.1:5001|alice|42";
    assert_eq!(manager.create_user_session(params(&user, &addr_one, socket_one, true)).await, socket_one);
    assert_eq!(manager.create_user_session(params(&user, &addr_two, socket_two, true)).await, socket_two);

    let catchup_one = "catchup|tp:start-1|alice|42|archive|1";
    let catchup_two = "catchup|tp:start-1|alice|42|archive|2";
    assert_eq!(manager.create_user_session(params(&user, &addr_one, catchup_one, false)).await, catchup_one);
    assert_eq!(manager.create_user_session(params(&user, &addr_one, catchup_two, false)).await, catchup_two);

    assert_eq!(
        session_tokens(&manager).await,
        vec![catchup_one.to_string(), catchup_two.to_string(), socket_one.to_string(), socket_two.to_string()]
    );
}

#[tokio::test]
async fn sealed_hls_tp_session_is_found_by_sealed_token_without_header() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();
    let sealed = "tp:start-1|alice|42|hls|0123456789abcdef";

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, "tp:start-1");
    assert_eq!(manager.create_user_session(params(&user, &addr, sealed, false)).await, sealed);

    let roaming = Fingerprint::new("203.0.113.9|agent-2".to_string(), "203.0.113.9".to_string(), addr);
    assert_eq!(manager.resolve_identity(USERNAME, &roaming).await, "203.0.113.9|agent-2");
    let found = manager.get_user_session(USERNAME, sealed).await.expect("sealed session");
    assert_eq!(found.token, sealed);
}

#[tokio::test]
async fn gc_prunes_bindings_when_no_live_session_carries_the_id() {
    use shared::utils::current_time_secs;
    use std::sync::atomic::Ordering;

    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, "tp:start-1");
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, "tp:start-1");

    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(USERNAME).unwrap();
        data.sessions[0].lifecycle = PlaybackLifecycle::Expired;
    }
    if let Some(gc_ts) = &manager.gc_ts {
        gc_ts.store(current_time_secs().saturating_sub(super::USER_GC_TTL + 1), Ordering::Release);
    }
    manager.gc();

    let connections = manager.connections.read().await;
    assert_eq!(connections.tp_bindings.get(USERNAME), None);
    drop(connections);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, CLASSIC_KEY);
}

#[tokio::test]
async fn invalid_header_ids_resolve_to_classic_without_binding() {
    use axum::http::{HeaderMap, HeaderValue};

    let manager = test_manager();
    for value in ["a|b", "x@1.2.3.4:5000"] {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("agent-1"));
        headers.insert("x-tp-session-id", HeaderValue::from_str(value).unwrap());
        let fp = Fingerprint::from_headers_and_addr(&headers, addr());
        assert_eq!(fp.tp_session_id, None, "value: {value}");
        assert_eq!(manager.resolve_identity(USERNAME, &fp).await, "198.51.100.1|agent-1", "value: {value}");
    }
    let connections = manager.connections.read().await;
    assert!(connections.tp_bindings.is_empty());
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

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, "tp:start-1");
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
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
