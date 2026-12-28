//! Characterization tests for `xtream_player_api_stream_with_query` paths that the
//! existing tests in this module do not reach. Each test pins the status code, the
//! fallback header where one is set, and that no user or provider connection is left.

use super::{
    cache_xtream_test_item, m3u_timeshift_input, m3u_timeshift_item, response_body_text, short_epg_live_item,
    short_epg_target, tv_channel_xtream_test_state, xtream_player_api_stream,
};
use crate::{
    api::{
        endpoints::xtream_api::{ApiStreamContext, ApiStreamRequest},
        model::{create_test_app_state, AppState, UserApiRequest},
    },
    auth::Fingerprint,
    model::{Config, ConfigInput, ConfigTarget, NetworkAccess, ProxyUserCredentials},
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use shared::model::{ClusterFlags, InputType, ProxyUserStatus, StreamProperties};
use std::sync::Arc;
use tempfile::tempdir;

fn fingerprint(ip: &str) -> Fingerprint {
    Fingerprint::new("fp".to_string(), ip.to_string(), "127.0.0.1:0".parse().expect("addr"))
}

fn stream_user(username: &str) -> Arc<ProxyUserCredentials> {
    let mut user = ProxyUserCredentials::default();
    user.username = username.to_string();
    user.password = "secret".to_string();
    user.max_connections = 5;
    user.output_clusters = ClusterFlags::all();
    Arc::new(user)
}

fn xtream_input() -> ConfigInput {
    ConfigInput {
        id: 1,
        name: "provider_a".into(),
        input_type: InputType::Xtream,
        url: "http://127.0.0.1:1".to_string(),
        username: Some("user".to_string()),
        password: Some("pass".to_string()),
        enabled: true,
        max_connections: 5,
        ..ConfigInput::default()
    }
}

async fn live_state() -> (tempfile::TempDir, Arc<AppState>, Arc<ConfigTarget>) {
    let dir = tempdir().expect("temp dir");
    let config = Config {
        storage_dir: dir.path().to_string_lossy().into_owned(),
        user_access_control: true,
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    let target = Arc::new(short_epg_target());
    let mut item = short_epg_live_item();
    item.provider_id = 100;
    item.input_name = "provider_a".into();
    item.url = "http://127.0.0.1:1/live/user/pass/100.ts".into();
    cache_xtream_test_item(&app_state, &target, item, Some(xtream_input())).await;
    app_state.active_provider.update_config(&app_state.app_config);
    (dir, app_state, target)
}

async fn call(
    app_state: &Arc<AppState>,
    user_target: Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)>,
    context: ApiStreamContext,
    stream_id: &str,
    action_path: &str,
    is_head: bool,
) -> axum::response::Response {
    xtream_player_api_stream(
        &fingerprint("127.0.0.1"),
        &HeaderMap::new(),
        app_state,
        &UserApiRequest::default(),
        ApiStreamRequest::from(context, "alice", "secret", stream_id, action_path),
        user_target,
        is_head,
    )
    .await
    .into_response()
}

fn fallback_header(response: &axum::response::Response) -> Option<String> {
    response.headers().get("X-Tuliprox-Fallback").and_then(|v| v.to_str().ok()).map(ToString::to_string)
}

async fn assert_no_connections(app_state: &Arc<AppState>, username: &str) {
    assert_eq!(app_state.active_users.user_connections(username).await, 0, "user connections after the request");
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0, "provider connections after the request");
}

#[tokio::test]
async fn wrong_credentials_answer_the_auth_status_and_take_no_connection() {
    let (_dir, app_state, _target) = live_state().await;
    let response = call(&app_state, None, ApiStreamContext::Live, "100.ts", "", false).await;
    // No api_proxy user matches alice/secret in this state, so the credential lookup fails.
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response_body_text(response).await.expect("body"), "");
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn network_access_denied_answers_forbidden_and_takes_no_connection() {
    let (_dir, app_state, target) = live_state().await;
    let mut user = (*stream_user("alice")).clone();
    user.network_access = Some(NetworkAccess {
        allowed_countries: Vec::new(),
        allowed_networks: vec!["192.168.0.0/16".parse().expect("cidr")],
    });
    let response = xtream_player_api_stream(
        &fingerprint("10.0.0.5"),
        &HeaderMap::new(),
        &app_state,
        &UserApiRequest::default(),
        ApiStreamRequest::from(ApiStreamContext::Live, "alice", "secret", "100.ts", ""),
        Some((Arc::new(user), target)),
        false,
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn target_without_xtream_output_answers_custom_video_for_ts_and_auth_status_for_m3u8() {
    let (_dir, app_state, target) = live_state().await;
    let mut bare = (*target).clone();
    bare.output = Vec::new();
    let target = Arc::new(bare);
    let user = stream_user("alice");

    let ts =
        call(&app_state, Some((Arc::clone(&user), Arc::clone(&target))), ApiStreamContext::Live, "100.ts", "", false)
            .await;
    assert_eq!(ts.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(fallback_header(&ts), Some("channel_unavailable".to_string()));

    let m3u8 = call(&app_state, Some((user, target)), ApiStreamContext::Live, "100.m3u8", "", false).await;
    assert_eq!(m3u8.status(), StatusCode::FORBIDDEN);
    assert_eq!(fallback_header(&m3u8), None);
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn non_numeric_stream_id_answers_bad_request_with_and_without_hls_extension() {
    let (_dir, app_state, target) = live_state().await;
    let user = stream_user("alice");
    for stream_id in ["abc.ts", "abc.m3u8"] {
        let response = call(
            &app_state,
            Some((Arc::clone(&user), Arc::clone(&target))),
            ApiStreamContext::Live,
            stream_id,
            "",
            false,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "stream_id={stream_id}");
    }
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn unknown_id_answers_custom_video_for_ts_and_hls_manifest_404_for_m3u8() {
    let (_dir, app_state, target) = live_state().await;
    let user = stream_user("alice");

    let ts =
        call(&app_state, Some((Arc::clone(&user), Arc::clone(&target))), ApiStreamContext::Live, "999.ts", "", false)
            .await;
    assert_eq!(ts.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(fallback_header(&ts), Some("channel_unavailable".to_string()));

    let m3u8 = call(&app_state, Some((user, target)), ApiStreamContext::Live, "999.m3u8", "", false).await;
    assert_eq!(m3u8.status(), StatusCode::NOT_FOUND);
    assert_eq!(fallback_header(&m3u8), Some("channel_unavailable".to_string()));
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn switched_off_channel_hls_timeshift_answers_the_switched_off_manifest_404() {
    let dir = tempdir().expect("temp dir");
    let config = Config {
        storage_dir: dir.path().to_string_lossy().into_owned(),
        user_access_control: true,
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    let target = Arc::new(short_epg_target());
    let mut item = m3u_timeshift_item();
    if let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() {
        live.tv_archive = Some(0);
        live.tv_archive_duration = Some(0);
        live.catchup = None;
        live.catchup_disabled = true;
    }
    cache_xtream_test_item(&app_state, &target, item, Some(m3u_timeshift_input())).await;
    let user = stream_user("alice");

    let response =
        call(&app_state, Some((user, target)), ApiStreamContext::Timeshift, "100.m3u8", "60/2024-01-01:00-00", false)
            .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(fallback_header(&response), Some("channel_unavailable".to_string()));
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn expired_user_plain_live_answers_admission_failure_for_ts_and_hls_for_m3u8() {
    let (_dir, app_state, target) = live_state().await;
    let mut expired = (*stream_user("alice")).clone();
    expired.status = Some(ProxyUserStatus::Expired);
    let expired = Arc::new(expired);

    let ts = call(
        &app_state,
        Some((Arc::clone(&expired), Arc::clone(&target))),
        ApiStreamContext::Live,
        "100.ts",
        "",
        false,
    )
    .await;
    assert_eq!(ts.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(fallback_header(&ts), Some("user_account_expired".to_string()));

    let m3u8 = call(&app_state, Some((expired, target)), ApiStreamContext::Live, "100.m3u8", "", false).await;
    assert_eq!(m3u8.status(), StatusCode::FORBIDDEN);
    assert_eq!(fallback_header(&m3u8), Some("user_account_expired".to_string()));
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn output_filter_denied_single_candidate_answers_custom_video_for_ts_and_manifest_404_for_m3u8() {
    let (_dir, app_state, target) = live_state().await;
    let mut user = (*stream_user("alice")).clone();
    user.output_clusters = ClusterFlags::empty();
    let user = Arc::new(user);

    let ts =
        call(&app_state, Some((Arc::clone(&user), Arc::clone(&target))), ApiStreamContext::Live, "100.ts", "", false)
            .await;
    assert_eq!(ts.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(fallback_header(&ts), Some("channel_unavailable".to_string()));

    let m3u8 = call(&app_state, Some((user, target)), ApiStreamContext::Live, "100.m3u8", "", false).await;
    assert_eq!(m3u8.status(), StatusCode::NOT_FOUND);
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn missing_input_single_candidate_answers_bad_request() {
    let dir = tempdir().expect("temp dir");
    let config = Config { storage_dir: dir.path().to_string_lossy().into_owned(), ..Config::default() };
    let app_state = create_test_app_state(config);
    let target = Arc::new(short_epg_target());
    let mut item = short_epg_live_item();
    item.provider_id = 100;
    item.url = "http://127.0.0.1:1/live/user/pass/100.ts".into();
    // No input is cached for the item, so the candidate has no input to play from.
    cache_xtream_test_item(&app_state, &target, item, None).await;
    let user = stream_user("alice");

    let response = call(&app_state, Some((user, target)), ApiStreamContext::Live, "100.ts", "", false).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn m3u_timeshift_with_unparseable_action_path_answers_bad_request_for_a_valid_user() {
    let dir = tempdir().expect("temp dir");
    let config = Config {
        storage_dir: dir.path().to_string_lossy().into_owned(),
        user_access_control: true,
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    let target = Arc::new(short_epg_target());
    cache_xtream_test_item(&app_state, &target, m3u_timeshift_item(), Some(m3u_timeshift_input())).await;
    let user = stream_user("alice");

    let response =
        call(&app_state, Some((user, target)), ApiStreamContext::Timeshift, "100.ts", "invalid", false).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn timeshift_outside_the_catchup_limit_answers_unavailable_for_ts_and_manifest_for_m3u8() {
    let dir = tempdir().expect("temp dir");
    let config = Config {
        storage_dir: dir.path().to_string_lossy().into_owned(),
        user_access_control: true,
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    let target = Arc::new(short_epg_target());
    let mut item = m3u_timeshift_item();
    if let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() {
        assert!(live.set_catchup_days(1));
    }
    cache_xtream_test_item(&app_state, &target, item, Some(m3u_timeshift_input())).await;
    let user = stream_user("alice");
    let start = (chrono::Utc::now() - chrono::Duration::days(2)).format("%Y-%m-%d:%H-%M").to_string();
    let action_path = format!("60/{start}");

    let ts = call(
        &app_state,
        Some((Arc::clone(&user), Arc::clone(&target))),
        ApiStreamContext::Timeshift,
        "100.ts",
        &action_path,
        false,
    )
    .await;
    assert_eq!(ts.status(), StatusCode::NOT_FOUND);

    let m3u8 =
        call(&app_state, Some((user, target)), ApiStreamContext::Timeshift, "100.m3u8", &action_path, false).await;
    assert_eq!(m3u8.status(), StatusCode::NOT_FOUND);
    assert_eq!(fallback_header(&m3u8), Some("channel_unavailable".to_string()));
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn tv_entry_head_answers_without_starting_the_encoder() {
    let dir = tempdir().expect("temp dir");
    let (app_state, target, _input, instances) = tv_channel_xtream_test_state(&dir).await;
    let user = stream_user("alice");

    let response = call(&app_state, Some((user, target)), ApiStreamContext::Live, "100.ts", "", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(instances.count(), 0, "a HEAD probe must not start the channel runtime");
    assert_no_connections(&app_state, "alice").await;
}

#[tokio::test]
async fn group_timeshift_serves_the_second_candidate_after_the_first_candidate_fails() {
    use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .with_member_archives(&[Some(7), Some(7)])
        .origin_status("solis", 502)
        .build()
        .await;
    let start = (chrono::Utc::now() - chrono::Duration::hours(1)).format("%Y-%m-%d:%H-%M").to_string();
    let response = env.get_xtream_timeshift(env.group_vid, "60", &start).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("korath"), 1, "the second candidate must serve");
    assert_eq!(env.origin_hits("solis"), 1, "the first candidate must be tried once");
}

#[tokio::test]
async fn group_timeshift_with_all_candidates_failing_keeps_the_last_candidate_response() {
    use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .with_member_archives(&[Some(7), Some(7)])
        .origin_status("solis", 502)
        .origin_status("korath", 502)
        .build()
        .await;
    let start = (chrono::Utc::now() - chrono::Duration::hours(1)).format("%Y-%m-%d:%H-%M").to_string();
    let response = env.get_xtream_timeshift(env.group_vid, "60", &start).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(env.origin_hits("solis"), 1, "the first candidate must be tried once");
    assert_eq!(env.origin_hits("korath"), 1, "the last candidate must be tried once");
}

#[tokio::test]
async fn blocked_user_answers_bad_request_before_playback() {
    let (_dir, app_state, target) = live_state().await;
    let user = stream_user("alice");
    let addr: std::net::SocketAddr = "127.0.0.1:55991".parse().expect("addr");
    let busy = Fingerprint::new("fp-busy".to_string(), "127.0.0.1".to_string(), addr);
    app_state.connection_manager.add_connection(&addr).await;
    app_state
        .active_users
        .create_user_session(crate::api::model::CreateUserSessionParams {
            user: &user,
            session_token: "watching-session",
            virtual_id: 100,
            provider: "provider_a",
            stream_url: "http://127.0.0.1:1/live/user/pass/100.ts",
            addr: &addr,
            client_ip: "",
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            connection_kind: Some(crate::api::model::ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let channel = shared::model::StreamChannel {
        target_id: 1,
        virtual_id: 100,
        group_virtual_id: None,
        provider_id: 100,
        input_name: "provider_a".into(),
        item_type: shared::model::PlaylistItemType::Live,
        cluster: shared::model::XtreamCluster::Live,
        group: "Live".into(),
        title: "Live".into(),
        url: "http://127.0.0.1:1/live/user/pass/100.ts".into(),
        shared: false,
        shared_joined_existing: None,
        shared_stream_id: None,
        technical: None,
        epg_channel_id: None,
        epg_reference_ts: None,
        upstream_user_agent: None,
    };
    app_state
        .connection_manager
        .update_connection(crate::api::model::ConnectionParams {
            meter_uid: 402,
            username: "alice",
            max_connections: 5,
            soft_connections: 0,
            connection_kind: crate::api::model::ConnectionKind::Normal,
            priority: 0,
            soft_priority: 0,
            fingerprint: &busy,
            provider: "provider_a".into(),
            stream_channel: &channel,
            user_agent: std::borrow::Cow::Borrowed("player/1.0"),
            session_token: Some("watching-session"),
        })
        .await;
    app_state.active_users.block_user_for_stream(&addr, shared::model::VirtualId::new(100), 60).await;
    assert!(app_state.active_users.is_user_blocked_for_stream("alice", shared::model::VirtualId::new(100)).await);

    let response = xtream_player_api_stream(
        &Fingerprint::new("fp-new".to_string(), "127.0.0.1".to_string(), "127.0.0.1:55992".parse().expect("addr")),
        &HeaderMap::new(),
        &app_state,
        &UserApiRequest::default(),
        ApiStreamRequest::from(ApiStreamContext::Live, "alice", "secret", "100.ts", ""),
        Some((user, target)),
        false,
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn user_shifted_timeshift_start_inside_the_limit_is_not_refused() {
    let dir = tempdir().expect("temp dir");
    let config = Config {
        storage_dir: dir.path().to_string_lossy().into_owned(),
        user_access_control: true,
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    let target = Arc::new(short_epg_target());
    let mut item = m3u_timeshift_item();
    if let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() {
        assert!(live.set_catchup_days(1));
    }
    cache_xtream_test_item(&app_state, &target, item, Some(m3u_timeshift_input())).await;
    let mut user = (*stream_user("alice")).clone();
    user.epg_request_timeshift = Some("2".to_string());
    let user = Arc::new(user);
    // 25 hours ago is outside the one day limit; the two hour user shift moves the start inside it.
    let start = (chrono::Utc::now() - chrono::Duration::hours(25)).format("%Y-%m-%d:%H-%M").to_string();
    let action_path = format!("60/{start}");

    let response =
        call(&app_state, Some((user, target)), ApiStreamContext::Timeshift, "100.ts", &action_path, false).await;
    let location = response.headers().get(axum::http::header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    assert_eq!(response.status(), StatusCode::FOUND, "location={location}");
    let shifted_start =
        chrono::NaiveDateTime::parse_from_str(&start, "%Y-%m-%d:%H-%M").expect("start format").and_utc()
            + chrono::Duration::hours(2);
    assert_eq!(location, format!("http://provider.example/channel/video-{}-3600.m3u8", shifted_start.timestamp()));
}
