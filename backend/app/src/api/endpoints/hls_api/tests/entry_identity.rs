use super::{
    access_lease_id_from_variant_uri, access_lease_session_token, cache_test_m3u_hls_item,
    configure_default_test_server, enable_channel_unavailable_custom_response, enable_hls_cache, get_response,
    hls_custom_video_test_user, proxy_session_id_from_variant_uri, response_body, single_hls_provider_input,
    single_variant_master_playlist, single_variant_uri, store_test_sources_with_target, test_addr_with_port,
    test_app_state, test_app_state_with_inputs, test_fingerprint, test_fingerprint_with_addr,
    test_hls_entry_stream_context, test_hls_input, test_hls_share_target, test_m3u_hls_item, test_m3u_hls_share_target,
};
use crate::{
    api::model::{
        build_proxy_session_id, ConnectionKind, HlsAccessLease, HlsAccessLeaseId, HlsAccessLeaseTouch,
        HlsOriginSourceKind, HlsPlaybackFamilyKey, HlsSessionKey, ProxySessionId,
    },
    model::{Config, ConfigInput, ConfigTarget, ProxyUserCredentials, ReverseProxyConfig},
    processing::parser::hls::{rewrite_hls, RewriteHlsProps},
};
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
};
use shared::{
    model::{
        InputType, PlaylistItem, PlaylistItemHeader, PlaylistItemType, ReverseProxyConfigDto, UserConnectionPermission,
        XtreamCluster,
    },
    utils::Internable,
};
use std::sync::Arc;
use tuliprox_session::ResolvedIdentity;

#[test]
fn virtual_hls_entry_path_uses_single_manifest_extension() {
    let user = hls_custom_video_test_user();
    let xtream_target = ConfigTarget::from(&shared::model::ConfigTargetDto {
        output: vec![shared::model::TargetOutputDto::Xtream(shared::model::XtreamTargetOutputDto::default())],
        ..Default::default()
    });
    let xtream_input = ConfigInput { input_type: InputType::Xtream, ..ConfigInput::default() };
    let m3u_target = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
    let m3u_input = ConfigInput { input_type: InputType::M3u, ..ConfigInput::default() };

    let xtream_path = super::super::build_virtual_hls_entry_path(&xtream_target, &xtream_input, &user, 59);
    let m3u_path = super::super::build_virtual_hls_entry_path(&m3u_target, &m3u_input, &user, 59);

    assert_eq!(xtream_path, "/live/viewer/secret/59.m3u8");
    assert_eq!(m3u_path, "/m3u-stream/live/viewer/secret/59.m3u8");
    assert!(!xtream_path.contains("..m3u8"));
    assert!(!m3u_path.contains("..m3u8"));
}

#[test]
fn hls_origin_source_kind_covers_xtream_m3u_and_direct_media_playlist() {
    assert_eq!(super::super::hls_origin_source_kind(InputType::Xtream), HlsOriginSourceKind::XtreamLive);
    assert_eq!(super::super::hls_origin_source_kind(InputType::M3u), HlsOriginSourceKind::M3uMediaPlaylist);
    assert_eq!(super::super::hls_origin_source_kind(InputType::Library), HlsOriginSourceKind::DirectMediaPlaylist);
}

#[test]
fn hls_origin_resolution_preserves_legacy_built_xtream_origin_url() {
    let input = ConfigInput {
        id: 7,
        name: Arc::from("xtream"),
        input_type: InputType::Xtream,
        url: "http://origin.example.com/base".to_string(),
        username: Some("source-user".to_string()),
        password: Some("source-pass".to_string()),
        ..ConfigInput::default()
    };

    let origin =
        super::super::build_hls_origin_resolution(&input, "http://other.example.com/live/other/creds/1025126.m3u8")
            .expect("xtream origin should resolve");

    assert_eq!(origin.session_entry_url.as_str(), "http://other.example.com/live/other/creds/1025126.m3u8");
    assert_eq!(origin.hls_url, origin.session_entry_url.as_str());
    assert!(origin.session_entry_url.url_failover_provider().is_none());
}

#[test]
fn hls_origin_resolution_uses_m3u_playlist_item_url() {
    let input = ConfigInput {
        id: 9,
        name: Arc::from("m3u"),
        input_type: InputType::M3u,
        url: "http://playlist.example.com/list.m3u".to_string(),
        ..ConfigInput::default()
    };

    let origin = super::super::build_hls_origin_resolution(&input, "http://media.example.com/live/channel/index.m3u8")
        .expect("m3u hls origin should resolve");
    let source = super::super::build_hls_origin_source(&input, "stable-item");

    assert_eq!(origin.session_entry_url.as_str(), "http://media.example.com/live/channel/index.m3u8");
    assert_eq!(source.source_kind, HlsOriginSourceKind::M3uMediaPlaylist);
    assert_eq!(source.session_key().stable_value(), "input:9|hls|stable-item");
}

#[tokio::test]
async fn hls_cache_entry_returns_master_playlist_without_origin_refresh_or_session_creation() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    let input = ConfigInput { id: 1, name: Arc::from("test-input"), ..Default::default() };
    let request_url = "http://origin.example.com/live/user/pass/12345.m3u8";
    let origin_source = super::super::build_hls_origin_source(&input, "12345");
    let session_key = origin_source.session_key();

    let response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source,
        12345,
        None,
        None,
        None,
        request_url,
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        Some("/iptv"),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()),
        Some("application/vnd.apple.mpegurl")
    );
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).and_then(|value| value.to_str().ok()),
        Some("private, no-store, no-cache, must-revalidate")
    );
    assert!(response.headers().get(header::LOCATION).is_none());
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
    assert!(response.headers().get(header::VARY).is_none());
    let content_length = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .expect("content length");
    let body = response_body(response).await;
    assert_eq!(content_length, body.len());
    let body = std::str::from_utf8(&body).expect("master playlist should be UTF-8");
    assert_eq!(body.matches("/iptv").count(), 1);
    let variant_uri = body.lines().nth(2).expect("single variant URI");
    assert!(variant_uri.starts_with("/iptv/hls/shared/live/"));
    assert!(variant_uri.ends_with("/manifest.m3u8"));
    let access_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(variant_uri).to_string());
    assert_eq!(access_lease_id.0.len(), 22);
    let proxy_session_id = ProxySessionId(proxy_session_id_from_variant_uri(variant_uri).to_string());
    let lease = app_state
        .hls
        .proxy
        .access_lease_response_snapshot(&access_lease_id, &proxy_session_id, super::super::current_time_millis())
        .await
        .expect("entry access lease");
    assert!(app_state
        .active_users
        .get_and_update_user_session(&lease.username, &lease.user_session_token)
        .await
        .is_some());
    assert!(app_state.hls.proxy.sessions().get_by_key(&session_key).await.is_none());
    assert_eq!(app_state.hls.proxy.metrics().snapshot().refresh_started, 0);
    assert_eq!(app_state.active_users.active_streams().await.len(), 0);
}

#[tokio::test]
async fn hls_cache_entry_master_playlist_uses_cache_when_target_hls_share_enabled() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let (bandwidth, variant_uri) = single_variant_master_playlist(response).await;
    assert_eq!(bandwidth, 3_000_000);
    assert!(variant_uri.starts_with("/hls/shared/live/"));
    assert!(variant_uri.ends_with("/manifest.m3u8"));
    assert_eq!(app_state.hls.proxy.access_leases().read().await.len(), 1);

    let proxy_session_id = ProxySessionId(proxy_session_id_from_variant_uri(&variant_uri).to_string());
    let origin_key = HlsSessionKey::new(input.id, "80510");
    let virtual_id_key = HlsSessionKey::new(input.id, "1001");
    assert_eq!(origin_key.stable_value(), "input:1|hls|80510");
    assert_eq!(proxy_session_id, build_proxy_session_id(&origin_key, &app_state.get_encrypt_secret()));
    assert_ne!(proxy_session_id, build_proxy_session_id(&virtual_id_key, &app_state.get_encrypt_secret()));

    let access_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&variant_uri).to_string());
    let lease = app_state
        .hls
        .proxy
        .access_leases()
        .write()
        .await
        .response_snapshot(&access_lease_id, &proxy_session_id, super::super::current_time_millis())
        .expect("access lease");
    assert_eq!(lease.stream_ref, "80510");
    assert_eq!(lease.virtual_id, 1001);
    assert_eq!(lease.known_bitrate_bps, Some(2_500_000));
}

#[tokio::test]
async fn hls_cache_entry_shares_content_session_across_targets_but_keeps_distinct_virtual_leases() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let first_target = test_hls_share_target(true);
    let mut second_target = test_hls_share_target(true);
    second_target.id = 2;

    let first_response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &first_target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", None),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &super::super::build_virtual_hls_entry_path(&first_target, &input, &user, 1001),
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();
    let second_response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint_with_addr(test_addr_with_port(55124)),
        app_state: &app_state,
        user: &user,
        target: &second_target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/9007.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(9007, "80510", None),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &super::super::build_virtual_hls_entry_path(&second_target, &input, &user, 9007),
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(first_response.status(), StatusCode::OK);
    assert_eq!(second_response.status(), StatusCode::OK);
    let first_variant_uri = single_variant_uri(first_response).await;
    let second_variant_uri = single_variant_uri(second_response).await;
    assert_eq!(
        proxy_session_id_from_variant_uri(&first_variant_uri),
        proxy_session_id_from_variant_uri(&second_variant_uri)
    );
    assert_ne!(
        access_lease_id_from_variant_uri(&first_variant_uri),
        access_lease_id_from_variant_uri(&second_variant_uri)
    );

    let proxy_session_id = ProxySessionId(proxy_session_id_from_variant_uri(&first_variant_uri).to_string());
    let first_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&first_variant_uri).to_string());
    let second_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&second_variant_uri).to_string());
    let now_ms = super::super::current_time_millis();
    let mut leases = app_state.hls.proxy.access_leases().write().await;
    let first_lease = leases.response_snapshot(&first_lease_id, &proxy_session_id, now_ms).expect("first access lease");
    let second_lease =
        leases.response_snapshot(&second_lease_id, &proxy_session_id, now_ms).expect("second access lease");
    assert_eq!(first_lease.virtual_id, 1001);
    assert_eq!(second_lease.virtual_id, 9007);
    assert_eq!(first_lease.stream_ref, "80510");
    assert_eq!(second_lease.stream_ref, "80510");
}

#[tokio::test]
async fn hls_cache_entry_uses_legacy_path_when_target_hls_share_disabled() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(false);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 12345);

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/12345.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(12345, "80510", None),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    let location = response.headers().get(header::LOCATION).and_then(|value| value.to_str().ok()).unwrap_or("");
    assert!(!location.contains("/hls/shared/live/"));
    assert!(app_state.hls.proxy.access_leases().read().await.is_empty());
    assert_eq!(app_state.hls.proxy.metrics().snapshot().refresh_started, 0);
}

#[tokio::test]
async fn legacy_hls_token_route_renders_channel_unavailable_inline_when_target_hls_share_enabled() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    app_state.app_config.config.store(Arc::new(Config {
        custom_stream_response_enabled: true,
        reverse_proxy: Some(ReverseProxyConfig::from(&ReverseProxyConfigDto {
            hls_cache: Some(super::test_hls_cache_dto(&app_state)),
            ..Default::default()
        })),
        ..Default::default()
    }));
    configure_default_test_server(&app_state);
    enable_channel_unavailable_custom_response(&app_state);
    let user = app_state.app_config.get_user_credentials("hls-user").expect("test user should exist");
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    store_test_sources_with_target(&app_state, input.clone(), target.clone());
    let encrypt_secret = app_state.get_encrypt_secret();
    let legacy_manifest = rewrite_hls(
        &user,
        &RewriteHlsProps {
            secret: &encrypt_secret,
            base_url: "",
            content: "#EXTM3U\n#EXTINF:4.0,\nseg.ts\n",
            hls_url: "http://origin.example.com/live/user/pass/12345.m3u8".to_string(),
            target_id: target.id,
            virtual_id: 12345,
            input_id: input.id,
            user_token: Some("legacy-session-token"),
            origin_provider: None,
            origin_member_vid: None,
            playlist_kind: None,
            rebase: None,
        },
    );
    let token = legacy_manifest
        .lines()
        .find_map(|line| line.rsplit_once('/').map(|(_, token)| token.trim().to_string()))
        .expect("legacy hls segment token should be rendered");

    let response = super::super::hls_api_stream_resolved(
        test_fingerprint(),
        HeaderMap::new(),
        Arc::clone(&app_state),
        Arc::clone(&user),
        Arc::new(target),
        input.id,
        12345,
        token,
        false,
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::LOCATION));
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/vnd.apple.mpegurl");
    assert!(app_state.hls.proxy.access_leases().read().await.is_empty());
    assert_eq!(app_state.active_users.active_streams().await.len(), 0);
}

#[tokio::test]
async fn legacy_hls_token_route_with_invalid_token_returns_bad_request_when_target_hls_share_enabled() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    let user = app_state.app_config.get_user_credentials("hls-user").expect("test user should exist");
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    store_test_sources_with_target(&app_state, input.clone(), target.clone());

    let response = super::super::hls_api_stream_resolved(
        test_fingerprint(),
        HeaderMap::new(),
        Arc::clone(&app_state),
        user,
        Arc::new(target),
        input.id,
        12345,
        "not-a-valid-legacy-token.ts".to_string(),
        false,
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(app_state.hls.proxy.access_leases().read().await.is_empty());
    assert_eq!(app_state.active_users.active_streams().await.len(), 0);
}

#[tokio::test]
async fn hls_cache_entry_leases_update_effective_origin_acquire_policy_for_shared_session() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    let mut soft_user = ProxyUserCredentials::default();
    soft_user.username = "soft-user".to_string();
    soft_user.soft_priority = 20;
    let mut normal_user = ProxyUserCredentials::default();
    normal_user.username = "normal-user".to_string();
    normal_user.priority = -5;
    let input = ConfigInput { id: 1, name: Arc::from("test-input"), ..Default::default() };
    let request_url = "http://origin.example.com/live/user/pass/12345.m3u8";
    let origin_source = super::super::build_hls_origin_source(&input, "12345");
    let session_key = origin_source.session_key();
    let proxy_session_id = build_proxy_session_id(&session_key, &app_state.get_encrypt_secret());

    let soft_response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &soft_user,
        origin_source.clone(),
        12345,
        None,
        None,
        None,
        request_url,
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Soft),
        None,
    )
    .await;
    assert_eq!(soft_response.status(), StatusCode::OK);
    let soft_snapshot =
        app_state.hls.proxy.access_lease_session_snapshot(&proxy_session_id, super::super::current_time_millis()).await;
    let soft_policy = soft_snapshot.effective_origin_policy.expect("soft policy");
    assert_eq!(soft_policy.connection_kind, ConnectionKind::Soft);
    assert_eq!(soft_policy.priority, soft_user.soft_priority);

    // Different user/family, same shared HLS session. Normal media admission must upgrade
    // the future origin-account acquire policy without changing the shared session identity.
    let normal_response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &normal_user,
        origin_source,
        12345,
        None,
        None,
        None,
        request_url,
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        None,
    )
    .await;
    assert_eq!(normal_response.status(), StatusCode::OK);
    let normal_snapshot =
        app_state.hls.proxy.access_lease_session_snapshot(&proxy_session_id, super::super::current_time_millis()).await;
    let normal_policy = normal_snapshot.effective_origin_policy.expect("normal policy");
    assert_eq!(normal_policy.connection_kind, ConnectionKind::Normal);
    assert_eq!(normal_policy.priority, normal_user.priority);

    let (session, _) = app_state
        .hls
        .proxy
        .get_or_create_session_with_source_and_outcome(
            session_key,
            super::super::build_hls_origin_source(&input, "12345"),
            &app_state.get_encrypt_secret(),
            super::super::current_time_millis(),
        )
        .await;
    app_state
        .hls
        .proxy
        .sync_session_access_lease_count_and_detach_if_needed(
            &app_state.active_users,
            &app_state.active_provider,
            &session,
            &proxy_session_id,
            super::super::current_time_millis(),
        )
        .await;
    let session_policy = session.read().await.effective_origin_acquire_policy_or_default();
    assert_eq!(session_policy.connection_kind, ConnectionKind::Normal);
    assert_eq!(session_policy.priority, normal_user.priority);
}

#[tokio::test]
async fn hls_entry_reservation_of_a_client_that_leaves_frees_the_account() {
    let input = single_hls_provider_input("available-provider");
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();

    let reservation = super::super::try_reserve_hls_entry_origin_account_for_redirect(
        &app_state,
        &test_fingerprint(),
        &user,
        &input,
        12345,
        "http://account.example.com/live/account-user/account-pass/12345.m3u8",
        "hls-session-token",
        "hls-cache:test-session",
        crate::model::PlaybackKind::LiveHls,
        super::super::hls_origin_account_reservation_ttl_secs_fallback(),
        UserConnectionPermission::Allowed,
        ConnectionKind::Normal,
        false,
        None,
        None,
    )
    .await
    .expect("the free account is reserved");
    let in_use = || app_state.active_provider.active_connections().map_or(0, |counts| counts.values().sum::<usize>());
    assert_eq!(in_use(), 1);

    drop(reservation);
    assert_eq!(in_use(), 0, "a dropped request must not keep the account");
}

#[tokio::test]
async fn hls_entry_origin_reservation_blocks_foreign_sessions_only_after_media_confirmation() {
    let input = single_hls_provider_input("available-provider");
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    let session_owner = "hls-cache:test-session";

    let reservation = super::super::try_reserve_hls_entry_origin_account_for_redirect(
        &app_state,
        &test_fingerprint(),
        &user,
        &input,
        12345,
        "http://account.example.com/live/account-user/account-pass/12345.m3u8",
        "hls-session-token",
        session_owner,
        crate::model::PlaybackKind::LiveHls,
        super::super::hls_origin_account_reservation_ttl_secs_fallback(),
        UserConnectionPermission::Allowed,
        ConnectionKind::Normal,
        false,
        None,
        None,
    )
    .await
    .expect("provider reservation should be acquired before provisioning redirect");

    assert_eq!(reservation.request_url, "http://account.example.com/live/account-user/account-pass/12345.m3u8");
    assert!(reservation.selected_provider_config.is_some());
    assert_eq!(app_state.active_users.active_streams().await.len(), 0);
    app_state.connection_manager.release_managed_provider_handle(reservation.provider_handle);

    // A manifest-only entry reservation is still unconfirmed, so it must not block a
    // different HLS session: an abandoned start or a manifest retry has to leave the
    // provider capacity free for unrelated clients behind the same reverse proxy.
    let other_handle = app_state.active_provider.acquire_connection_with_grace_for_session(
        &input.name,
        &test_addr_with_port(55251),
        false,
        0,
        ConnectionKind::Normal,
        Some("other-owner"),
    );
    assert!(other_handle.is_some(), "an unconfirmed entry reservation must not block other HLS sessions");
    app_state.connection_manager.release_provider_handle(other_handle);

    let same_owner_handle = app_state.active_provider.acquire_connection_with_grace_for_session(
        &input.name,
        &test_addr_with_port(55252),
        false,
        0,
        ConnectionKind::Normal,
        Some(session_owner),
    );
    assert!(same_owner_handle.is_some(), "reserved provider must be reusable by the same HLS session owner");
    app_state.connection_manager.release_provider_handle(same_owner_handle);

    // Once real media activity confirms the lease, it reserves the provider slot and
    // other sessions are routed away from it.
    app_state.active_provider.confirm_playback_activity(session_owner);
    assert!(
        app_state
            .active_provider
            .acquire_connection_with_grace_for_session(
                &input.name,
                &test_addr_with_port(55253),
                false,
                0,
                ConnectionKind::Normal,
                Some("other-owner"),
            )
            .is_none(),
        "a confirmed reservation must stay blocked for other HLS sessions"
    );
}

#[tokio::test]
async fn hls_entry_origin_reservation_uses_persisted_alias_manifest_url() {
    use shared::model::PlaylistGroup;
    use tuliprox_repository::{get_input_m3u_playlist_file_path, get_input_storage_path, persist_input_m3u_playlist};

    let temp = tempfile::tempdir().expect("temp dir should be created");
    let input = ConfigInput {
        id: 1,
        name: Arc::from("primary-account"),
        input_type: InputType::M3u,
        url: "http://playlist.example/list.m3u?access_key=primary-playlist-key".to_string(),
        enabled: true,
        max_connections: 1,
        aliases: Some(vec![crate::model::ConfigInputAlias {
            id: 2,
            name: Arc::from("alias-account"),
            url: "http://playlist.example/list.m3u?access_key=alias-playlist-key".to_string(),
            username: None,
            password: None,
            max_connections: 0,
            priority: 0,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }]),
        ..ConfigInput::default()
    };
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    let mut config = (*app_state.app_config.config.load_full()).clone();
    config.storage_dir = temp.path().to_string_lossy().into_owned();
    app_state.app_config.config.store(Arc::new(config));

    let alias_name = "alias-account".intern();
    let storage_path = get_input_storage_path(&alias_name, &app_state.app_config.config.load().storage_dir)
        .await
        .expect("alias storage should be created");
    let playlist_path = get_input_m3u_playlist_file_path(&storage_path, &alias_name);
    let alias_playlist = vec![PlaylistGroup {
        id: 1,
        title: "Live".intern(),
        channels: vec![PlaylistItem {
            header: PlaylistItemHeader {
                id: "news24hd".intern(),
                input_stream_id: "news24hd".intern(),
                url: "http://stream.example:4000/news24hd/mono.m3u8?token=alias-stream-token".intern(),
                item_type: PlaylistItemType::Live,
                xtream_cluster: XtreamCluster::Live,
                ..PlaylistItemHeader::default()
            },
        }],
        xtream_cluster: XtreamCluster::Live,
    }];
    persist_input_m3u_playlist(&app_state.app_config, &playlist_path, &alias_playlist)
        .await
        .expect("alias playlist should persist");

    let primary_handle = app_state
        .active_provider
        .acquire_exact_connection_with_grace_for_session(
            &input.name,
            &test_fingerprint().addr,
            false,
            0,
            ConnectionKind::Normal,
            Some("primary-session"),
        )
        .expect("primary account should be allocated");

    let reservation = super::super::try_reserve_hls_entry_origin_account_for_redirect(
        &app_state,
        &test_fingerprint(),
        &{
            let mut creds = ProxyUserCredentials::default();
            creds.username = "hls-user".to_string();
            creds
        },
        &input,
        12345,
        "http://stream.example:4000/news24hd/mono.m3u8?token=primary-stream-token",
        "alias-session-token",
        "alias-session-owner",
        crate::model::PlaybackKind::LiveHls,
        super::super::hls_origin_account_reservation_ttl_secs_fallback(),
        UserConnectionPermission::Allowed,
        ConnectionKind::Normal,
        false,
        None,
        None,
    )
    .await
    .expect("alias provider reservation should succeed");

    assert_eq!(
        reservation.selected_provider_config.as_ref().map(|provider| provider.name.as_ref()),
        Some("alias-account")
    );
    assert_eq!(reservation.request_url, "http://stream.example:4000/news24hd/mono.m3u8?token=alias-stream-token");

    app_state.connection_manager.release_managed_provider_handle(reservation.provider_handle);
    app_state.connection_manager.release_provider_handle(Some(primary_handle));
}

#[tokio::test]
async fn hls_virtual_entry_reservation_uses_input_stream_id_for_shared_session_owner() {
    let input = single_hls_provider_input("origin-id-reservation-input");
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    enable_hls_cache(&app_state);
    let target = Arc::new(test_m3u_hls_share_target());
    let item = test_m3u_hls_item(
        &input,
        1001,
        "80510",
        "http://account.example.com/live/account-user/account-pass/80510.m3u8",
    );
    cache_test_m3u_hls_item(&app_state, &target, item).await;
    let stream_identity = super::super::HlsEntryStreamIdentity::new(1001, "80510").expect("input stream identity");
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();

    assert!(
        super::super::try_reserve_hls_virtual_entry_origin_account_for_redirect(
            &app_state,
            &test_fingerprint(),
            &user,
            &target,
            &input,
            &stream_identity,
            "",
            false,
        )
        .await
    );

    let expected_key = HlsSessionKey::new(input.id, "80510");
    let expected_proxy_session_id = build_proxy_session_id(&expected_key, &app_state.get_encrypt_secret());
    let expected_owner = crate::api::model::build_hls_origin_session_owner(&expected_proxy_session_id);
    let same_owner_handle = app_state.active_provider.acquire_connection_with_grace_for_session(
        &input.name,
        &test_addr_with_port(55253),
        false,
        0,
        ConnectionKind::Normal,
        Some(&expected_owner),
    );
    assert!(same_owner_handle.is_some(), "reservation must be owned by input:1|hls|80510, not virtual_id=1001");
    app_state.connection_manager.release_provider_handle(same_owner_handle);
}

#[tokio::test]
async fn hls_cache_entry_creates_new_lease_for_same_user_session_and_proxy_session() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    let input = ConfigInput { id: 1, name: Arc::from("test-input"), ..Default::default() };
    let request_url = "http://origin.example.com/live/user/pass/12345.m3u8";
    let origin_source = super::super::build_hls_origin_source(&input, "12345");

    let first_response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source.clone(),
        12345,
        None,
        None,
        None,
        request_url,
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        None,
    )
    .await;
    let first_variant_uri = single_variant_uri(first_response).await;
    let proxy_session_id = ProxySessionId(proxy_session_id_from_variant_uri(&first_variant_uri).to_string());
    let first_access_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&first_variant_uri).to_string());
    let first_session_token = access_lease_session_token(&app_state, &proxy_session_id, &first_access_lease_id).await;

    let second_response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source,
        12345,
        None,
        None,
        None,
        request_url,
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        None,
    )
    .await;
    let second_variant_uri = single_variant_uri(second_response).await;
    assert_ne!(
        access_lease_id_from_variant_uri(&first_variant_uri),
        access_lease_id_from_variant_uri(&second_variant_uri)
    );
    let second_access_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&second_variant_uri).to_string());
    let second_session_token = access_lease_session_token(&app_state, &proxy_session_id, &second_access_lease_id).await;
    assert_ne!(first_session_token, second_session_token);
}

#[tokio::test]
async fn hls_cache_entry_creates_new_lease_after_manifest_touch() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    let input = ConfigInput { id: 1, name: Arc::from("test-input"), ..Default::default() };
    let request_url = "http://origin.example.com/live/user/pass/12345.m3u8";
    let origin_source = super::super::build_hls_origin_source(&input, "12345");

    let first_response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source.clone(),
        12345,
        None,
        None,
        None,
        request_url,
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        None,
    )
    .await;
    let first_variant_uri = single_variant_uri(first_response).await;
    let first_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&first_variant_uri).to_string());
    let proxy_session_id = ProxySessionId(proxy_session_id_from_variant_uri(&first_variant_uri).to_string());
    let first_session_token = access_lease_session_token(&app_state, &proxy_session_id, &first_lease_id).await;
    let now_ms = super::super::current_time_millis();

    assert!(matches!(
        app_state
            .hls
            .proxy
            .touch_manifest_access_lease(
                &first_lease_id,
                &proxy_session_id,
                now_ms,
                None,
                Some(super::HlsAccessLeasePendingDeadline::Bootstrap {
                    deadline_ms: now_ms.saturating_add(super::super::hls_pending_bootstrap_window_ms(&app_state)),
                }),
                super::super::hls_access_lease_ttl_ms(&app_state),
            )
            .await,
        HlsAccessLeaseTouch::Touched { .. }
    ));

    let second_response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source,
        12345,
        None,
        None,
        None,
        request_url,
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        None,
    )
    .await;
    let second_variant_uri = single_variant_uri(second_response).await;

    assert_ne!(
        access_lease_id_from_variant_uri(&first_variant_uri),
        access_lease_id_from_variant_uri(&second_variant_uri)
    );
    let second_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&second_variant_uri).to_string());
    let second_session_token = access_lease_session_token(&app_state, &proxy_session_id, &second_lease_id).await;
    assert_ne!(first_session_token, second_session_token);
}

#[tokio::test]
async fn hls_cache_entry_ignores_existing_pending_lease_for_new_playback() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    let input = ConfigInput { id: 1, name: Arc::from("test-input"), ..Default::default() };
    let request_url = "http://origin.example.com/live/user/pass/12345.m3u8";
    let origin_source = super::super::build_hls_origin_source(&input, "12345");
    let proxy_session_id = build_proxy_session_id(&origin_source.session_key(), &app_state.get_encrypt_secret());
    let old_lease_id = HlsAccessLeaseId("old-pending-lease".to_string());
    let old_session_token = "old-hls-session-token";
    let old_issued_at_ms = super::super::current_time_millis().saturating_sub(6_000);
    app_state
        .hls
        .proxy
        .prepare_access_lease(HlsAccessLease::pending(
            old_lease_id.clone(),
            HlsPlaybackFamilyKey::new("hls-user", test_fingerprint().key),
            proxy_session_id.clone(),
            "hls-user".to_string(),
            old_session_token.to_string(),
            1,
            "12345".to_string(),
            12345,
            old_issued_at_ms,
            super::super::hls_access_lease_ttl_ms(&app_state),
        ))
        .await;

    let response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source,
        12345,
        None,
        None,
        None,
        request_url,
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        None,
    )
    .await;
    let variant_uri = single_variant_uri(response).await;
    let new_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&variant_uri).to_string());
    let new_session_token = access_lease_session_token(&app_state, &proxy_session_id, &new_lease_id).await;

    assert_ne!(old_lease_id, new_lease_id);
    assert_ne!(old_session_token, new_session_token);
}

#[tokio::test]
async fn hls_cache_entry_master_playlist_for_xtream_uses_stream_ref_session_identity() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    let input =
        ConfigInput { id: 7, name: Arc::from("xtream-input"), input_type: InputType::Xtream, ..ConfigInput::default() };
    let origin_source = super::super::build_hls_origin_source(&input, "80510");
    let expected_proxy_session_id =
        build_proxy_session_id(&origin_source.session_key(), &app_state.get_encrypt_secret());

    let response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source,
        80510,
        None,
        None,
        None,
        "http://origin.example.com/live/user/pass/80510.m3u8",
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        None,
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let variant_uri = single_variant_uri(response).await;
    assert!(variant_uri.starts_with(&format!("/hls/shared/live/{}/", expected_proxy_session_id.0)));
    assert!(variant_uri.ends_with("/manifest.m3u8"));
    assert!(app_state.hls.proxy.sessions().get_by_key(&HlsSessionKey::new(7, "80510")).await.is_none());
    assert_eq!(app_state.hls.proxy.metrics().snapshot().refresh_started, 0);
}

#[tokio::test]
async fn hls_cache_entry_master_playlist_for_m3u_uses_stream_ref_session_identity() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    let input =
        ConfigInput { id: 9, name: Arc::from("m3u-input"), input_type: InputType::M3u, ..ConfigInput::default() };
    let origin_source = super::super::build_hls_origin_source(&input, "70001");
    let expected_proxy_session_id =
        build_proxy_session_id(&origin_source.session_key(), &app_state.get_encrypt_secret());

    let response = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source,
        70001,
        None,
        None,
        None,
        "http://media.example.com/channel/playlist.m3u8",
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        Some("/iptv"),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let variant_uri = single_variant_uri(response).await;
    assert!(variant_uri.starts_with(&format!("/iptv/hls/shared/live/{}/", expected_proxy_session_id.0)));
    assert!(variant_uri.ends_with("/manifest.m3u8"));
    assert!(app_state.hls.proxy.sessions().get_by_key(&HlsSessionKey::new(9, "70001")).await.is_none());
    assert_eq!(app_state.hls.proxy.metrics().snapshot().refresh_started, 0);
}

#[tokio::test]
async fn hls_proxy_manifest_invalid_token_starts_no_origin_work() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);

    let response = get_response(
        Arc::clone(&app_state),
        "/hls/shared/live/a8f31c9eQ7sLk92pV0mTaw/not-a-valid-token/manifest.m3u8",
        None,
    )
    .await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(app_state.hls.proxy.metrics().snapshot().refresh_started, 0);
    assert!(app_state.hls.proxy.sessions().is_empty().await);
}

#[tokio::test]
async fn head_on_shared_manifest_has_no_side_effects_and_returns_405_without_state() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);

    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    store_test_sources_with_target(&app_state, input.clone(), target.clone());

    let origin_source = super::super::build_hls_origin_source(&input, "80510");
    let expected_proxy_session_id =
        build_proxy_session_id(&origin_source.session_key(), &app_state.get_encrypt_secret());

    let entry_resp = super::super::create_hls_cache_entry_master_playlist_response(
        &app_state,
        &test_fingerprint(),
        &user,
        origin_source,
        80510,
        None,
        None,
        None,
        "http://127.0.0.1:9/live/u/p/80510.m3u8",
        &input,
        UserConnectionPermission::Allowed,
        Some(ConnectionKind::Normal),
        None,
    )
    .await;
    assert_eq!(entry_resp.status(), StatusCode::OK);
    let variant_uri = single_variant_uri(entry_resp).await;
    assert!(variant_uri.starts_with(&format!("/hls/shared/live/{}/", expected_proxy_session_id.0)));

    // Cold HEAD before any GET/session exists: must return 405 and create no session or origin work.
    let cold_head = super::request_response(Arc::clone(&app_state), axum::http::Method::HEAD, &variant_uri, None).await;
    assert_eq!(cold_head.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(app_state.hls.proxy.sessions().is_empty().await);
    assert_eq!(app_state.hls.proxy.metrics().snapshot().refresh_started, 0);

    // Seed an existing session with a rendered manifest: HEAD answers 200 without side effects.
    let mut cfg = (*app_state.app_config.api_proxy.load_full().unwrap_or_default()).clone();
    let cred = shared::model::ProxyUserCredentialsDto {
        username: "hls-user".to_string(),
        password: "hls-pass".to_string(),
        ..Default::default()
    };
    let target_user = shared::model::TargetUserDto { target: target.name.clone(), credentials: vec![cred] };
    cfg.user.push(crate::model::TargetUser::from(&target_user));
    let _ = app_state.app_config.set_api_proxy(cfg);
    configure_default_test_server(&app_state);

    let origin_source = super::super::build_hls_origin_source(&input, "80510");
    let (session, _) = app_state
        .hls
        .proxy
        .get_or_create_session_with_source_and_outcome(
            origin_source.session_key(),
            origin_source,
            &app_state.get_encrypt_secret(),
            app_state.hls.proxy.now_ms(),
        )
        .await;
    {
        let mut guard = session.write().await;
        guard.store_rendered_manifest(tuliprox_hls::api::RenderedManifest {
            body: "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg0.ts\n".to_string(),
            first_proxy_seq: 1,
            last_proxy_seq: 1,
            discontinuity_sequence: 0,
            target_duration_ms: 4_000,
            playlist_duration_ms: 4_000,
            valid_until_ms: app_state.hls.proxy.now_ms().saturating_add(10_000),
            render_gap_segments: 0,
            rendered_at_ms: app_state.hls.proxy.now_ms(),
            segment_proxy_seqs: vec![1],
        });
    }
    let commits_before = session.read().await.origin_manifest_commits();
    let warm_head = super::request_response(Arc::clone(&app_state), axum::http::Method::HEAD, &variant_uri, None).await;
    assert_eq!(warm_head.status(), StatusCode::OK);
    assert_eq!(warm_head.headers().get(header::CONTENT_TYPE).unwrap(), "application/vnd.apple.mpegurl");
    let content_len: usize = warm_head
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    assert!(content_len > 0);
    let body_bytes = axum::body::to_bytes(warm_head.into_body(), 4096).await.expect("body");
    assert!(body_bytes.is_empty());
    assert_eq!(session.read().await.origin_manifest_commits(), commits_before);
    assert_eq!(app_state.hls.proxy.metrics().snapshot().refresh_started, 0);
}

#[tokio::test]
async fn hls_entry_for_input_in_maintenance_opens_no_session() {
    // Same setup as `hls_cache_entry_master_playlist_uses_cache_when_target_hls_share_enabled`,
    // which answers 200 with one access lease when the input is not in maintenance.
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);
    app_state.maintenance.add(&input.name, None, 1).await.expect("maintenance");

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    // No maintenance clip is configured here, so the configured fallback status answers.
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(app_state.hls.proxy.access_leases().read().await.is_empty(), "no lease for a maintenance input");
    assert_eq!(app_state.active_users.active_streams().await.len(), 0);
}

#[tokio::test]
async fn hls_entry_for_input_in_maintenance_records_get_but_not_head() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let history_dir = tempfile::tempdir().expect("history dir");
    app_state
        .connection_manager
        .reload_history_writer(Some(&crate::model::StreamHistoryConfig {
            filter_text: None,
            stream_history_enabled: true,
            stream_history_batch_size: 100,
            stream_history_retention_days: 1,
            stream_history_directory: history_dir.path().to_string_lossy().into_owned(),
            filter: None,
        }))
        .await;
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);
    app_state.maintenance.add(&input.name, None, 1).await.expect("maintenance");
    let writer = app_state.connection_manager.history_writer().load_full().expect("history writer");

    for (is_head, expected) in [(true, 0), (false, 1)] {
        let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
            fingerprint: &test_fingerprint(),
            app_state: &app_state,
            user: &user,
            target: &target,
            user_session: None,
            session_token_hint: None,
            hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
            archive_reference: None,
            stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
            input: &input,
            req_headers: &HeaderMap::new(),
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            original_hls_entry_path: &original_hls_entry_path,
            stage: super::super::HlsRequestStage::Entry,
            entry_identity: None,
            is_head,
        })
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let records = writer.get_current_batch().await.expect("history batch");
        assert_eq!(records.len(), expected, "is_head={is_head}");
        for record in records {
            assert_eq!(record.event_type, shared::model::StreamHistoryEventType::MaintenanceRejected);
            assert_eq!(record.api_username.as_deref(), Some("hls-user"));
            assert_eq!(record.virtual_id, Some(1001));
            assert_eq!(record.provider_name.as_deref(), Some(input.name.as_ref()));
        }
    }
}

#[tokio::test]
async fn hls_entry_refresh_of_a_running_session_is_not_gated() {
    // Without media-playlist wrapping the player re-polls the entry URL; a known user session
    // is a running playback and keeps playing through maintenance.
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);
    app_state.maintenance.add(&input.name, None, 1).await.expect("maintenance");
    let session = crate::api::model::UserSession {
        token: "running-hls-session".to_string(),
        virtual_id: 1001,
        provider: Arc::clone(&input.name),
        lifecycle: crate::api::model::PlaybackLifecycle::Active,
        ..Default::default()
    };

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: Some(&session),
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK, "a running session is not switched to the maintenance clip");
}

#[tokio::test]
async fn hls_entry_with_an_expired_session_is_gated() {
    // A known but no longer counted session is not a running playback: it would be admitted
    // anew, so maintenance answers it.
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);
    app_state.maintenance.add(&input.name, None, 1).await.expect("maintenance");
    let session = crate::api::model::UserSession {
        token: "expired-hls-session".to_string(),
        virtual_id: 1001,
        provider: Arc::clone(&input.name),
        lifecycle: crate::api::model::PlaybackLifecycle::Expired,
        ..Default::default()
    };

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: Some(&session),
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(app_state.hls.proxy.access_leases().read().await.is_empty(), "no lease for a maintenance input");
}

#[tokio::test]
async fn hls_entry_origin_reservation_tags_session_with_playback_id_atomically() {
    let input = single_hls_provider_input("available-provider");
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-playback-id-user".to_string();

    let reservation = super::super::try_reserve_hls_entry_origin_account_for_redirect(
        &app_state,
        &test_fingerprint(),
        &user,
        &input,
        12345,
        "http://account.example.com/live/account-user/account-pass/12345.m3u8",
        "hls-playback-id-token",
        "hls-playback-id-token",
        crate::model::PlaybackKind::LiveHls,
        super::super::hls_origin_account_reservation_ttl_secs_fallback(),
        UserConnectionPermission::Allowed,
        ConnectionKind::Normal,
        true,
        Some("hls-dev-1"),
        None,
    )
    .await
    .expect("provider reservation should succeed");

    let session = app_state
        .active_users
        .get_and_update_user_session(&user.username, &reservation.session_token)
        .await
        .expect("session created by legacy HLS entry reservation");
    assert_eq!(
        session.playback_id.as_deref(),
        Some("hls-dev-1"),
        "legacy HLS entry reservation must tag session playback_id atomically at creation"
    );
    app_state.connection_manager.release_managed_provider_handle(reservation.provider_handle);
}

#[tokio::test]
async fn tv_token_head_with_foreign_session_is_forbidden() {
    let app_state = test_app_state();
    let input = Arc::new(ConfigInput {
        id: 77,
        name: Arc::from("test-tv"),
        input_type: InputType::TvChannel,
        enabled: true,
        ..ConfigInput::default()
    });
    let target = test_hls_share_target(true);
    store_test_sources_with_target(&app_state, (*input).clone(), target.clone());
    let user = app_state.app_config.get_user_credentials("hls-user").expect("test user should exist");
    let token = crate::processing::parser::hls::create_hls_resource_token(
        &app_state.get_encrypt_secret(),
        Some("foreign-session"),
        "tvchannel://test-tv::Prime/seg-000000.ts",
        Some(crate::processing::parser::hls::HlsResourceKind::Media),
        None,
        None,
    );
    let response = super::super::hls_api_stream_resolved(
        test_fingerprint(),
        HeaderMap::new(),
        Arc::clone(&app_state),
        user,
        Arc::new(target),
        77,
        42,
        token,
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "HEAD on a TV token must validate the sealed session");
}

#[tokio::test]
async fn hls_cache_fresh_entry_uses_the_route_entry_identity() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);
    let fp = test_fingerprint();
    let header_fp = crate::auth::Fingerprint::new(fp.key.clone(), fp.client_ip.clone(), fp.addr)
        .with_tp_session_id(Some(Arc::from("start-1")));
    // A concurrent header request bound the id after this attempt resolved
    // its Classic identity at route entry.
    assert_eq!(
        app_state.active_users.resolve_identity(&user.username, &header_fp).await,
        ResolvedIdentity::Tp("start-1".to_string())
    );
    let entry_identity = ResolvedIdentity::Classic(fp.key.clone());

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &fp,
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: Some(&entry_identity),
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let variant_uri = single_variant_uri(response).await;
    let proxy_session_id = ProxySessionId(proxy_session_id_from_variant_uri(&variant_uri).to_string());
    let access_lease_id = HlsAccessLeaseId(access_lease_id_from_variant_uri(&variant_uri).to_string());
    let session_token = access_lease_session_token(&app_state, &proxy_session_id, &access_lease_id).await;
    let expected_prefix = format!("{}|hls-user|1001|hls|", fp.key);
    assert!(
        session_token.starts_with(&expected_prefix),
        "session token {session_token} must use the route entry Classic identity"
    );
    assert_eq!(session_token.len(), expected_prefix.len() + 43);
    assert_eq!(&session_token[expected_prefix.len() + 16..expected_prefix.len() + 27], "|hls-cache|");
}

#[tokio::test]
async fn missing_server_info_answers_503_without_lease_or_session() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    app_state.app_config.api_proxy.store(None);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(app_state.hls.proxy.access_leases().read().await.is_empty(), "no lease without server info");
    assert_eq!(app_state.active_users.active_streams().await.len(), 0);
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
}

#[tokio::test]
async fn cache_entry_with_unresolvable_origin_answers_503_without_lease_or_session() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: None,
        session_token_hint: None,
        hls_url: "provider://unknown-provider/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(app_state.hls.proxy.access_leases().read().await.is_empty(), "no lease for an unresolvable origin");
    assert_eq!(app_state.active_users.active_streams().await.len(), 0);
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
}

#[tokio::test]
async fn variant_refresh_is_not_gated_by_maintenance() {
    let app_state = test_app_state();
    enable_hls_cache(&app_state);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let input = test_hls_input();
    let target = test_hls_share_target(true);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 1001);
    app_state.maintenance.add(&input.name, None, 1).await.expect("maintenance");

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://origin.example.com/live/user/pass/1001.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(1001, "80510", Some(2_500_000)),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Variant {
            source: crate::processing::parser::hls::HlsManifestSource::Child,
            origin_provider: None,
            origin_member_vid: None,
        },
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK, "a variant refresh is not gated by maintenance");
    assert_eq!(app_state.hls.proxy.access_leases().read().await.len(), 1);
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
}

#[tokio::test]
async fn pinned_session_with_blocked_provider_account_answers_503() {
    let mut input = single_hls_provider_input("available-provider");
    input.account_disabled = true;
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    configure_default_test_server(&app_state);
    assert!(
        app_state.active_provider.find_provider_config(&input.name).is_some_and(|config| config.is_account_blocked()),
        "precondition: the pinned account is blocked"
    );
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let target = test_hls_share_target(false);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 12345);
    let session = crate::api::model::UserSession {
        token: "pinned-blocked-session".to_string(),
        virtual_id: 12345,
        provider: Arc::clone(&input.name),
        lifecycle: crate::api::model::PlaybackLifecycle::Active,
        ..Default::default()
    };

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: Some(&session),
        session_token_hint: None,
        hls_url: "http://account.example.com/live/account-user/account-pass/12345.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(12345, "12345", None),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
    assert!(app_state.active_users.get_user_session(&user.username, &session.token).await.is_none());
}

#[tokio::test]
async fn pinned_session_with_unconfigured_provider_answers_503_without_rebinding() {
    let input = single_hls_provider_input("available-provider");
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let target = test_hls_share_target(false);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 12345);
    let removed_provider: Arc<str> = Arc::from("removed-provider");
    assert!(app_state.active_provider.find_provider_config(&removed_provider).is_none(), "precondition: provider gone");
    let fingerprint = test_fingerprint();
    app_state
        .active_users
        .create_user_session(crate::api::model::CreateUserSessionParams {
            user: &user,
            session_token: "pinned-removed-session",
            virtual_id: 12345,
            provider: &removed_provider,
            stream_url: "http://account.example.com/live/account-user/account-pass/12345.m3u8",
            addr: &fingerprint.addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    let session = app_state
        .active_users
        .get_user_session(&user.username, "pinned-removed-session")
        .await
        .expect("pinned session stored");

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: Some(&session),
        session_token_hint: None,
        hls_url: "http://account.example.com/live/account-user/account-pass/12345.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(12345, "12345", None),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let after = app_state
        .active_users
        .get_user_session(&user.username, "pinned-removed-session")
        .await
        .expect("pinned session remains");
    assert_eq!(after.provider.as_ref(), "removed-provider");
    assert_eq!(after.stream_url.as_ref(), "http://account.example.com/live/account-user/account-pass/12345.m3u8");
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
}

#[tokio::test]
async fn pinned_session_gone_at_refresh_answers_503() {
    let input = single_hls_provider_input("available-provider");
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let target = test_hls_share_target(false);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 12345);
    let session = crate::api::model::UserSession {
        token: "pinned-gone-session".to_string(),
        virtual_id: 12345,
        provider: Arc::clone(&input.name),
        lifecycle: crate::api::model::PlaybackLifecycle::Active,
        ..Default::default()
    };
    let url = "http://account.example.com/live/account-user/account-pass/12345.m3u8";
    let provider_config =
        app_state.active_provider.find_provider_config(&input.name).expect("precondition: provider configured");
    let selected =
        crate::api::api_utils::select_provider_stream_url(url, &input, &provider_config, false, &app_state.app_config)
            .await;
    assert!(selected.is_some(), "precondition: the stream resolves for the pinned account");
    assert_eq!(app_state.active_users.session_identity(&user.username, &session.token).await, None);

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: Some(&session),
        session_token_hint: None,
        hls_url: url,
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(12345, "12345", None),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
    assert!(app_state.active_users.get_user_session(&user.username, &session.token).await.is_none());
}

#[tokio::test]
async fn plain_entry_without_free_account_answers_503_and_releases_slot() {
    let input = single_hls_provider_input("available-provider");
    let app_state = test_app_state_with_inputs(vec![Arc::new(input.clone())]);
    configure_default_test_server(&app_state);
    let mut user = ProxyUserCredentials::default();
    user.username = "hls-user".to_string();
    user.password = "hls-pass".to_string();
    let target = test_hls_share_target(false);
    let original_hls_entry_path = super::super::build_virtual_hls_entry_path(&target, &input, &user, 12345);
    let occupying = super::super::try_reserve_hls_entry_origin_account_for_redirect(
        &app_state,
        &test_fingerprint(),
        &user,
        &input,
        12345,
        "http://account.example.com/live/account-user/account-pass/12345.m3u8",
        "occupying-token",
        "occupying-token",
        crate::model::PlaybackKind::LiveHls,
        super::super::hls_origin_account_reservation_ttl_secs_fallback(),
        UserConnectionPermission::Allowed,
        ConnectionKind::Normal,
        true,
        None,
        None,
    )
    .await
    .expect("precondition: the single account slot is occupied");
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 1);

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &test_fingerprint(),
        app_state: &app_state,
        user: &user,
        target: &target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://account.example.com/live/account-user/account-pass/12345.m3u8",
        archive_reference: None,
        stream_context: test_hls_entry_stream_context(12345, "12345", None),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &original_hls_entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    app_state.connection_manager.release_managed_provider_handle(occupying.provider_handle);
    assert_eq!(app_state.active_provider.get_provider_connections_count(), 0);
}
