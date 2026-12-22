use super::{ActiveUserManager, CreateUserSessionParams, PlaybackLifecycle};
use crate::ResolvedIdentity;
use arc_swap::ArcSwapOption;
use shared::{model::UserConnectionPermission, utils::current_time_secs};
use std::{net::SocketAddr, sync::Arc};
use tuliprox_core::model::{Config, Fingerprint, ProxyUserCredentials};
use tuliprox_repository::GeoIp;

const USERNAME: &str = "alice";
const CLASSIC_KEY: &str = "198.51.100.1|agent-1";
const CLASSIC: &str = "198.51.100.1|agent-1|alice|42";
const MASTER_ONE: &str = "tp:start-1|alice|42";
const MASTER_TWO: &str = "tp:start-2|alice|42";

fn tp(id: &str) -> ResolvedIdentity { ResolvedIdentity::Tp(id.to_string()) }

fn classic() -> ResolvedIdentity { ResolvedIdentity::Classic(CLASSIC_KEY.to_string()) }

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
    assert_eq!(identity, tp("start-1"));
    let token = format!("{}|{USERNAME}|42", identity.component());
    assert_eq!(token, MASTER_ONE);
    assert_eq!(manager.create_user_session(params(&user, &addr, &token, false)).await, MASTER_ONE);

    let identity = manager.resolve_identity(USERNAME, &fingerprint(None)).await;
    assert_eq!(identity, tp("start-1"));
    let token = format!("{}|{USERNAME}|42", identity.component());
    assert_eq!(manager.create_user_session(params(&user, &addr, &token, false)).await, MASTER_ONE);
    assert_eq!(session_tokens(&manager).await, vec![MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn two_ids_on_one_fingerprint_header_less_gets_classic_identity() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-2"))).await, tp("start-2"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_TWO, false)).await, MASTER_TWO);

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, classic());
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
    assert_eq!(identity, classic());
    let token = format!("{}|{USERNAME}|42", identity.component());
    assert_eq!(token, CLASSIC);
    assert_eq!(manager.create_user_session(params(&user, &addr, &token, false)).await, CLASSIC);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string()]);
}

#[tokio::test]
async fn header_less_session_is_not_merged_into_later_header_session() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, classic());
    assert_eq!(manager.create_user_session(params(&user, &addr, CLASSIC, false)).await, CLASSIC);

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    assert_eq!(session_tokens(&manager).await, vec![CLASSIC.to_string(), MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn socket_bound_and_catchup_tokens_keep_scope_with_tp_identity() {
    let manager = test_manager();
    let user = test_user();
    let addr_one: SocketAddr = "198.51.100.1:5000".parse().unwrap();
    let addr_two: SocketAddr = "198.51.100.1:5001".parse().unwrap();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    let socket_one = "tp:start-1@198.51.100.1:5000|alice|42";
    let socket_two = "tp:start-1@198.51.100.1:5001|alice|42";
    assert_eq!(manager.create_user_session(params(&user, &addr_one, socket_one, true)).await, socket_one);
    assert_eq!(manager.create_user_session(params(&user, &addr_two, socket_two, true)).await, socket_two);

    let catchup_one = "catchup|tp:start-1|alice|42|archive|1";
    let catchup_two = "catchup|tp:start-1|alice|42|archive|2";
    assert_eq!(manager.create_user_session(params(&user, &addr_one, catchup_one, false)).await, catchup_one);
    assert_eq!(manager.create_user_session(params(&user, &addr_two, catchup_two, false)).await, catchup_two);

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

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.create_user_session(params(&user, &addr, sealed, false)).await, sealed);

    let roaming = Fingerprint::new("203.0.113.9|agent-2".to_string(), "203.0.113.9".to_string(), addr);
    assert_eq!(
        manager.resolve_identity(USERNAME, &roaming).await,
        ResolvedIdentity::Classic("203.0.113.9|agent-2".to_string())
    );
    let found = manager.get_user_session(USERNAME, sealed).await.expect("sealed session");
    assert_eq!(found.token, sealed);
}

#[tokio::test]
async fn rebind_identity_restores_the_header_id_a_failed_attempt_dropped() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();
    let identity = manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await;
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);

    assert!(manager.terminate_session(USERNAME, MASTER_ONE).await);
    let classic = ResolvedIdentity::Classic(CLASSIC_KEY.to_string());
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, classic);

    manager.rebind_identity(USERNAME, &fingerprint(None), &classic).await;
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, classic);

    manager.rebind_identity(USERNAME, &fingerprint(None), &identity).await;
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-1"));
}

#[tokio::test]
async fn gc_prunes_bindings_when_no_live_session_carries_the_id() {
    use shared::utils::current_time_secs;
    use std::sync::atomic::Ordering;

    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-1"));

    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(USERNAME).unwrap();
        data.sessions[0].lifecycle = PlaybackLifecycle::Expired;
        let last_seen = connections
            .tp_bindings
            .get_mut(USERNAME)
            .unwrap()
            .get_mut(CLASSIC_KEY)
            .unwrap()
            .get_mut("start-1")
            .unwrap();
        *last_seen = current_time_secs().saturating_sub(super::TP_BINDING_GRACE_SECS + 1);
    }
    if let Some(gc_ts) = &manager.gc_ts {
        gc_ts.store(current_time_secs().saturating_sub(super::USER_GC_TTL + 1), Ordering::Release);
    }
    manager.gc();

    let connections = manager.connections.read().await;
    assert_eq!(connections.tp_bindings.get(USERNAME), None);
    drop(connections);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, classic());
}

#[tokio::test]
async fn gc_before_session_insert_keeps_the_fresh_binding() {
    use shared::utils::current_time_secs;
    use std::sync::atomic::Ordering;

    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    // The header request binds the id; the GC runs before the session
    // insert (`create_user_session` calls it first) and must not wipe the
    // binding that has no session yet.
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    if let Some(gc_ts) = &manager.gc_ts {
        gc_ts.store(current_time_secs().saturating_sub(super::USER_GC_TTL + 1), Ordering::Release);
    }
    manager.gc();

    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-1"));
    assert_eq!(session_tokens(&manager).await, vec![MASTER_ONE.to_string()]);
}

#[tokio::test]
async fn restart_s1_to_s2_header_less_resolves_to_s2_after_s1_session_ended() {
    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    // The app restarts and binds a new id on the same fingerprint.
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-2"))).await, tp("start-2"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_TWO, false)).await, MASTER_TWO);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, classic());

    assert!(manager.terminate_session(USERNAME, MASTER_ONE).await);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-2"));
    assert_eq!(session_tokens(&manager).await, vec![MASTER_TWO.to_string()]);
}

#[tokio::test]
async fn binding_cap_drops_the_oldest_last_seen() {
    use shared::utils::current_time_secs;

    let manager = test_manager();
    let now = current_time_secs();
    for index in 0..super::USER_SESSION_LIMIT {
        let id = format!("start-{index}");
        assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some(&id))).await, tp(&id));
    }
    {
        let mut connections = manager.connections.write().await;
        let ids = connections.tp_bindings.get_mut(USERNAME).unwrap().get_mut(CLASSIC_KEY).unwrap();
        assert_eq!(ids.len(), super::USER_SESSION_LIMIT);
        ids.insert("start-0".to_string(), now.saturating_sub(120));
        for index in 1..super::USER_SESSION_LIMIT {
            ids.insert(format!("start-{index}"), now);
        }
    }

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-new"))).await, tp("start-new"));

    let connections = manager.connections.read().await;
    let ids = connections.tp_bindings.get(USERNAME).unwrap().get(CLASSIC_KEY).unwrap();
    assert_eq!(ids.len(), super::USER_SESSION_LIMIT);
    assert!(!ids.contains_key("start-0"));
    assert!(ids.contains_key("start-1"));
    assert!(ids.contains_key("start-new"));
}

#[tokio::test]
async fn clear_and_retain_drop_user_bindings() {
    use std::collections::HashSet;

    let manager = test_manager();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    let bob = Fingerprint::new("203.0.113.9|agent-9".to_string(), "203.0.113.9".to_string(), addr())
        .with_tp_session_id(Some(Arc::from("bob-1")));
    assert_eq!(manager.resolve_identity("bob", &bob).await, tp("bob-1"));

    manager.retain_tp_binding_users(&HashSet::from(["bob".to_string()])).await;
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, classic());
    assert_eq!(
        manager.resolve_identity("bob", &Fingerprint::new(bob.key.clone(), bob.client_ip.clone(), bob.addr)).await,
        tp("bob-1")
    );

    manager.clear_user_tp_bindings("bob").await;
    assert_eq!(
        manager.resolve_identity("bob", &Fingerprint::new(bob.key.clone(), bob.client_ip.clone(), bob.addr)).await,
        ResolvedIdentity::Classic(bob.key.clone())
    );
    let connections = manager.connections.read().await;
    assert!(connections.tp_bindings.is_empty());
}

#[tokio::test]
async fn forwarded_ip_starting_with_tp_is_ignored() {
    use axum::http::{HeaderMap, HeaderValue};

    let manager = test_manager();
    let mut headers = HeaderMap::new();
    headers.insert("user-agent", HeaderValue::from_static("agent-1"));
    headers.insert("x-real-ip", HeaderValue::from_static("tp:foo"));
    let fp = Fingerprint::from_headers_and_addr(&headers, addr());
    assert_eq!(fp.client_ip, "198.51.100.1");
    assert_eq!(fp.key, "198.51.100.1|agent-1");
    assert_eq!(fp.tp_session_id, None);
    assert_eq!(
        manager.resolve_identity(USERNAME, &fp).await,
        ResolvedIdentity::Classic("198.51.100.1|agent-1".to_string())
    );
    let connections = manager.connections.read().await;
    assert!(connections.tp_bindings.is_empty());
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
        assert_eq!(
            manager.resolve_identity(USERNAME, &fp).await,
            ResolvedIdentity::Classic("198.51.100.1|agent-1".to_string()),
            "value: {value}"
        );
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

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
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

#[tokio::test]
async fn binding_cap_never_evicts_the_binding_just_recorded() {
    use shared::utils::current_time_secs;

    let manager = test_manager();
    let now = current_time_secs();
    for index in 0..super::USER_SESSION_LIMIT {
        let id = format!("start-{index}");
        assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some(&id))).await, tp(&id));
    }
    {
        let mut connections = manager.connections.write().await;
        let ids = connections.tp_bindings.get_mut(USERNAME).unwrap().get_mut(CLASSIC_KEY).unwrap();
        for index in 0..super::USER_SESSION_LIMIT {
            ids.insert(format!("start-{index}"), now);
        }
    }

    // Same last-seen for all; the new id sorts before every other one.
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("a-new"))).await, tp("a-new"));

    let connections = manager.connections.read().await;
    let ids = connections.tp_bindings.get(USERNAME).unwrap().get(CLASSIC_KEY).unwrap();
    assert_eq!(ids.len(), super::USER_SESSION_LIMIT);
    assert!(ids.contains_key("a-new"));
}

#[tokio::test]
async fn replacement_with_same_tp_id_keeps_the_incoming_binding() {
    let manager = Arc::new(test_manager());
    let user = test_user();
    let addr = addr();
    let incoming = "tp:start-1|alice|43";

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(USERNAME).unwrap();
        let session = data.sessions.iter_mut().find(|session| session.token == MASTER_ONE).unwrap();
        session.playback_id = Some(Arc::from("pb-1"));
    }
    // The incoming request records the same id again before the replacement.
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));

    let (_admission, effect, placeholder_info, _post_commit) = manager
        .replace_playback_id_and_connection_admission_with_placeholder(
            USERNAME,
            2,
            0,
            &addr,
            "pb-1",
            true,
            Some(incoming),
            true,
            None,
        )
        .await;

    assert_eq!(effect.ended_session_tokens, vec![MASTER_ONE.to_string()]);
    assert_eq!(placeholder_info, None);
    assert_eq!(session_tokens(&manager).await, Vec::<String>::new());
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-1"));
}

#[tokio::test]
async fn replacement_with_different_tp_id_prunes_the_old_binding() {
    let manager = Arc::new(test_manager());
    let user = test_user();
    let addr = addr();
    let incoming = "tp:start-2|alice|43";

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(USERNAME).unwrap();
        let session = data.sessions.iter_mut().find(|session| session.token == MASTER_ONE).unwrap();
        session.playback_id = Some(Arc::from("pb-1"));
    }
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-2"))).await, tp("start-2"));

    let (_admission, effect, _placeholder_info, _post_commit) = manager
        .replace_playback_id_and_connection_admission_with_placeholder(
            USERNAME,
            2,
            0,
            &addr,
            "pb-1",
            true,
            Some(incoming),
            true,
            None,
        )
        .await;

    assert_eq!(effect.ended_session_tokens, vec![MASTER_ONE.to_string()]);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-2"));
    let connections = manager.connections.read().await;
    let ids: Vec<&String> = connections.tp_bindings.get(USERNAME).unwrap().get(CLASSIC_KEY).unwrap().keys().collect();
    assert_eq!(ids, vec!["start-2"]);
}

#[tokio::test]
async fn gc_ttl_removal_keeps_a_fresh_binding_of_the_same_id() {
    use shared::utils::current_time_secs;
    use std::sync::atomic::Ordering;

    let manager = test_manager();
    let user = test_user();
    let addr = addr();

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.create_user_session(params(&user, &addr, MASTER_ONE, false)).await, MASTER_ONE);
    {
        let mut connections = manager.connections.write().await;
        let data = connections.by_key.get_mut(USERNAME).unwrap();
        data.sessions[0].ts = data.sessions[0].ts.saturating_sub(super::USER_CON_TTL + 1);
    }
    // A fresh header request records the same id while the expired
    // session is still stored; its session insert follows later.
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    if let Some(gc_ts) = &manager.gc_ts {
        gc_ts.store(current_time_secs().saturating_sub(super::USER_GC_TTL + 1), Ordering::Release);
    }
    manager.gc();

    assert_eq!(session_tokens(&manager).await, Vec::<String>::new());
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-1"));
}

#[tokio::test]
async fn peek_identity_records_no_binding() {
    let manager = test_manager();

    assert_eq!(manager.peek_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    {
        let connections = manager.connections.read().await;
        assert!(connections.tp_bindings.is_empty());
    }
    assert_eq!(manager.peek_identity(USERNAME, &fingerprint(None)).await, classic());

    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    assert_eq!(manager.peek_identity(USERNAME, &fingerprint(None)).await, tp("start-1"));
    assert_eq!(manager.peek_identity(USERNAME, &fingerprint(Some("start-2"))).await, tp("start-2"));
    let connections = manager.connections.read().await;
    let ids: Vec<&String> = connections.tp_bindings.get(USERNAME).unwrap().get(CLASSIC_KEY).unwrap().keys().collect();
    assert_eq!(ids, vec!["start-1"]);
}

const ARCHIVE_CLASSIC: &str = "catchup|198.51.100.1|agent-1|alice|42|timeshift/60/1";
const ARCHIVE_ONE: &str = "catchup|tp:start-1|alice|42|timeshift/60/1";

async fn closed_direct_archive(manager: &ActiveUserManager, token: &str) {
    manager.create_user_session(params(&test_user(), &addr(), token, false)).await;
    manager.mark_direct_archive(USERNAME, token).await;
}

#[tokio::test]
async fn closed_archive_of_a_classic_client_survives_a_client_with_header_id() {
    let manager = test_manager();
    closed_direct_archive(&manager, ARCHIVE_CLASSIC).await;

    assert_eq!(
        manager.end_abandoned_direct_archives(USERNAME, &fingerprint(Some("start-2")), MASTER_TWO).await,
        Vec::<String>::new()
    );
    assert_eq!(session_tokens(&manager).await, vec![ARCHIVE_CLASSIC.to_string()]);

    let ended = manager.end_abandoned_direct_archives(USERNAME, &fingerprint(None), CLASSIC).await;
    assert_eq!(ended, vec![ARCHIVE_CLASSIC.to_string()]);
    assert_eq!(session_tokens(&manager).await, Vec::<String>::new());
}

#[tokio::test]
async fn header_less_request_ends_the_closed_archive_of_its_header_id_and_keeps_the_binding() {
    let manager = test_manager();
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(Some("start-1"))).await, tp("start-1"));
    closed_direct_archive(&manager, ARCHIVE_ONE).await;
    // Watched for longer than a binding lives on its own.
    *manager
        .connections
        .write()
        .await
        .tp_bindings
        .get_mut(USERNAME)
        .and_then(|by_key| by_key.get_mut(CLASSIC_KEY))
        .and_then(|ids| ids.get_mut("start-1"))
        .unwrap() = current_time_secs().saturating_sub(super::TP_BINDING_GRACE_SECS + 1);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-1"));

    let ended = manager.end_abandoned_direct_archives(USERNAME, &fingerprint(None), MASTER_ONE).await;

    assert_eq!(ended, vec![ARCHIVE_ONE.to_string()]);
    assert_eq!(manager.resolve_identity(USERNAME, &fingerprint(None)).await, tp("start-1"));
}

#[tokio::test]
async fn reopened_archive_is_not_ended_by_a_parallel_request() {
    let manager = test_manager();
    closed_direct_archive(&manager, ARCHIVE_CLASSIC).await;

    assert_eq!(
        manager.end_abandoned_direct_archives(USERNAME, &fingerprint(None), ARCHIVE_CLASSIC).await,
        Vec::<String>::new()
    );
    assert_eq!(
        manager.end_abandoned_direct_archives(USERNAME, &fingerprint(None), CLASSIC).await,
        Vec::<String>::new()
    );
    assert_eq!(session_tokens(&manager).await, vec![ARCHIVE_CLASSIC.to_string()]);
}

#[tokio::test]
async fn archive_whose_reopening_failed_is_ended_after_the_grace() {
    let manager = test_manager();
    closed_direct_archive(&manager, ARCHIVE_CLASSIC).await;
    manager.end_abandoned_direct_archives(USERNAME, &fingerprint(None), ARCHIVE_CLASSIC).await;
    manager.connections.write().await.by_key.get_mut(USERNAME).unwrap().sessions[0].archive_reopened_at =
        Some(current_time_secs().saturating_sub(super::ARCHIVE_REOPEN_GRACE_SECS));

    assert_eq!(
        manager.end_abandoned_direct_archives(USERNAME, &fingerprint(None), CLASSIC).await,
        vec![ARCHIVE_CLASSIC.to_string()]
    );
}

#[tokio::test]
async fn refreshed_session_is_no_direct_archive_until_marked_again() {
    let manager = test_manager();
    closed_direct_archive(&manager, ARCHIVE_CLASSIC).await;
    manager.create_user_session(params(&test_user(), &addr(), ARCHIVE_CLASSIC, false)).await;

    assert_eq!(
        manager.end_abandoned_direct_archives(USERNAME, &fingerprint(None), CLASSIC).await,
        Vec::<String>::new()
    );
    manager.mark_direct_archive(USERNAME, ARCHIVE_CLASSIC).await;
    assert_eq!(
        manager.end_abandoned_direct_archives(USERNAME, &fingerprint(None), CLASSIC).await,
        vec![ARCHIVE_CLASSIC.to_string()]
    );
}
