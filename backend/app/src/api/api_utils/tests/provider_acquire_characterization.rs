use super::{
    group_playback_support::{ts_fixture, GroupPlaybackEnv},
    support::{
        create_test_app_state_for_config, create_test_fingerprint, create_test_live_channel,
        create_test_provider_app_config, create_test_provider_app_state, spawn_legacy_hls_test_origin, FakeOriginMode,
    },
};
use crate::{
    api::{
        api_utils::{
            stream_response_with_provider_handle, PlaybackSource, ProviderStreamRequest, StreamPlaybackOutcome,
        },
        model::{AppState, ConnectionKind, GraceMode},
    },
    auth::Fingerprint,
    model::{ConfigTarget, ProxyUserCredentials},
};
use arc_swap::{ArcSwap, ArcSwapOption};
use axum::http::{HeaderMap, StatusCode};
use shared::{
    foundation::Filter,
    model::{
        AdmissionStrategy, PlaylistItemType, ProcessingOrder, StreamChannel, UserConnectionPermission,
        HEADER_TULIPROX_FALLBACK, HEADER_TULIPROX_REJECTION,
    },
    utils::Internable,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tuliprox_session::{
    failover_group::{CircuitView, FailureClass, SelectionMode},
    ManagedProviderHandle, PlaybackLifecycle,
};

#[allow(clippy::struct_excessive_bools)]
struct CharCall<'a> {
    fingerprint: &'a Fingerprint,
    app_state: &'a Arc<AppState>,
    session_token: &'a str,
    stream_channel: StreamChannel,
    source: PlaybackSource<'a>,
    pinned_provider: Option<&'a Arc<str>>,
    req_headers: HeaderMap,
    target: &'a Arc<ConfigTarget>,
    user: &'a ProxyUserCredentials,
    connection_permission: UserConnectionPermission,
    grace_mode: Option<GraceMode>,
    preacquired_provider_handle: Option<ManagedProviderHandle>,
    join_shared: bool,
    is_free_join: bool,
    dedicated: bool,
    is_head: bool,
}

fn char_call<'a>(
    fingerprint: &'a Fingerprint,
    app_state: &'a Arc<AppState>,
    session_token: &'a str,
    stream_channel: StreamChannel,
    source: PlaybackSource<'a>,
    target: &'a Arc<ConfigTarget>,
    user: &'a ProxyUserCredentials,
) -> CharCall<'a> {
    CharCall {
        fingerprint,
        app_state,
        session_token,
        stream_channel,
        source,
        pinned_provider: None,
        req_headers: HeaderMap::new(),
        target,
        user,
        connection_permission: UserConnectionPermission::Allowed,
        grace_mode: None,
        preacquired_provider_handle: None,
        join_shared: false,
        is_free_join: false,
        dedicated: false,
        is_head: false,
    }
}

impl CharCall<'_> {
    async fn run(self) -> StreamPlaybackOutcome {
        stream_response_with_provider_handle(ProviderStreamRequest {
            fingerprint: self.fingerprint,
            app_state: self.app_state,
            session_token: self.session_token,
            request_class: None,
            stream_channel: self.stream_channel,
            source: self.source,
            pinned_provider: self.pinned_provider,
            req_headers: &self.req_headers,
            target: self.target,
            user: self.user,
            connection_permission: self.connection_permission,
            connection_kind: ConnectionKind::Normal,
            allow_exhausted_shared_reconnect: false,
            grace_mode: self.grace_mode,
            preacquired_provider_handle: self.preacquired_provider_handle,
            join_shared: self.join_shared,
            is_free_join: self.is_free_join,
            dedicated: self.dedicated,
            is_head: self.is_head,
        })
        .await
    }
}

fn plain_target() -> Arc<ConfigTarget> {
    Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id: 1,
        enabled: true,
        name: "test".to_string(),
        options: None,
        sort: None,
        filter: Filter::default().into(),
        output: Vec::new(),
        rename: None,
        mapping_ids: None,
        mapping: Arc::new(ArcSwapOption::default()),
        favourites: None,
        processing_order: ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    })
}

fn make_user(username: &str, max_connections: u32) -> ProxyUserCredentials {
    let mut user = ProxyUserCredentials::default();
    user.username = username.to_string();
    user.max_connections = max_connections;
    user
}

fn enable_user_limits(app_state: &Arc<AppState>) {
    let mut config = (**app_state.app_config.config.load()).clone();
    config.user_access_control = true;
    app_state.app_config.config.store(Arc::new(config));
}

fn header_str(response: &axum::response::Response, name: &str) -> Option<String> {
    response.headers().get(name).and_then(|value| value.to_str().ok()).map(ToString::to_string)
}

async fn wait_for_provider_zero(app_state: &Arc<AppState>) {
    for _ in 0..100 {
        if app_state.active_provider.get_provider_connections_count() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn provider_state_with_input_url(input_url: &str) -> Arc<AppState> {
    let mut config = create_test_provider_app_config();
    let mut sources = (**config.sources.load()).clone();
    let mut updated = (*sources.inputs[0]).clone();
    updated.url = input_url.to_string();
    sources.inputs[0] = Arc::new(updated);
    config.sources = Arc::new(ArcSwap::from_pointee(sources));
    create_test_app_state_for_config(Arc::new(config))
}

#[tokio::test]
async fn join_shared_without_a_shared_stream_returns_503_and_drops_the_reservation() {
    let app_state = create_test_provider_app_state();
    enable_user_limits(&app_state);
    let input = app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
    let target = plain_target();
    let user = make_user("join-user", 1);
    let fingerprint = create_test_fingerprint("127.0.0.1:55301".parse().expect("addr"));
    let stream_url = "http://provider-1.example/live/user1/pass1/42.ts";
    let channel = create_test_live_channel(stream_url);

    let mut call = char_call(
        &fingerprint,
        &app_state,
        "join-token",
        channel,
        PlaybackSource::Single { input: &input, stream_url },
        &target,
        &user,
    );
    call.join_shared = true;
    let outcome = call.run().await;

    assert_eq!(outcome.response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(header_str(&outcome.response, HEADER_TULIPROX_FALLBACK).as_deref(), Some("channel_unavailable"));
    assert_eq!(outcome.failure_class, Some(FailureClass::Capacity));
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
    assert_eq!(app_state.active_users.user_connections(&user.username).await, 0);
    assert!(
        app_state.active_users.get_and_update_user_session(&user.username, "join-token").await.is_none(),
        "the refused join releases its placeholder reservation"
    );
}

#[tokio::test]
async fn join_shared_joins_the_running_shared_stream_without_a_second_slot() {
    let mut burst = Vec::new();
    for _ in 0..4 {
        burst.extend(ts_fixture());
    }
    let env = GroupPlaybackEnv::builder(&["solis"])
        .share_ts()
        .origin_mode("solis", FakeOriginMode::TsThenStall(burst))
        .build()
        .await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let stream_url = format!("http://{}/live/viewer/secret/101.ts", env.origins["solis"].addr);
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
    let channel = |port: u16| {
        let mut channel = create_test_live_channel(&stream_url);
        channel.target_id = env.target.id;
        channel.input_name = Arc::clone(&input.name);
        let _ = port;
        channel
    };

    let first_fp = create_test_fingerprint("127.0.0.1:55302".parse().expect("addr"));
    let first = char_call(
        &first_fp,
        &env.app_state,
        "shared-first",
        channel(55302),
        PlaybackSource::Single { input: &input, stream_url: &stream_url },
        &env.target,
        &user,
    )
    .run()
    .await;
    assert_eq!(first.response.status(), StatusCode::OK);
    assert_eq!(first.failure_class, None);
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 1);

    let second_fp = create_test_fingerprint("127.0.0.1:55303".parse().expect("addr"));
    let mut second_call = char_call(
        &second_fp,
        &env.app_state,
        "shared-second",
        channel(55303),
        PlaybackSource::Single { input: &input, stream_url: &stream_url },
        &env.target,
        &user,
    );
    second_call.join_shared = true;
    let second = second_call.run().await;

    assert_eq!(second.response.status(), StatusCode::OK);
    assert_eq!(second.failure_class, None);
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 1, "the join opens no second slot");
    assert_eq!(env.origin_hits("solis"), 1, "the join reuses the running origin stream");

    drop(first);
    drop(second);
    wait_for_provider_zero(&env.app_state).await;
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0);
}

#[tokio::test]
async fn group_without_a_resolvable_member_fails_before_any_session_work() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
    let mut record = (*env.group_record).clone();
    for member in &mut record.members {
        member.input_name = "missing_input".intern();
    }
    let group = Arc::new(record);
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let fingerprint = create_test_fingerprint("127.0.0.1:55304".parse().expect("addr"));
    let mut channel = create_test_live_channel("http://127.0.0.1/live/viewer/secret/101.ts");
    channel.target_id = env.target.id;
    channel.virtual_id = env.group_vid;

    let outcome = char_call(
        &fingerprint,
        &env.app_state,
        "missing-group-token",
        channel,
        PlaybackSource::Group { group, mode: SelectionMode::Live, prefer: None, member_requested: false },
        &env.target,
        &user,
    )
    .run()
    .await;

    assert_eq!(outcome.response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(header_str(&outcome.response, HEADER_TULIPROX_FALLBACK).as_deref(), Some("channel_unavailable"));
    assert_eq!(outcome.failure_class, Some(FailureClass::Capacity));
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0);
    assert_eq!(env.app_state.active_users.user_connections(&user.username).await, 0);
    assert!(
        env.app_state.active_users.get_user_session(&user.username, "missing-group-token").await.is_none(),
        "no session work runs when no member resolves"
    );
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (0, 0));
}

#[tokio::test]
async fn user_at_limit_without_strategies_gets_the_exhausted_answer_and_no_slot() {
    let env = GroupPlaybackEnv::builder(&["solis"]).user_limit(1).admission(vec![]).build().await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let stream_url = format!("http://{}/live/viewer/secret/101.ts", env.origins["solis"].addr);
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
    let channel = |token_port: u16| {
        let _ = token_port;
        let mut channel = create_test_live_channel(&stream_url);
        channel.target_id = env.target.id;
        channel.input_name = Arc::clone(&input.name);
        channel
    };

    let first_fp = create_test_fingerprint("127.0.0.1:55305".parse().expect("addr"));
    let first = char_call(
        &first_fp,
        &env.app_state,
        "limit-first",
        channel(55305),
        PlaybackSource::Single { input: &input, stream_url: &stream_url },
        &env.target,
        &user,
    )
    .run()
    .await;
    assert_eq!(first.response.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("solis"), 1);

    let second_fp = create_test_fingerprint("127.0.0.1:55306".parse().expect("addr"));
    let second = char_call(
        &second_fp,
        &env.app_state,
        "limit-second",
        channel(55306),
        PlaybackSource::Single { input: &input, stream_url: &stream_url },
        &env.target,
        &user,
    )
    .run()
    .await;

    assert_eq!(second.response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(header_str(&second.response, HEADER_TULIPROX_FALLBACK).as_deref(), Some("user_connections_exhausted"));
    assert_eq!(header_str(&second.response, HEADER_TULIPROX_REJECTION).as_deref(), Some("admission_rejected"));
    assert_eq!(second.failure_class, Some(FailureClass::Capacity));
    assert_eq!(env.origin_hits("solis"), 1, "the exhausted request opens nothing");
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 1, "only the first stream holds a slot");
    assert_eq!(env.app_state.active_users.user_connections(&user.username).await, 1);

    drop(first);
    drop(second);
    wait_for_provider_zero(&env.app_state).await;
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0);
}

#[tokio::test]
async fn group_grace_hold_that_never_frees_capacity_opens_no_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .user_limit(1)
        .admission(vec![AdmissionStrategy::GraceHoldStream])
        .build()
        .await;
    let mut config = (**env.app_state.app_config.config.load()).clone();
    config.reverse_proxy.as_mut().expect("reverse proxy config").stream =
        Some(crate::model::StreamConfig { grace_period_millis: 100, ..crate::model::StreamConfig::default() });
    env.app_state.app_config.config.store(Arc::new(config));

    let first = env.get_xtream_live(env.plain_vid).await;
    assert_eq!(first.status(), 200);
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.slots_in_use(), 1);

    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let fingerprint = create_test_fingerprint("127.0.0.1:55307".parse().expect("addr"));
    let mut channel = create_test_live_channel("http://127.0.0.1/live/viewer/secret/101.ts");
    channel.target_id = env.target.id;
    channel.virtual_id = env.group_vid;
    channel.group_virtual_id = Some(env.group_vid);

    let outcome = char_call(
        &fingerprint,
        &env.app_state,
        "grace-hold-token",
        channel,
        PlaybackSource::Group {
            group: Arc::clone(&env.group_record),
            mode: SelectionMode::Live,
            prefer: None,
            member_requested: false,
        },
        &env.target,
        &user,
    )
    .run()
    .await;

    assert_eq!(outcome.response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(header_str(&outcome.response, HEADER_TULIPROX_FALLBACK).as_deref(), Some("user_connections_exhausted"));
    assert_eq!(outcome.failure_class, Some(FailureClass::Capacity));
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 0), "no member was opened during the hold");
    assert_eq!(env.slots_in_use(), 1, "only the first stream holds a slot");
    assert_eq!(env.app_state.active_users.user_connections(&user.username).await, 1);
}

#[tokio::test]
async fn catchup_payload_over_the_manifest_limit_returns_502_and_frees_everything() {
    let mut body = b"#EXTM3U\r\n".to_vec();
    body.resize(2 * 1024 * 1024 + 1024, b'x');
    let env = GroupPlaybackEnv::builder(&["solis"]).origin_body("solis", "video/mp2t", body).build().await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let stream_url = format!("http://{}/live/viewer/secret/101.ts", env.origins["solis"].addr);
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
    let mut channel = create_test_live_channel(&stream_url);
    channel.target_id = env.target.id;
    channel.input_name = Arc::clone(&input.name);
    channel.item_type = PlaylistItemType::Catchup;
    let fingerprint = create_test_fingerprint("127.0.0.1:55308".parse().expect("addr"));

    let outcome = char_call(
        &fingerprint,
        &env.app_state,
        "catchup-token",
        channel,
        PlaybackSource::Single { input: &input, stream_url: &stream_url },
        &env.target,
        &user,
    )
    .run()
    .await;

    assert_eq!(outcome.response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(outcome.failure_class, Some(FailureClass::Transport));
    wait_for_provider_zero(&env.app_state).await;
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0);
    assert_eq!(env.app_state.active_users.user_connections(&user.username).await, 0);
    assert!(
        env.app_state.active_users.get_user_session(&user.username, "catchup-token").await.is_none(),
        "the failed catch-up probe ends the session"
    );
}

#[tokio::test]
async fn provider_exhausted_tail_answers_capacity_and_keeps_the_holders_slot() {
    let mut config = create_test_provider_app_config();
    config.config = Arc::new(ArcSwap::from_pointee(crate::model::Config {
        reverse_proxy: Some(crate::model::ReverseProxyConfig {
            resource_rewrite_disabled: false,
            rewrite_secret: [0; 16],
            resource_retry: crate::model::ResourceRetryConfig::default(),
            disabled_header: None,
            stream: Some(crate::model::StreamConfig {
                grace_period_millis: 0,
                ..crate::model::StreamConfig::default()
            }),
            cache: None,
            rate_limit: None,
            geoip: None,
            stream_history: None,
            qos_aggregation: None,
            hls_cache: None,
            hls_origin_telemetry: None,
            trusted_proxies: vec![],
        }),
        user_access_control: true,
        ..crate::model::Config::default()
    }));
    let app_state = create_test_app_state_for_config(Arc::new(config));
    let holder_addr: SocketAddr = "127.0.0.1:55309".parse().expect("addr");
    let held = app_state
        .active_provider
        .acquire_connection(&"provider_1".intern(), &holder_addr, 0, ConnectionKind::Normal)
        .expect("the only slot is free to hold");
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 1);

    let input = app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
    let target = plain_target();
    let user = make_user("exhausted-user", 2);
    let fingerprint = create_test_fingerprint("127.0.0.1:55310".parse().expect("addr"));
    let stream_url = "http://provider-1.example/live/user1/pass1/42.ts";
    let channel = create_test_live_channel(stream_url);

    let outcome = char_call(
        &fingerprint,
        &app_state,
        "exhausted-token",
        channel,
        PlaybackSource::Single { input: &input, stream_url },
        &target,
        &user,
    )
    .run()
    .await;

    assert_eq!(outcome.response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        header_str(&outcome.response, HEADER_TULIPROX_FALLBACK).as_deref(),
        Some("provider_connections_exhausted")
    );
    assert_eq!(header_str(&outcome.response, HEADER_TULIPROX_REJECTION).as_deref(), Some("admission_rejected"));
    assert_eq!(outcome.failure_class, Some(FailureClass::Capacity));
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 1, "the holder keeps its slot");
    assert_eq!(app_state.active_users.user_connections(&user.username).await, 0);

    app_state.active_provider.release_handle(&held);
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
}

#[tokio::test]
async fn no_stream_without_a_reason_answers_the_fallback_status_and_frees_the_reservation() {
    let app_state = create_test_provider_app_state();
    enable_user_limits(&app_state);
    let input = app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
    let target = plain_target();
    let user = make_user("tail-user", 1);
    let fingerprint = create_test_fingerprint("127.0.0.1:55311".parse().expect("addr"));
    let channel = create_test_live_channel("provider://bad-url");

    let outcome = char_call(
        &fingerprint,
        &app_state,
        "tail-token",
        channel,
        PlaybackSource::Single { input: &input, stream_url: "provider://bad-url" },
        &target,
        &user,
    )
    .run()
    .await;

    assert_eq!(outcome.response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(header_str(&outcome.response, HEADER_TULIPROX_FALLBACK).as_deref(), Some("channel_unavailable"));
    assert_eq!(outcome.failure_class, Some(FailureClass::Stream));
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
    assert_eq!(app_state.active_users.user_connections(&user.username).await, 0);
    assert!(
        app_state.active_users.get_and_update_user_session(&user.username, "tail-token").await.is_none(),
        "the failed open releases the placeholder reservation"
    );
}

#[tokio::test]
async fn head_probe_on_an_existing_session_keeps_it_when_the_open_fails() {
    let app_state = create_test_provider_app_state();
    enable_user_limits(&app_state);
    let user = make_user("head-user", 2);
    let addr: SocketAddr = "127.0.0.1:55312".parse().expect("addr");
    let token = "head-token";
    app_state
        .active_users
        .create_user_session(crate::api::model::CreateUserSessionParams {
            user: &user,
            session_token: token,
            virtual_id: 42,
            provider: "provider_1",
            stream_url: "http://provider-1.example/live/user1/pass1/42.ts",
            addr: &addr,
            client_ip: "127.0.0.1",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let before = app_state.active_users.get_user_session(&user.username, token).await.expect("the existing session");
    let before_version = before.transition_version;

    let input = app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
    let target = plain_target();
    let fingerprint = create_test_fingerprint(addr);
    let channel = create_test_live_channel("provider://bad-url");
    let mut call = char_call(
        &fingerprint,
        &app_state,
        token,
        channel,
        PlaybackSource::Single { input: &input, stream_url: "provider://bad-url" },
        &target,
        &user,
    );
    call.is_head = true;
    let outcome = call.run().await;

    assert_eq!(outcome.response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(outcome.failure_class, Some(FailureClass::Stream));
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
    let after = app_state
        .active_users
        .get_user_session(&user.username, token)
        .await
        .expect("a head probe must not end the session it only reused");
    assert_eq!(after.provider.as_ref(), "provider_1");
    assert_eq!(after.stream_url.as_ref(), "http://provider-1.example/live/user1/pass1/42.ts");
    assert_eq!(
        after.transition_version,
        before_version + 1,
        "activation adoption advances the version once; the kept reservation is not released"
    );
}

#[tokio::test]
async fn preacquired_handle_opens_past_maintenance_without_a_second_slot() {
    let body = ts_fixture();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let (origin_addr, origin_task) = spawn_legacy_hls_test_origin(head, body).await;
    let app_state = provider_state_with_input_url(&format!("http://{origin_addr}"));
    let input = app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
    app_state.maintenance.add(&input.name, None, 1).await.expect("maintenance");

    let client_addr: SocketAddr = "127.0.0.1:55313".parse().expect("addr");
    let reserved_handle = app_state
        .active_provider
        .acquire_connection(&input.name, &client_addr, 0, ConnectionKind::Normal)
        .expect("the slot is free to preacquire");
    let preacquired = ManagedProviderHandle::new(Arc::clone(&app_state.active_provider), reserved_handle);

    let target = plain_target();
    let user = make_user("reserved-user", 2);
    let fingerprint = create_test_fingerprint(client_addr);
    let stream_url = format!("http://{origin_addr}/live/user1/pass1/42.ts");
    let channel = create_test_live_channel(&stream_url);
    let mut call = char_call(
        &fingerprint,
        &app_state,
        "reserved-token",
        channel,
        PlaybackSource::Single { input: &input, stream_url: &stream_url },
        &target,
        &user,
    );
    call.preacquired_provider_handle = Some(preacquired);
    let outcome = call.run().await;

    assert_eq!(outcome.response.status(), StatusCode::OK);
    assert_eq!(outcome.failure_class, None);
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 1, "the reserved slot is the only slot");
    let request =
        tokio::time::timeout(Duration::from_secs(5), origin_task).await.expect("origin answered").expect("origin task");
    assert!(request.contains("/live/user1/pass1/42.ts"), "the origin saw the stream request: {request}");

    drop(outcome);
    wait_for_provider_zero(&app_state).await;
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
}

async fn spawn_stalling_origin(
    initial_response: Option<&'static [u8]>,
) -> (SocketAddr, Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let origin_addr = listener.local_addr().expect("origin addr");
    let accepted = Arc::new(tokio::sync::Notify::new());
    let accepted_clone = Arc::clone(&accepted);
    let server_task = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut chunk = [0_u8; 1024];
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(count) => request.extend_from_slice(&chunk[..count]),
                }
            }
            if let Some(head) = initial_response {
                if socket.write_all(head).await.is_err() {
                    return;
                }
            }
            accepted_clone.notify_one();
            let mut sink = [0_u8; 1024];
            loop {
                match socket.read(&mut sink).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = socket.shutdown().await;
        }
    });
    (origin_addr, accepted, server_task)
}

async fn wait_for_session_removed(app_state: &AppState, username: &str, token: &str) {
    for _ in 0..100 {
        if app_state.active_users.user_connections(username).await == 0
            && app_state.active_users.get_user_session(username, token).await.is_none()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn abort_while_the_provider_open_waits_for_headers_frees_slot_and_user_count() {
    let (origin_addr, accepted, server_task) = spawn_stalling_origin(None).await;

    let app_state = provider_state_with_input_url(&format!("http://{origin_addr}"));
    enable_user_limits(&app_state);
    let task_state = Arc::clone(&app_state);
    let task = tokio::spawn(async move {
        let input = task_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
        let target = plain_target();
        let user = make_user("abort-user", 1);
        let fingerprint = create_test_fingerprint("127.0.0.1:55314".parse().expect("addr"));
        let stream_url = format!("http://{origin_addr}/live/user1/pass1/42.ts");
        let channel = create_test_live_channel(&stream_url);
        char_call(
            &fingerprint,
            &task_state,
            "abort-token",
            channel,
            PlaybackSource::Single { input: &input, stream_url: &stream_url },
            &target,
            &user,
        )
        .run()
        .await
    });

    tokio::time::timeout(Duration::from_secs(5), accepted.notified()).await.expect("the open reached the origin");
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 1, "the open holds its slot");
    assert_eq!(app_state.active_users.playback_resource_counts().await, (0, 1), "the open holds its user reservation");
    assert!(app_state.active_users.get_user_session("abort-user", "abort-token").await.is_some());
    task.abort();
    assert!(task.await.is_err(), "the aborted open must not produce an outcome");

    wait_for_provider_zero(&app_state).await;
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
    wait_for_session_removed(&app_state, "abort-user", "abort-token").await;
    assert_eq!(app_state.active_users.user_connections("abort-user").await, 0);
    assert_eq!(app_state.active_users.playback_resource_counts().await, (0, 0));
    assert!(app_state.active_users.get_user_session("abort-user", "abort-token").await.is_none());
    server_task.abort();
}

#[tokio::test]
async fn abort_group_stream_after_bind_group_member_and_before_registration_frees_slot_and_user_count() {
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\n\r\n#EXTM3U\n";
    let (origin_addr, _accepted, server_task) = spawn_stalling_origin(Some(head)).await;

    let env = GroupPlaybackEnv::builder(&["solis"]).build().await;
    enable_user_limits(&env.app_state);
    let mut sources = (**env.app_state.app_config.sources.load()).clone();
    let mut solis = (*sources.inputs[0]).clone();
    solis.url = format!("http://{origin_addr}");
    sources.inputs[0] = Arc::new(solis);
    env.app_state.app_config.sources.store(Arc::new(sources));

    let mut group_record = (*env.group_record).clone();
    let member_url = format!("http://{origin_addr}/live/viewer/secret/101.ts");
    group_record.members[0].url = Arc::from(member_url.as_str());
    group_record.members[0].item_type = PlaylistItemType::Catchup;
    let group_record = Arc::new(group_record);

    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let token = "abort-group-token";
    let task_state = Arc::clone(&env.app_state);
    let task_group = Arc::clone(&group_record);
    let task_target = Arc::clone(&env.target);
    let task_user = user.clone();
    let task = tokio::spawn(async move {
        let fingerprint = create_test_fingerprint("127.0.0.1:55317".parse().expect("addr"));
        let mut channel = create_test_live_channel("http://127.0.0.1/live/viewer/secret/101.ts");
        channel.target_id = task_target.id;
        channel.virtual_id = task_group.group_vid.get();
        channel.group_virtual_id = Some(task_group.group_vid.get());
        channel.item_type = PlaylistItemType::Catchup;
        char_call(
            &fingerprint,
            &task_state,
            token,
            channel,
            PlaybackSource::Group {
                group: task_group,
                mode: SelectionMode::Live,
                prefer: None,
                member_requested: false,
            },
            &task_target,
            &task_user,
        )
        .run()
        .await
    });

    let mut bound = false;
    for _ in 0..200 {
        if env
            .app_state
            .active_users
            .get_user_session(&user.username, token)
            .await
            .is_some_and(|session| session.member_binding.is_some())
        {
            bound = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(bound, "bind_group_member must have updated the session before abort");
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 1);
    assert_eq!(env.app_state.active_users.playback_resource_counts().await, (0, 1));

    task.abort();
    assert!(task.await.is_err(), "the aborted group open must not produce an outcome");

    wait_for_provider_zero(&env.app_state).await;
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0);
    wait_for_session_removed(&env.app_state, &user.username, token).await;
    assert_eq!(env.app_state.active_users.user_connections(&user.username).await, 0);
    assert_eq!(env.app_state.active_users.playback_resource_counts().await, (0, 0));
    assert!(env.app_state.active_users.get_user_session(&user.username, token).await.is_none());
    server_task.abort();
}

#[tokio::test]
async fn abort_adopted_session_after_replacement_to_same_version_keeps_new_session() {
    let (origin_addr, accepted, server_task) = spawn_stalling_origin(None).await;

    let app_state = provider_state_with_input_url(&format!("http://{origin_addr}"));
    enable_user_limits(&app_state);
    let input = app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
    let target = plain_target();
    let user = make_user("adopt-user", 1);
    let addr: SocketAddr = "127.0.0.1:55318".parse().expect("addr");
    let fingerprint = create_test_fingerprint(addr);
    let token = "adopt-token";
    let stream_url = format!("http://{origin_addr}/live/user1/pass1/42.ts");
    let placeholder_params = || crate::api::model::CreateUserSessionParams {
        user: &user,
        session_token: token,
        virtual_id: 42,
        provider: "provider_1",
        stream_url: &stream_url,
        addr: &addr,
        client_ip: "127.0.0.1",
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        socket_bound: false,
    };

    let (initial_version, initial_identity, initial_created) =
        app_state.active_users.ensure_user_session_placeholder_with_identity(placeholder_params(), None, false).await;
    assert!(initial_created);
    assert_eq!(initial_version, 1);

    let channel = create_test_live_channel(&stream_url);
    {
        let mut open = std::pin::pin!(char_call(
            &fingerprint,
            &app_state,
            token,
            channel,
            PlaybackSource::Single { input: &input, stream_url: &stream_url },
            &target,
            &user,
        )
        .run());
        tokio::select! {
            _ = &mut open => panic!("origin should keep waiting for headers"),
            res = tokio::time::timeout(Duration::from_secs(5), accepted.notified()) => {
                res.expect("the open reached the origin");
            }
        }
    }

    let adopted = app_state.active_users.get_user_session(&user.username, token).await.expect("adopted session");
    let adopted_identity = adopted.identity();
    let adopted_version = adopted.transition_version;
    assert_eq!(adopted_identity, initial_identity);
    assert_eq!(adopted_version, 2);

    // End the adopted session and create a new one with the same token at the same version
    // before yielding to the spawned cleanup task.
    assert!(app_state.active_users.terminate_session(&user.username, token).await);
    let (_, new_identity, created) =
        app_state.active_users.ensure_user_session_placeholder_with_identity(placeholder_params(), None, true).await;
    assert!(created);
    let new_version = app_state
        .active_users
        .mark_grace_active_with_transition_version(&user.username, token)
        .await
        .expect("mark grace active");
    assert_ne!(new_identity, adopted_identity);
    assert_eq!(new_version, adopted_version);

    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    wait_for_provider_zero(&app_state).await;

    let surviving = app_state.active_users.get_user_session(&user.username, token).await.expect("new session stays");
    assert_eq!(surviving.identity(), new_identity);
    assert_eq!(surviving.transition_version, adopted_version);
    assert_eq!(app_state.active_users.user_connections(&user.username).await, 1);
    assert_eq!(app_state.active_users.playback_resource_counts().await, (0, 1));
    server_task.abort();
}

#[tokio::test]
async fn successful_open_keeps_session_and_count_after_spawned_tasks_run() {
    // Direct stream.
    let body = ts_fixture();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let (origin_addr, origin_task) = spawn_legacy_hls_test_origin(head, body).await;
    let app_state = provider_state_with_input_url(&format!("http://{origin_addr}"));
    enable_user_limits(&app_state);
    let input = app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
    let target = plain_target();
    let user = make_user("direct-ok-user", 1);
    let fingerprint = create_test_fingerprint("127.0.0.1:55319".parse().expect("addr"));
    let stream_url = format!("http://{origin_addr}/live/user1/pass1/42.ts");
    let channel = create_test_live_channel(&stream_url);

    let direct_outcome = char_call(
        &fingerprint,
        &app_state,
        "direct-ok-token",
        channel,
        PlaybackSource::Single { input: &input, stream_url: &stream_url },
        &target,
        &user,
    )
    .run()
    .await;
    assert_eq!(direct_outcome.response.status(), StatusCode::OK);
    assert_eq!(direct_outcome.failure_class, None);
    let _ = tokio::time::timeout(Duration::from_secs(5), origin_task).await.expect("origin answered");

    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(app_state.active_users.user_connections(&user.username).await, 1);
    assert_eq!(app_state.active_users.playback_resource_counts().await, (1, 1));
    assert!(app_state.active_users.get_user_session(&user.username, "direct-ok-token").await.is_some());
    drop(direct_outcome);
    wait_for_provider_zero(&app_state).await;

    // Catch-up HLS handoff.
    let manifest =
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg0.ts\n#EXT-X-ENDLIST\n".to_vec();
    let env = GroupPlaybackEnv::builder(&["solis"])
        .origin_body("solis", "application/vnd.apple.mpegurl", manifest)
        .build()
        .await;
    enable_user_limits(&env.app_state);
    let hls_user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let solis_input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
    let hls_url = format!("http://{}/live/viewer/secret/101.ts", env.origins["solis"].addr);
    let mut hls_channel = create_test_live_channel(&hls_url);
    hls_channel.target_id = env.target.id;
    hls_channel.input_name = Arc::clone(&solis_input.name);
    hls_channel.item_type = PlaylistItemType::Catchup;
    let hls_fingerprint = create_test_fingerprint("127.0.0.1:55320".parse().expect("addr"));

    let hls_outcome = char_call(
        &hls_fingerprint,
        &env.app_state,
        "catchup-hls-ok-token",
        hls_channel,
        PlaybackSource::Single { input: &solis_input, stream_url: &hls_url },
        &env.target,
        &hls_user,
    )
    .run()
    .await;
    assert_eq!(hls_outcome.response.status(), StatusCode::OK);
    assert_eq!(hls_outcome.failure_class, None);

    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(env.app_state.active_users.user_connections(&hls_user.username).await, 0);
    assert_eq!(env.app_state.active_users.playback_resource_counts().await, (0, 1));
    assert!(env.app_state.active_users.get_user_session(&hls_user.username, "catchup-hls-ok-token").await.is_some());
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0);
}

#[tokio::test]
async fn group_with_every_member_failing_answers_capacity_and_leaks_no_slot() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_status("solis", 503)
        .origin_status("korath", 503)
        .build()
        .await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let fingerprint = create_test_fingerprint("127.0.0.1:55315".parse().expect("addr"));
    let mut channel = create_test_live_channel("http://127.0.0.1/live/viewer/secret/101.ts");
    channel.target_id = env.target.id;
    channel.virtual_id = env.group_vid;
    channel.group_virtual_id = Some(env.group_vid);

    let outcome = char_call(
        &fingerprint,
        &env.app_state,
        "all-fail-token",
        channel,
        PlaybackSource::Group {
            group: Arc::clone(&env.group_record),
            mode: SelectionMode::Live,
            prefer: None,
            member_requested: false,
        },
        &env.target,
        &user,
    )
    .run()
    .await;

    assert_eq!(outcome.response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        header_str(&outcome.response, HEADER_TULIPROX_FALLBACK).as_deref(),
        Some("provider_connections_exhausted")
    );
    assert_eq!(header_str(&outcome.response, HEADER_TULIPROX_REJECTION).as_deref(), Some("admission_rejected"));
    assert_eq!(outcome.failure_class, Some(FailureClass::Capacity));
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 1), "each member was tried once");
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
    assert!(matches!(env.circuit("korath"), CircuitView::Counting(1)));
    wait_for_provider_zero(&env.app_state).await;
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0);
    assert_eq!(env.app_state.active_users.user_connections(&user.username).await, 0);
}

#[tokio::test]
async fn range_header_reaches_the_provider_open() {
    let env = GroupPlaybackEnv::builder(&["solis"]).build().await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let stream_url = format!("http://{}/live/viewer/secret/101.ts", env.origins["solis"].addr);
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
    let mut channel = create_test_live_channel(&stream_url);
    channel.target_id = env.target.id;
    channel.input_name = Arc::clone(&input.name);
    channel.item_type = PlaylistItemType::Video;
    channel.cluster = shared::model::XtreamCluster::Video;
    let fingerprint = create_test_fingerprint("127.0.0.1:55316".parse().expect("addr"));

    let mut call = char_call(
        &fingerprint,
        &env.app_state,
        "range-token",
        channel,
        PlaybackSource::Single { input: &input, stream_url: &stream_url },
        &env.target,
        &user,
    );
    call.req_headers.insert("range", "bytes=100-199".parse().expect("range value"));
    let outcome = call.run().await;

    assert_eq!(outcome.response.status(), StatusCode::OK);
    assert_eq!(outcome.failure_class, None);
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(
        env.last_request_headers("solis").get("range").and_then(|value| value.to_str().ok()),
        Some("bytes=100-199")
    );

    drop(outcome);
    wait_for_provider_zero(&env.app_state).await;
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 0);
}

async fn wait_for_accepts(accepts: &std::sync::atomic::AtomicUsize, expected: usize) {
    for _ in 0..5000 {
        if accepts.load(std::sync::atomic::Ordering::Acquire) >= expected {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("origin accepts did not reach {expected}");
}

async fn wait_for_cleanup<F, Fut>(mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..5000 {
        if condition().await {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("cleanup condition did not settle");
}

#[tokio::test]
async fn abort_of_adopted_preserved_vod_range_keeps_the_session() {
    let (origin_addr, accepted, server_task) = spawn_stalling_origin(None).await;
    let app_state = provider_state_with_input_url(&format!("http://{origin_addr}"));
    enable_user_limits(&app_state);
    let user = make_user("vod-preserved-user", 1);
    let addr: SocketAddr = "127.0.0.1:55321".parse().expect("addr");
    let fingerprint = create_test_fingerprint(addr);
    let token = "vod-preserved-token";
    let stream_url = format!("http://{origin_addr}/movie/user/pass/42.ts");
    let mut channel = create_test_live_channel(&stream_url);
    channel.item_type = PlaylistItemType::Video;
    channel.cluster = shared::model::XtreamCluster::Video;

    app_state.active_users.add_connection(&addr).await;
    app_state
        .active_users
        .create_user_session(crate::api::model::CreateUserSessionParams {
            user: &user,
            session_token: token,
            virtual_id: channel.virtual_id,
            provider: "provider_1",
            stream_url: &stream_url,
            addr: &addr,
            client_ip: "127.0.0.1",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let bound = app_state
        .active_users
        .update_connection(tuliprox_session::ActiveUserConnectionParams {
            uid: 7701,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: 0,
            connection_kind: ConnectionKind::Normal,
            priority: user.priority,
            soft_priority: user.soft_priority,
            fingerprint: &fingerprint,
            provider: Arc::from("provider_1"),
            stream_channel: &channel,
            user_agent: std::borrow::Cow::Borrowed("ua"),
            session_token: Some(token),
            history: tuliprox_session::HistoryDecision::default(),
        })
        .await;
    assert!(bound.is_some(), "the first range registers its stream");
    let _ = app_state.active_users.release_stream(&addr).await;
    app_state
        .active_users
        .media_started_flag(&user.username, token)
        .await
        .expect("preserved session")
        .store(true, std::sync::atomic::Ordering::Release);
    let preserved = app_state.active_users.get_user_session(&user.username, token).await.expect("preserved session");
    assert_eq!(preserved.lifecycle, PlaybackLifecycle::Preserved);
    assert_eq!(app_state.active_users.user_connections(&user.username).await, 0);
    let preserved_version = preserved.transition_version;

    let input = app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input");
    let target = plain_target();
    let task_state = Arc::clone(&app_state);
    let task_input = Arc::clone(&input);
    let task_url = stream_url.clone();
    let task = tokio::spawn(async move {
        let user = make_user("vod-preserved-user", 1);
        let fingerprint = create_test_fingerprint(addr);
        let mut channel = create_test_live_channel(&task_url);
        channel.item_type = PlaylistItemType::Video;
        channel.cluster = shared::model::XtreamCluster::Video;
        let mut call = char_call(
            &fingerprint,
            &task_state,
            token,
            channel,
            PlaybackSource::Single { input: &task_input, stream_url: &task_url },
            &target,
            &user,
        );
        call.req_headers.insert("range", "bytes=100-199".parse().expect("range value"));
        call.run().await
    });
    tokio::time::timeout(Duration::from_secs(5), accepted.notified()).await.expect("the open reached the origin");
    task.abort();
    assert!(task.await.is_err(), "the aborted range must not produce an outcome");

    let app_ref = &app_state;
    wait_for_cleanup(|| async move {
        app_ref
            .active_users
            .get_user_session("vod-preserved-user", token)
            .await
            .is_some_and(|session| session.transition_version == preserved_version + 2)
    })
    .await;
    let kept =
        app_state.active_users.get_user_session(&user.username, token).await.expect("the preserved session stays");
    assert_eq!(kept.lifecycle, PlaybackLifecycle::Preserved);
    assert!(kept.media_started.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(kept.provider.as_ref(), "provider_1");
    assert_eq!(app_state.active_users.user_connections(&user.username).await, 0);
    server_task.abort();
}

async fn spawn_retry_origin(
    head: Vec<u8>,
    body: Vec<u8>,
) -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let origin_addr = listener.local_addr().expect("origin addr");
    let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task_accepts = Arc::clone(&accepts);
    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let count = task_accepts.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
            let head = head.clone();
            let body = body.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut chunk = [0_u8; 1024];
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                if count > 1 {
                    if socket.write_all(&head).await.is_err() {
                        return;
                    }
                    let _ = socket.write_all(&body).await;
                }
                let mut sink = [0_u8; 1024];
                loop {
                    match socket.read(&mut sink).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                }
            });
        }
    });
    (origin_addr, accepts, server_task)
}

#[tokio::test]
async fn cancel_then_immediate_retry_same_token_registers_its_stream() {
    let body = ts_fixture();
    let head_text = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    for without_limits in [false, true] {
        let (origin_addr, accepts, server_task) = spawn_retry_origin(head_text.as_bytes().to_vec(), body.clone()).await;
        let app_state = provider_state_with_input_url(&format!("http://{origin_addr}"));
        enable_user_limits(&app_state);
        let input =
            Arc::clone(&app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input"));
        let target = plain_target();
        let stream_url = format!("http://{origin_addr}/live/user1/pass1/42.ts");
        let token = if without_limits { "retry-nolimits-token" } else { "retry-grace-token" };
        let username = if without_limits { "retry-nolimits-user" } else { "retry-grace-user" };

        let first_state = Arc::clone(&app_state);
        let first_input = Arc::clone(&input);
        let first_target = Arc::clone(&target);
        let first_url = stream_url.clone();
        let first = tokio::spawn(async move {
            let user = make_user(username, 1);
            let fingerprint = create_test_fingerprint("127.0.0.1:55322".parse().expect("addr"));
            let channel = create_test_live_channel(&first_url);
            let mut call = char_call(
                &fingerprint,
                &first_state,
                token,
                channel,
                PlaybackSource::Single { input: &first_input, stream_url: &first_url },
                &first_target,
                &user,
            );
            call.connection_permission = UserConnectionPermission::GracePeriod;
            call.grace_mode = Some(GraceMode::Instant);
            call.run().await
        });
        wait_for_accepts(&accepts, 1).await;
        assert_eq!(app_state.active_users.user_connections(username).await, 1, "grace reservation counted");
        first.abort();
        if without_limits {
            let mut config = (**app_state.app_config.config.load()).clone();
            config.user_access_control = false;
            app_state.app_config.config.store(Arc::new(config));
        }
        let second_state = Arc::clone(&app_state);
        let second_input = Arc::clone(&input);
        let second_target = Arc::clone(&target);
        let second_url = stream_url.clone();
        let second = tokio::spawn(async move {
            let user = make_user(username, 1);
            let fingerprint = create_test_fingerprint("127.0.0.1:55323".parse().expect("addr"));
            let channel = create_test_live_channel(&second_url);
            char_call(
                &fingerprint,
                &second_state,
                token,
                channel,
                PlaybackSource::Single { input: &second_input, stream_url: &second_url },
                &second_target,
                &user,
            )
            .run()
            .await
        });
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), second).await.expect("retry finishes").expect("retry task");
        assert!(first.await.is_err(), "the cancelled first attempt has no outcome");
        assert_eq!(outcome.response.status(), StatusCode::OK, "without_limits={without_limits}");
        assert_eq!(outcome.failure_class, None, "without_limits={without_limits}");
        assert_eq!(app_state.active_users.user_connections(username).await, 1, "without_limits={without_limits}");
        // The no-limits retry registers its stream without a session row.
        assert_eq!(
            app_state.active_users.playback_resource_counts().await,
            (1, usize::from(!without_limits)),
            "without_limits={without_limits}"
        );
        drop(outcome);
        let app_ref = &app_state;
        wait_for_cleanup(|| async move { app_ref.active_provider.get_provider_connections_count() == 0 }).await;
        server_task.abort();
    }
}

#[tokio::test]
async fn abort_of_counted_grace_reservation_frees_the_user_count() {
    let (origin_addr, accepted, server_task) = spawn_stalling_origin(None).await;
    let app_state = provider_state_with_input_url(&format!("http://{origin_addr}"));
    enable_user_limits(&app_state);
    let input = Arc::clone(&app_state.app_config.get_input_by_name(&"provider_1".intern()).expect("provider input"));
    let target = plain_target();
    let task_state = Arc::clone(&app_state);
    let task_input = Arc::clone(&input);
    let stream_url = format!("http://{origin_addr}/live/user1/pass1/42.ts");
    let task_url = stream_url.clone();
    let task = tokio::spawn(async move {
        let user = make_user("counted-abort-user", 1);
        let fingerprint = create_test_fingerprint("127.0.0.1:55324".parse().expect("addr"));
        let channel = create_test_live_channel(&task_url);
        let mut call = char_call(
            &fingerprint,
            &task_state,
            "counted-abort-token",
            channel,
            PlaybackSource::Single { input: &task_input, stream_url: &task_url },
            &target,
            &user,
        );
        call.connection_permission = UserConnectionPermission::GracePeriod;
        call.grace_mode = Some(GraceMode::Instant);
        call.run().await
    });
    tokio::time::timeout(Duration::from_secs(5), accepted.notified()).await.expect("the open reached the origin");
    assert_eq!(app_state.active_users.user_connections("counted-abort-user").await, 1);
    let counted = app_state
        .active_users
        .get_user_session("counted-abort-user", "counted-abort-token")
        .await
        .expect("counted session");
    assert_eq!(counted.lifecycle, PlaybackLifecycle::GraceActive);

    task.abort();
    assert!(task.await.is_err(), "the aborted open must not produce an outcome");
    let app_ref = &app_state;
    wait_for_cleanup(|| async move {
        app_ref.active_users.user_connections("counted-abort-user").await == 0
            && app_ref.active_users.get_user_session("counted-abort-user", "counted-abort-token").await.is_none()
    })
    .await;
    assert_eq!(app_state.active_users.user_connections("counted-abort-user").await, 0);
    assert_eq!(app_state.active_users.playback_resource_counts().await, (0, 0));
    server_task.abort();
}
