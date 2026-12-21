use super::{ActiveUserManager, CreateUserSessionParams, PlaybackLifecycle};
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

    let resolved = manager.resolve_session_token(USERNAME, CLASSIC, None, CLASSIC).await;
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

    let resolved = manager.resolve_session_token(USERNAME, CLASSIC, None, CLASSIC).await;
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

    let resolved = manager.resolve_session_token(USERNAME, CLASSIC, None, CLASSIC).await;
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

    let resolved = manager.resolve_session_token(USERNAME, CLASSIC, None, CLASSIC).await;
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

    let (_, classic_identity, created) =
        manager.ensure_user_session_placeholder_with_identity(params(&user, &addr, CLASSIC, None), None, false).await;
    assert!(created);

    let (_, adopted_identity, created) = manager
        .ensure_user_session_placeholder_with_identity(
            params(&user, &addr, MASTER_ONE, Some(Arc::from("start-1"))),
            None,
            false,
        )
        .await;
    assert!(!created);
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
