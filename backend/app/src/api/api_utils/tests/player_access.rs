use crate::{
    api::{
        endpoints::{
            custom_video_stream_api::cvs_api_register, hls_api::hls_api_register, m3u_api::m3u_api_register,
            stremio_api::stremio_api_register, xmltv_api::xmltv_api_register, xtream_api::xtream_api_register,
        },
        model::{create_test_app_state, AppState},
    },
    model::{
        ApiProxyConfig, Config, ConfigInput, ConfigInputOptions, ConfigSource, ConfigTarget, M3uTargetOutput,
        SourcesConfig, TargetOutput, XtreamTargetOutput,
    },
    repository::BPlusTree,
};
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{header, Request, StatusCode},
    response::Response,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use shared::{
    model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, ConfigInputOptionsDto, M3uPlaylistItem, PlaylistItemType, ProxyType,
        ProxyUserCredentialsDto, RedirectSigningDto, TargetUserDto, VirtualId,
    },
    utils::Internable,
};
use std::{net::SocketAddr, sync::Arc};
use tower::ServiceExt;

const ORIGIN: &str = "http://93.184.216.34";

fn player_config() -> ApiProxyConfig {
    let dto = ApiProxyConfigDto {
        server: vec![ApiProxyServerInfoDto {
            name: "default".to_string(),
            protocol: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port: Some("8901".to_string()),
            timezone: "UTC".to_string(),
            message: "test".to_string(),
            path: None,
        }],
        user: vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "pass".to_string(),
                    token: Some("alice-token".to_string()),
                    proxy: ProxyType::Redirect,
                    ..Default::default()
                },
                ProxyUserCredentialsDto {
                    username: "bob".to_string(),
                    password: "bobs-pass".to_string(),
                    token: Some("bob-token".to_string()),
                    proxy: ProxyType::Redirect,
                    ..Default::default()
                },
            ],
        }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credential in &mut target_user.credentials {
            Arc::make_mut(credential).resolve_plan(&std::collections::HashMap::new());
        }
    }
    api_proxy
}

/// One user, one target with M3u and Xtream output, one input that signs redirects bound to the
/// client address, and one live channel.
fn player_app_state(dir: &std::path::Path) -> Arc<AppState> {
    let config = Config { storage_dir: dir.to_string_lossy().into_owned(), ..Config::default() };
    let app_state = create_test_app_state(config);
    app_state.app_config.set_api_proxy(player_config()).expect("api proxy");

    let target = Arc::new(ConfigTarget {
        id: 1,
        enabled: true,
        name: "main".to_string(),
        output: vec![
            TargetOutput::M3u(M3uTargetOutput {
                filename: None,
                include_type_in_url: false,
                mask_redirect_url: false,
                filter: None,
            }),
            TargetOutput::Xtream(XtreamTargetOutput::default()),
        ],
        ..ConfigTarget::from(&shared::model::ConfigTargetDto::default())
    });
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "signed".intern(),
        url: ORIGIN.to_string(),
        enabled: true,
        options: Some(ConfigInputOptions::from(&ConfigInputOptionsDto {
            redirect_signing: Some(RedirectSigningDto {
                secret: "binding-test-secret".to_string(),
                bind_client_ip: true,
                ..Default::default()
            }),
            ..ConfigInputOptionsDto::default()
        })),
        ..ConfigInput::default()
    });
    app_state.app_config.sources.store(Arc::new(SourcesConfig {
        inputs: vec![Arc::clone(&input)],
        sources: vec![ConfigSource { inputs: vec![Arc::clone(&input.name)], targets: vec![target] }],
        ..SourcesConfig::default()
    }));

    let target_path =
        crate::repository::get_target_storage_path(&app_state.app_config.config.load(), "main").expect("target path");
    let database = crate::repository::m3u_get_file_path_for_db(&target_path);
    std::fs::create_dir_all(database.parent().expect("storage dir")).expect("storage dir");
    let mut tree = BPlusTree::new();
    tree.insert(100_u32, channel());
    tree.store(&database).expect("store m3u db");
    app_state
}

fn channel() -> M3uPlaylistItem {
    M3uPlaylistItem {
        virtual_id: VirtualId::new(100),
        provider_id: "100".intern(),
        name: "Channel One".intern(),
        chno: 0,
        logo: format!("{ORIGIN}/logo.png").intern(),
        logo_small: "".intern(),
        group: "Sports".intern(),
        title: "Channel One".intern(),
        parent_code: "".intern(),
        audio_track: "".intern(),
        time_shift: "".intern(),
        rec: "".intern(),
        url: format!("{ORIGIN}/live.ts").intern(),
        epg_channel_id: None,
        input_name: "signed".intern(),
        item_type: PlaylistItemType::Live,
        t_stream_url: "".intern(),
        t_resource_url: None,
        t_catchup_source: None,
        t_catchup_mode: None,
        source_ordinal: 0,
        additional_properties: None,
        input_stream_id: "100".intern(),
        upstream_user_agent: None,
        input_url: "".intern(),
    }
}

fn router(app_state: &Arc<AppState>) -> Router {
    m3u_api_register()
        .merge(xtream_api_register())
        .merge(xmltv_api_register())
        .merge(hls_api_register())
        .merge(cvs_api_register())
        .merge(stremio_api_register())
        .with_state(Arc::clone(app_state))
}

async fn send(router: &Router, peer: &str, uri: &str, headers: &[(&str, &str)]) -> Response {
    let mut request = Request::builder().uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::empty()).expect("request");
    let peer = SocketAddr::new(peer.parse().expect("peer"), 5000);
    request.extensions_mut().insert(ConnectInfo(peer));
    router.clone().oneshot(request).await.expect("response")
}

/// The `ip` claim of the signed redirect in the `Location` header.
fn signed_ip(response: &Response) -> String {
    let location = response.headers().get(header::LOCATION).expect("location").to_str().expect("location text");
    let url = url::Url::parse(location).expect("location url");
    let token = url.query_pairs().find(|(name, _)| name == "token").expect("token").1.into_owned();
    let claims = token.split('.').nth(1).expect("claims");
    let claims = URL_SAFE_NO_PAD.decode(claims).expect("base64");
    let claims: serde_json::Value = serde_json::from_slice(&claims).expect("json");
    claims["ip"].as_str().expect("ip claim").to_string()
}

#[tokio::test]
async fn spoofed_forwarding_headers_do_not_move_the_signed_client_ip() {
    let dir = tempfile::tempdir().expect("temp dir");
    let app_state = player_app_state(dir.path());
    let router = router(&app_state);
    let spoofed = [("x-forwarded-for", "192.0.2.99"), ("x-real-ip", "192.0.2.99")];

    for uri in ["/resource/m3u/alice/pass/100/logo", "/m3u-stream/live/alice/pass/100"] {
        let response = send(&router, "198.51.100.7", uri, &spoofed).await;
        assert_eq!(signed_ip(&response), "198.51.100.7", "{uri}");
    }
}

/// Every route that checks a password or token a player sends.
const WRONG_CREDENTIAL_ROUTES: [&str; 11] = [
    "/get.php?username=alice&password=wrong",
    "/get.php?token=wrong",
    "/player_api.php?username=alice&password=wrong",
    "/xmltv.php?username=alice&password=wrong",
    "/resource/m3u/alice/wrong/100/logo",
    "/m3u-stream/live/alice/wrong/100",
    "/live/alice/wrong/100",
    "/hls/alice/wrong/1/1/100/token",
    "/cvs/alice/wrong/channel_unavailable",
    "/cvs/hls/alice/wrong/provisioning.m3u8?id=100",
    "/stremio/wrong/main/manifest.json",
];

#[tokio::test]
async fn failed_player_lookups_are_throttled_on_every_credential_route() {
    let dir = tempfile::tempdir().expect("temp dir");
    let app_state = player_app_state(dir.path());
    let router = router(&app_state);
    let refused = app_state.app_config.get_auth_error_status();

    for (index, uri) in WRONG_CREDENTIAL_ROUTES.into_iter().enumerate() {
        let attacker = format!("198.51.100.{}", index + 1);
        // Only distinct secrets count, so every attempt guesses another one.
        let guess = |attempt: u32| uri.replacen("wrong", &format!("wrong{attempt}"), 1);
        for attempt in 1..=4 {
            let response = send(&router, &attacker, &guess(attempt), &[]).await;
            assert_eq!(response.status(), refused, "{uri} attempt {attempt}");
        }
        let blocked = send(&router, &attacker, &guess(5), &[]).await;
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS, "{uri}");
        assert_eq!(blocked.headers()[header::RETRY_AFTER], "1", "{uri}");
    }

    let other = send(&router, "203.0.113.8", "/player_api.php?username=alice&password=pass", &[]).await;
    assert_eq!(other.status(), StatusCode::OK);
}

async fn status_of(router: &Router, peer: &str, username: &str, password: &str) -> StatusCode {
    let uri = format!("/player_api.php?username={username}&password={password}");
    send(router, peer, &uri, &[]).await.status()
}

#[tokio::test]
async fn a_repeated_wrong_password_does_not_block_and_a_working_player_passes_a_block() {
    let dir = tempfile::tempdir().expect("temp dir");
    let app_state = player_app_state(dir.path());
    let router = router(&app_state);
    let refused = app_state.app_config.get_auth_error_status();
    let home = "203.0.113.20";

    assert_eq!(status_of(&router, home, "alice", "pass").await, StatusCode::OK);
    // A second device behind the same address keeps retrying an old password.
    for attempt in 1..=100 {
        assert_eq!(status_of(&router, home, "alice", "old").await, refused, "attempt {attempt}");
    }
    // The old password was one secret, three more are free or start the block.
    for guess in ["guess1", "guess2", "guess3"] {
        assert_eq!(status_of(&router, home, "alice", guess).await, refused, "{guess}");
    }
    assert_eq!(status_of(&router, home, "alice", "guess4").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(status_of(&router, home, "alice", "old").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(status_of(&router, home, "alice", "pass").await, StatusCode::OK);
}

#[tokio::test]
async fn too_many_wrong_secrets_stop_working_credentials_from_passing_a_block() {
    let dir = tempfile::tempdir().expect("temp dir");
    let app_state = player_app_state(dir.path());
    let router = router(&app_state);
    let shared = "203.0.113.30";

    assert_eq!(status_of(&router, shared, "alice", "pass").await, StatusCode::OK);
    assert_eq!(status_of(&router, shared, "bob", "bobs-pass").await, StatusCode::OK);
    // 50 distinct wrong secrets, all but the first four answered while blocked.
    for attempt in 1..=50 {
        status_of(&router, shared, "bob", &format!("guess{attempt}")).await;
    }
    assert_eq!(status_of(&router, shared, "alice", "pass").await, StatusCode::OK);

    assert_eq!(status_of(&router, shared, "bob", "guess51").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(status_of(&router, shared, "alice", "pass").await, StatusCode::OK);
    // Guessing the password bob uses from this address tells nothing any more.
    assert_eq!(status_of(&router, shared, "bob", "bobs-pass").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(status_of(&router, "203.0.113.31", "bob", "bobs-pass").await, StatusCode::OK);
}

#[tokio::test]
async fn addresses_of_one_ipv6_prefix_share_the_backoff() {
    let dir = tempfile::tempdir().expect("temp dir");
    let app_state = player_app_state(dir.path());
    let router = router(&app_state);
    let refused = app_state.app_config.get_auth_error_status();

    for guess in ["a", "b", "c", "d"] {
        assert_eq!(status_of(&router, "2001:db8:1:2::1", "alice", guess).await, refused, "{guess}");
    }
    assert_eq!(status_of(&router, "2001:db8:1:2:ffff::9", "alice", "e").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(status_of(&router, "2001:db8:1:3::1", "alice", "e").await, refused);
}

#[tokio::test]
async fn wrong_tokens_do_not_end_proven_token_bypass_for_another_user() {
    let dir = tempfile::tempdir().expect("temp dir");
    let app_state = player_app_state(dir.path());
    let router = router(&app_state);
    let refused = app_state.app_config.get_auth_error_status();
    let shared = "203.0.113.32";

    assert_eq!(send(&router, shared, "/get.php?token=alice-token", &[]).await.status(), StatusCode::OK);

    for attempt in 1..=4 {
        let uri = format!("/get.php?token=wrong-token-{attempt}");
        assert_eq!(send(&router, shared, &uri, &[]).await.status(), refused, "attempt {attempt}");
    }
    for attempt in 5..=60 {
        let uri = format!("/get.php?token=wrong-token-{attempt}");
        assert_eq!(send(&router, shared, &uri, &[]).await.status(), StatusCode::TOO_MANY_REQUESTS, "attempt {attempt}");
    }

    assert_eq!(send(&router, shared, "/get.php?token=alice-token", &[]).await.status(), StatusCode::OK);
    assert_eq!(send(&router, shared, "/get.php?token=bob-token", &[]).await.status(), StatusCode::TOO_MANY_REQUESTS);
}
