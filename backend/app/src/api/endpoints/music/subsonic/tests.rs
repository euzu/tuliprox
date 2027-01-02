use super::{response::render_xml, subsonic_api_register};
use crate::{
    api::model::create_test_app_state,
    model::{ApiProxyConfig, Config, ConfigInput, ConfigSource, ConfigTarget, SourcesConfig, SubsonicConfig},
};
use axum::{
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode},
    Router,
};
use md5::Digest;
use serde_json::{json, Value};
use shared::model::{
    ApiProxyConfigDto, InputType, NetworkAccessDto, PlayerFeaturesDto, ProxyUserCredentialsDto, ProxyUserStatus,
    TargetUserDto,
};
use std::sync::Arc;
use tower::ServiceExt;

const SALT: &str = "salt1";

fn token(secret: &str, salt: &str) -> String {
    let mut hasher = md5::Md5::new();
    hasher.update(secret.as_bytes());
    hasher.update(salt.as_bytes());
    let digest = hasher.finalize();
    hex::encode(digest)
}

fn auth_query(username: &str, secret: &str) -> String {
    format!("u={username}&t={}&s={SALT}&v=1.16.1&c=tester", token(secret, SALT))
}

fn user(username: &str, password: &str, music_password: Option<&str>, music: bool) -> ProxyUserCredentialsDto {
    ProxyUserCredentialsDto {
        username: username.to_string(),
        password: password.to_string(),
        subsonic_password: music_password.map(str::to_string),
        music_id: Some(format!("{username}-id")),
        player_features: Some(PlayerFeaturesDto { music: Some(music), ..Default::default() }),
        ..Default::default()
    }
}

fn test_state(enabled: bool, legacy: bool) -> Arc<crate::api::model::AppState> {
    test_state_with_storage(enabled, legacy, None)
}

fn test_target_outputs() -> Vec<tuliprox_core::model::TargetOutput> {
    vec![
        tuliprox_core::model::TargetOutput::Xtream(tuliprox_core::model::XtreamTargetOutput::from(
            &shared::model::XtreamTargetOutputDto::default(),
        )),
        tuliprox_core::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::from(
            &shared::model::M3uTargetOutputDto::default(),
        )),
        tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default()),
    ]
}

fn radio_test_input() -> Arc<ConfigInput> {
    Arc::new(ConfigInput {
        name: Arc::from("test-radio"),
        input_type: InputType::MusicRadio,
        enabled: true,
        options: Some(crate::model::ConfigInputOptions {
            flags: crate::model::ConfigInputFlags::XtreamLiveStreamUsePrefix.into(),
            ..crate::model::ConfigInputOptions::defaults().clone()
        }),
        radio: Some(tuliprox_core::model::RadioInputConfig {
            stations: vec![
                tuliprox_core::model::RadioStation { name: Arc::from("Jazz"), ..Default::default() },
                tuliprox_core::model::RadioStation { name: Arc::from("Blues"), ..Default::default() },
            ],
        }),
        ..ConfigInput::default()
    })
}

fn test_state_with_storage(
    enabled: bool,
    legacy: bool,
    storage_dir: Option<&std::path::Path>,
) -> Arc<crate::api::model::AppState> {
    let config = Config {
        subsonic: Some(SubsonicConfig {
            enabled,
            legacy_plaintext_auth: legacy,
            ignored_articles: "The".to_string(),
            ..SubsonicConfig::default()
        }),
        user_access_control: true,
        storage_dir: storage_dir.map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let state = create_test_app_state(config);
    let target = Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id: 1,
        enabled: true,
        name: "main".into(),
        options: None,
        sort: None,
        filter: tuliprox_core::model::StagedFilter::default(),
        output: test_target_outputs(),
        rename: None,
        mapping_ids: None,
        mapping: Arc::default(),
        favourites: None,
        processing_order: shared::model::ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    });
    let mut other = (*target).clone();
    other.id = 2;
    other.name = "other".into();
    let music_input = Arc::new(ConfigInput {
        name: Arc::from("musicin"),
        input_type: InputType::MusicLibrary,
        ..ConfigInput::default()
    });
    let radio_input = radio_test_input();
    let sources = SourcesConfig {
        inputs: vec![music_input, radio_input],
        sources: vec![ConfigSource {
            inputs: vec![Arc::from("musicin"), Arc::from("test-radio")],
            targets: vec![target, Arc::new(other)],
        }],
        ..Default::default()
    };
    state.app_config.sources.store(Arc::new(sources));

    let mut dave = user("dave", "davepass", None, true);
    dave.exp_date = Some(1);
    let mut erin = user("erin", "erinpass", None, true);
    erin.status = Some(ProxyUserStatus::Disabled);
    let mut frank = user("frank", "frankpass", Some("frankmusic"), true);
    frank.network_access =
        Some(NetworkAccessDto { allowed_networks: Some(vec!["10.0.0.0/8".to_string()]), allowed_countries: None });
    let mut grace = user("grace", "gracepass", Some("gracemusic"), true);
    grace.network_access =
        Some(NetworkAccessDto { allowed_networks: Some(vec!["127.0.0.0/8".to_string()]), allowed_countries: None });
    let dto = ApiProxyConfigDto {
        user: vec![
            TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    user("alice", "alicepass", Some("musicpass"), true),
                    user("bob", "bobpass", None, true),
                    user("carol", "carolpass", None, false),
                    dave,
                    erin,
                    frank,
                    grace,
                ],
            },
            TargetUserDto {
                target: "other".to_string(),
                credentials: vec![user("mallory", "mallorypass", Some("mallorymusic"), true)],
            },
        ],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    state.subsonic_users.seed_accounts_for_test(&[
        ("alice", Some("alice-id")),
        ("bob", Some("bob-id")),
        ("carol", Some("carol-id")),
        ("dave", Some("dave-id")),
        ("erin", Some("erin-id")),
        ("frank", Some("frank-id")),
        ("grace", Some("grace-id")),
        ("mallory", Some("mallory-id")),
    ]);
    state
}

/// Removes alice from the configured accounts (the sync retires
/// her legacy state file) and adds her back as a legacy account
/// with a fresh incarnation. Stands in for a delete plus recreate
/// of the account.
fn recreate_alice(state: &Arc<crate::api::model::AppState>) {
    state.subsonic_users.seed_accounts_for_test(&[
        ("bob", Some("bob-id")),
        ("carol", Some("carol-id")),
        ("dave", Some("dave-id")),
        ("erin", Some("erin-id")),
        ("frank", Some("frank-id")),
        ("grace", Some("grace-id")),
        ("mallory", Some("mallory-id")),
    ]);
    state.subsonic_users.seed_accounts_for_test(&[
        ("alice", Some("alice-id")),
        ("bob", Some("bob-id")),
        ("carol", Some("carol-id")),
        ("dave", Some("dave-id")),
        ("erin", Some("erin-id")),
        ("frank", Some("frank-id")),
        ("grace", Some("grace-id")),
        ("mallory", Some("mallory-id")),
    ]);
}

fn router(state: &Arc<crate::api::model::AppState>) -> Router {
    subsonic_api_register()
        .with_state(Arc::clone(state))
        .layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))))
}

async fn call(
    state: &Arc<crate::api::model::AppState>,
    method: Method,
    uri: &str,
    form: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    if form.is_some() {
        builder = builder.header("content-type", "application/x-www-form-urlencoded");
    }
    let request =
        builder.body(form.map(|body| Body::from(body.to_string())).unwrap_or_default()).expect("request builds");
    let response = router(state).oneshot(request).await.expect("router answers");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.expect("body reads");
    (status, String::from_utf8(bytes.to_vec()).expect("body is utf8"))
}

fn error_code(body: &str) -> i64 {
    let value: Value = serde_json::from_str(body).expect("json body");
    value["subsonic-response"]["error"]["code"].as_i64().expect("error code present")
}

fn status_field(body: &str) -> String {
    let value: Value = serde_json::from_str(body).expect("json body");
    value["subsonic-response"]["status"].as_str().expect("status present").to_string()
}

#[tokio::test]
async fn ping_envelope_is_exact_in_xml_and_json() {
    let state = test_state(true, false);
    let auth = auth_query("alice", "musicpass");
    let version = env!("CARGO_PKG_VERSION");

    let (status, body) = call(&state, Method::GET, &format!("/rest/ping?{auth}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        format!(
            "<subsonic-response xmlns=\"http://subsonic.org/restapi\" status=\"ok\" version=\"1.16.1\" \
             type=\"tuliprox\" serverVersion=\"{version}\" openSubsonic=\"true\"></subsonic-response>"
        )
    );

    let (status, body) = call(&state, Method::GET, &format!("/rest/ping?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        format!(
            "{{\"subsonic-response\":{{\"status\":\"ok\",\"version\":\"1.16.1\",\"type\":\"tuliprox\",\
             \"serverVersion\":\"{version}\",\"openSubsonic\":true}}}}"
        )
    );
}

#[tokio::test]
async fn error_envelope_is_exact() {
    let state = test_state(true, false);
    let version = env!("CARGO_PKG_VERSION");
    let (status, body) = call(&state, Method::GET, "/rest/ping?f=json", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        format!(
            "{{\"subsonic-response\":{{\"status\":\"failed\",\"version\":\"1.16.1\",\"type\":\"tuliprox\",\
             \"serverVersion\":\"{version}\",\"openSubsonic\":true,\
             \"error\":{{\"code\":10,\"message\":\"Required parameter is missing: u\"}}}}}}"
        )
    );
}

#[test]
fn nested_fixture_xml_conversion() {
    let fixture = json!({
        "status": "ok",
        "version": "1.16.1",
        "type": "tuliprox",
        "serverVersion": "3.3.239",
        "openSubsonic": true,
        "genres": {"genre": [
            {"value": "Rock & Roll <live>", "songCount": 1, "albumCount": 1},
            {"value": "Jazz", "songCount": 2, "albumCount": 3}
        ]},
        "artistInfo": {"biography": "A & B <band>", "musicBrainzId": "mb-1"},
        "openSubsonicExtensions": [{"name": "formPost", "versions": [1]}]
    });
    let xml = render_xml(fixture.as_object().expect("object")).expect("xml renders");
    assert_eq!(
        xml,
        "<subsonic-response xmlns=\"http://subsonic.org/restapi\" status=\"ok\" version=\"1.16.1\" \
         type=\"tuliprox\" serverVersion=\"3.3.239\" openSubsonic=\"true\">\
         <genres><genre songCount=\"1\" albumCount=\"1\">Rock &amp; Roll &lt;live&gt;</genre>\
         <genre songCount=\"2\" albumCount=\"3\">Jazz</genre></genres>\
         <artistInfo><biography>A &amp; B &lt;band&gt;</biography><musicBrainzId>mb-1</musicBrainzId></artistInfo>\
         <openSubsonicExtensions name=\"formPost\"><versions>1</versions></openSubsonicExtensions>\
         </subsonic-response>"
    );
}

#[tokio::test]
async fn jsonp_wraps_and_bad_callback_is_error_10() {
    let state = test_state(true, false);
    let auth = auth_query("bob", "bobpass");
    let (status, body) = call(&state, Method::GET, &format!("/rest/ping?f=jsonp&callback=app.cb&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("app.cb({\"subsonic-response\":"), "{body}");
    assert!(body.ends_with("})"), "{body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/ping?f=jsonp&callback=bad-name&{auth}"), None).await;
    assert_eq!(status_field(&body), "failed");
    assert_eq!(error_code(&body), 10);
}

#[tokio::test]
async fn view_suffix_and_post_form_work() {
    let state = test_state(true, false);
    let auth = auth_query("bob", "bobpass");
    let (status, body) = call(&state, Method::GET, &format!("/rest/ping.view?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(status_field(&body), "ok");

    let (status, body) = call(&state, Method::POST, "/rest/ping", Some(&format!("f=json&{auth}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(status_field(&body), "ok");
}

#[tokio::test]
async fn token_auth_matrix() {
    let state = test_state(true, false);
    // Valid token with the music password.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("alice", "musicpass")), None).await;
    assert_eq!(status_field(&body), "ok");
    // Wrong token.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("alice", "wrong")), None).await;
    assert_eq!(error_code(&body), 40);
    // IPTV password token while a music password is set.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("alice", "alicepass")), None).await;
    assert_eq!(error_code(&body), 40);
    // IPTV password token when no music password is set.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("bob", "bobpass")), None).await;
    assert_eq!(status_field(&body), "ok");
    // Missing u.
    let missing = format!("t={}&s={SALT}&f=json", token("bobpass", SALT));
    let (_, body) = call(&state, Method::GET, &format!("/rest/ping?{missing}"), None).await;
    assert_eq!(error_code(&body), 10);
}

#[tokio::test]
async fn music_password_never_grants_iptv_access() {
    let state = test_state(true, false);
    assert!(state.app_config.get_target_for_user("alice", "musicpass").is_none());
    assert!(state.app_config.get_target_for_user("alice", "alicepass").is_some());
}

#[tokio::test]
async fn plaintext_auth_needs_the_opt_in() {
    let off = test_state(true, false);
    let (_, body) = call(&off, Method::GET, "/rest/ping?f=json&u=bob&p=bobpass", None).await;
    assert_eq!(error_code(&body), 42);

    let on = test_state(true, true);
    let (_, body) = call(&on, Method::GET, "/rest/ping?f=json&u=bob&p=bobpass", None).await;
    assert_eq!(status_field(&body), "ok");
    let enc = hex::encode(b"bobpass");
    let (_, body) = call(&on, Method::GET, &format!("/rest/ping?f=json&u=bob&p=enc:{enc}"), None).await;
    assert_eq!(status_field(&body), "ok");
    // With a music password set, plaintext must match the music secret.
    let (_, body) = call(&on, Method::GET, "/rest/ping?f=json&u=alice&p=musicpass", None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&on, Method::GET, "/rest/ping?f=json&u=alice&p=alicepass", None).await;
    assert_eq!(error_code(&body), 40);
}

#[tokio::test]
async fn api_key_matrix() {
    let state = test_state(true, false);
    let (_, body) = call(&state, Method::GET, "/rest/ping?f=json&apiKey=musicpass", None).await;
    assert_eq!(status_field(&body), "ok");
    // apiKey together with u conflicts.
    let (_, body) = call(&state, Method::GET, "/rest/ping?f=json&apiKey=musicpass&u=alice", None).await;
    assert_eq!(error_code(&body), 43);
    // Unknown key.
    let (_, body) = call(&state, Method::GET, "/rest/ping?f=json&apiKey=nope", None).await;
    assert_eq!(error_code(&body), 44);
    // The IPTV password is never an API key.
    let (_, body) = call(&state, Method::GET, "/rest/ping?f=json&apiKey=alicepass", None).await;
    assert_eq!(error_code(&body), 44);
    let (_, body) = call(&state, Method::GET, "/rest/ping?f=json&apiKey=bobpass", None).await;
    assert_eq!(error_code(&body), 44);
}

#[tokio::test]
async fn authorization_matrix() {
    let state = test_state(true, false);
    // Music feature off.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("carol", "carolpass")), None).await;
    assert_eq!(error_code(&body), 50);
    // Expired account.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("dave", "davepass")), None).await;
    assert_eq!(error_code(&body), 50);
    // Disabled account.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("erin", "erinpass")), None).await;
    assert_eq!(error_code(&body), 50);
}

#[tokio::test]
async fn throttled_requests_skip_the_credential_check() {
    let state = test_state(true, false);
    for _ in 0..4 {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("bob", "wrong")), None).await;
        assert_eq!(error_code(&body), 40);
    }
    // The correct secret now answers 40 without being checked.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("bob", "bobpass")), None).await;
    assert_eq!(error_code(&body), 40);
}

#[tokio::test]
async fn changing_forwarding_headers_do_not_get_around_the_throttle() {
    let state = test_state(true, false);
    let config = state.app_config.config.load().subsonic.clone().expect("subsonic config");
    let attempt = |peer: &str, forwarded: &str, user: &str, password: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-forwarded-for", forwarded.parse().unwrap());
        let fingerprint = crate::auth::Fingerprint::from_headers_and_addr(&headers, peer.parse().unwrap());
        let params = super::params::SubsonicParams::from_query_and_body(Some(&auth_query(user, password)), None);
        super::auth::authenticate(&state, &params, &fingerprint, &config, super::auth::AuthKind::Authenticated).is_ok()
    };
    // Another name and another invented address each time, so only the address of the peer can block.
    for index in 1..=4 {
        assert!(!attempt("198.51.100.99:5000", &format!("203.0.113.{index}"), &format!("user{index}"), "wrong"));
    }
    assert!(!attempt("198.51.100.99:5000", "203.0.113.9", "bob", "bobpass"));
    assert!(attempt("198.51.100.98:5000", "203.0.113.9", "bob", "bobpass"));
}

#[tokio::test]
async fn subsonic_throttle_failures_do_not_block_web_login_and_reverse() {
    let state = test_state(true, false);
    for _ in 0..4 {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("bob", "wrong")), None).await;
        assert_eq!(error_code(&body), 40);
    }
    assert_eq!(state.auth.login_throttle.retry_after("bob", "127.0.0.1"), None);
    assert!(state.auth.login_throttle.retry_after_exact("subsonic:bob", "subsonic:127.0.0.1").is_some());

    let state = test_state(true, false);
    for _ in 0..4 {
        state.auth.login_throttle.record_failure("bob", "127.0.0.1");
    }
    assert!(state.auth.login_throttle.retry_after("bob", "127.0.0.1").is_some());
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("bob", "bobpass")), None).await;
    assert_eq!(status_field(&body), "ok");
}

#[tokio::test]
async fn subsonic_throttle_keeps_case_sensitive_accounts_separate() {
    let state = test_state(true, false);
    let mut api_proxy = (*state.app_config.api_proxy.load_full().expect("api_proxy")).clone();
    let mut upper = crate::model::ProxyUserCredentials::from(&user("Alice", "Alicepass", None, true));
    upper.resolve_plan(&std::collections::HashMap::new());
    api_proxy.user[0].credentials.push(Arc::new(upper));
    state.app_config.set_api_proxy(api_proxy).expect("set api_proxy");
    state.subsonic_users.seed_accounts_for_test(&[
        ("alice", Some("alice-id")),
        ("Alice", Some("Alice-id")),
        ("bob", Some("bob-id")),
    ]);

    let config = state.app_config.config.load().subsonic.clone().expect("subsonic config");
    let peer: std::net::SocketAddr = "198.51.100.10:5000".parse().expect("peer");
    let fingerprint = crate::auth::Fingerprint::from_headers_and_addr(&HeaderMap::new(), peer);
    let auth = |username: &str, secret: &str| {
        let params = super::params::SubsonicParams::from_query_and_body(Some(&auth_query(username, secret)), None);
        super::auth::authenticate(&state, &params, &fingerprint, &config, super::auth::AuthKind::Authenticated)
    };

    for _ in 0..3 {
        assert!(auth("alice", "wrong").is_err());
    }
    // A successful login for `Alice` must not clear `alice`'s accumulated failures.
    assert!(auth("Alice", "Alicepass").is_ok());

    // One more failure for `alice` arms `alice`'s account block without blocking `Alice`.
    assert!(auth("alice", "wrong").is_err());
    assert!(auth("alice", "musicpass").is_err(), "alice must be throttled after 4 failures");
    assert!(auth("Alice", "Alicepass").is_ok(), "alice's failures must not block Alice");
}

#[tokio::test]
async fn oversized_form_body_is_rejected_at_one_mebibyte() {
    assert_eq!(super::MAX_FORM_BODY, 1024 * 1024);
    let state = test_state(true, false);
    let auth = auth_query("alice", "musicpass");
    let pad = "a".repeat(1024 * 1024);
    let (_, body) = call(&state, Method::POST, &format!("/rest/ping?f=json&{auth}"), Some(&format!("pad={pad}"))).await;
    assert_eq!(error_code(&body), 0);
}

#[tokio::test]
async fn system_endpoints() {
    let state = test_state(true, false);
    let auth = auth_query("alice", "musicpass");

    let (status, body) = call(&state, Method::GET, &format!("/rest/getLicense?{auth}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("valid=\"true\""), "{body}");
    assert!(body.contains("licenseExpires=\"9999-12-31T23:59:59Z\""), "{body}");

    // Public endpoint, no credentials at all.
    let (status, body) = call(&state, Method::GET, "/rest/getOpenSubsonicExtensions?f=json", None).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&body).expect("json body");
    let extensions = value["subsonic-response"]["openSubsonicExtensions"].as_array().expect("extension list");
    assert_eq!(extensions.len(), 5);
    assert_eq!(extensions[0]["name"], "formPost");
    assert_eq!(extensions[0]["versions"], json!([1]));
    assert_eq!(extensions[1]["name"], "apiKeyAuthentication");
    assert_eq!(extensions[2]["name"], "songLyrics");
    assert_eq!(extensions[2]["versions"], json!([1]));
    assert_eq!(extensions[3]["name"], "transcodeOffset");
    assert_eq!(extensions[3]["versions"], json!([1]));
    assert_eq!(extensions[4]["name"], "indexBasedQueue");
    assert_eq!(extensions[4]["versions"], json!([1]));

    // tokenInfo by apiKey returns the account; by token auth it does not.
    let (_, body) = call(&state, Method::GET, "/rest/tokenInfo?f=json&apiKey=musicpass", None).await;
    assert_eq!(status_field(&body), "ok");
    let value: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(value["subsonic-response"]["tokenInfo"]["username"], "alice");
    let (_, body) = call(&state, Method::GET, &format!("/rest/tokenInfo?f=json&{auth}"), None).await;
    assert_eq!(error_code(&body), 44);
}

#[tokio::test]
async fn routing_gone_not_implemented_and_unknown() {
    let state = test_state(true, false);
    let auth = auth_query("bob", "bobpass");
    let (status, _) = call(&state, Method::GET, &format!("/rest/search?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::GONE);
    let (status, _) = call(&state, Method::GET, &format!("/rest/getUsers?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    let (status, body) = call(&state, Method::GET, &format!("/rest/noSuchEndpoint?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.is_empty(), "{body}");
}

#[tokio::test]
async fn disabled_subsonic_answers_404_everywhere() {
    let state = test_state(false, false);
    let auth = auth_query("bob", "bobpass");
    let (status, body) = call(&state, Method::GET, &format!("/rest/ping?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.is_empty(), "{body}");
    let (status, body) = call(&state, Method::GET, "/rest/getOpenSubsonicExtensions?f=json", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.is_empty(), "{body}");
}

#[tokio::test]
async fn network_access_restricts_token_and_api_key() {
    let state = test_state(true, false);
    // Frank may only come from 10.0.0.0/8; the test client is 127.0.0.1.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("frank", "frankmusic")), None).await;
    assert_eq!(error_code(&body), 50);
    let (_, body) = call(&state, Method::GET, "/rest/ping?f=json&apiKey=frankmusic", None).await;
    assert_eq!(error_code(&body), 50);
    // Grace allows 127.0.0.0/8 and signs in normally.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("grace", "gracemusic")), None).await;
    assert_eq!(status_field(&body), "ok");
}

use tuliprox_library::library::{
    MediaMetadata, MetadataCacheEntry, MusicIndex, MusicMetadata, MusicScanDir, ReplayGain,
};

fn fixture_entry(path: &str, metadata: MusicMetadata) -> MetadataCacheEntry {
    MetadataCacheEntry::new(path.to_string(), 1, 1, MediaMetadata::Music(metadata))
}

fn fixture_track(_path: &str, title: &str, artist: &str, album_artist: &str, album: &str) -> MusicMetadata {
    MusicMetadata {
        title: title.to_string(),
        artist: artist.to_string(),
        album_artist: Some(album_artist.to_string()),
        album: album.to_string(),
        suffix: "mp3".to_string(),
        content_type: "audio/mpeg".to_string(),
        ..MusicMetadata::default()
    }
}

fn music_dir(path: String) -> MusicScanDir {
    MusicScanDir {
        path,
        name: String::new(),
        content_type: shared::model::LibraryContentType::Music,
        recursive: true,
        name_pattern: String::new(),
    }
}

fn build_fixture_index() -> MusicIndex {
    let mut alpha =
        fixture_track("/lib/Various Artists/Hits/01 - Alpha.mp3", "Alpha Song", "Artist A", "Various Artists", "Hits");
    alpha.compilation = true;
    alpha.year = Some(2001);
    alpha.genre = Some("Rock".to_string());
    alpha.track = Some(1);
    alpha.duration_secs = Some(180);
    alpha.size_bytes = 1000;
    alpha.bit_rate_kbps = Some(128);
    alpha.created = 1_700_000_300;
    alpha.cover_path = Some("/lib/Various Artists/Hits/cover.jpg".to_string());
    alpha.title_sort = Some("Alpha, Song".to_string());
    alpha.mb_recording_id = Some("mb-rec-1".to_string());
    alpha.mb_track_id = Some("mb-track-1".to_string());
    alpha.replay_gain = Some(ReplayGain {
        track_gain: Some(-7.25),
        track_peak: Some(0.75),
        album_gain: Some(-6.5),
        album_peak: Some(1.0),
    });
    alpha.bpm = Some(128);
    alpha.isrc = vec!["USRC1234567".to_string()];
    alpha.comment = Some("fixture comment".to_string());

    let mut beta =
        fixture_track("/lib/Various Artists/Hits/02 - Beta.mp3", "Beta Song", "Artist B", "Various Artists", "Hits");
    beta.compilation = true;
    beta.year = Some(2001);
    beta.genre = Some("Rock".to_string());
    beta.track = Some(2);
    beta.duration_secs = Some(200);
    beta.size_bytes = 2000;
    beta.bit_rate_kbps = Some(128);
    beta.created = 1_700_000_300;

    let mut cafe = fixture_track("/lib/Béatrice/Nuit/01 - Café.mp3", "Café Song", "Béatrice", "Béatrice", "Nuit");
    cafe.year = Some(1999);
    cafe.genre = Some("Jazz".to_string());
    cafe.track = Some(1);
    cafe.duration_secs = Some(210);
    cafe.size_bytes = 3000;
    cafe.bit_rate_kbps = Some(192);
    cafe.created = 1_700_000_100;
    cafe.mb_artist_id = Some("mb-beatrice".to_string());
    cafe.mb_album_artist_id = Some("mb-beatrice".to_string());
    cafe.mb_album_id = Some("mb-nuit".to_string());

    let mut abbey_one = fixture_track(
        "/lib/The Echoes/Abbey Road/01 - Abbey One.mp3",
        "Abbey One",
        "The Echoes",
        "The Echoes",
        "Abbey Road",
    );
    abbey_one.year = Some(1969);
    abbey_one.genre = Some("Rock".to_string());
    abbey_one.track = Some(1);
    abbey_one.disc = Some(1);
    abbey_one.disc_subtitle = Some("Side One".to_string());
    abbey_one.duration_secs = Some(100);
    abbey_one.size_bytes = 4000;
    abbey_one.bit_rate_kbps = Some(128);
    abbey_one.created = 1_700_000_200;
    abbey_one.cover_path = Some("/lib/The Echoes/Abbey Road/cover.jpg".to_string());

    let mut abbey_two = fixture_track(
        "/lib/The Echoes/Abbey Road/02 - Abbey Two.mp3",
        "Abbey Two",
        "The Echoes",
        "The Echoes",
        "Abbey Road",
    );
    abbey_two.year = Some(1969);
    abbey_two.genre = Some("Rock".to_string());
    abbey_two.track = Some(2);
    abbey_two.disc = Some(1);
    abbey_two.disc_subtitle = Some("Side One".to_string());
    abbey_two.duration_secs = Some(110);
    abbey_two.size_bytes = 4100;
    abbey_two.bit_rate_kbps = Some(128);
    abbey_two.created = 1_700_000_200;

    let mut zoo = fixture_track("/lib/The Echoes/Zoo/01 - Zoo.mp3", "Zoo Song", "The Echoes", "The Echoes", "Zoo");
    zoo.year = Some(1975);
    zoo.genre = Some("Pop".to_string());
    zoo.track = Some(1);
    zoo.duration_secs = Some(120);
    zoo.size_bytes = 5000;
    zoo.bit_rate_kbps = Some(128);
    zoo.created = 1_700_000_400;

    let mut loose = fixture_track("/lib/Loose.mp3", "Loose Song", "Root Artist", "Root Artist", "Root Album");
    loose.duration_secs = Some(90);
    loose.size_bytes = 6000;
    loose.created = 1_700_000_500;

    let entries = vec![
        fixture_entry("/lib/Various Artists/Hits/01 - Alpha.mp3", alpha),
        fixture_entry("/lib/Various Artists/Hits/02 - Beta.mp3", beta),
        fixture_entry("/lib/Béatrice/Nuit/01 - Café.mp3", cafe),
        fixture_entry("/lib/The Echoes/Abbey Road/01 - Abbey One.mp3", abbey_one),
        fixture_entry("/lib/The Echoes/Abbey Road/02 - Abbey Two.mp3", abbey_two),
        fixture_entry("/lib/The Echoes/Zoo/01 - Zoo.mp3", zoo),
        fixture_entry("/lib/Loose.mp3", loose),
    ];
    let dirs = vec![music_dir("/lib".to_string())];
    MusicIndex::build(&entries, &dirs, "The")
}

struct Fixture {
    index: Arc<MusicIndex>,
    // Keeps the default fixture storage dir alive for its lifetime.
    _storage_dir: Option<tempfile::TempDir>,
}

impl Fixture {
    fn track_id(&self, title: &str) -> String {
        self.index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
    }

    fn album_id(&self, name: &str) -> String {
        self.index.albums().iter().find(|album| album.name.as_ref() == name).expect("fixture album").id.to_string()
    }

    fn artist_id(&self, name: &str) -> String {
        self.index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("fixture artist").id.to_string()
    }

    fn dir_id(&self, path: &str) -> String {
        self.index.dirs().iter().find(|dir| dir.path.as_ref() == path).expect("fixture dir").id.to_string()
    }
}

/// Writes the target catalog file of the `main` target with every
/// track of the index, so the dispatch view serves the full fixture
/// catalog like the raw index did before the view existed.
fn write_visible_tracks(state: &Arc<crate::api::model::AppState>, index: &MusicIndex) {
    let ids: Vec<String> = index.tracks().iter().map(|track| track.id.to_string()).collect();
    write_target_tracks(state, "main", &ids);
}

fn write_target_tracks(state: &Arc<crate::api::model::AppState>, target: &str, ids: &[String]) {
    let config = state.app_config.config.load();
    let Some(target_path) = tuliprox_repository::get_target_storage_path(&config, target) else {
        return;
    };
    std::fs::create_dir_all(&target_path).expect("target storage dir");
    let file = json!({ "version": 1, "track_ids": ids });
    let file_path = tuliprox_repository::get_target_music_tracks_file_path(&target_path);
    std::fs::write(&file_path, serde_json::to_string_pretty(&file).expect("tracks json"))
        .expect("target music tracks write");
}

fn state_with_fixture() -> (Arc<crate::api::model::AppState>, Fixture) { state_with_fixture_in(None) }

fn state_with_fixture_in(storage_dir: Option<&std::path::Path>) -> (Arc<crate::api::model::AppState>, Fixture) {
    let mut owned_dir: Option<tempfile::TempDir> = None;
    let storage_path: Option<std::path::PathBuf> = if let Some(path) = storage_dir {
        Some(path.to_path_buf())
    } else {
        let dir = tempfile::TempDir::new().expect("fixture temp dir");
        let path = dir.path().to_path_buf();
        owned_dir = Some(dir);
        Some(path)
    };
    let state = test_state_with_storage(true, false, storage_path.as_deref());
    let index = build_fixture_index();
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index.clone()));
    write_visible_tracks(&state, &index);
    (state, Fixture { index: Arc::new(index), _storage_dir: owned_dir })
}

/// Two tracks of one `MusicBrainz` album with different album
/// artists, years, genres and folders, plus one track in the
/// hidden track folder so both folders stay visible.
fn shared_album_http_index() -> MusicIndex {
    let mut hidden =
        fixture_track("/one/Artist A/Shared/01 - Hidden.mp3", "Hidden Song", "Artist A", "Artist A", "Shared");
    hidden.mb_album_id = Some("mb-shared".to_string());
    hidden.artist_sort = Some("Alphax".to_string());
    hidden.year = Some(2024);
    hidden.genre = Some("Jazz".to_string());
    hidden.duration_secs = Some(100);
    hidden.track = Some(1);
    let mut visible =
        fixture_track("/two/Artist B/Shared/01 - Visible.mp3", "Visible Song", "Artist B", "Artist B", "Shared");
    visible.mb_album_id = Some("mb-shared".to_string());
    visible.artist_sort = Some("Betax".to_string());
    visible.year = Some(2020);
    visible.genre = Some("Rock".to_string());
    visible.duration_secs = Some(110);
    visible.track = Some(1);
    let mut other = fixture_track("/one/Artist C/Other/01 - Other.mp3", "Other Song", "Artist C", "Artist C", "Other");
    other.year = Some(2021);
    other.genre = Some("Pop".to_string());
    other.duration_secs = Some(120);
    other.track = Some(1);
    let entries = vec![
        fixture_entry("/one/Artist A/Shared/01 - Hidden.mp3", hidden),
        fixture_entry("/two/Artist B/Shared/01 - Visible.mp3", visible),
        fixture_entry("/one/Artist C/Other/01 - Other.mp3", other),
    ];
    MusicIndex::build(&entries, &[music_dir("/one".to_string()), music_dir("/two".to_string())], "The")
}

struct SharedAlbumFixture {
    visible_track: String,
    other_track: String,
    shared_album: String,
    other_album: String,
    artist_a: String,
    artist_b: String,
}

/// Publishes the shared album index over a fixture state and makes
/// only the Artist B track and the folder one other track visible.
fn state_with_shared_album() -> (Arc<crate::api::model::AppState>, Fixture, SharedAlbumFixture) {
    let (state, fixture) = state_with_fixture();
    let index = shared_album_http_index();
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index.clone()));
    let track = |title: &str| {
        index.tracks().iter().find(|track| track.title.as_ref() == title).expect("shared fixture track").id.to_string()
    };
    let album = |name: &str| {
        index.albums().iter().find(|album| album.name.as_ref() == name).expect("shared fixture album").id.to_string()
    };
    let artist = |name: &str| {
        index
            .artists()
            .iter()
            .find(|artist| artist.name.as_ref() == name)
            .expect("shared fixture artist")
            .id
            .to_string()
    };
    let shared = SharedAlbumFixture {
        visible_track: track("Visible Song"),
        other_track: track("Other Song"),
        shared_album: album("Shared"),
        other_album: album("Other"),
        artist_a: artist("Artist A"),
        artist_b: artist("Artist B"),
    };
    write_target_tracks(&state, "main", &[shared.visible_track.clone(), shared.other_track.clone()]);
    (state, fixture, shared)
}

fn payload_of(body: &str) -> Value {
    let value: Value = serde_json::from_str(body).expect("json body");
    value["subsonic-response"].clone()
}

fn expected_alpha(fixture: &Fixture) -> Value {
    let hits = fixture.album_id("Hits");
    json!({
        "id": fixture.track_id("Alpha Song"),
        "parent": hits,
        "isDir": false,
        "title": "Alpha Song",
        "album": "Hits",
        "artist": "Artist A",
        "track": 1,
        "year": 2001,
        "genre": "Rock",
        "coverArt": hits,
        "size": 1000,
        "contentType": "audio/mpeg",
        "suffix": "mp3",
        "duration": 180,
        "bitRate": 128,
        "path": "Various Artists/Hits/01 - Alpha.mp3",
        "type": "music",
        "isVideo": false,
        "created": "2023-11-14T22:18:20Z",
        "albumId": hits,
        "artistId": fixture.artist_id("Artist A"),
        "mediaType": "song",
        "sortName": "Alpha, Song",
        "musicBrainzId": "mb-rec-1",
        "isrc": ["USRC1234567"],
        "genres": [{"name": "Rock"}],
        "artists": [{"id": fixture.artist_id("Artist A"), "name": "Artist A"}],
        "displayArtist": "Artist A",
        "albumArtists": [{"id": fixture.artist_id("Various Artists"), "name": "Various Artists"}],
        "displayAlbumArtist": "Various Artists",
        "replayGain": {"trackGain": -7.25, "albumGain": -6.5, "trackPeak": 0.75, "albumPeak": 1.0},
        "bpm": 128,
        "comment": "fixture comment"
    })
}

fn expected_hits_album(fixture: &Fixture) -> Value {
    let hits = fixture.album_id("Hits");
    let various = fixture.artist_id("Various Artists");
    json!({
        "id": hits,
        "name": "Hits",
        "artist": "Various Artists",
        "artistId": various,
        "coverArt": hits,
        "songCount": 2,
        "duration": 380,
        "created": "2023-11-14T22:18:20Z",
        "year": 2001,
        "genre": "Rock",
        "genres": [{"name": "Rock"}],
        "artists": [{"id": various, "name": "Various Artists"}],
        "displayArtist": "Various Artists",
        "sortName": "Hits",
        "isCompilation": true,
        "song": [
            expected_alpha(fixture),
            {
                "id": fixture.track_id("Beta Song"),
                "parent": hits,
                "isDir": false,
                "title": "Beta Song",
                "album": "Hits",
                "artist": "Artist B",
                "track": 2,
                "year": 2001,
                "genre": "Rock",
                "coverArt": hits,
                "size": 2000,
                "contentType": "audio/mpeg",
                "suffix": "mp3",
                "duration": 200,
                "bitRate": 128,
                "path": "Various Artists/Hits/02 - Beta.mp3",
                "type": "music",
                "isVideo": false,
                "created": "2023-11-14T22:18:20Z",
                "albumId": hits,
                "artistId": fixture.artist_id("Artist B"),
                "mediaType": "song",
                "genres": [{"name": "Rock"}],
                "artists": [{"id": fixture.artist_id("Artist B"), "name": "Artist B"}],
                "displayArtist": "Artist B",
                "albumArtists": [{"id": various, "name": "Various Artists"}],
                "displayAlbumArtist": "Various Artists"
            }
        ]
    })
}

#[tokio::test]
async fn folders_genres_artists_and_indexes_are_exact() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    let modified = state.music_view("main", state.music_index.load()).await.last_modified_ms();
    assert!(modified > 0);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicFolders?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["musicFolders"], json!({"musicFolder": [{"id": 1, "name": "lib"}]}));

    let (_, body) = call(&state, Method::GET, &format!("/rest/getGenres?f=json&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["genres"],
        json!({"genre": [
            {"value": "Jazz", "songCount": 1, "albumCount": 1},
            {"value": "Pop", "songCount": 1, "albumCount": 1},
            {"value": "Rock", "songCount": 4, "albumCount": 2}
        ]})
    );

    let beatrice = fixture.artist_id("Béatrice");
    let echoes = fixture.artist_id("The Echoes");
    let root = fixture.artist_id("Root Artist");
    let various = fixture.artist_id("Various Artists");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtists?f=json&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["artists"],
        json!({
            "lastModified": modified,
            "ignoredArticles": "The",
            "index": [
                {"name": "B", "artist": [{"id": beatrice, "name": "Béatrice", "albumCount": 1, "musicBrainzId": "mb-beatrice", "sortName": "Béatrice"}]},
                {"name": "E", "artist": [{"id": echoes, "name": "The Echoes", "coverArt": echoes, "albumCount": 2, "sortName": "The Echoes"}]},
                {"name": "R", "artist": [{"id": root, "name": "Root Artist", "albumCount": 1, "sortName": "Root Artist"}]},
                {"name": "V", "artist": [{"id": various, "name": "Various Artists", "coverArt": various, "albumCount": 1, "sortName": "Various Artists"}]}
            ]
        })
    );

    // Not modified since a future time: empty index list, same stamps.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getIndexes?f=json&ifModifiedSince=9999999999999&{auth}"), None).await;
    assert_eq!(payload_of(&body)["indexes"], json!({"lastModified": modified, "ignoredArticles": "The"}));
    // Modified since the epoch: folder-style artists per letter, plus
    // the loose track in the folder root as a top-level child.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getIndexes?f=json&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["indexes"],
        json!({
            "lastModified": modified,
            "ignoredArticles": "The",
            "index": [
                {"name": "B", "artist": [{"id": beatrice, "name": "Béatrice"}]},
                {"name": "E", "artist": [{"id": echoes, "name": "The Echoes", "coverArt": echoes}]},
                {"name": "R", "artist": [{"id": root, "name": "Root Artist"}]},
                {"name": "V", "artist": [{"id": various, "name": "Various Artists", "coverArt": various}]}
            ],
            "child": [{
                "id": fixture.track_id("Loose Song"),
                "parent": fixture.album_id("Root Album"),
                "isDir": false,
                "title": "Loose Song",
                "album": "Root Album",
                "artist": "Root Artist",
                "size": 6000,
                "contentType": "audio/mpeg",
                "suffix": "mp3",
                "duration": 90,
                "path": "Loose.mp3",
                "type": "music",
                "isVideo": false,
                "created": "2023-11-14T22:21:40Z",
                "albumId": fixture.album_id("Root Album"),
                "artistId": root,
                "mediaType": "song",
                "artists": [{"id": root, "name": "Root Artist"}],
                "displayArtist": "Root Artist",
                "albumArtists": [{"id": root, "name": "Root Artist"}],
                "displayAlbumArtist": "Root Artist"
            }]
        })
    );
}

#[tokio::test]
async fn song_and_album_payloads_are_exact() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");

    let alpha_id = fixture.track_id("Alpha Song");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha_id}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["song"], expected_alpha(&fixture));

    let hits_id = fixture.album_id("Hits");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbum?f=json&id={hits_id}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["album"], expected_hits_album(&fixture));

    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id=tr-nope&{auth}"), None).await;
    assert_eq!(error_code(&body), 70);
    let value: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(value["subsonic-response"]["error"]["message"], "The requested data was not found");
}

#[tokio::test]
async fn music_directory_for_dir_album_and_folder_root() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    let hits_dir = fixture.dir_id("/lib/Various Artists/Hits");
    let various_dir = fixture.dir_id("/lib/Various Artists");

    // One directory level down: the Hits folder with both songs.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getMusicDirectory?f=json&id={hits_dir}&{auth}"), None).await;
    let album = expected_hits_album(&fixture);
    let songs = album["song"].clone();
    assert_eq!(
        payload_of(&body)["directory"],
        json!({"id": hits_dir, "parent": various_dir, "name": "Hits", "child": songs})
    );

    // Album id resolves like Navidrome: songs under the album, parent is the artist.
    let hits_id = fixture.album_id("Hits");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getMusicDirectory?f=json&id={hits_id}&{auth}"), None).await;
    let album = expected_hits_album(&fixture);
    assert_eq!(
        payload_of(&body)["directory"],
        json!({
            "id": hits_id,
            "parent": fixture.artist_id("Various Artists"),
            "name": "Hits",
            "child": album["song"].clone()
        })
    );

    // Folder root by numeric folder id: top dirs plus the root track.
    let root_dir = fixture.dir_id("/lib");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicDirectory?f=json&id=1&{auth}"), None).await;
    let directory = payload_of(&body)["directory"].clone();
    assert_eq!(directory["id"], root_dir);
    assert_eq!(directory["name"], "lib");
    assert!(directory.get("parent").is_none(), "{directory}");
    let children = directory["child"].as_array().expect("children");
    assert_eq!(children.len(), 4);
    assert_eq!(
        children[0],
        json!({
            "id": fixture.dir_id("/lib/Béatrice"),
            "parent": root_dir,
            "isDir": true,
            "title": "Béatrice",
            "isVideo": false,
            "path": "Béatrice"
        })
    );
    assert_eq!(children[3]["title"], "Loose Song");
    assert_eq!(children[3]["isDir"], false);
    assert_eq!(children[3]["path"], "Loose.mp3");
}

fn album_ids_of(body: &str, key: &str) -> Vec<String> {
    payload_of(body)[key]["album"]
        .as_array()
        .expect("album list")
        .iter()
        .map(|album| album["id"].as_str().expect("album id").to_string())
        .collect()
}

#[tokio::test]
async fn album_list_recent_with_size_zero_answers_no_albums() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let cafe = fixture.track_id("Café Song");
    let hits = fixture.album_id("Hits");
    let nuit = fixture.album_id("Nuit");
    for (id, time) in [(&alpha, 2000), (&cafe, 1000)] {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={id}&time={time}&{auth}"), None).await;
        assert_eq!(status_field(&body), "ok", "{body}");
    }
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList?f=json&type=recent&{auth}"), None).await;
    assert_eq!(album_ids_of(&body, "albumList"), vec![hits.clone(), nuit.clone()], "recent ranks both albums: {body}");
    for offset in [0, 1] {
        let (_, body) = call(
            &state,
            Method::GET,
            &format!("/rest/getAlbumList?f=json&type=recent&offset={offset}&size=0&{auth}"),
            None,
        )
        .await;
        assert_eq!(status_field(&body), "ok", "{body}");
        assert!(
            payload_of(&body)["albumList"].get("album").is_none(),
            "size=0 answers no albums at offset {offset}: {body}"
        );
        let (_, body) = call(
            &state,
            Method::GET,
            &format!("/rest/getAlbumList2?f=json&type=recent&offset={offset}&size=0&{auth}"),
            None,
        )
        .await;
        assert_eq!(status_field(&body), "ok", "{body}");
        assert!(
            payload_of(&body)["albumList2"].get("album").is_none(),
            "size=0 answers no albums at offset {offset}: {body}"
        );
    }
}

#[tokio::test]
async fn album_lists_page_and_filter_exactly() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    let hits = fixture.album_id("Hits");
    let nuit = fixture.album_id("Nuit");
    let abbey = fixture.album_id("Abbey Road");
    let zoo = fixture.album_id("Zoo");
    let root_album = fixture.album_id("Root Album");

    // Newest: album created descends Root, Zoo, Hits, Abbey Road, Nuit.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=newest&{auth}"), None).await;
    assert_eq!(
        album_ids_of(&body, "albumList2"),
        vec![root_album.clone(), zoo.clone(), hits.clone(), abbey.clone(), nuit.clone()]
    );

    // Alphabetical by name pages of two over five albums.
    for (offset, expected) in
        [(0, vec![abbey.clone(), hits.clone()]), (2, vec![nuit.clone(), root_album.clone()]), (4, vec![zoo.clone()])]
    {
        let (_, body) = call(
            &state,
            Method::GET,
            &format!("/rest/getAlbumList2?f=json&type=alphabeticalByName&size=2&offset={offset}&{auth}"),
            None,
        )
        .await;
        assert_eq!(album_ids_of(&body, "albumList2"), expected, "offset {offset}");
    }

    // By year ascending inside the range; Root Album has no year.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/getAlbumList2?f=json&type=byYear&fromYear=1970&toYear=2000&{auth}"),
        None,
    )
    .await;
    assert_eq!(album_ids_of(&body, "albumList2"), vec![zoo.clone(), nuit.clone()]);

    // By genre sorts by album name.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=byGenre&genre=Rock&{auth}"), None).await;
    assert_eq!(album_ids_of(&body, "albumList2"), vec![abbey.clone(), hits.clone()]);

    // getAlbumList carries directory entries with the artist as parent.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getAlbumList?f=json&type=newest&size=1&{auth}"), None).await;
    let entries = payload_of(&body)["albumList"]["album"].as_array().expect("album entries").clone();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], root_album);
    assert_eq!(entries[0]["isDir"], true);
    assert_eq!(entries[0]["parent"], fixture.artist_id("Root Artist"));
    assert_eq!(entries[0]["mediaType"], "album");

    // Per-user list kinds stay empty; missing type is 10, unknown is 0.
    for kind in ["frequent", "recent", "starred", "highest"] {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type={kind}&{auth}"), None).await;
        assert_eq!(status_field(&body), "ok", "{kind}");
        assert_eq!(payload_of(&body)["albumList2"], json!({}), "{kind}");
    }
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=bogus&{auth}"), None).await;
    assert_eq!(error_code(&body), 0);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=byYear&fromYear=1970&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);
}

fn search_ids(body: &str, key: &str, field: &str) -> Vec<String> {
    payload_of(body)[key][field]
        .as_array()
        .map(|items| items.iter().map(|item| item["id"].as_str().expect("hit id").to_string()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn search_accent_empty_query_and_genre_songs() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");

    // Accent-insensitive: "cafe" finds the Café song, "beatrice" the artist.
    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&query=cafe&{auth}"), None).await;
    assert_eq!(search_ids(&body, "searchResult3", "song"), vec![fixture.track_id("Café Song")]);
    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&query=beatrice&{auth}"), None).await;
    assert_eq!(search_ids(&body, "searchResult3", "artist"), vec![fixture.artist_id("Béatrice")]);

    // search2 artist entries carry no albumCount.
    let (_, body) = call(&state, Method::GET, &format!("/rest/search2?f=json&query=beatrice&{auth}"), None).await;
    let artists = payload_of(&body)["searchResult2"]["artist"].as_array().expect("artists").clone();
    assert_eq!(artists, vec![json!({"id": fixture.artist_id("Béatrice"), "name": "Béatrice"})]);

    // Empty query and "" sync everything, paged by title order.
    let sorted_titles = ["Abbey One", "Abbey Two", "Alpha Song", "Beta Song", "Café Song", "Loose Song", "Zoo Song"];
    let all_ids: Vec<String> = sorted_titles.iter().map(|title| fixture.track_id(title)).collect();
    for (query, label) in [("", "empty"), ("%22%22", "quoted")] {
        let mut paged: Vec<String> = Vec::new();
        for offset in [0, 3, 6] {
            let uri = format!("/rest/search3?f=json&query={query}&songCount=3&songOffset={offset}&{auth}");
            let (_, body) = call(&state, Method::GET, &uri, None).await;
            paged.extend(search_ids(&body, "searchResult3", "song"));
        }
        assert_eq!(paged, all_ids, "{label} query");
    }

    // Songs by genre page by title order.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getSongsByGenre?f=json&genre=Rock&count=2&offset=2&{auth}"), None)
            .await;
    let songs = payload_of(&body)["songsByGenre"]["song"].as_array().expect("songs").clone();
    let ids: Vec<String> = songs.iter().map(|song| song["id"].as_str().expect("song id").to_string()).collect();
    assert_eq!(ids, vec![fixture.track_id("Alpha Song"), fixture.track_id("Beta Song")]);

    // Random songs with a big size return the whole library as a set.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getRandomSongs?f=json&size=500&{auth}"), None).await;
    let mut ids = search_ids(&body, "randomSongs", "song");
    ids.sort();
    let mut expected: Vec<String> = sorted_titles.iter().map(|title| fixture.track_id(title)).collect();
    expected.sort();
    assert_eq!(ids, expected);
}

#[tokio::test]
async fn user_scan_info_and_empty_endpoints() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getUser?f=json&username=alice&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["user"],
        json!({
            "username": "alice",
            "scrobblingEnabled": true,
            "adminRole": false,
            "settingsRole": false,
            "downloadRole": true,
            "uploadRole": false,
            "playlistRole": true,
            "coverArtRole": true,
            "commentRole": false,
            "podcastRole": false,
            "streamRole": true,
            "jukeboxRole": false,
            "shareRole": false,
            "videoConversionRole": false,
            "folder": [1]
        })
    );
    let (_, body) = call(&state, Method::GET, &format!("/rest/getUser?f=json&username=bob&{auth}"), None).await;
    assert_eq!(error_code(&body), 50);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getUser?f=json&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getScanStatus?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["scanStatus"], json!({"scanning": false, "count": 7}));
    let (_, body) = call(&state, Method::GET, &format!("/rest/startScan?f=json&{auth}"), None).await;
    assert_eq!(error_code(&body), 50);

    let artist = fixture.artist_id("The Echoes");
    let album = fixture.album_id("Nuit");
    let song = fixture.track_id("Café Song");
    for (endpoint, key, id) in
        [("getArtistInfo", "artistInfo", artist.as_str()), ("getArtistInfo2", "artistInfo2", artist.as_str())]
    {
        let (_, body) = call(&state, Method::GET, &format!("/rest/{endpoint}?f=json&id={id}&{auth}"), None).await;
        assert_eq!(payload_of(&body)[key], json!({}), "{endpoint}");
    }
    for (endpoint, id) in [("getAlbumInfo", album.as_str()), ("getAlbumInfo2", song.as_str())] {
        let (_, body) = call(&state, Method::GET, &format!("/rest/{endpoint}?f=json&id={id}&{auth}"), None).await;
        assert_eq!(payload_of(&body)["albumInfo"], json!({"musicBrainzId": "mb-nuit"}), "{endpoint}");
    }
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtistInfo?f=json&id=ar-nope&{auth}"), None).await;
    assert_eq!(error_code(&body), 70);

    for (endpoint, key) in [("getSimilarSongs", "similarSongs"), ("getSimilarSongs2", "similarSongs2")] {
        let (_, body) = call(&state, Method::GET, &format!("/rest/{endpoint}?f=json&id={song}&{auth}"), None).await;
        assert_eq!(payload_of(&body)[key], json!({}), "{endpoint}");
    }
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getTopSongs?f=json&artist=B%C3%A9atrice&{auth}"), None).await;
    assert_eq!(payload_of(&body)["topSongs"], json!({}));
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["nowPlaying"], json!({}));

    // getArtist lists the artist albums in year order.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtist?f=json&id={artist}&{auth}"), None).await;
    let albums = payload_of(&body)["artist"]["album"].as_array().expect("artist albums").clone();
    let album_ids: Vec<String> =
        albums.iter().map(|album| album["id"].as_str().expect("album id").to_string()).collect();
    assert_eq!(album_ids, vec![fixture.album_id("Abbey Road"), fixture.album_id("Zoo")]);
    assert_eq!(payload_of(&body)["artist"]["albumCount"], 2);
}

#[tokio::test]
async fn album_xml_maps_attributes_and_elements() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    let nuit = fixture.album_id("Nuit");
    let beatrice = fixture.artist_id("Béatrice");
    let cafe = fixture.track_id("Café Song");
    let version = env!("CARGO_PKG_VERSION");

    let (status, body) = call(&state, Method::GET, &format!("/rest/getAlbum?id={nuit}&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        format!(
            "<subsonic-response xmlns=\"http://subsonic.org/restapi\" status=\"ok\" version=\"1.16.1\" \
             type=\"tuliprox\" serverVersion=\"{version}\" openSubsonic=\"true\">\
             <album id=\"{nuit}\" name=\"Nuit\" artist=\"Béatrice\" artistId=\"{beatrice}\" songCount=\"1\" \
             duration=\"210\" created=\"2023-11-14T22:15:00Z\" year=\"1999\" genre=\"Jazz\" \
             musicBrainzId=\"mb-nuit\" displayArtist=\"Béatrice\" sortName=\"Nuit\" isCompilation=\"false\">\
             <genres name=\"Jazz\"></genres><artists id=\"{beatrice}\" name=\"Béatrice\"></artists>\
             <song id=\"{cafe}\" parent=\"{nuit}\" isDir=\"false\" title=\"Café Song\" album=\"Nuit\" \
             artist=\"Béatrice\" track=\"1\" year=\"1999\" genre=\"Jazz\" size=\"3000\" \
             contentType=\"audio/mpeg\" suffix=\"mp3\" duration=\"210\" bitRate=\"192\" \
             path=\"Béatrice/Nuit/01 - Café.mp3\" type=\"music\" isVideo=\"false\" \
             created=\"2023-11-14T22:15:00Z\" albumId=\"{nuit}\" artistId=\"{beatrice}\" mediaType=\"song\" \
             displayArtist=\"Béatrice\" displayAlbumArtist=\"Béatrice\">\
             <genres name=\"Jazz\"></genres><artists id=\"{beatrice}\" name=\"Béatrice\"></artists>\
             <albumArtists id=\"{beatrice}\" name=\"Béatrice\"></albumArtists></song></album></subsonic-response>"
        )
    );
}

async fn json_call(state: &Arc<crate::api::model::AppState>, request: &str) -> Value {
    let auth = auth_query("bob", "bobpass");
    let (_, body) = call(state, Method::GET, &format!("/rest/{request}&f=json&{auth}"), None).await;
    payload_of(&body)
}

fn listed(songs: &Value, field: &str) -> Vec<String> {
    songs.as_array().into_iter().flatten().map(|song| song[field].as_str().expect("text").to_string()).collect()
}

/// Turns the artist lookup on and stores what it found for The Echoes.
fn store_echoes_relations(state: &Arc<crate::api::model::AppState>) {
    let mut config = state.app_config.config.load().as_ref().clone();
    config.metadata_update = Some(tuliprox_core::model::MetadataUpdateConfig {
        deezer: tuliprox_core::model::DeezerConfig { enabled: true, similar_artists: true, ..Default::default() },
        ..Default::default()
    });
    let storage =
        tuliprox_library::library::resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
    let dir = tuliprox_library::library::MetadataStorage::new(storage).deezer_dir();
    std::fs::create_dir_all(&dir).expect("deezer dir");
    let names = |names: &[&str]| names.iter().map(ToString::to_string).collect();
    let mut tree = tuliprox_btree::BPlusTree::new();
    tree.insert(
        "the echoes".to_string(),
        tuliprox_library::library::ArtistRelations {
            updated_at: 1,
            similar: names(&["Nobody Here", "Beatrice", "Artist B", "The Echoes"]),
            top_titles: names(&["Zoo Song", "Not In Library", "Abbey Two"]),
        },
    );
    tree.store(&dir.join(tuliprox_library::library::DEEZER_RELATIONS_FILE)).expect("relations store");
    state.app_config.config.store(Arc::new(config));
}

#[tokio::test]
async fn artist_info_lists_similar_artists_of_the_library() {
    let (state, fixture) = state_with_fixture();
    store_echoes_relations(&state);
    let echoes = fixture.artist_id("The Echoes");
    for (endpoint, key) in [("getArtistInfo", "artistInfo"), ("getArtistInfo2", "artistInfo2")] {
        let info = json_call(&state, &format!("{endpoint}?id={echoes}")).await[key].clone();
        assert_eq!(listed(&info["similarArtist"], "name"), ["Béatrice", "Artist B"], "{endpoint}");
        let one = json_call(&state, &format!("{endpoint}?id={echoes}&count=1")).await[key].clone();
        assert_eq!(listed(&one["similarArtist"], "name"), ["Béatrice"], "{endpoint}");
    }
    let beatrice = fixture.artist_id("Béatrice");
    let info = json_call(&state, &format!("getArtistInfo2?id={beatrice}")).await["artistInfo2"].clone();
    assert_eq!(info, json!({"musicBrainzId": "mb-beatrice"}));
}

#[tokio::test]
async fn artist_info_leaves_hidden_artists_out() {
    let (state, fixture) = state_with_fixture();
    store_echoes_relations(&state);
    write_target_tracks(&state, "main", &[fixture.track_id("Zoo Song"), fixture.track_id("Beta Song")]);
    let echoes = fixture.artist_id("The Echoes");
    let info = json_call(&state, &format!("getArtistInfo2?id={echoes}")).await["artistInfo2"].clone();
    assert_eq!(listed(&info["similarArtist"], "name"), ["Artist B"]);
}

/// Stores Last.fm info for The Echoes and sets the lookup switches.
fn store_echoes_lastfm(state: &Arc<crate::api::model::AppState>, lastfm_enabled: bool, similar: &[&str]) {
    let mut config = state.app_config.config.load().as_ref().clone();
    let deezer = config.metadata_update.as_ref().map(|update| update.deezer.clone()).unwrap_or_default();
    config.metadata_update = Some(tuliprox_core::model::MetadataUpdateConfig {
        deezer,
        lastfm: tuliprox_core::model::LastFmInfoConfig { enabled: lastfm_enabled, ..Default::default() },
        ..Default::default()
    });
    let storage =
        tuliprox_library::library::resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
    let dir = tuliprox_library::library::MetadataStorage::new(storage).lastfm_dir();
    std::fs::create_dir_all(&dir).expect("lastfm dir");
    let mut tree = tuliprox_btree::BPlusTree::new();
    tree.insert(
        "the echoes".to_string(),
        tuliprox_library::library::ArtistInfoRecord {
            updated_at: 1,
            biography: Some("Echoes bio.".to_string()),
            url: Some("https://www.last.fm/music/The+Echoes".to_string()),
            similar: similar.iter().map(ToString::to_string).collect(),
        },
    );
    tree.store(&dir.join(tuliprox_library::library::lastfm_file("en"))).expect("lastfm store");
    state.app_config.config.store(Arc::new(config));
}

#[tokio::test]
async fn artist_info_merges_lastfm_order_before_deezer_and_answers_biography() {
    let (state, fixture) = state_with_fixture();
    store_echoes_relations(&state);
    store_echoes_lastfm(&state, true, &["Artist B", "Beatrice"]);
    let echoes = fixture.artist_id("The Echoes");
    let info = json_call(&state, &format!("getArtistInfo2?id={echoes}")).await["artistInfo2"].clone();
    assert_eq!(info["biography"], "Echoes bio.");
    assert_eq!(info["lastFmUrl"], "https://www.last.fm/music/The+Echoes");
    assert_eq!(listed(&info["similarArtist"], "name"), ["Artist B", "Béatrice"]);
    let info = json_call(&state, &format!("getArtistInfo?id={echoes}")).await["artistInfo"].clone();
    assert_eq!(info["biography"], "Echoes bio.");
    assert_eq!(listed(&info["similarArtist"], "name"), ["Artist B", "Béatrice"]);
}

#[tokio::test]
async fn artist_info_leaves_hidden_artists_out_of_the_lastfm_list() {
    let (state, fixture) = state_with_fixture();
    store_echoes_lastfm(&state, true, &["Beatrice", "Artist B"]);
    write_target_tracks(&state, "main", &[fixture.track_id("Zoo Song"), fixture.track_id("Beta Song")]);
    let echoes = fixture.artist_id("The Echoes");
    let info = json_call(&state, &format!("getArtistInfo2?id={echoes}")).await["artistInfo2"].clone();
    assert_eq!(listed(&info["similarArtist"], "name"), ["Artist B"]);
    assert_eq!(info["biography"], "Echoes bio.");
}

#[tokio::test]
async fn artist_info_ignores_stored_lastfm_records_while_disabled() {
    let (state, fixture) = state_with_fixture();
    store_echoes_lastfm(&state, false, &["Artist B"]);
    let echoes = fixture.artist_id("The Echoes");
    let info = json_call(&state, &format!("getArtistInfo2?id={echoes}")).await["artistInfo2"].clone();
    assert_eq!(info.get("biography"), None);
    assert_eq!(info.get("lastFmUrl"), None);
    assert_eq!(listed(&info["similarArtist"], "name"), Vec::<String>::new());
}

#[tokio::test]
async fn top_songs_follow_the_stored_order_and_skip_missing_titles() {
    let (state, fixture) = state_with_fixture();
    let by_name = "getTopSongs?artist=the%20echoes";
    assert_eq!(json_call(&state, by_name).await["topSongs"], json!({}), "nothing is known before a lookup");
    store_echoes_relations(&state);
    let by_id = format!("getTopSongs?id={}", fixture.artist_id("The Echoes"));
    for request in [by_name, by_id.as_str()] {
        let songs = json_call(&state, request).await["topSongs"]["song"].clone();
        assert_eq!(listed(&songs, "title"), ["Zoo Song", "Abbey Two"], "{request}");
    }
    let songs = json_call(&state, &format!("{by_name}&count=1")).await["topSongs"]["song"].clone();
    assert_eq!(listed(&songs, "title"), ["Zoo Song"]);
}

#[tokio::test]
async fn similar_songs_mix_similar_artists_then_the_genre() {
    let (state, fixture) = state_with_fixture();
    let sorted = |songs: &Value| {
        let mut titles = listed(songs, "title");
        titles.sort();
        titles
    };
    // Without a lookup: songs of the artist and of the genre, never the song itself.
    let request = format!("getSimilarSongs2?id={}", fixture.track_id("Abbey One"));
    let songs = json_call(&state, &request).await["similarSongs2"]["song"].clone();
    assert_eq!(sorted(&songs), ["Abbey Two", "Alpha Song", "Beta Song", "Zoo Song"]);

    store_echoes_relations(&state);
    let songs = json_call(&state, &request).await["similarSongs2"]["song"].clone();
    assert_eq!(sorted(&songs), ["Abbey Two", "Alpha Song", "Beta Song", "Café Song", "Zoo Song"]);

    // A short list takes one song per artist first.
    let request = format!("getSimilarSongs?id={}&count=3", fixture.artist_id("The Echoes"));
    let songs = json_call(&state, &request).await["similarSongs"]["song"].clone();
    let mut artists = listed(&songs, "artist");
    artists.sort();
    assert_eq!(artists, ["Artist B", "Béatrice", "The Echoes"]);
}

async fn call_parts(
    state: &Arc<crate::api::model::AppState>,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(Body::empty()).expect("request builds");
    let response = router(state).oneshot(request).await.expect("router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 10_000_000).await.expect("body reads").to_vec();
    (status, headers, bytes)
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_string)
}

fn write_bytes(path: &std::path::Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("fixture dirs");
    }
    std::fs::write(path, bytes).expect("fixture file");
}

fn ffmpeg_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn make_cover_png(path: &std::path::Path) -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-y", "-f", "lavfi", "-i", "color=c=red:s=64x32", "-frames:v", "1"])
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
        && path.exists()
}

struct MediaFixture {
    fixture: Fixture,
    storage: std::path::PathBuf,
    album_dir: std::path::PathBuf,
    cover_bytes: Vec<u8>,
    ffmpeg: bool,
}

const SIDE_LRC: &str =
    "[ar:Side Artist]\n[ti:Side Title]\n[offset:+100]\n[00:01.00]first line\n[00:02.00][00:03.00]second line\n";
const SONG_BYTES: &[u8] = b"0123456789ABCDEFGHIJ";

#[allow(clippy::too_many_lines)]
fn media_state(temp_root: &std::path::Path) -> (Arc<crate::api::model::AppState>, MediaFixture) {
    let lib = temp_root.join("lib");
    let storage = temp_root.join("storage");
    let foreign = temp_root.join("foreign");
    let album_dir = lib.join("Artist").join("Album");
    let cover_path = album_dir.join("cover.png");
    std::fs::create_dir_all(&album_dir).expect("album dir");
    let ffmpeg = ffmpeg_available() && make_cover_png(&cover_path);
    let cover_bytes = if ffmpeg {
        std::fs::read(&cover_path).expect("cover reads")
    } else {
        let fake = b"\x89PNG\r\n\x1a\nfake-cover-bytes".to_vec();
        write_bytes(&cover_path, &fake);
        fake
    };
    let lrc_path = album_dir.join("01 - Song.lrc");
    let side_lrc_path = album_dir.join("03 - Side.lrc");
    write_bytes(&lrc_path, SIDE_LRC.as_bytes());
    write_bytes(&side_lrc_path, SIDE_LRC.as_bytes());
    write_bytes(&album_dir.join("01 - Song.mp3"), SONG_BYTES);
    write_bytes(&album_dir.join("02 - Second.mp3"), b"second-track-bytes");
    write_bytes(&album_dir.join("03 - Side.mp3"), b"side-track-bytes");
    write_bytes(&album_dir.join("Café ♫.mp3"), b"unicode-bytes");
    write_bytes(&lib.join("Béatrice").join("Nuit").join("01 - Café.mp3"), b"cafe-bytes");
    write_bytes(&lib.join("Plain").join("NoCover").join("01 - Quiet.mp3"), b"quiet-bytes");
    write_bytes(&foreign.join("secret.mp3"), b"SECRET-BYTES");
    let foreign_cover = foreign.join("secret-cover.png");
    write_bytes(&foreign_cover, b"\x89PNG\r\n\x1a\nSECRET-COVER");
    let foreign_lrc = foreign.join("secret.lrc");
    write_bytes(&foreign_lrc, b"[00:01.00]secret line\n");

    let path_text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let mut song = fixture_track("", "Song One", "Artist", "Artist", "Album");
    song.track = Some(1);
    song.content_type = "audio/x-fixture-tone".to_string();
    song.cover_path = Some(path_text(&cover_path));
    song.lyrics = Some("embedded line one\nembedded line two".to_string());
    song.lyrics_path = Some(path_text(&lrc_path));
    let mut second = fixture_track("", "Second Song", "Artist", "Artist", "Album");
    second.track = Some(2);
    let mut side = fixture_track("", "Side Song", "Side Artist", "Side Artist", "Album");
    side.track = Some(3);
    side.lyrics_path = Some(path_text(&side_lrc_path));
    let mut unicode = fixture_track("", "Unicode Song", "Artist", "Artist", "Album");
    unicode.track = Some(4);
    let mut cafe = fixture_track("", "Café Song", "Béatrice", "Béatrice", "Nuit");
    cafe.track = Some(1);
    cafe.lyrics = Some("café line".to_string());
    let quiet = fixture_track("", "Quiet Song", "Plain", "Plain", "NoCover");
    let mut foreign_track = fixture_track("", "Foreign Song", "Foreign", "Foreign", "Elsewhere");
    foreign_track.cover_path = Some(path_text(&foreign_cover));
    foreign_track.lyrics_path = Some(path_text(&foreign_lrc));
    let entries = vec![
        fixture_entry(&path_text(&album_dir.join("01 - Song.mp3")), song),
        fixture_entry(&path_text(&album_dir.join("02 - Second.mp3")), second),
        fixture_entry(&path_text(&album_dir.join("03 - Side.mp3")), side),
        fixture_entry(&path_text(&album_dir.join("Café ♫.mp3")), unicode),
        fixture_entry(&path_text(&lib.join("Béatrice/Nuit/01 - Café.mp3")), cafe),
        fixture_entry(&path_text(&lib.join("Plain/NoCover/01 - Quiet.mp3")), quiet),
        fixture_entry(&path_text(&foreign.join("secret.mp3")), foreign_track),
    ];
    // The foreign track sits under its own build root, so the index
    // carries it; the serving config below only allows the lib root.
    let dirs = vec![
        MusicScanDir {
            path: path_text(&lib),
            name: String::new(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        },
        MusicScanDir {
            path: path_text(&foreign),
            name: String::new(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        },
    ];
    let index = MusicIndex::build(&entries, &dirs, "The");

    let state = test_state(true, false);
    {
        let mut config = (*state.app_config.config.load_full()).clone();
        config.library = Some(crate::model::LibraryConfig {
            enabled: true,
            scan_directories: vec![crate::model::LibraryScanDirectory {
                enabled: true,
                path: path_text(&lib),
                content_type: shared::model::LibraryContentType::Music,
                ..Default::default()
            }],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: crate::model::LibraryMetadataConfig {
                read_existing: crate::model::LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: false,
                formats: Vec::new(),
            },
            playlist: crate::model::LibraryPlaylistConfig {
                movie_category: Arc::from(""),
                series_category: Arc::from(""),
                music_category: Arc::from(""),
            },
            thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        });
        config.storage_dir = path_text(&storage);
        state.app_config.config.store(Arc::new(config));
    }
    super::lyrics::store_test_entries(&state, &entries);
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index.clone()));
    write_visible_tracks(&state, &index);
    let media = MediaFixture {
        fixture: Fixture { index: Arc::new(index), _storage_dir: None },
        storage,
        album_dir,
        cover_bytes,
        ffmpeg,
    };
    (state, media)
}

#[tokio::test]
async fn stream_ranges_head_and_errors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let id = media.fixture.track_id("Song One");
    let base = format!("/rest/stream?id={id}&{auth}");

    let (status, headers, body) = call_parts(&state, Method::GET, &base, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("audio/x-fixture-tone"));
    assert_eq!(header_text(&headers, "accept-ranges").as_deref(), Some("bytes"));
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("20"));
    assert_eq!(body, SONG_BYTES);

    let (status, headers, body) = call_parts(&state, Method::GET, &base, &[("range", "bytes=0-9")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_text(&headers, "content-range").as_deref(), Some("bytes 0-9/20"));
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("10"));
    assert_eq!(body, b"0123456789");

    let (status, headers, body) = call_parts(&state, Method::GET, &base, &[("range", "bytes=15-")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_text(&headers, "content-range").as_deref(), Some("bytes 15-19/20"));
    assert_eq!(body, b"FGHIJ");

    let (status, _, _) = call_parts(&state, Method::GET, &base, &[("range", "bytes=20-")]).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);

    let (status, headers, body) = call_parts(&state, Method::HEAD, &base, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("20"));
    assert!(body.is_empty(), "HEAD body must be empty");

    let uri = format!("/rest/stream?id={id}&format=raw&maxBitRate=128&estimateContentLength=true&{auth}");
    let (status, _, body) = call_parts(&state, Method::GET, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, SONG_BYTES);

    let (_, _, body) = call_parts(&state, Method::GET, &format!("/rest/stream?id=tr-nope&f=json&{auth}"), &[]).await;
    assert_eq!(error_code(std::str::from_utf8(&body).expect("utf8")), 70);
    let (_, _, body) = call_parts(&state, Method::GET, &format!("/rest/stream?f=json&{auth}"), &[]).await;
    assert_eq!(error_code(std::str::from_utf8(&body).expect("utf8")), 10);
}

#[tokio::test]
async fn media_successes_carry_private_cache_control() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let id = media.fixture.track_id("Song One");
    let base = format!("/rest/stream?id={id}&{auth}");
    let (status, headers, _) = call_parts(&state, Method::GET, &base, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"), "raw GET");
    let (status, headers, _) = call_parts(&state, Method::HEAD, &base, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"), "raw HEAD");
    let (status, headers, _) = call_parts(&state, Method::GET, &format!("/rest/download?id={id}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"), "download");
    let (status, headers, body) = call_parts(&state, Method::GET, &base, &[("range", "bytes=-5")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"), "raw range");
    assert_eq!(body, b"FGHIJ");
    std::fs::write(media.album_dir.join("01 - Song.mp3"), b"").expect("empty song writes");
    let (status, _, _) = call_parts(&state, Method::GET, &base, &[("range", "bytes=-5")]).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "suffix range on an empty file");
}

#[tokio::test]
async fn transcode_success_carries_private_cache_control() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("lib/Artist/Album")).expect("album dir");
    let Some((state, id)) = transcode_state(temp.path()) else {
        eprintln!("ffmpeg unavailable; transcode cache-control test skipped");
        return;
    };
    let auth = auth_query("alice", "musicpass");
    let uri = format!("/rest/stream?id={id}&format=mp3&maxBitRate=128&{auth}");
    let (status, headers, body) = call_parts(&state, Method::GET, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.is_empty(), "transcoded body must not be empty");
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"), "transcode GET");
    let (status, headers, _) = call_parts(&state, Method::HEAD, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"), "transcode HEAD");
}

#[tokio::test]
async fn cover_art_head_answers_from_metadata_without_rendering() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let album = media.fixture.album_id("Album");
    let (status, headers, body) =
        call_parts(&state, Method::HEAD, &format!("/rest/getCoverArt?id={album}&size=32&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty(), "HEAD body must be empty");
    assert_eq!(header_text(&headers, "content-type"), None, "sized HEAD miss omits the content type");
    assert_eq!(header_text(&headers, "content-length"), None, "sized HEAD miss omits the content length");
    assert_eq!(header_text(&headers, "etag"), None, "sized HEAD miss omits the etag");
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"));
    assert_eq!(cover_cache_names(&media.storage).len(), 0, "HEAD must not render or write the cache");
}

#[tokio::test]
async fn cover_art_over_source_cap_is_not_found() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let cover_path = media.album_dir.join("cover.png");
    let file = std::fs::File::create(&cover_path).expect("oversize cover writes");
    file.set_len(20 * 1024 * 1024 + 1).expect("sparse oversize cover sized");
    drop(file);
    let auth = auth_query("alice", "musicpass");
    let album = media.fixture.album_id("Album");
    let (status, _, body) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={album}&f=json&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(error_code(std::str::from_utf8(&body).expect("utf8")), 70, "oversize source counts as no cover");
}

#[tokio::test]
async fn download_sets_unicode_disposition() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let id = media.fixture.track_id("Unicode Song");
    let (status, headers, body) = call_parts(&state, Method::GET, &format!("/rest/download?id={id}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_text(&headers, "content-disposition").as_deref(),
        Some("attachment; filename=\"Caf_ _.mp3\"; filename*=UTF-8''Caf%C3%A9%20%E2%99%AB.mp3")
    );
    assert_eq!(body, b"unicode-bytes");
}

#[tokio::test]
async fn stream_rejects_path_outside_scan_roots() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let id = media.fixture.track_id("Foreign Song");
    let (status, _, body) = call_parts(&state, Method::GET, &format!("/rest/stream?id={id}&f=json&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let text = std::str::from_utf8(&body).expect("utf8");
    assert_eq!(error_code(text), 70);
    assert!(!text.contains("SECRET"), "foreign file bytes must not be served");
}

/// One linked track: the catalog path inside the library is a link
/// to a file outside the root. The scan-root rule of the fixture
/// decides whether the raw stream and download paths serve it.
fn linked_state(temp_root: &std::path::Path, follow_symlinks: bool) -> (Arc<crate::api::model::AppState>, String) {
    let lib = temp_root.join("lib");
    let storage = temp_root.join("storage");
    let external = temp_root.join("external");
    std::fs::create_dir_all(&lib).expect("lib dir");
    std::fs::create_dir_all(&external).expect("external dir");
    let real = external.join("song.mp3");
    std::fs::write(&real, b"linked-bytes").expect("external song writes");
    let link = lib.join("link.mp3");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, &link).expect("link writes");
    #[cfg(not(unix))]
    let link = real.clone();
    let path_text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let linked = fixture_track("", "Linked Song", "Artist", "Artist", "Album");
    let entries = vec![fixture_entry(&path_text(&link), linked)];
    let dirs = vec![MusicScanDir {
        path: path_text(&lib),
        name: String::new(),
        content_type: shared::model::LibraryContentType::Music,
        recursive: true,
        name_pattern: String::new(),
    }];
    let index = MusicIndex::build(&entries, &dirs, "The");
    let fixture = Fixture { index: Arc::new(index.clone()), _storage_dir: None };
    let id = fixture.track_id("Linked Song");

    let state = test_state(true, false);
    {
        let mut config = (*state.app_config.config.load_full()).clone();
        config.library = Some(crate::model::LibraryConfig {
            enabled: true,
            scan_directories: vec![crate::model::LibraryScanDirectory {
                enabled: true,
                path: path_text(&lib),
                follow_symlinks,
                content_type: shared::model::LibraryContentType::Music,
                ..Default::default()
            }],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: crate::model::LibraryMetadataConfig {
                read_existing: crate::model::LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: false,
                formats: Vec::new(),
            },
            playlist: crate::model::LibraryPlaylistConfig {
                movie_category: Arc::from(""),
                series_category: Arc::from(""),
                music_category: Arc::from(""),
            },
            thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        });
        config.storage_dir = path_text(&storage);
        state.app_config.config.store(Arc::new(config));
    }
    write_visible_tracks(&state, &index);
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index));
    (state, id)
}

/// Track under an enabled follow root, through a disabled nested
/// no-follow root. Both properties ride on the state config only;
/// the index sees the outer root.
#[cfg(unix)]
fn nested_disabled_state(temp_root: &std::path::Path) -> (Arc<crate::api::model::AppState>, String) {
    let lib = temp_root.join("lib");
    let nested = lib.join("nested");
    let storage = temp_root.join("storage");
    let external = temp_root.join("external");
    std::fs::create_dir_all(&nested).expect("lib dir");
    std::fs::create_dir_all(&external).expect("external dir");
    let real = external.join("song.mp3");
    std::fs::write(&real, b"linked-bytes").expect("external song writes");
    let link = nested.join("link.mp3");
    std::os::unix::fs::symlink(&real, &link).expect("link writes");
    let path_text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let linked = fixture_track("", "Linked Song", "Artist", "Artist", "Album");
    let entries = vec![fixture_entry(&path_text(&link), linked)];
    let dirs = vec![MusicScanDir {
        path: path_text(&lib),
        name: String::new(),
        content_type: shared::model::LibraryContentType::Music,
        recursive: true,
        name_pattern: String::new(),
    }];
    let index = MusicIndex::build(&entries, &dirs, "The");
    let fixture = Fixture { index: Arc::new(index.clone()), _storage_dir: None };
    let id = fixture.track_id("Linked Song");

    let state = test_state(true, false);
    {
        let mut config = (*state.app_config.config.load_full()).clone();
        let scan_dir =
            |enabled: bool, path: &std::path::Path, follow_symlinks: bool| crate::model::LibraryScanDirectory {
                enabled,
                path: path_text(path),
                follow_symlinks,
                content_type: shared::model::LibraryContentType::Music,
                ..Default::default()
            };
        config.library = Some(crate::model::LibraryConfig {
            enabled: true,
            scan_directories: vec![scan_dir(true, &lib, true), scan_dir(false, &nested, false)],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: crate::model::LibraryMetadataConfig {
                read_existing: crate::model::LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: false,
                formats: Vec::new(),
            },
            playlist: crate::model::LibraryPlaylistConfig {
                movie_category: Arc::from(""),
                series_category: Arc::from(""),
                music_category: Arc::from(""),
            },
            thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        });
        config.storage_dir = path_text(&storage);
        state.app_config.config.store(Arc::new(config));
    }
    write_visible_tracks(&state, &index);
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index));
    (state, id)
}

#[cfg(unix)]
#[tokio::test]
async fn stream_head_and_raw_agree_on_a_disabled_nested_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, id) = nested_disabled_state(temp.path());
    let auth = auth_query("alice", "musicpass");

    let (status, headers, body) = call_parts(&state, Method::HEAD, &format!("/rest/stream?id={id}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK, "HEAD accepts the track under the enabled follow root");
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("12"));
    assert!(body.is_empty(), "HEAD body must be empty");

    let (status, _, body) = call_parts(&state, Method::GET, &format!("/rest/stream?id={id}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK, "raw stream agrees with HEAD on the root set");
    assert_eq!(body, b"linked-bytes");

    let (status, _, body) = call_parts(&state, Method::GET, &format!("/rest/download?id={id}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK, "download agrees with HEAD on the root set");
    assert_eq!(body, b"linked-bytes");
}

#[cfg(unix)]
#[tokio::test]
async fn stream_and_download_follow_a_link_under_a_follow_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, id) = linked_state(temp.path(), true);
    let auth = auth_query("alice", "musicpass");

    let (status, _, body) = call_parts(&state, Method::GET, &format!("/rest/stream?id={id}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK, "stream follows the link under a follow root");
    assert_eq!(body, b"linked-bytes");

    let (status, _, body) = call_parts(&state, Method::GET, &format!("/rest/download?id={id}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK, "download follows the link under a follow root");
    assert_eq!(body, b"linked-bytes");
}

#[cfg(unix)]
#[tokio::test]
async fn stream_rejects_a_link_escaping_a_no_follow_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, id) = linked_state(temp.path(), false);
    let auth = auth_query("alice", "musicpass");

    let (status, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={id}&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK, "the linked track is visible before the stream rejection");
    assert_eq!(status_field(&body), "ok");
    assert_eq!(payload_of(&body)["song"]["id"], json!(id), "getSong returns the linked track id");

    let (status, _, body) = call_parts(&state, Method::GET, &format!("/rest/stream?id={id}&f=json&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let text = std::str::from_utf8(&body).expect("utf8");
    assert_eq!(error_code(text), 70, "a link out of a no-follow root counts as not found");
    assert!(!text.contains("linked-bytes"), "the escaped file must not be served");
}

#[tokio::test]
async fn cover_and_lyrics_outside_roots_are_not_read() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let foreign = media.fixture.track_id("Foreign Song");

    let (status, _, body) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={foreign}&f=json&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let text = std::str::from_utf8(&body).expect("utf8");
    assert_eq!(error_code(text), 70);
    assert!(!text.contains("SECRET"), "foreign cover bytes must not be served");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyricsBySongId?f=json&id={foreign}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["lyricsList"], json!({"structuredLyrics": []}));
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyrics?f=json&artist=foreign&title=foreign%20song&{auth}"), None)
            .await;
    assert_eq!(payload_of(&body)["lyrics"], json!({}));
}

fn make_sine_flac(path: &std::path::Path) -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=1", "-c:a", "flac"])
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
        && path.exists()
}

/// One-track library with a real one-second sine FLAC, so ffmpeg can
/// transcode it. The track metadata claims a long duration and a
/// high bit rate; only the estimate header reads those numbers.
fn transcode_state(temp_root: &std::path::Path) -> Option<(Arc<crate::api::model::AppState>, String)> {
    if !ffmpeg_available() {
        return None;
    }
    let lib = temp_root.join("lib");
    let storage = temp_root.join("storage");
    let flac_path = lib.join("Artist").join("Album").join("01 - Sine.flac");
    if !make_sine_flac(&flac_path) {
        return None;
    }
    let path_text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let mut sine = fixture_track("", "Sine Song", "Artist", "Artist", "Album");
    sine.suffix = "flac".to_string();
    sine.content_type = "audio/flac".to_string();
    sine.track = Some(1);
    sine.duration_secs = Some(200);
    sine.bit_rate_kbps = Some(900);
    let entries = vec![fixture_entry(&path_text(&flac_path), sine)];
    let dirs = vec![MusicScanDir {
        path: path_text(&lib),
        name: String::new(),
        content_type: shared::model::LibraryContentType::Music,
        recursive: true,
        name_pattern: String::new(),
    }];
    let index = MusicIndex::build(&entries, &dirs, "The");
    let fixture = Fixture { index: Arc::new(index.clone()), _storage_dir: None };
    let id = fixture.track_id("Sine Song");

    let state = test_state(true, false);
    {
        let mut config = (*state.app_config.config.load_full()).clone();
        config.library = Some(crate::model::LibraryConfig {
            enabled: true,
            scan_directories: vec![crate::model::LibraryScanDirectory {
                enabled: true,
                path: path_text(&lib),
                content_type: shared::model::LibraryContentType::Music,
                ..Default::default()
            }],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: crate::model::LibraryMetadataConfig {
                read_existing: crate::model::LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: false,
                formats: Vec::new(),
            },
            playlist: crate::model::LibraryPlaylistConfig {
                movie_category: Arc::from(""),
                series_category: Arc::from(""),
                music_category: Arc::from(""),
            },
            thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        });
        config.storage_dir = path_text(&storage);
        state.app_config.config.store(Arc::new(config));
    }
    write_visible_tracks(&state, &index);
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index));
    Some((state, id))
}

fn is_mp3_body(body: &[u8]) -> bool {
    body.starts_with(b"ID3") || (body.len() >= 2 && body[0] == 0xFF && body[1] & 0xE0 == 0xE0)
}

#[tokio::test]
async fn transcode_mp3_stream_estimate_range_and_download() {
    let temp = tempfile::tempdir().expect("tempdir");
    let Some((state, id)) = transcode_state(temp.path()) else {
        eprintln!("ffmpeg unavailable; transcode test skipped");
        return;
    };
    let auth = auth_query("alice", "musicpass");
    let uri = format!("/rest/stream?id={id}&format=mp3&maxBitRate=128&{auth}");

    let (status, headers, body) = call_parts(&state, Method::GET, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("audio/mpeg"));
    assert_eq!(header_text(&headers, "accept-ranges").as_deref(), Some("none"));
    assert!(header_text(&headers, "content-length").is_none(), "chunked without the estimate flag");
    assert!(!body.is_empty(), "transcoded body must not be empty");
    assert!(is_mp3_body(&body), "body starts with an MP3 header: {:02x?}", &body[..body.len().min(4)]);

    let (status, _, range_body) = call_parts(&state, Method::GET, &uri, &[("range", "bytes=0-9")]).await;
    assert_eq!(status, StatusCode::OK, "Range is ignored on a transcode");
    assert!(range_body.len() > 10, "full body streams despite the Range header");
    assert!(is_mp3_body(&range_body));

    let est_uri = format!("/rest/stream?id={id}&format=mp3&maxBitRate=128&estimateContentLength=true&{auth}");
    let (status, headers, _) = call_parts(&state, Method::GET, &est_uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("3200000"));

    let flac_bytes = std::fs::read(temp.path().join("lib/Artist/Album/01 - Sine.flac")).expect("fixture flac reads");
    let (status, headers, dl_body) =
        call_parts(&state, Method::GET, &format!("/rest/download?id={id}&format=mp3&maxBitRate=128&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("audio/flac"));
    assert_eq!(dl_body, flac_bytes, "download never transcodes");
}

#[tokio::test(start_paused = true)]
async fn transcode_semaphore_busy_then_release_on_drop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let Some((state, id)) = transcode_state(temp.path()) else {
        eprintln!("ffmpeg unavailable; transcode semaphore test skipped");
        return;
    };
    {
        let mut config = (*state.app_config.config.load_full()).clone();
        if let Some(subsonic) = config.subsonic.as_mut() {
            subsonic.max_transcodes = 1;
        }
        state.app_config.config.store(Arc::new(config));
    }
    let auth = auth_query("alice", "musicpass");
    let uri = format!("/rest/stream?id={id}&format=mp3&maxBitRate=128&{auth}");

    let request = Request::builder().method(Method::GET).uri(&uri).body(Body::empty()).expect("request builds");
    let first = router(&state).oneshot(request).await.expect("router answers");
    assert_eq!(first.status(), StatusCode::OK);

    let second_state = Arc::clone(&state);
    let second_uri = uri.clone();
    let second = tokio::spawn(async move { call_parts(&second_state, Method::GET, &second_uri, &[]).await });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    let (status, headers, body) = second.await.expect("second request finishes");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(header_text(&headers, "retry-after").as_deref(), Some("5"));
    assert!(body.is_empty(), "busy answer carries no audio");

    drop(first);
    let (status, headers, body) = call_parts(&state, Method::GET, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("audio/mpeg"));
    assert!(!body.is_empty(), "permit freed by the drop admits a new transcode");
    assert!(is_mp3_body(&body));
}

#[tokio::test]
async fn cover_art_unscaled_for_every_id_kind_and_etag() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let album = media.fixture.album_id("Album");
    let artist = media.fixture.artist_id("Artist");
    let track = media.fixture.track_id("Song One");
    let dir = media.fixture.dir_id(&media.album_dir.to_string_lossy());
    let mut etag = String::new();
    for id in [&album, &artist, &track, &dir] {
        let (status, headers, body) =
            call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={id}&{auth}"), &[]).await;
        assert_eq!(status, StatusCode::OK, "id {id}");
        assert_eq!(body, media.cover_bytes, "id {id}");
        assert_eq!(header_text(&headers, "content-type").as_deref(), Some("image/png"), "id {id}");
        assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"), "id {id}");
        let current = header_text(&headers, "etag").expect("etag present");
        if etag.is_empty() {
            etag = current;
        }
    }
    let (status, headers, body) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={album}&{auth}"), &[("if-none-match", &etag)])
            .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(header_text(&headers, "etag").as_deref(), Some(etag.as_str()));
    assert!(body.is_empty(), "304 answers carry no body");

    let no_cover = media.fixture.album_id("NoCover");
    let (_, _, body) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={no_cover}&f=json&{auth}"), &[]).await;
    assert_eq!(error_code(std::str::from_utf8(&body).expect("utf8")), 70);
    let (_, _, body) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id=al-nope&f=json&{auth}"), &[]).await;
    assert_eq!(error_code(std::str::from_utf8(&body).expect("utf8")), 70);
    let (_, _, body) = call_parts(&state, Method::GET, &format!("/rest/getCoverArt?f=json&{auth}"), &[]).await;
    assert_eq!(error_code(std::str::from_utf8(&body).expect("utf8")), 10);
}

fn cover_cache_dir(storage: &std::path::Path) -> std::path::PathBuf {
    storage.join("metadata").join("library").join("covers")
}

fn cover_cache_names(storage: &std::path::Path) -> Vec<String> {
    let dir = cover_cache_dir(storage);
    let mut names: Vec<String> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| std::path::Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("jpg")))
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

#[tokio::test]
async fn cover_art_scaled_writes_cache_and_clamps_size() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    if !media.ffmpeg {
        eprintln!("ffmpeg unavailable; scaled cover art test skipped");
        return;
    }
    let auth = auth_query("alice", "musicpass");
    let album = media.fixture.album_id("Album");
    let (status, headers, body) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={album}&size=32&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("image/jpeg"));
    assert!(body.starts_with(&[0xff, 0xd8, 0xff]), "scaled cover is a JPEG");
    let etag = header_text(&headers, "etag").expect("etag present");
    let names = cover_cache_names(&media.storage);
    assert_eq!(names.len(), 1, "one cache file after the render: {names:?}");
    assert!(names[0].ends_with("-32.jpg"), "cache name carries the size: {}", names[0]);
    let cached = std::fs::read(cover_cache_dir(&media.storage).join(&names[0])).expect("cache reads");
    assert_eq!(cached, body);

    let (status, _, again) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={album}&size=32&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again, body);
    assert_eq!(cover_cache_names(&media.storage).len(), 1);

    let (status, _, _) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={album}&size=99999&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) =
        call_parts(&state, Method::GET, &format!("/rest/getCoverArt?id={album}&size=1&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let names = cover_cache_names(&media.storage);
    assert!(names.iter().any(|name| name.ends_with("-2048.jpg")), "clamped high: {names:?}");
    assert!(names.iter().any(|name| name.ends_with("-16.jpg")), "clamped low: {names:?}");

    let (status, _, body) = call_parts(
        &state,
        Method::GET,
        &format!("/rest/getCoverArt?id={album}&size=32&{auth}"),
        &[("if-none-match", &etag)],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty(), "304 answers carry no body");
}

#[tokio::test]
async fn lyrics_plain_and_structured_are_exact() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let song = media.fixture.track_id("Song One");
    let side = media.fixture.track_id("Side Song");
    let second = media.fixture.track_id("Second Song");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyrics?f=json&artist=artist&title=song%20one&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["lyrics"],
        json!({"artist": "Artist", "title": "Song One", "value": "embedded line one\nembedded line two"})
    );
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyrics?f=json&artist=beatrice&title=cafe%20song&{auth}"), None)
            .await;
    assert_eq!(payload_of(&body)["lyrics"], json!({"artist": "Béatrice", "title": "Café Song", "value": "café line"}));
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/getLyrics?f=json&artist=side%20artist&title=side%20song&{auth}"),
        None,
    )
    .await;
    assert_eq!(
        payload_of(&body)["lyrics"],
        json!({"artist": "Side Artist", "title": "Side Song", "value": "first line\nsecond line"})
    );
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyrics?f=json&artist=nobody&title=nothing&{auth}"), None).await;
    assert_eq!(payload_of(&body)["lyrics"], json!({}));

    let synced = json!({
        "displayArtist": "Side Artist",
        "displayTitle": "Side Title",
        "lang": "xxx",
        "offset": 100,
        "synced": true,
        "line": [
            {"start": 1000, "value": "first line"},
            {"start": 2000, "value": "second line"},
            {"start": 3000, "value": "second line"}
        ]
    });
    let (_, body) = call(&state, Method::GET, &format!("/rest/getLyricsBySongId?f=json&id={song}&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["lyricsList"],
        json!({"structuredLyrics": [
            synced.clone(),
            {
                "displayArtist": "Artist",
                "displayTitle": "Song One",
                "lang": "xxx",
                "offset": 0,
                "synced": false,
                "line": [{"value": "embedded line one"}, {"value": "embedded line two"}]
            }
        ]})
    );
    let (_, body) = call(&state, Method::GET, &format!("/rest/getLyricsBySongId?f=json&id={side}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["lyricsList"], json!({"structuredLyrics": [synced]}));
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyricsBySongId?f=json&id={second}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["lyricsList"], json!({"structuredLyrics": []}));
    let (_, body) = call(&state, Method::GET, &format!("/rest/getLyricsBySongId?f=json&id=tr-nope&{auth}"), None).await;
    assert_eq!(error_code(&body), 70);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getLyricsBySongId?f=json&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);
}

#[tokio::test]
async fn indexes_and_artists_report_the_index_snapshot_articles() {
    let entries =
        vec![fixture_entry("/lib/El Echo/Alba/01 - Uno.mp3", fixture_track("", "Uno", "El Echo", "El Echo", "Alba"))];
    let dirs = vec![MusicScanDir {
        path: "/lib".to_string(),
        name: String::new(),
        content_type: shared::model::LibraryContentType::Music,
        recursive: true,
        name_pattern: String::new(),
    }];
    let (state, _fixture) = state_with_index(MusicIndex::build(&entries, &dirs, "El"));
    let auth = auth_query("alice", "musicpass");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getIndexes?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["indexes"]["ignoredArticles"], "El", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtists?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["artists"]["ignoredArticles"], "El", "{body}");
}

fn state_with_index(index: MusicIndex) -> (Arc<crate::api::model::AppState>, Fixture) {
    let dir = tempfile::TempDir::new().expect("fixture temp dir");
    let state = test_state_with_storage(true, false, Some(dir.path()));
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index.clone()));
    write_visible_tracks(&state, &index);
    (state, Fixture { index: Arc::new(index), _storage_dir: Some(dir) })
}

#[tokio::test]
async fn search_folder_filter_pages_without_shrinking() {
    let entries = vec![
        fixture_entry("/one/a/01.mp3", fixture_track("", "Alpha One", "Band One", "Band One", "First")),
        fixture_entry("/two/a/01.mp3", fixture_track("", "Alpha Two", "Band Two", "Band Two", "Second")),
        fixture_entry("/one/a/02.mp3", fixture_track("", "Alpha Three", "Band Three", "Band Three", "Third")),
        fixture_entry("/two/a/02.mp3", fixture_track("", "Alpha Four", "Band Four", "Band Four", "Fourth")),
        fixture_entry("/one/a/03.mp3", fixture_track("", "Alpha Five", "Band Five", "Band Five", "Fifth")),
    ];
    let dirs = vec![
        MusicScanDir {
            path: "/one".to_string(),
            name: String::new(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        },
        MusicScanDir {
            path: "/two".to_string(),
            name: String::new(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        },
    ];
    let (state, fixture) = state_with_index(MusicIndex::build(&entries, &dirs, "The"));
    let auth = auth_query("alice", "musicpass");

    let page = |offset: usize| {
        format!("/rest/search3?f=json&query=alpha&songCount=2&songOffset={offset}&musicFolderId=1&{auth}")
    };
    let (_, body) = call(&state, Method::GET, &page(0), None).await;
    assert_eq!(
        search_ids(&body, "searchResult3", "song"),
        vec![fixture.track_id("Alpha Five"), fixture.track_id("Alpha One")]
    );
    let (_, body) = call(&state, Method::GET, &page(2), None).await;
    assert_eq!(search_ids(&body, "searchResult3", "song"), vec![fixture.track_id("Alpha Three")]);

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/search3?f=json&query=alpha&musicFolderId=99&{auth}"), None).await;
    assert_eq!(error_code(&body), 70);
}

#[tokio::test]
async fn disc_titles_carry_their_disc_numbers() {
    let mut one = fixture_track("", "One", "Artist", "Artist", "Discs");
    one.track = Some(1);
    one.disc = Some(1);
    one.disc_subtitle = Some("Part One".to_string());
    let mut two = fixture_track("", "Two", "Artist", "Artist", "Discs");
    two.track = Some(2);
    two.disc = Some(3);
    two.disc_subtitle = Some("Part Two".to_string());
    let entries = vec![fixture_entry("/lib/a/01.mp3", one), fixture_entry("/lib/a/02.mp3", two)];
    let dirs = vec![MusicScanDir {
        path: "/lib".to_string(),
        name: String::new(),
        content_type: shared::model::LibraryContentType::Music,
        recursive: true,
        name_pattern: String::new(),
    }];
    let (state, fixture) = state_with_index(MusicIndex::build(&entries, &dirs, "The"));
    let auth = auth_query("alice", "musicpass");
    let album = fixture.album_id("Discs");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbum?f=json&id={album}&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["album"]["discTitles"],
        json!([{"disc": 1, "title": "Part One"}, {"disc": 3, "title": "Part Two"}])
    );
}

fn ids_at(value: &Value) -> Vec<String> {
    value.as_array().map_or_else(Vec::new, |items| {
        items.iter().filter_map(|item| item["id"].as_str().map(str::to_string)).collect()
    })
}

#[tokio::test]
async fn playlist_lifecycle_owner_and_public_rules() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let bob = auth_query("bob", "bobpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let cafe = fixture.track_id("Café Song");
    let zoo = fixture.track_id("Zoo Song");

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&name=Mix&songId={alpha}&songId={beta}&{auth}"),
        None,
    )
    .await;
    let created = payload_of(&body)["playlist"].clone();
    let playlist_id = created["id"].as_str().expect("playlist id").to_string();
    assert!(playlist_id.starts_with("pl-"), "{created}");
    assert_eq!(created["name"], "Mix");
    assert_eq!(created["owner"], "alice");
    assert_eq!(created["public"], false);
    assert_eq!(created["songCount"], 2);
    assert_eq!(ids_at(&created["entry"]), vec![alpha.clone(), beta.clone()]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    assert_eq!(ids_at(&payload_of(&body)["playlist"]["entry"]), vec![alpha.clone(), beta.clone()]);

    // Replace the entries through createPlaylist with the playlist id.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&playlistId={playlist_id}&songId={zoo}&{auth}"),
        None,
    )
    .await;
    assert_eq!(ids_at(&payload_of(&body)["playlist"]["entry"]), vec![zoo.clone()]);

    // Restore two entries, then update: remove index 0 and append one.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&playlistId={playlist_id}&songId={alpha}&songId={beta}&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!(
            "/rest/updatePlaylist?f=json&playlistId={playlist_id}&name=Renamed&comment=hi&public=true&songIndexToRemove=0&songIdToAdd={cafe}&{auth}"
        ),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    let playlist = payload_of(&body)["playlist"].clone();
    assert_eq!(playlist["name"], "Renamed");
    assert_eq!(playlist["comment"], "hi");
    assert_eq!(playlist["public"], true);
    assert_eq!(ids_at(&playlist["entry"]), vec![beta.clone(), cafe.clone()]);

    // Bob sees and reads the public playlist but cannot change it.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{bob}"), None).await;
    assert_eq!(ids_at(&payload_of(&body)["playlists"]["playlist"]), vec![playlist_id.clone()]);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{bob}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/updatePlaylist?f=json&playlistId={playlist_id}&name=Nope&{bob}"),
        None,
    )
    .await;
    assert_eq!(error_code(&body), 50);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/deletePlaylist?f=json&id={playlist_id}&{bob}"), None).await;
    assert_eq!(error_code(&body), 50);

    // Alice asks for another user list; that needs the admin role.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&username=bob&{auth}"), None).await;
    assert_eq!(error_code(&body), 50);

    // Private again: bob loses read access.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/updatePlaylist?f=json&playlistId={playlist_id}&public=false&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{bob}"), None).await;
    assert_eq!(error_code(&body), 70);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{bob}"), None).await;
    assert_eq!(payload_of(&body)["playlists"], json!({}));

    // Missing name on create is 10; the owner deletes at the end.
    let (_, body) = call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/deletePlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    assert_eq!(error_code(&body), 70);
}

#[tokio::test]
async fn playlist_entries_with_missing_tracks_are_skipped_on_read() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&name=Mix&songId={alpha}&{auth}"), None).await;
    let playlist_id = payload_of(&body)["playlist"]["id"].as_str().expect("playlist id").to_string();
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.playlists[0].entries.insert(0, "bogus-track".to_string());
            Ok(())
        })
        .await
        .expect("direct entry insert");
    let all_ids: Vec<String> = fixture.index.tracks().iter().map(|track| track.id.to_string()).collect();
    let view = crate::api::model::MusicView::build(
        Arc::clone(&fixture.index),
        Arc::new(crate::api::model::TargetMusicSet::new(all_ids)),
    );
    assert_eq!(super::user::visible_entry_ids(&view, &["bogus-track".to_string(), alpha.clone()]), vec![alpha.clone()]);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    let playlist = payload_of(&body)["playlist"].clone();
    assert_eq!(playlist["songCount"], 1);
    assert_eq!(ids_at(&playlist["entry"]), vec![alpha]);
    // The stored entries keep the missing id.
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.playlists[0].entries.len(), 2);
}

#[tokio::test]
async fn star_rating_and_starred_lists() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let hits = fixture.album_id("Hits");
    let artist_a = fixture.artist_id("Artist A");

    let (_, body) = call(&state, Method::GET, &format!("/rest/star?f=json&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/star?f=json&id={alpha}&albumId={hits}&artistId={artist_a}&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    let starred = payload_of(&body)["starred2"].clone();
    assert_eq!(ids_at(&starred["song"]), vec![alpha.clone()]);
    assert_eq!(ids_at(&starred["album"]), vec![hits.clone()]);
    assert_eq!(ids_at(&starred["artist"]), vec![artist_a.clone()]);
    assert!(starred["song"][0]["starred"].as_str().is_some_and(|value| value.ends_with('Z')));

    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred?f=json&{auth}"), None).await;
    let folder = payload_of(&body)["starred"].clone();
    assert_eq!(ids_at(&folder["album"]), vec![hits.clone()]);
    assert_eq!(folder["album"][0]["isDir"], true);
    assert_eq!(ids_at(&folder["artist"]), vec![artist_a.clone()]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert!(payload_of(&body)["song"]["starred"].as_str().is_some());

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=3&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["song"]["userRating"], 3);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=7&{auth}"), None).await;
    assert_eq!(error_code(&body), 0);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=abc&{auth}"), None).await;
    assert_eq!(error_code(&body), 0);
    let (_, body) = call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=0&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["status"], "ok");
    let song = payload_of(&body)["song"].clone();
    assert!(song.is_object(), "{song}");
    assert!(song.get("userRating").is_none(), "{song}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/setRating?f=json&id={hits}&rating=5&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=highest&{auth}"), None).await;
    assert_eq!(album_ids_of(&body, "albumList2"), vec![hits.clone()]);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=starred&{auth}"), None).await;
    assert_eq!(album_ids_of(&body, "albumList2"), vec![hits.clone()]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/unstar?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    assert!(payload_of(&body)["starred2"].get("song").is_none());
}

struct RecordedScrobbles {
    events: Arc<std::sync::Mutex<Vec<crate::api::model::ScrobbleEvent>>>,
}

impl crate::api::model::ScrobbleHook for RecordedScrobbles {
    fn on_scrobble(&self, event: &crate::api::model::ScrobbleEvent) {
        self.events.lock().expect("hook lock").push(event.clone());
    }
}

#[tokio::test]
async fn scrobble_now_playing_counts_and_hook() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let hits = fixture.album_id("Hits");
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.subsonic_users.set_scrobble_hook(Some(Arc::new(RecordedScrobbles { events: Arc::clone(&events) })));

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/scrobble?f=json&id={alpha}&submission=false&c=PhoneApp&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    let entry = payload_of(&body)["nowPlaying"]["entry"][0].clone();
    assert_eq!(entry["id"], alpha);
    assert_eq!(entry["username"], "alice");
    assert_eq!(entry["minutesAgo"], 0);
    assert_eq!(entry["playerId"], 0);
    assert_eq!(entry["playerName"], "PhoneApp");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert!(payload_of(&body)["song"].get("playCount").is_none(), "now playing must not count");

    let (_, body) = call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    let song = payload_of(&body)["song"].clone();
    assert_eq!(song["playCount"], 1);
    assert!(song["played"].as_str().is_some());
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=frequent&{auth}"), None).await;
    assert_eq!(album_ids_of(&body, "albumList2"), vec![hits.clone()]);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=recent&{auth}"), None).await;
    assert_eq!(album_ids_of(&body, "albumList2"), vec![hits.clone()]);

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={alpha}&time=1000&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["song"]["playCount"], 2);

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={alpha}&id={beta}&time=1&{auth}"), None).await;
    assert_eq!(error_code(&body), 0);
    let (_, body) = call(&state, Method::GET, &format!("/rest/scrobble?f=json&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);

    let recorded = events.lock().expect("hook lock").clone();
    assert_eq!(recorded.len(), 3);
    assert!(!recorded[0].submission);
    assert_eq!(recorded[0].track_id, alpha);
    assert_eq!(recorded[0].username, "alice");
    assert!(recorded[0].played_at_ms > 0);
    assert!(recorded[1].submission);
    assert_eq!(recorded[2].played_at_ms, 1000);
}

#[tokio::test]
async fn scrobble_batch_over_the_limit_is_rejected_before_counting() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let batch = |count: usize| (0..count).map(|_| format!("id={alpha}")).collect::<Vec<_>>().join("&");

    let (_, body) = call(&state, Method::GET, &format!("/rest/scrobble?f=json&{}&{auth}", batch(500)), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.recent_plays.len(), 500);
    assert_eq!(data.plays.get(&alpha).map(|stat| stat.count), Some(500));

    let (_, body) = call(&state, Method::GET, &format!("/rest/scrobble?f=json&{}&{auth}", batch(501)), None).await;
    assert_eq!(error_code(&body), 0, "{body}");
    assert_eq!(payload_of(&body)["error"]["message"], "scrobble batch limit of 500 entries exceeded", "{body}");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.recent_plays.len(), 500, "the rejected batch stored nothing");
    assert_eq!(data.plays.get(&alpha).map(|stat| stat.count), Some(500));
}

#[tokio::test]
async fn rest_scrobble_playback_id_never_answers_the_web_receipt() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    // A live Web attempt of the same track exists, as a Web
    // now-playing report would have registered it.
    let registered =
        state.subsonic_users.register_web_playback("music:alice-id", &alpha, Some("pb-rest"), Some(100), 1_000_000);
    assert_eq!(registered, "pb-rest");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/scrobble?f=json&id={alpha}&time=1000&playback_id=pb-rest&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    assert!(
        !state
            .subsonic_users
            .has_recorded_web_playback(
                "music:alice-id",
                state.subsonic_users.epoch("music:alice-id"),
                &alpha,
                "pb-rest",
            )
            .await
            .expect("web receipt lookup"),
        "the REST recorded play does not satisfy the Web receipt"
    );
    let snapshot = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(snapshot.plays.get(&alpha).map_or(0, |stat| stat.count), 1, "the REST report still counts its play");
    assert_eq!(snapshot.recent_playback_ids, vec!["pb-rest".to_string()]);
    assert_eq!(snapshot.recent_playback_from_web, vec![false], "the stored source marks the REST play");
}

#[tokio::test]
async fn now_playing_rows_land_before_the_connection_load_in_report_order() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.subsonic_users.set_scrobble_hook(Some(Arc::new(RecordedScrobbles { events: Arc::clone(&events) })));
    let hold = state.subsonic_users.arm_test_hold("music:alice-id", crate::api::model::TestGatePoint::Load);

    let first_state = Arc::clone(&state);
    let first_alpha = alpha.clone();
    let first_auth = auth.clone();
    let first = tokio::spawn(async move {
        call(
            &first_state,
            Method::GET,
            &format!("/rest/scrobble?f=json&id={first_alpha}&submission=false&c=PhoneA&{first_auth}"),
            None,
        )
        .await
    });
    for _ in 0..1000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the first report reached the connection load");
    let second_state = Arc::clone(&state);
    let second_beta = beta.clone();
    let second_auth = auth.clone();
    let second = tokio::spawn(async move {
        call(
            &second_state,
            Method::GET,
            &format!("/rest/scrobble?f=json&id={second_beta}&submission=false&c=PhoneB&{second_auth}"),
            None,
        )
        .await
    });
    for _ in 0..1000 {
        if hold.entered_count() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 2, "the second report reached the connection load");

    // Both reports parked on the load, yet their rows already
    // landed in arrival order.
    let rows: Vec<String> =
        state.subsonic_users.now_playing_entries().iter().map(|entry| entry.track_id.clone()).collect();
    assert_eq!(rows, vec![alpha.clone(), beta.clone()], "rows landed before the load await, in order");

    hold.release();
    let (first_status, first_body) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
        .await
        .expect("first report finishes")
        .expect("first task");
    assert_eq!(first_status, StatusCode::OK, "{first_body}");
    let (second_status, second_body) = tokio::time::timeout(std::time::Duration::from_secs(10), second)
        .await
        .expect("second report finishes")
        .expect("second task");
    assert_eq!(second_status, StatusCode::OK, "{second_body}");

    let recorded = events.lock().expect("hook lock").clone();
    assert_eq!(recorded.len(), 2, "both reports fire after the load");
    assert!(recorded.iter().all(|event| !event.submission));
    let mut fired: Vec<String> = recorded.iter().map(|event| event.track_id.clone()).collect();
    fired.sort();
    let mut expected = vec![alpha, beta];
    expected.sort();
    assert_eq!(fired, expected);
}

#[tokio::test]
async fn now_playing_same_client_report_superseded_during_cold_load_never_forwards() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.subsonic_users.set_scrobble_hook(Some(Arc::new(RecordedScrobbles { events: Arc::clone(&events) })));
    let hold = state.subsonic_users.arm_test_hold("music:alice-id", crate::api::model::TestGatePoint::Load);

    let first_state = Arc::clone(&state);
    let first_alpha = alpha.clone();
    let first_auth = auth.clone();
    let first = tokio::spawn(async move {
        call(
            &first_state,
            Method::GET,
            &format!("/rest/scrobble?f=json&id={first_alpha}&submission=false&c=PhoneApp&{first_auth}"),
            None,
        )
        .await
    });
    for _ in 0..1000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the first report reached the connection load");
    let second_state = Arc::clone(&state);
    let second_beta = beta.clone();
    let second_auth = auth.clone();
    let second = tokio::spawn(async move {
        call(
            &second_state,
            Method::GET,
            &format!("/rest/scrobble?f=json&id={second_beta}&submission=false&c=PhoneApp&{second_auth}"),
            None,
        )
        .await
    });
    for _ in 0..1000 {
        if hold.entered_count() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 2, "the second report reached the connection load");
    let rows: Vec<String> =
        state.subsonic_users.now_playing_entries().iter().map(|entry| entry.track_id.clone()).collect();
    assert_eq!(rows, vec![beta.clone()], "the second report replaced the row for this client");

    hold.release();
    let (first_status, first_body) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
        .await
        .expect("first report finishes")
        .expect("first task");
    assert_eq!(first_status, StatusCode::OK, "{first_body}");
    let (second_status, second_body) = tokio::time::timeout(std::time::Duration::from_secs(10), second)
        .await
        .expect("second report finishes")
        .expect("second task");
    assert_eq!(second_status, StatusCode::OK, "{second_body}");

    let recorded = events.lock().expect("hook lock").clone();
    assert_eq!(recorded.len(), 1, "only the current report forwards: {recorded:?}");
    assert!(!recorded[0].submission);
    assert_eq!(recorded[0].track_id, beta, "the provider keeps the newer report, not the parked one");
}

#[tokio::test]
async fn scrobble_submission_appends_recent_plays_and_now_playing_does_not() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/scrobble?f=json&id={alpha}&submission=false&c=PhoneApp&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert!(data.recent_plays.is_empty(), "now playing must not append: {:?}", data.recent_plays);

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={alpha}&time=1000&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.recent_plays, vec![(alpha.clone(), 1000)]);
    assert_eq!(data.plays.get(&alpha).map(|stat| stat.count), Some(1));

    let (_, body) = call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={beta}&time=2000&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.recent_plays, vec![(alpha, 1000), (beta, 2000)]);
}

#[tokio::test]
async fn scrobble_keeps_the_epoch_captured_at_authentication() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.subsonic_users.set_scrobble_hook(Some(Arc::new(RecordedScrobbles { events: Arc::clone(&events) })));
    let config = state.app_config.config.load().subsonic.clone().expect("subsonic config");
    let query = format!("u=alice&t={}&s={SALT}&v=1.16.1&c=tester&id={alpha}", token("musicpass", SALT));
    let params = super::params::SubsonicParams::from_query_and_body(Some(&query), None);
    let auth_user = super::auth::authenticate(
        &state,
        &params,
        &crate::auth::Fingerprint::new(
            "127.0.0.1|test".to_string(),
            "127.0.0.1".to_string(),
            "127.0.0.1:0".parse().unwrap(),
        ),
        &config,
        super::auth::AuthKind::Authenticated,
    )
    .expect("alice authenticates");
    let epoch_at_auth = state.subsonic_users.epoch("music:alice-id");
    recreate_alice(&state);
    let addr: std::net::SocketAddr = "127.0.0.1:12345".parse().expect("socket addr");
    let make_request = |params: super::params::SubsonicParams| {
        let index = state.music_index.load();
        let view = crate::api::model::MusicView::build(
            Arc::clone(&index),
            Arc::new(crate::api::model::TargetMusicSet::new([alpha.clone()])),
        );
        super::SubsonicRequest {
            index,
            view,
            state: Arc::clone(&state),
            params,
            web_adapter: false,
            user: Some(auth_user.clone()),
            headers: HeaderMap::new(),
            fingerprint: crate::auth::Fingerprint::from_headers_and_addr(&HeaderMap::new(), addr),
            method: Method::GET,
        }
    };

    // A submission authenticated before the recreation must not count
    // a play on the recreated user.
    let submitted = super::user::scrobble(make_request(params)).await;
    assert!(submitted.is_err(), "stale submission must fail: {submitted:?}");
    assert_eq!(events.lock().expect("hook lock").len(), 0, "stale submission must not fire the hook");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert!(payload_of(&body)["song"].get("playCount").is_none(), "recreated user must not gain the play: {body}");

    // A now playing update from before the recreation must not show
    // for the recreated user, and its event keeps the old epoch.
    let now_query = format!("{query}&submission=false&c=PhoneApp");
    let now_params = super::params::SubsonicParams::from_query_and_body(Some(&now_query), None);
    let now_playing = super::user::scrobble(make_request(now_params)).await;
    assert!(now_playing.is_ok(), "now playing call answers ok: {now_playing:?}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    assert!(payload_of(&body)["nowPlaying"].get("entry").is_none(), "stale entry must not show: {body}");
    let recorded = events.lock().expect("hook lock").clone();
    assert_eq!(recorded.len(), 1);
    assert!(!recorded[0].submission);
    assert_eq!(recorded[0].epoch, epoch_at_auth);
}

#[tokio::test]
async fn user_state_writes_keep_the_epoch_captured_at_authentication() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let config = state.app_config.config.load().subsonic.clone().expect("subsonic config");
    let query = format!("u=alice&t={}&s={SALT}&v=1.16.1&c=tester", token("musicpass", SALT));
    let params = super::params::SubsonicParams::from_query_and_body(Some(&query), None);
    let auth_user = super::auth::authenticate(
        &state,
        &params,
        &crate::auth::Fingerprint::new(
            "127.0.0.1|test".to_string(),
            "127.0.0.1".to_string(),
            "127.0.0.1:0".parse().unwrap(),
        ),
        &config,
        super::auth::AuthKind::Authenticated,
    )
    .expect("alice authenticates");
    recreate_alice(&state);
    let addr: std::net::SocketAddr = "127.0.0.1:12345".parse().expect("socket addr");
    let make_request = |extra: &str| {
        let index = state.music_index.load();
        let view = crate::api::model::MusicView::build(
            Arc::clone(&index),
            Arc::new(crate::api::model::TargetMusicSet::new([alpha.clone()])),
        );
        let full = format!("{query}&{extra}");
        super::SubsonicRequest {
            index,
            view,
            state: Arc::clone(&state),
            params: super::params::SubsonicParams::from_query_and_body(Some(&full), None),
            web_adapter: false,
            user: Some(auth_user.clone()),
            headers: HeaderMap::new(),
            fingerprint: crate::auth::Fingerprint::from_headers_and_addr(&HeaderMap::new(), addr),
            method: Method::GET,
        }
    };

    // Writes authenticated before the recreation must not land on
    // the recreated user.
    assert!(super::user::star(make_request(&format!("id={alpha}"))).await.is_err(), "stale star must fail");
    assert!(
        super::user::set_rating(make_request(&format!("id={alpha}&rating=5"))).await.is_err(),
        "stale rating must fail"
    );
    assert!(
        super::user::create_playlist(make_request(&format!("name=Stale&songId={alpha}"))).await.is_err(),
        "stale playlist create must fail"
    );
    assert!(
        super::user::save_play_queue(make_request(&format!("id={alpha}&current={alpha}"))).await.is_err(),
        "stale queue save must fail"
    );
    assert!(
        super::user::create_bookmark(make_request(&format!("id={alpha}&position=10"))).await.is_err(),
        "stale bookmark must fail"
    );
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert!(data.starred.is_empty(), "recreated user gained no star: {data:?}");
    assert!(data.ratings.is_empty(), "recreated user gained no rating: {data:?}");
    assert!(data.playlists.is_empty(), "recreated user gained no playlist: {data:?}");
    assert!(data.play_queue.entries.is_empty(), "recreated user gained no queue: {data:?}");
    assert!(data.bookmarks.is_empty(), "recreated user gained no bookmark: {data:?}");

    // A fresh sign-in writes normally again.
    let (_, body) = call(&state, Method::GET, &format!("/rest/star?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert!(data.starred.contains_key(alpha.as_str()), "fresh star lands: {data:?}");
}

#[tokio::test]
async fn shared_album_labels_and_search_come_from_visible_tracks() {
    let (state, _fixture) = state_with_fixture();
    let mut hidden =
        fixture_track("/one/Artist A/Shared/01 - Hidden.mp3", "Hidden Song", "Artist A", "Artist A", "Hidden Album");
    hidden.mb_album_id = Some("mb-named".to_string());
    hidden.album_sort = Some("ZHidden Sort".to_string());
    hidden.track = Some(1);
    let mut visible =
        fixture_track("/two/Artist B/Shared/01 - Visible.mp3", "Visible Song", "Artist B", "Artist B", "Visible Album");
    visible.mb_album_id = Some("mb-named".to_string());
    visible.album_sort = Some("AVisible Sort".to_string());
    visible.track = Some(1);
    let built = MusicIndex::build(
        &[
            fixture_entry("/one/Artist A/Shared/01 - Hidden.mp3", hidden),
            fixture_entry("/two/Artist B/Shared/01 - Visible.mp3", visible),
        ],
        &[music_dir("/one".to_string()), music_dir("/two".to_string())],
        "The",
    );
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, built.clone()));
    let index = Arc::new(built);
    let visible_track = index
        .tracks()
        .iter()
        .find(|track| track.title.as_ref() == "Visible Song")
        .expect("visible track")
        .id
        .to_string();
    let album_id = index.albums()
        [index.tracks().iter().find(|track| track.title.as_ref() == "Visible Song").expect("track").album_id]
        .id
        .to_string();
    assert_eq!(index.albums().len(), 1);
    assert_eq!(index.albums()[0].name.as_ref(), "Hidden Album", "the global label comes from the hidden track");
    write_target_tracks(&state, "main", std::slice::from_ref(&visible_track));
    let auth = auth_query("alice", "musicpass");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbum?f=json&id={album_id}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let album = &payload_of(&body)["album"];
    assert_eq!(album["name"], "Visible Album", "{body}");
    assert_eq!(album["sortName"], "AVisible Sort", "{body}");
    assert_eq!(album["song"][0]["album"], "Visible Album", "{body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={visible_track}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    assert_eq!(payload_of(&body)["song"]["album"], "Visible Album", "{body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&query=Hidden&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    assert_eq!(payload_of(&body)["searchResult3"], json!({}), "hidden album words match nothing: {body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&query=Visible&{auth}"), None).await;
    let result = &payload_of(&body)["searchResult3"];
    assert_eq!(result["album"].as_array().expect("album array").len(), 1, "{body}");
    assert_eq!(result["album"][0]["id"], album_id, "{body}");
    assert_eq!(result["album"][0]["name"], "Visible Album", "{body}");
    assert_eq!(result["song"].as_array().expect("song array").len(), 1, "{body}");
    assert_eq!(result["song"][0]["album"], "Visible Album", "{body}");
}

#[tokio::test]
async fn now_playing_annotations_stay_with_the_entry_incarnation() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let bob = auth_query("bob", "bobpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=5&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    // A submitted play gives alice a play count on Alpha before
    // the now-playing entry exists, so the play-count assertions
    // below cannot pass on a count that never happened.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={alpha}&submission=true&c=PhoneApp&{auth}"), None)
            .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/scrobble?f=json&id={alpha}&submission=false&c=PhoneApp&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    let own_entry = payload_of(&body)["nowPlaying"]["entry"][0].clone();
    assert_eq!(own_entry["id"], alpha);
    assert_eq!(own_entry["playCount"], 1, "alice sees her submitted play count: {own_entry}");
    assert_eq!(own_entry["userRating"], 5, "alice sees her own rating: {own_entry}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{bob}"), None).await;
    let entry = payload_of(&body)["nowPlaying"]["entry"][0].clone();
    assert_eq!(entry["id"], alpha);
    assert!(entry.get("userRating").is_none(), "bob must not see alice rating: {entry}");
    assert!(entry.get("playCount").is_none(), "bob must not see alice play count: {entry}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=3&{bob}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{bob}"), None).await;
    let entry = payload_of(&body)["nowPlaying"]["entry"][0].clone();
    assert_eq!(entry["userRating"], 3, "bob sees his own rating on the entry: {entry}");
    assert!(entry.get("playCount").is_none(), "bob must not see alice play count on his entry: {entry}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    let entry = payload_of(&body)["nowPlaying"]["entry"][0].clone();
    assert_eq!(entry["userRating"], 5, "alice sees her own rating on her entry: {entry}");
    assert_eq!(entry["playCount"], 1, "alice sees her play count on her entry: {entry}");

    recreate_alice(&state);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={beta}&submission=false&c=PhoneApp&{auth}"), None)
            .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{bob}"), None).await;
    let entries = payload_of(&body)["nowPlaying"]["entry"].clone();
    assert_eq!(entries.as_array().expect("entries array").len(), 1);
    assert_eq!(entries[0]["id"], beta);
    assert!(entries[0].get("userRating").is_none(), "recreated annotations must not leak: {entries}");
}

#[tokio::test]
async fn stale_epoch_reads_do_not_leak_recreated_user_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let config = state.app_config.config.load().subsonic.clone().expect("subsonic config");
    let query = format!("u=alice&t={}&s={SALT}&v=1.16.1&c=tester", token("musicpass", SALT));
    let params = super::params::SubsonicParams::from_query_and_body(Some(&query), None);
    let auth_user = super::auth::authenticate(
        &state,
        &params,
        &crate::auth::Fingerprint::new(
            "127.0.0.1|test".to_string(),
            "127.0.0.1".to_string(),
            "127.0.0.1:0".parse().unwrap(),
        ),
        &config,
        super::auth::AuthKind::Authenticated,
    )
    .expect("alice authenticates");
    recreate_alice(&state);
    // The recreated alice stores private state through fresh sign-ins.
    for uri in [
        format!("/rest/setRating?f=json&id={alpha}&rating=5&{auth}"),
        format!("/rest/star?f=json&id={alpha}&{auth}"),
        format!("/rest/createBookmark?f=json&id={alpha}&position=10&{auth}"),
        format!("/rest/savePlayQueue?f=json&id={alpha}&current={alpha}&{auth}"),
    ] {
        let (_, body) = call(&state, Method::GET, &uri, None).await;
        assert_eq!(status_field(&body), "ok", "{body}");
    }
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&name=NewPrivate&songId={alpha}&{auth}"), None)
            .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let new_playlist = payload_of(&body)["playlist"]["id"].as_str().expect("new playlist id").to_string();
    let addr: std::net::SocketAddr = "127.0.0.1:12345".parse().expect("socket addr");
    let make_request = |extra: &str| {
        let index = state.music_index.load();
        let view = crate::api::model::MusicView::build(
            Arc::clone(&index),
            Arc::new(crate::api::model::TargetMusicSet::new([alpha.clone()])),
        );
        let full = format!("{query}&{extra}");
        super::SubsonicRequest {
            index,
            view,
            state: Arc::clone(&state),
            params: super::params::SubsonicParams::from_query_and_body(Some(&full), None),
            web_adapter: false,
            user: Some(auth_user.clone()),
            headers: HeaderMap::new(),
            fingerprint: crate::auth::Fingerprint::from_headers_and_addr(&HeaderMap::new(), addr),
            method: Method::GET,
        }
    };
    // Reads authenticated before the recreation must not serve the
    // recreated user state.
    let err = super::user::get_playlists(make_request("")).await.expect_err("stale getPlaylists must fail");
    assert_eq!(err.code, 50, "stale getPlaylists code");
    let err = super::user::get_playlist(make_request(&format!("id={new_playlist}")))
        .await
        .expect_err("stale getPlaylist must fail");
    assert_eq!(err.code, 50, "stale getPlaylist code");
    let err = super::user::get_bookmarks(make_request("")).await.expect_err("stale getBookmarks must fail");
    assert_eq!(err.code, 50, "stale getBookmarks code");
    let err = super::user::get_play_queue(make_request("")).await.expect_err("stale getPlayQueue must fail");
    assert_eq!(err.code, 50, "stale getPlayQueue code");
    let err = super::user::get_starred(make_request("")).await.expect_err("stale getStarred must fail");
    assert_eq!(err.code, 50, "stale getStarred code");
    let err = super::user::get_starred2(make_request("")).await.expect_err("stale getStarred2 must fail");
    assert_eq!(err.code, 50, "stale getStarred2 code");
    let err =
        super::browsing::get_song(make_request(&format!("id={alpha}"))).await.expect_err("stale getSong must fail");
    assert_eq!(err.code, 50, "stale getSong code");
}

#[tokio::test]
async fn get_playlists_fails_when_the_account_is_deleted_mid_call() {
    use std::{
        future::Future,
        task::{Context, Poll},
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let alpha = fixture.track_id("Alpha Song");
    let auth = auth_query("alice", "musicpass");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&name=Mine&songId={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let config = state.app_config.config.load().subsonic.clone().expect("subsonic config");
    let query = format!("u=alice&t={}&s={SALT}&v=1.16.1&c=tester", token("musicpass", SALT));
    let params = super::params::SubsonicParams::from_query_and_body(Some(&query), None);
    let auth_user = super::auth::authenticate(
        &state,
        &params,
        &crate::auth::Fingerprint::new(
            "127.0.0.1|test".to_string(),
            "127.0.0.1".to_string(),
            "127.0.0.1:0".parse().unwrap(),
        ),
        &config,
        super::auth::AuthKind::Authenticated,
    )
    .expect("alice authenticates");
    // A test hold parks the other-owner read at the gate.
    state.subsonic_users.seed_accounts_for_test(&[
        ("aaa", Some("aaa-id")),
        ("alice", Some("alice-id")),
        ("bob", Some("bob-id")),
        ("carol", Some("carol-id")),
        ("dave", Some("dave-id")),
        ("erin", Some("erin-id")),
        ("frank", Some("frank-id")),
        ("grace", Some("grace-id")),
        ("mallory", Some("mallory-id")),
    ]);
    // Bob loads now, so the handler parks on his read, after
    // the own playlists copy and before the epoch recheck.
    state.subsonic_users.snapshot("music:bob-id").await.expect("bob load");
    let hold = state.subsonic_users.arm_test_hold("music:bob-id", crate::api::model::TestGatePoint::BeforeDataLock);
    let waker = std::task::Waker::noop();
    let mut cx = Context::from_waker(waker);
    let index = state.music_index.load();
    let view = crate::api::model::MusicView::build(
        Arc::clone(&index),
        Arc::new(crate::api::model::TargetMusicSet::new([alpha.clone()])),
    );
    let addr: std::net::SocketAddr = "127.0.0.1:12345".parse().expect("socket addr");
    let request = super::SubsonicRequest {
        index,
        view,
        state: Arc::clone(&state),
        params: super::params::SubsonicParams::from_query_and_body(Some(&query), None),
        web_adapter: false,
        user: Some(auth_user),
        headers: HeaderMap::new(),
        fingerprint: crate::auth::Fingerprint::from_headers_and_addr(&HeaderMap::new(), addr),
        method: Method::GET,
    };
    let mut pending = std::pin::pin!(super::user::get_playlists(request));
    // Drive the handler until the other-owner read parks at
    // the gate: by then it copied the own playlists already.
    let mut completed = None;
    for _ in 0..1000 {
        if hold.entered_count() >= 1 {
            break;
        }
        if let Poll::Ready(result) = pending.as_mut().poll(&mut cx) {
            completed = Some(result);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the handler reached the gate after the own-state read");
    recreate_alice(&state);
    hold.release();
    if completed.is_none() {
        for _ in 0..1000 {
            if let Poll::Ready(result) = pending.as_mut().poll(&mut cx) {
                completed = Some(result);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }
    let err = completed.expect("handler completes").expect_err("a mid-call deletion must not answer ok");
    assert_eq!(err.code, 50, "a mid-call deletion answers not authorized");
}

#[tokio::test]
async fn get_playlists_propagates_own_state_io_error() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, _fixture) = state_with_fixture_in(Some(dir.path()));
    let stem = hex::encode(blake3::hash(b"music:alice-id").as_bytes());
    let path = dir.path().join("subsonic").join("users").join(format!("{stem}.db"));
    std::fs::create_dir_all(&path).expect("state path is a directory");
    let auth = auth_query("alice", "musicpass");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{auth}"), None).await;
    assert_eq!(status_field(&body), "failed", "own state io error must fail the call: {body}");
    assert_eq!(error_code(&body), 0, "own state io error code: {body}");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn get_playlists_disk_pass_skips_owner_loaded_mid_call() {
    use std::future::Future as _;
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let alpha = fixture.track_id("Alpha Song");
    // Seed bob and carol with one public playlist each through a
    // separate store, so the fixture store has no entry for them.
    let seed_dir = dir.path().to_path_buf();
    let seed_store = crate::api::model::SubsonicUserState::new(move || seed_dir.clone());
    seed_store.seed_accounts_for_test(&[("bob", Some("bob-id")), ("carol", Some("carol-id"))]);
    for (owner, key, id, name) in
        [("bob", "music:bob-id", "pl-bob", "BobPublic"), ("carol", "music:carol-id", "pl-carol", "CarolPublic")]
    {
        seed_store
            .update(key, |data| {
                data.username = owner.to_string();
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                data.upsert_playlist(crate::api::model::PlaylistData {
                    id: id.to_string(),
                    name: name.to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: vec![alpha.clone()],
                    source_url: None,
                    order,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed owner");
        seed_store.flush_user(key).await.expect("flush owner");
    }
    drop(seed_store);
    let primed = state.subsonic_users.disk_snapshots_cached().await;
    for (owner, key) in [("bob", "music:bob-id"), ("carol", "music:carol-id")] {
        assert!(
            primed
                .iter()
                .any(|listing| listing.username == owner && listing.playlists.iter().any(|header| header.public)),
            "primed listing holds {owner} public copy: {primed:?}"
        );
        assert!(!state.subsonic_users.is_loaded(key), "{owner} is not loaded in the fixture store");
    }
    // A test hold parks the handler on the read of a loaded
    // other owner after the loaded-owner pass has taken its
    // list, so bob (still unloaded then) stays out of that pass
    // and only the disk-pass loaded recheck can drop his copy.
    state.subsonic_users.seed_accounts_for_test(&[
        ("aaa", Some("aaa-id")),
        ("alice", Some("alice-id")),
        ("bob", Some("bob-id")),
        ("carol", Some("carol-id")),
        ("dave", Some("dave-id")),
        ("erin", Some("erin-id")),
        ("frank", Some("frank-id")),
        ("grace", Some("grace-id")),
        ("mallory", Some("mallory-id")),
    ]);
    // Dave loads now, so the handler parks on his read: account
    // names sort, so bob and carol were already checked (both
    // unloaded) when the gate counts the handler in.
    state.subsonic_users.snapshot("music:dave-id").await.expect("dave load");
    let hold = state.subsonic_users.arm_test_hold("music:dave-id", crate::api::model::TestGatePoint::BeforeDataLock);
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let config = state.app_config.config.load().subsonic.clone().expect("subsonic config");
    let query = format!("u=alice&t={}&s={SALT}&v=1.16.1&c=tester", token("musicpass", SALT));
    let params = super::params::SubsonicParams::from_query_and_body(Some(&query), None);
    let auth_user = super::auth::authenticate(
        &state,
        &params,
        &crate::auth::Fingerprint::new(
            "127.0.0.1|test".to_string(),
            "127.0.0.1".to_string(),
            "127.0.0.1:0".parse().unwrap(),
        ),
        &config,
        super::auth::AuthKind::Authenticated,
    )
    .expect("alice authenticates");
    let index = state.music_index.load();
    let view = crate::api::model::MusicView::build(
        Arc::clone(&index),
        Arc::new(crate::api::model::TargetMusicSet::new([alpha.clone()])),
    );
    let addr: std::net::SocketAddr = "127.0.0.1:12345".parse().expect("socket addr");
    let request = super::SubsonicRequest {
        index,
        view,
        state: Arc::clone(&state),
        params: super::params::SubsonicParams::from_query_and_body(Some(&query), None),
        web_adapter: false,
        user: Some(auth_user),
        headers: HeaderMap::new(),
        fingerprint: crate::auth::Fingerprint::from_headers_and_addr(&HeaderMap::new(), addr),
        method: Method::GET,
    };
    let mut pending = std::pin::pin!(super::user::get_playlists(request));
    // Drive the handler until its other-owner read parks at the
    // gate. Reaching it proves the loaded-owner pass already
    // checked bob and carol as unloaded, on every scheduler.
    for _ in 0..1000 {
        if hold.entered_count() >= 1 {
            break;
        }
        let _ = pending.as_mut().poll(&mut cx);
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the handler parked on the other-owner read past the loaded checks");
    // Bob loads and marks the playlist private while the handler
    // is parked past the loaded-owner pass. Only the disk-pass
    // loaded recheck can drop his stale disk copy. The disk copy
    // stays public while the flush is debounced.
    state
        .subsonic_users
        .update("music:bob-id", |data| {
            assert!(data.playlists.iter().any(|playlist| playlist.id == "pl-bob" && playlist.public));
            for playlist in &mut data.playlists {
                if playlist.id == "pl-bob" {
                    playlist.public = false;
                }
            }
            Ok(())
        })
        .await
        .expect("bob marks playlist private");
    assert!(state.subsonic_users.is_loaded("music:bob-id"), "bob is loaded now");
    assert!(!state.subsonic_users.is_loaded("music:carol-id"), "carol stays unloaded");
    // Inject the primed listing as the current disk cache, so the
    // handler reads the stale public copy at the disk-pass
    // boundary regardless of the listing TTL clock.
    state.subsonic_users.inject_disk_listing_for_test(primed);
    let at_boundary = state.subsonic_users.disk_snapshots_cached().await;
    assert!(
        at_boundary.iter().any(|listing| listing.username == "bob"
            && listing.playlists.iter().any(|header| header.id == "pl-bob" && header.public)),
        "the listing at the handler boundary still holds bob public copy: {at_boundary:?}"
    );
    hold.release();
    // The released loads finish on blocking threads outside these
    // polls, so wait on the clock instead of spinning: under full
    // suite load a bare yield loop can exhaust its bound before a
    // blocking thread gets scheduled.
    let mut completed = None;
    for _ in 0..1000 {
        if let std::task::Poll::Ready(result) = pending.as_mut().poll(&mut cx) {
            completed = Some(result);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    let body = completed.expect("handler completes").expect("getPlaylists answers");
    let listed = body["playlists"]["playlist"].as_array().cloned().unwrap_or_default();
    let ids: Vec<&str> = listed.iter().filter_map(|playlist| playlist["id"].as_str()).collect();
    assert!(ids.contains(&"pl-carol"), "the injected listing reaches the handler through carol: {body}");
    assert!(!ids.contains(&"pl-bob"), "the use-time filter drops the loaded owner stale copy: {body}");
    assert_eq!(ids, vec!["pl-carol"], "only the unloaded owner public playlist lists: {body}");
}

#[tokio::test]
async fn get_playlists_never_lists_a_disk_playlist_that_turned_private() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let alpha = fixture.track_id("Alpha Song");
    let seed_dir = dir.path().to_path_buf();
    let seed_store = crate::api::model::SubsonicUserState::new(move || seed_dir.clone());
    seed_store.seed_accounts_for_test(&[("bob", Some("bob-id")), ("carol", Some("carol-id"))]);
    for (owner, key, id, name) in
        [("bob", "music:bob-id", "pl-bob", "BobPublic"), ("carol", "music:carol-id", "pl-carol", "CarolPublic")]
    {
        seed_store
            .update(key, |data| {
                data.username = owner.to_string();
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                data.upsert_playlist(crate::api::model::PlaylistData {
                    id: id.to_string(),
                    name: name.to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: vec![alpha.clone()],
                    source_url: None,
                    order,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed owner");
        seed_store.flush_user(key).await.expect("flush owner");
    }
    let primed = state.subsonic_users.disk_snapshots_cached().await;
    for owner in ["bob", "carol"] {
        assert!(
            primed
                .iter()
                .any(|listing| listing.username == owner && listing.playlists.iter().any(|header| header.public)),
            "primed listing holds {owner} public copy: {primed:?}"
        );
        assert!(!state.subsonic_users.is_loaded(&format!("music:{owner}-id")), "{owner} stays unloaded");
    }
    // Bob turns the playlist private on disk after the listing
    // was primed, so the primed header still reads public.
    let seed_dir = dir.path().to_path_buf();
    let seed_store = crate::api::model::SubsonicUserState::new(move || seed_dir.clone());
    seed_store.seed_accounts_for_test(&[("bob", Some("bob-id")), ("carol", Some("carol-id"))]);
    seed_store
        .update("music:bob-id", |data| {
            for playlist in &mut data.playlists {
                if playlist.id == "pl-bob" {
                    playlist.public = false;
                }
            }
            data.touch_playlist("pl-bob");
            Ok(())
        })
        .await
        .expect("bob turns private");
    seed_store.flush_user("music:bob-id").await.expect("flush private");
    drop(seed_store);
    state.subsonic_users.inject_disk_listing_for_test(primed);
    let auth = auth_query("alice", "musicpass");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{auth}"), None).await;
    let value: Value = serde_json::from_str(&body).expect("json body");
    let listed = value["subsonic-response"]["playlists"]["playlist"].as_array().cloned().unwrap_or_default();
    let ids: Vec<&str> = listed.iter().filter_map(|playlist| playlist["id"].as_str()).collect();
    assert!(ids.contains(&"pl-carol"), "the public control playlist lists: {body}");
    assert!(!ids.contains(&"pl-bob"), "a playlist that turned private never lists: {body}");
}

#[tokio::test]
async fn starred_rating_and_play_caps_reject_one_past_the_limit() {
    let (state, fixture) = state_with_fixture();
    let alpha = fixture.track_id("Alpha Song");
    let auth = auth_query("alice", "musicpass");
    let key = "music:alice-id";
    state
        .subsonic_users
        .update(key, |data| {
            for index in 0..50_000 {
                data.starred.insert(format!("seed-star-{index}"), 1);
                data.ratings.insert(format!("seed-rating-{index}"), 3);
                data.plays.insert(format!("seed-play-{index}"), crate::api::model::PlayStat::default());
            }
            Ok(())
        })
        .await
        .expect("seed caps");

    let (_, body) = call(&state, Method::GET, &format!("/rest/star?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "failed", "star past the cap fails: {body}");
    assert!(body.contains("starred limit of 50000 reached"), "the limit message reaches the client: {body}");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=5&{auth}"), None).await;
    assert_eq!(status_field(&body), "failed", "rating past the cap fails: {body}");
    assert!(body.contains("rating limit of 50000 reached"), "the limit message reaches the client: {body}");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={alpha}&submission=true&{auth}"), None).await;
    assert_eq!(status_field(&body), "failed", "a play past the cap fails: {body}");
    assert!(body.contains("play stats limit of 50000 reached"), "the limit message reaches the client: {body}");

    let data = state.subsonic_users.snapshot(key).await.expect("snapshot");
    assert_eq!(data.starred.len(), 50_000);
    assert!(!data.starred.contains_key(&alpha), "no star lands past the cap");
    assert_eq!(data.ratings.len(), 50_000);
    assert!(!data.ratings.contains_key(&alpha), "no rating lands past the cap");
    assert_eq!(data.plays.len(), 50_000);
    assert!(!data.plays.contains_key(&alpha), "no play counts past the cap");
}

#[tokio::test]
async fn set_rating_rejects_playlist_deleted_before_the_call() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&name=Temp&songId={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let playlist_id = payload_of(&body)["playlist"]["id"].as_str().expect("playlist id").to_string();
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/deletePlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={playlist_id}&rating=5&{auth}"), None).await;
    assert_eq!(status_field(&body), "failed", "rating a deleted playlist must fail: {body}");
    assert_eq!(error_code(&body), 70, "rating a deleted playlist code: {body}");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert!(!data.ratings.contains_key(playlist_id.as_str()), "no orphan rating stored: {data:?}");
}

#[tokio::test]
async fn submission_does_not_set_now_playing() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={alpha}&c=PhoneApp&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    assert!(payload_of(&body)["nowPlaying"].get("entry").is_none(), "submission must not set now playing");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["song"]["playCount"], 1);
}

#[tokio::test]
async fn rating_validation_codes_and_clear() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    for (suffix, expected) in [("rating=6", 0), ("rating=abc", 0), ("rating=-1", 0), ("", 10)] {
        let glue = if suffix.is_empty() { "" } else { "&" };
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}{glue}{suffix}&{auth}"), None).await;
        assert_eq!(error_code(&body), expected, "suffix {suffix}: {body}");
    }
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=5&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["song"]["userRating"], 5);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={alpha}&rating=0&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert!(payload_of(&body)["song"].get("userRating").is_none(), "rating 0 clears");
}

#[tokio::test]
async fn play_queue_by_index_without_a_visible_current_omits_index_and_position() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");

    // An unknown queue id rejects the save like an invisible one.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/savePlayQueue?f=json&id={alpha}&id=bogus&current=bogus&position=1500&{auth}"),
        None,
    )
    .await;
    assert_eq!(error_code(&body), 70, "{body}");

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/savePlayQueue?f=json&id={alpha}&id={beta}&current={beta}&position=1500&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    // Hiding the current track drops the index and the position from
    // the answer without deleting the stored queue.
    write_target_tracks(&state, "main", std::slice::from_ref(&alpha));
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    let by_index = payload_of(&body)["playQueueByIndex"].clone();
    assert!(by_index.get("currentIndex").is_none(), "hidden current has no index: {by_index}");
    assert!(by_index.get("position").is_none(), "hidden current has no position: {by_index}");
    assert_eq!(ids_at(&by_index["entry"]), vec![alpha.clone()]);
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(
        data.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect::<Vec<_>>(),
        vec![alpha.clone(), beta.clone()]
    );
    assert_eq!(
        data.play_queue.current_entry_id.and_then(|id| data
            .play_queue
            .entries
            .iter()
            .find(|entry| entry.entry_id == id)
            .map(|entry| entry.track_id.as_str())),
        Some(beta.as_str())
    );
    write_visible_tracks(&state, &fixture.index);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    let by_index = payload_of(&body)["playQueueByIndex"].clone();
    assert_eq!(by_index["currentIndex"], 1, "{by_index}");
    assert_eq!(by_index["position"], 1500, "{by_index}");
    assert_eq!(ids_at(&by_index["entry"]), vec![alpha.clone(), beta.clone()]);

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/savePlayQueue?f=json&id={alpha}&position=1500&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    let by_index = payload_of(&body)["playQueueByIndex"].clone();
    assert!(by_index.get("currentIndex").is_none(), "no saved current has no index: {by_index}");
    assert!(by_index.get("position").is_none(), "no saved current has no position: {by_index}");
}

#[test]
fn now_playing_expiry_boundaries() {
    use crate::api::model::NowPlayingEntry;
    let entry = NowPlayingEntry {
        key: "alice".to_string(),
        username: "alice".to_string(),
        track_id: "song".to_string(),
        client: "phone".to_string(),
        from_web: false,
        player_id: 0,
        started_ms: 1_000_000,
        expires_at_ms: 1_240_000,
        epoch: 0,
        report_seq: 0,
    };
    // 180 seconds of track plus 60 seconds grace.
    assert!(super::user::now_playing_live(&entry, Some(180), 1_000_000 + 239_999));
    assert!(!super::user::now_playing_live(&entry, Some(180), 1_000_000 + 240_000));
    // Without a duration only the grace minute counts.
    assert!(super::user::now_playing_live(&entry, None, 1_000_000 + 59_999));
    assert!(!super::user::now_playing_live(&entry, None, 1_000_000 + 60_000));
}

#[tokio::test]
async fn play_queue_and_by_index_variants() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let cafe = fixture.track_id("Café Song");

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/savePlayQueue?f=json&id={alpha}&id={beta}&current={beta}&position=1500&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueue?f=json&{auth}"), None).await;
    let queue = payload_of(&body)["playQueue"].clone();
    assert_eq!(queue["current"], beta);
    assert_eq!(queue["position"], 1500);
    assert_eq!(queue["username"], "alice");
    assert_eq!(queue["changedBy"], "tester");
    assert!(queue["changed"].as_str().is_some());
    assert_eq!(ids_at(&queue["entry"]), vec![alpha.clone(), beta.clone()]);
    let saved = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(saved.play_queue.revision, 1, "the first replace bumps the revision once");
    assert_eq!(saved.play_queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(saved.play_queue.current_entry_id, Some(2));
    assert_eq!(saved.play_queue.next_entry_id, 3);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    let by_index = payload_of(&body)["playQueueByIndex"].clone();
    assert_eq!(by_index["currentIndex"], 1);
    assert_eq!(by_index["position"], 1500);

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/savePlayQueueByIndex?f=json&id={alpha}&id={beta}&id={cafe}&currentIndex=0&position=5&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueue?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["playQueue"]["current"], alpha);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["playQueueByIndex"]["currentIndex"], 0);
    assert_eq!(payload_of(&body)["playQueueByIndex"]["position"], 5);
    let saved = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(saved.play_queue.revision, 2, "the second replace bumps the revision again");
    assert_eq!(
        saved.play_queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(),
        vec![3, 4, 5],
        "a replace assigns fresh entry ids even for known tracks"
    );
    assert_eq!(saved.play_queue.current_entry_id, Some(3));

    let (_, body) = call(&state, Method::GET, &format!("/rest/savePlayQueue?f=json&id={alpha}&c=x&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueue?f=json&{auth}"), None).await;
    let queue = payload_of(&body)["playQueue"].clone();
    assert!(queue.get("current").is_none());
    assert_eq!(ids_at(&queue["entry"]), vec![alpha.clone()]);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/savePlayQueueByIndex?f=json&id={alpha}&currentIndex=9&{auth}"), None)
            .await;
    assert_eq!(error_code(&body), 0);

    let (_, body) = call(&state, Method::GET, &format!("/rest/savePlayQueue?f=json&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueue?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["status"], "ok");
    let queue = payload_of(&body)["playQueue"].clone();
    assert!(queue.is_object(), "{queue}");
    assert!(queue.get("entry").is_none() && queue.get("current").is_none(), "{queue}");
}

#[tokio::test]
async fn bookmarks_create_overwrite_and_delete() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createBookmark?f=json&id={alpha}&position=42000&comment=later&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getBookmarks?f=json&{auth}"), None).await;
    let bookmark = payload_of(&body)["bookmarks"]["bookmark"][0].clone();
    assert_eq!(bookmark["entry"]["id"], alpha);
    assert_eq!(bookmark["entry"]["bookmarkPosition"], 42000);
    assert_eq!(bookmark["position"], 42000);
    assert_eq!(bookmark["username"], "alice");
    assert_eq!(bookmark["comment"], "later");
    assert!(bookmark["created"].as_str().is_some() && bookmark["changed"].as_str().is_some());

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createBookmark?f=json&id={alpha}&position=1&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getBookmarks?f=json&{auth}"), None).await;
    let bookmarks = payload_of(&body)["bookmarks"]["bookmark"].as_array().expect("one bookmark").clone();
    assert_eq!(bookmarks.len(), 1);
    assert_eq!(bookmarks[0]["position"], 1);

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createBookmark?f=json&id=bogus&position=1&{auth}"), None).await;
    assert_eq!(error_code(&body), 70);
    let (_, body) = call(&state, Method::GET, &format!("/rest/deleteBookmark?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getBookmarks?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["bookmarks"], json!({}));
}

#[tokio::test]
async fn concurrent_star_requests_do_not_lose_updates() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let track_params: Vec<String> =
        ["Alpha Song", "Beta Song", "Café Song", "Abbey One", "Abbey Two", "Zoo Song", "Loose Song"]
            .iter()
            .map(|title| format!("id={}", fixture.track_id(title)))
            .collect();
    let mut tasks = Vec::new();
    for param in track_params {
        let state = Arc::clone(&state);
        let auth = auth.clone();
        tasks.push(tokio::spawn(async move {
            call(&state, Method::GET, &format!("/rest/star?f=json&{param}&{auth}"), None).await
        }));
    }
    let hits = fixture.album_id("Hits");
    let artist_a = fixture.artist_id("Artist A");
    for extra in [format!("albumId={hits}"), format!("artistId={artist_a}")] {
        let state = Arc::clone(&state);
        let auth = auth.clone();
        tasks.push(tokio::spawn(async move {
            call(&state, Method::GET, &format!("/rest/star?f=json&{extra}&{auth}"), None).await
        }));
    }
    for task in tasks {
        let (_, body) = task.await.expect("star task");
        assert_eq!(status_field(&body), "ok");
    }
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    let starred = payload_of(&body)["starred2"].clone();
    assert_eq!(starred["song"].as_array().expect("starred songs").len(), 7);
    assert_eq!(ids_at(&starred["album"]), vec![hits]);
    assert_eq!(ids_at(&starred["artist"]), vec![artist_a]);
}

#[tokio::test]
async fn head_on_writing_endpoint_is_405_and_changes_nothing() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");

    let (status, headers, body) =
        call_parts(&state, Method::HEAD, &format!("/rest/star?f=json&id={alpha}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header_text(&headers, "allow").as_deref(), Some("GET, POST"));
    assert_eq!(body, [] as [u8; 0]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["status"], "ok");
    assert!(payload_of(&body)["starred2"].get("song").is_none());

    let (status, _, body) = call_parts(&state, Method::HEAD, &format!("/rest/ping?f=json&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, [] as [u8; 0]);
}

#[tokio::test]
async fn jsonp_without_callback_on_scrobble_counts_no_play() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");

    let (_, body) = call(&state, Method::GET, &format!("/rest/scrobble?f=jsonp&id={alpha}&{auth}"), None).await;
    assert_eq!(error_code(&body), 10);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["status"], "ok");
    assert!(payload_of(&body)["song"].get("playCount").is_none(), "rejected scrobble must not count: {body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["status"], "ok");
    assert!(payload_of(&body)["nowPlaying"].get("entry").is_none());
}

#[tokio::test]
async fn loaded_owner_state_beats_the_stale_disk_cache_for_playlists() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let bob = auth_query("bob", "bobpass");
    let alpha = fixture.track_id("Alpha Song");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&name=Mix&songId={alpha}&{auth}"), None).await;
    let playlist_id = payload_of(&body)["playlist"]["id"].as_str().expect("playlist id").to_string();
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/updatePlaylist?f=json&playlistId={playlist_id}&public=true&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok");
    state.subsonic_users.flush_user("music:alice-id").await.expect("flush alice state");

    // A fresh store over the same directory: alice is not loaded yet.
    let (state, _fixture) = state_with_fixture_in(Some(dir.path()));
    // Prime the disk listing cache with a lookup that misses.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id=pl-nope&{bob}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
    // Alice deletes the playlist. Her loaded state now has no such
    // playlist, while the disk file and the cache still hold it.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/deletePlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{bob}"), None).await;
    assert_eq!(error_code(&body), 70, "deleted playlist must not come back from the stale disk cache: {body}");
}

#[tokio::test]
async fn deleted_owner_playlist_stays_out_of_the_stale_disk_listing_cache() {
    use std::future::Future as _;

    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, _fixture) = state_with_fixture_in(Some(dir.path()));
    let bob = auth_query("bob", "bobpass");
    let users_dir = dir.path().join("subsonic").join("users");
    std::fs::create_dir_all(&users_dir).expect("users dir");
    let write_state = |username: &str, data: crate::api::model::UserStateData| {
        let stem = hex::encode(blake3::hash(username.as_bytes()).as_bytes());
        crate::api::model::write_state_db_for_test(&users_dir.join(format!("{stem}.db")), &data);
    };
    for index in 0..31 {
        let name = format!("ghost{index}");
        write_state(
            &name,
            crate::api::model::UserStateData {
                username: name.clone(),
                version: 1,
                playlists: vec![crate::api::model::PlaylistData {
                    id: format!("pl-{name}"),
                    name: "Ghost Mix".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 2,
                    entries: Vec::new(),
                    source_url: None,
                    order: 0,
                    revision: 0,
                }],
                ..Default::default()
            },
        );
    }
    write_state(
        "dummy",
        crate::api::model::UserStateData { username: "dummy".to_string(), version: 1, ..Default::default() },
    );
    // Start the listing scan and pause it before the last reads, then
    // retire the ghost owner. The scan resumes and stores its stale
    // listing in the short listing cache.
    let mut scan = std::pin::pin!(state.subsonic_users.disk_snapshots_cached());
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    let mut finished = false;
    for _ in 0..100_000 {
        if matches!(scan.as_mut().poll(&mut context), std::task::Poll::Ready(_)) {
            finished = true;
            break;
        }
        if state.subsonic_users.disk_read_count() >= 31 {
            break;
        }
        tokio::task::yield_now().await;
    }
    // The ghost owners are not configured accounts, so no listing ever serves them.
    if !finished {
        for _ in 0..100_000 {
            if matches!(scan.as_mut().poll(&mut context), std::task::Poll::Ready(_)) {
                finished = true;
                break;
            }
            tokio::task::yield_now().await;
        }
    }
    assert!(finished, "scan must finish after the ghosts retire");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{bob}"), None).await;
    assert_eq!(payload_of(&body)["playlists"], json!({}), "retired owner playlist must not be served: {body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id=pl-ghost0&{bob}"), None).await;
    assert_eq!(error_code(&body), 70, "retired owner playlist must answer not found: {body}");
}

#[tokio::test]
async fn listings_show_only_configured_accounts() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let bob = auth_query("bob", "bobpass");
    let alpha = fixture.track_id("Alpha Song");
    let users_dir = dir.path().join("subsonic").join("users");
    std::fs::create_dir_all(&users_dir).expect("users dir");
    let write_public_playlist = |key: &str, username: &str, playlist_id: &str| {
        let stem = hex::encode(blake3::hash(key.as_bytes()).as_bytes());
        let data = crate::api::model::UserStateData {
            username: username.to_string(),
            version: 1,
            playlists: vec![crate::api::model::PlaylistData {
                id: playlist_id.to_string(),
                name: "Mix".to_string(),
                comment: None,
                public: true,
                created_ms: 1,
                changed_ms: 2,
                entries: Vec::new(),
                source_url: None,
                order: 0,
                revision: 0,
            }],
            ..Default::default()
        };
        crate::api::model::write_state_db_for_test(&users_dir.join(format!("{stem}.db")), &data);
    };
    write_public_playlist("music:alice-id", "alice", "pl-alice");
    write_public_playlist("music:ghost-id", "ghost", "pl-ghost");

    // The ghost plays a track while configured; removing the account
    // must drop the entry and hide its public playlist.
    state.subsonic_users.seed_accounts_for_test(&[
        ("alice", Some("alice-id")),
        ("bob", Some("bob-id")),
        ("ghost", Some("ghost-id")),
    ]);
    state.subsonic_users.set_now_playing(crate::api::model::NowPlayingEntry {
        key: "music:ghost-id".to_string(),
        username: "ghost".to_string(),
        track_id: alpha.clone(),
        client: "phone".to_string(),
        from_web: false,
        player_id: 0,
        started_ms: 1_000_000,
        expires_at_ms: 4_000_000_000_000,
        epoch: state.subsonic_users.epoch("music:ghost-id"),
        report_seq: 0,
    });
    assert_eq!(state.subsonic_users.now_playing_entries().len(), 1, "ghost entry lands while configured");
    state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id")), ("bob", Some("bob-id"))]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{bob}"), None).await;
    assert!(body.contains("pl-alice"), "configured owner playlist lists: {body}");
    assert!(!body.contains("pl-ghost"), "unconfigured owner playlist stays out: {body}");
    let ghost_file = users_dir.join(format!("{}.db", hex::encode(blake3::hash(b"music:ghost-id").as_bytes())));
    assert!(ghost_file.exists(), "the removed ghost file stays on disk");
    let retired: Vec<std::path::PathBuf> = std::fs::read_dir(&users_dir)
        .expect("users dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().contains(".retired-"))
        .collect();
    assert!(retired.is_empty(), "no ghost state was moved aside: {retired:?}");
    let alice = auth_query("alice", "musicpass");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{alice}"), None).await;
    assert!(payload_of(&body)["nowPlaying"].get("entry").is_none(), "unconfigured owner never shows: {body}");
    assert!(state.subsonic_users.now_playing_entries().is_empty(), "removal dropped the ghost entry");
}

#[tokio::test]
async fn jsonp_callback_shape_matrix() {
    let state = test_state(true, false);
    let auth = auth_query("bob", "bobpass");
    for (callback, valid) in [
        ("app.cb", true),
        ("app..cb", false),
        ("app.", false),
        (".app", false),
        ("1app", false),
        ("app.1cb", false),
        ("class.cb", false),
        ("app.class", true),
        ("_cb", true),
        ("$cb", true),
        ("app.cb1", true),
    ] {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/ping?f=jsonp&callback={callback}&{auth}"), None).await;
        if valid {
            assert!(body.starts_with(&format!("{callback}(")), "{callback}: {body}");
        } else {
            assert_eq!(error_code(&body), 10, "{callback}");
        }
    }
}

#[tokio::test]
async fn head_stream_keeps_active_stream_and_headers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let id = media.fixture.track_id("Song One");
    let base = format!("/rest/stream?id={id}&{auth}");

    let held = router(&state)
        .oneshot(Request::builder().method(Method::GET).uri(&base).body(Body::empty()).expect("request builds"))
        .await
        .expect("router answers");
    assert_eq!(held.status(), StatusCode::OK);
    let (_, connections_before) = state.active_users.active_users_and_connections().await;
    assert_eq!(connections_before, 1);

    let (status, headers, body) = call_parts(&state, Method::HEAD, &base, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("audio/x-fixture-tone"));
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("20"));
    assert_eq!(header_text(&headers, "accept-ranges").as_deref(), Some("bytes"));
    assert_eq!(body, [] as [u8; 0]);

    let (_, connections_after) = state.active_users.active_users_and_connections().await;
    assert_eq!(connections_after, connections_before);
    let bytes = axum::body::to_bytes(held.into_body(), 1_000_000).await.expect("held body reads");
    assert_eq!(bytes.as_ref(), SONG_BYTES);

    let (status, headers, body) = call_parts(&state, Method::HEAD, &base, &[("range", "bytes=0-9")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("10"));
    assert_eq!(header_text(&headers, "content-range").as_deref(), Some("bytes 0-9/20"));
    assert_eq!(body, [] as [u8; 0]);

    let (status, headers, body) =
        call_parts(&state, Method::HEAD, &format!("/rest/download?id={id}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("20"));
    assert!(
        header_text(&headers, "content-disposition").is_some_and(|value| value.starts_with("attachment;")),
        "{headers:?}"
    );
    assert_eq!(body, [] as [u8; 0]);
}

#[tokio::test]
async fn head_stream_does_not_evict_at_connection_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let mut alice = user("alice", "alicepass", Some("musicpass"), true);
    alice.max_connections = 1;
    let dto = ApiProxyConfigDto {
        user: vec![TargetUserDto { target: "main".to_string(), credentials: vec![alice] }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.api_proxy.store(Some(Arc::new(api_proxy)));

    let auth = auth_query("alice", "musicpass");
    let first = media.fixture.track_id("Song One");
    let second = media.fixture.track_id("Second Song");
    let held = router(&state)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/rest/stream?id={first}&{auth}"))
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router answers");
    assert_eq!(held.status(), StatusCode::OK);
    let (_, connections_before) = state.active_users.active_users_and_connections().await;
    assert_eq!(connections_before, 1);

    let (status, headers, body) =
        call_parts(&state, Method::HEAD, &format!("/rest/stream?id={second}&{auth}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-length").as_deref(), Some("18"));
    assert_eq!(body, [] as [u8; 0]);

    let (_, connections_after) = state.active_users.active_users_and_connections().await;
    assert_eq!(connections_after, connections_before);
    let bytes = axum::body::to_bytes(held.into_body(), 1_000_000).await.expect("held body reads");
    assert_eq!(bytes.as_ref(), SONG_BYTES);
}

#[tokio::test]
async fn download_exhausted_fallback_keeps_video_headers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let mut alice = user("alice", "alicepass", Some("musicpass"), true);
    alice.max_connections = 1;
    let dto = ApiProxyConfigDto {
        user: vec![TargetUserDto { target: "main".to_string(), credentials: vec![alice] }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.api_proxy.store(Some(Arc::new(api_proxy)));
    {
        let mut config = (*state.app_config.config.load_full()).clone();
        config.custom_stream_response_enabled = true;
        state.app_config.config.store(Arc::new(config));
    }
    let mut ts_packet = vec![0_u8; 188];
    ts_packet[0] = 0x47;
    let buffer = crate::api::model::TransportStreamBuffer::new(ts_packet.clone());
    state.app_config.custom_stream_response.store(Some(Arc::new(crate::model::CustomStreamResponse {
        channel_unavailable: None,
        user_connections_exhausted: Some(buffer),
        provider_connections_exhausted: None,
        low_priority_preempted: None,
        user_account_expired: None,
        panel_api_provisioning: None,
        hls_session_or_lease_expired: None,
        maintenance: None,
        panel_api_provisioning_hls_segments: Vec::new(),
    })));
    let auth = auth_query("alice", "musicpass");
    let first = media.fixture.track_id("Song One");
    let second = media.fixture.track_id("Second Song");
    let held = router(&state)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/rest/stream?id={first}&{auth}"))
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router answers");
    assert_eq!(held.status(), StatusCode::OK);
    let (_, connections_before) = state.active_users.active_users_and_connections().await;
    assert_eq!(connections_before, 1);
    let fallback = router(&state)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/rest/download?id={second}&{auth}"))
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router answers");
    assert_eq!(fallback.status(), StatusCode::OK);
    let headers = fallback.headers().clone();
    assert_eq!(
        header_text(&headers, shared::model::HEADER_TULIPROX_FALLBACK).as_deref(),
        Some("user_connections_exhausted"),
        "fallback marker stays: {headers:?}"
    );
    assert_eq!(
        header_text(&headers, "content-type").as_deref(),
        Some("video/mp2t"),
        "fallback video type stays: {headers:?}"
    );
    assert_eq!(
        header_text(&headers, "cache-control").as_deref(),
        Some("no-store"),
        "fallback cache stays: {headers:?}"
    );
    assert!(
        header_text(&headers, "content-disposition").is_none(),
        "no attachment disposition on fallback: {headers:?}"
    );
    drop(fallback);
    let bytes = axum::body::to_bytes(held.into_body(), 1_000_000).await.expect("held body reads");
    assert_eq!(bytes.as_ref(), SONG_BYTES);
}

#[tokio::test]
async fn raw_stream_on_directory_answers_not_found() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let second_path = media.album_dir.join("02 - Second.mp3");
    std::fs::remove_file(&second_path).expect("remove second file");
    std::fs::create_dir(&second_path).expect("second path is a directory");
    let auth = auth_query("alice", "musicpass");
    let second = media.fixture.track_id("Second Song");
    let response = router(&state)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/rest/stream?f=json&id={second}&{auth}"))
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router answers");
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "a directory is not a track file");
}

#[cfg(unix)]
#[tokio::test]
async fn raw_stream_on_fifo_answers_not_found_without_blocking() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let second_path = media.album_dir.join("02 - Second.mp3");
    std::fs::remove_file(&second_path).expect("remove second file");
    let made = std::process::Command::new("mkfifo").arg(&second_path).status().expect("mkfifo runs");
    assert!(made.success(), "mkfifo succeeds");
    let auth = auth_query("alice", "musicpass");
    let second = media.fixture.track_id("Second Song");
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!("/rest/stream?f=json&id={second}&{auth}"))
        .body(Body::empty())
        .expect("request builds");
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), router(&state).oneshot(request))
        .await
        .expect("fifo stream answers within 5s instead of blocking")
        .expect("router answers");
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "a fifo is not a track file");
}

#[tokio::test]
async fn transcoded_stream_on_directory_answers_not_found() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    if !media.ffmpeg {
        return;
    }
    let second_path = media.album_dir.join("02 - Second.mp3");
    std::fs::remove_file(&second_path).expect("remove second file");
    std::fs::create_dir(&second_path).expect("second path is a directory");
    let auth = auth_query("alice", "musicpass");
    let second = media.fixture.track_id("Second Song");
    let (status, headers, body) =
        call_parts(&state, Method::GET, &format!("/rest/stream?f=json&id={second}&format=opus&{auth}"), &[]).await;
    let text = String::from_utf8_lossy(&body).into_owned();
    assert_ne!(
        header_text(&headers, "content-type").as_deref(),
        Some("audio/ogg"),
        "a directory never transcodes: status {status} headers {headers:?} body {text}"
    );
    assert_eq!(error_code(&text), 70, "transcoded directory code: {text}");
}

fn duplicate_music_password_proxy() -> ApiProxyConfig {
    let dto = ApiProxyConfigDto {
        user: vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                user("alice", "alicepass", Some("musicpass"), true),
                user("mallory", "mallorypass", Some("musicpass"), true),
            ],
        }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    api_proxy
}

#[tokio::test]
async fn duplicate_api_key_is_rejected_not_first_match() {
    let state = test_state(true, false);
    state
        .app_config
        .set_api_proxy_at_startup(duplicate_music_password_proxy())
        .expect("startup tolerates an existing duplicate");
    assert!(state.app_config.api_proxy.load_full().is_some(), "the startup publish stores the config");
    let (_, body) = call(&state, Method::GET, "/rest/ping?f=json&apiKey=musicpass", None).await;
    assert_eq!(error_code(&body), 44);
}

#[tokio::test]
async fn duplicate_music_id_blocks_music_auth_for_both_accounts_only() {
    let state = test_state(true, false);
    let mut alice = user("alice", "alicepass", Some("musicpass"), true);
    alice.music_id = Some("shared-id".to_string());
    let mut mallory = user("mallory", "mallorypass", Some("mallorymusic"), true);
    mallory.music_id = Some(" shared-id ".to_string());
    let dto = ApiProxyConfigDto {
        user: vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![alice, mallory, user("bob", "bobpass", None, true)],
        }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.set_api_proxy_at_startup(api_proxy).expect("startup tolerates an existing duplicate music id");
    state.subsonic_users.seed_accounts_for_test(&[
        ("alice", Some("shared-id")),
        ("mallory", Some("shared-id")),
        ("bob", Some("bob-id")),
    ]);

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("alice", "musicpass")), None).await;
    assert_eq!(error_code(&body), 50, "alice has no music access while the id collides: {body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("mallory", "mallorymusic")), None).await;
    assert_eq!(error_code(&body), 50, "mallory has no music access while the id collides: {body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("bob", "bobpass")), None).await;
    assert_eq!(status_field(&body), "ok", "an unrelated account keeps its music access: {body}");
}

#[tokio::test]
async fn account_without_music_id_has_no_music_access() {
    let state = test_state(true, false);
    let eve = ProxyUserCredentialsDto {
        username: "eve".to_string(),
        password: "evepass".to_string(),
        player_features: Some(PlayerFeaturesDto { music: Some(true), ..Default::default() }),
        ..Default::default()
    };
    let dto = ApiProxyConfigDto {
        user: vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user("alice", "alicepass", Some("musicpass"), true), eve],
        }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.set_api_proxy(api_proxy).expect("an account without a music id publishes");
    state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id")), ("eve", None)]);
    assert!(state.app_config.get_user_credentials("eve").is_some(), "the account stays configured for the proxy APIs");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("eve", "evepass")), None).await;
    assert_eq!(error_code(&body), 50, "an account without a music id has no music access: {body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/ping?f=json&{}", auth_query("alice", "musicpass")), None).await;
    assert_eq!(status_field(&body), "ok", "an account with a music id keeps its music access: {body}");
}

#[tokio::test]
async fn duplicate_subsonic_password_is_a_config_error() {
    let state = test_state(true, false);
    let result = state.app_config.set_api_proxy(duplicate_music_password_proxy());
    let err = result.expect_err("duplicate music passwords must not publish");
    assert!(err.to_string().contains("subsonic_password"), "{err}");
}

#[tokio::test]
async fn token_path_without_token_is_error_10() {
    let state = test_state(true, false);
    let (_, body) = call(&state, Method::GET, &format!("/rest/ping?f=json&u=bob&s={SALT}"), None).await;
    assert_eq!(error_code(&body), 10);
    let (_, body) = call(&state, Method::GET, "/rest/ping?f=json&u=bob&t=abc", None).await;
    assert_eq!(error_code(&body), 10);
}

#[tokio::test]
async fn form_content_type_is_case_insensitive_with_parameters() {
    let state = test_state(true, false);
    let auth = auth_query("bob", "bobpass");
    let request = Request::builder()
        .method(Method::POST)
        .uri("/rest/ping")
        .header("content-type", "Application/X-Www-Form-Urlencoded; charset=UTF-8")
        .body(Body::from(format!("f=json&{auth}")))
        .expect("request builds");
    let response = router(&state).oneshot(request).await.expect("router answers");
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.expect("body reads");
    let body = String::from_utf8(bytes.to_vec()).expect("body is utf8");
    assert_eq!(status_field(&body), "ok");
}

#[test]
fn xml_output_replaces_forbidden_characters() {
    let fixture = json!({"status": "o\u{0}k", "note": "a\u{0}b\u{8}c\u{1f}d\u{fffe}e"});
    let xml = render_xml(fixture.as_object().expect("object")).expect("xml renders");
    assert!(!xml.contains('\u{0}'), "{xml:?}");
    assert!(!xml.contains('\u{8}'), "{xml:?}");
    assert!(!xml.contains('\u{1f}'), "{xml:?}");
    assert!(!xml.contains('\u{fffe}'), "{xml:?}");
    assert!(xml.contains('\u{fffd}'), "{xml:?}");
}

#[tokio::test]
async fn transcode_offset_extension_follows_transcoding_config() {
    let state = test_state(true, false);
    let names = |body: &str| -> Vec<String> {
        payload_of(body)["openSubsonicExtensions"]
            .as_array()
            .expect("extensions array")
            .iter()
            .map(|item| item["name"].as_str().expect("extension name").to_string())
            .collect()
    };
    let (_, body) = call(&state, Method::GET, "/rest/getOpenSubsonicExtensions?f=json", None).await;
    assert_eq!(payload_of(&body)["status"], "ok");
    assert!(names(&body).iter().any(|name| name == "transcodeOffset"));

    {
        let mut config = (*state.app_config.config.load_full()).clone();
        if let Some(subsonic) = config.subsonic.as_mut() {
            subsonic.transcoding = false;
        }
        state.app_config.config.store(Arc::new(config));
    }
    let (_, body) = call(&state, Method::GET, "/rest/getOpenSubsonicExtensions?f=json", None).await;
    let names = names(&body);
    assert!(!names.iter().any(|name| name == "transcodeOffset"), "{names:?}");
    assert!(names.iter().any(|name| name == "formPost"), "{names:?}");
}

#[tokio::test]
async fn default_fixture_has_its_own_storage_dir() {
    let (state, fixture) = state_with_fixture();
    let first = state.app_config.config.load().storage_dir.clone();
    assert_ne!(first, "");
    assert!(std::path::Path::new(&first).is_dir(), "{first}");
    let (other_state, other_fixture) = state_with_fixture();
    let second = other_state.app_config.config.load().storage_dir.clone();
    assert_ne!(second, "");
    assert_ne!(first, second);
    drop(fixture);
    drop(other_fixture);
}

#[tokio::test]
async fn envelope_responses_carry_private_no_store() {
    let state = test_state(true, false);
    let auth = auth_query("bob", "bobpass");
    for uri in [
        format!("/rest/ping?f=json&{auth}"),
        format!("/rest/ping?{auth}"),
        format!("/rest/ping?f=jsonp&callback=app.cb&{auth}"),
        format!("/rest/ping?f=jsonp&callback=bad-name&{auth}"),
        "/rest/ping?f=json".to_string(),
    ] {
        let (_, headers, _) = call_parts(&state, Method::GET, &uri, &[]).await;
        assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-store"), "{uri}");
    }
}

#[tokio::test]
async fn jsonp_bad_callback_keeps_the_original_error() {
    let state = test_state(true, false);
    let wrong = auth_query("bob", "wrong");
    let (_, body) = call(&state, Method::GET, &format!("/rest/ping?f=jsonp&callback=bad-name&{wrong}"), None).await;
    assert_eq!(error_code(&body), 40, "{body}");
    let auth = auth_query("bob", "bobpass");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/stream?f=jsonp&callback=bad-name&id=tr-nope&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
}

#[tokio::test]
async fn password_with_token_or_salt_is_error_43() {
    let legacy_on = test_state(true, true);
    let (_, body) = call(&legacy_on, Method::GET, "/rest/ping?f=json&u=bob&p=bobpass&t=garbage&s=x", None).await;
    assert_eq!(error_code(&body), 43, "{body}");
    let (_, body) = call(&legacy_on, Method::GET, "/rest/ping?f=json&u=bob&p=bobpass&s=x", None).await;
    assert_eq!(error_code(&body), 43, "{body}");

    let legacy_off = test_state(true, false);
    let valid = token("bobpass", SALT);
    let (_, body) =
        call(&legacy_off, Method::GET, &format!("/rest/ping?f=json&u=bob&p=whatever&t={valid}&s={SALT}"), None).await;
    assert_eq!(error_code(&body), 43, "{body}");
}

#[tokio::test]
async fn music_folder_id_malformed_is_a_generic_error() {
    let (state, _fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    for raw in ["abc", "-1"] {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/getStarred?f=json&musicFolderId={raw}&{auth}"), None).await;
        assert_eq!(error_code(&body), 0, "musicFolderId={raw}: {body}");
    }
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred?f=json&musicFolderId=99&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
}

#[tokio::test]
async fn star_unknown_or_directory_id_is_error_70_before_any_change() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let dir_id = fixture.dir_id("/lib/Various Artists");

    let (_, body) = call(&state, Method::GET, &format!("/rest/star?f=json&id={alpha}&id=tr-nope&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    assert!(payload_of(&body)["starred2"].get("song").is_none(), "nothing starred: {body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/star?f=json&id={dir_id}&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");

    // Unstar stays lenient for unknown ids.
    let (_, body) = call(&state, Method::GET, &format!("/rest/unstar?f=json&id=tr-nope&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");

    // A directory can still be rated; that read path stays intact.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/setRating?f=json&id={dir_id}&rating=4&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
}

#[tokio::test]
async fn scrobble_unknown_id_is_error_70_before_counting() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.subsonic_users.set_scrobble_hook(Some(Arc::new(RecordedScrobbles { events: Arc::clone(&events) })));

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={alpha}&id=tr-nope&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert!(payload_of(&body)["song"].get("playCount").is_none(), "not counted: {body}");
    assert_eq!(events.lock().expect("hook lock").len(), 0);

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/scrobble?f=json&id=tr-nope&submission=false&c=PhoneApp&{auth}"),
        None,
    )
    .await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    assert!(payload_of(&body)["nowPlaying"].get("entry").is_none(), "no now playing: {body}");
    assert_eq!(events.lock().expect("hook lock").len(), 0);
}

#[tokio::test]
async fn play_queue_by_index_duplicate_current_keeps_its_rank() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/savePlayQueueByIndex?f=json&id={alpha}&id={beta}&id={alpha}&currentIndex=2&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["playQueueByIndex"]["currentIndex"], 2, "{body}");

    // An unknown queue id rejects the save and keeps the old queue.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/savePlayQueueByIndex?f=json&id={alpha}&id=tr-nope&id={alpha}&currentIndex=2&{auth}"),
        None,
    )
    .await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["playQueueByIndex"]["currentIndex"], 2, "{body}");

    // Hiding the middle track moves the second alpha slot to rank 1
    // in the shown queue; showing it again restores rank 2.
    let without_beta: Vec<String> = fixture
        .index
        .tracks()
        .iter()
        .filter(|track| track.id.as_ref() != beta.as_str())
        .map(|track| track.id.to_string())
        .collect();
    write_target_tracks(&state, "main", &without_beta);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["playQueueByIndex"]["currentIndex"], 1, "{body}");
    write_visible_tracks(&state, &fixture.index);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["playQueueByIndex"]["currentIndex"], 2, "{body}");
}

#[tokio::test]
async fn empty_playlist_name_keeps_the_old_name_and_empty_comment_clears() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&name=Mix&songId={alpha}&{auth}"), None).await;
    let playlist_id = payload_of(&body)["playlist"]["id"].as_str().expect("playlist id").to_string();

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/updatePlaylist?f=json&playlistId={playlist_id}&name=&comment=hi&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    let playlist = payload_of(&body)["playlist"].clone();
    assert_eq!(playlist["name"], "Mix", "{body}");
    assert_eq!(playlist["comment"], "hi", "{body}");

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&playlistId={playlist_id}&name=&songId={alpha}&{auth}"),
        None,
    )
    .await;
    assert_eq!(payload_of(&body)["playlist"]["name"], "Mix", "{body}");

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/updatePlaylist?f=json&playlistId={playlist_id}&comment=&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    assert!(payload_of(&body)["playlist"].get("comment").is_none(), "comment cleared: {body}");
}

fn broken_user_state(storage_dir: &std::path::Path) {
    let stem = hex::encode(blake3::hash(b"music:alice-id").as_bytes());
    let path = storage_dir.join("subsonic").join("users").join(format!("{stem}.db"));
    std::fs::create_dir_all(&path).expect("state path blocks as a directory");
}

#[tokio::test]
async fn user_state_error_hides_the_server_path_from_clients() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    broken_user_state(dir.path());
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(error_code(&body), 0, "{body}");
    let message = payload_of(&body)["error"]["message"].as_str().expect("error message").to_string();
    assert_eq!(message, "Internal server error", "{body}");
    assert!(!body.contains(&*dir.path().to_string_lossy()), "path leaked: {body}");
}

#[tokio::test]
async fn get_indexes_unchanged_check_skips_the_user_state_load() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, _fixture) = state_with_fixture_in(Some(dir.path()));
    broken_user_state(dir.path());
    let auth = auth_query("alice", "musicpass");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getIndexes?f=json&ifModifiedSince=9999999999999&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
}

#[tokio::test]
async fn get_playlist_unknown_id_stays_not_found_on_repeat() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, _fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    for _ in 0..2 {
        let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id=pl-bogus&{auth}"), None).await;
        assert_eq!(error_code(&body), 70, "{body}");
    }
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id=pl-bogus&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
}

#[tokio::test]
async fn lyrics_all_empty_sidecar_answers_no_lyrics() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    write_bytes(&media.album_dir.join("03 - Side.lrc"), b"[00:01.00]\n[00:02.00]\n");
    let auth = auth_query("alice", "musicpass");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/getLyrics?f=json&artist=side%20artist&title=side%20song&{auth}"),
        None,
    )
    .await;
    assert_eq!(payload_of(&body)["lyrics"], json!({}), "{body}");
}

#[tokio::test]
async fn indexes_and_scan_status_carry_one_config_generation() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtists?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["artists"]["ignoredArticles"], "The", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getScanStatus?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["scanStatus"], json!({"scanning": false, "count": fixture.index.track_count()}));
    state.music_index.scan_started();
    let (_, body) = call(&state, Method::GET, &format!("/rest/getScanStatus?f=json&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["scanStatus"],
        json!({"scanning": true, "count": fixture.index.track_count()}),
        "{body}"
    );
    state.music_index.scan_finished();
}

#[tokio::test]
async fn artist_aggregates_follow_visible_tracks() {
    let (state, _fixture, shared) = state_with_shared_album();
    let auth = auth_query("alice", "musicpass");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getArtist?f=json&id={}&{auth}", shared.artist_a), None).await;
    assert_eq!(error_code(&body), 70, "the hidden album artist answers not found: {body}");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getArtist?f=json&id={}&{auth}", shared.artist_b), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let artist = &payload_of(&body)["artist"];
    assert_eq!(artist["id"], shared.artist_b);
    assert_eq!(artist["album"].as_array().expect("album array").len(), 1);
    assert_eq!(artist["album"][0]["id"], shared.shared_album);
    assert_eq!(artist["album"][0]["name"], "Shared");
    assert_eq!(artist["album"][0]["artist"], "Artist B");

    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&query=Alphax&{auth}"), None).await;
    assert_eq!(payload_of(&body)["searchResult3"], json!({}), "search agrees: Artist A is invisible: {body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&query=Shared&{auth}"), None).await;
    let result = &payload_of(&body)["searchResult3"];
    assert_eq!(result["album"].as_array().expect("album array").len(), 1);
    assert_eq!(result["album"][0]["id"], shared.shared_album);
    assert_eq!(result["album"][0]["artist"], "Artist B");
    assert_eq!(result["album"][0]["artistId"], shared.artist_b);
    assert_eq!(result["album"][0]["artists"], json!([{"id": shared.artist_b, "name": "Artist B"}]));

    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&query=Betax&{auth}"), None).await;
    let artists = &payload_of(&body)["searchResult3"]["artist"];
    assert_eq!(artists.as_array().expect("artist array").len(), 1);
    assert_eq!(artists[0]["id"], shared.artist_b);
}

async fn album_list_body(state: &Arc<crate::api::model::AppState>, auth: &str, query: &str) -> String {
    call(state, Method::GET, &format!("/rest/getAlbumList?f=json&{query}&{auth}"), None).await.1
}

#[tokio::test]
async fn album_lists_filter_over_view_values() {
    let (state, _fixture, shared) = state_with_shared_album();
    let auth = auth_query("alice", "musicpass");
    let album_ids = |body: &str| -> Vec<String> {
        payload_of(body)["albumList"]["album"]
            .as_array()
            .map(|albums| albums.iter().filter_map(|album| album["id"].as_str().map(ToString::to_string)).collect())
            .unwrap_or_default()
    };
    let body = album_list_body(&state, &auth, "type=byYear&fromYear=2020&toYear=2020").await;
    assert_eq!(album_ids(&body), vec![shared.shared_album.clone()], "{body}");
    let body = album_list_body(&state, &auth, "type=byYear&fromYear=2024&toYear=2024").await;
    assert_eq!(payload_of(&body)["albumList"], json!({}), "the hidden 2024 track lists nothing: {body}");
    let body = album_list_body(&state, &auth, "type=byGenre&genre=Jazz").await;
    assert_eq!(payload_of(&body)["albumList"], json!({}), "the hidden Jazz track lists nothing: {body}");
    let body = album_list_body(&state, &auth, "type=byGenre&genre=Rock").await;
    assert_eq!(album_ids(&body), vec![shared.shared_album.clone()], "{body}");
    let body = album_list_body(&state, &auth, "type=alphabeticalByName&musicFolderId=2").await;
    assert_eq!(album_ids(&body), vec![shared.shared_album.clone()], "{body}");
    let body = album_list_body(&state, &auth, "type=alphabeticalByName&musicFolderId=1").await;
    assert_eq!(album_ids(&body), vec![shared.other_album.clone()], "{body}");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/search3?f=json&query=Shared&musicFolderId=1&{auth}"), None).await;
    assert_eq!(payload_of(&body)["searchResult3"], json!({}), "folder 1 holds the hidden track only: {body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/search3?f=json&query=Shared&musicFolderId=2&{auth}"), None).await;
    let result = &payload_of(&body)["searchResult3"];
    assert_eq!(result["album"].as_array().expect("album array").len(), 1);
    assert_eq!(result["album"][0]["id"], shared.shared_album);
    assert_eq!(result["song"].as_array().expect("song array").len(), 1);
    assert_eq!(result["song"][0]["id"], shared.visible_track);
}

#[tokio::test]
async fn catalog_change_moves_the_index_stamp_and_scan_count() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getIndexes?f=json&{auth}"), None).await;
    let first = payload_of(&body)["indexes"]["lastModified"].as_i64().expect("index stamp");
    assert!(first > 0);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getScanStatus?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["scanStatus"], json!({"scanning": false, "count": 7}));

    write_target_tracks(&state, "main", &[fixture.track_id("Café Song")]);

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getIndexes?f=json&ifModifiedSince={first}&{auth}"), None).await;
    let indexes = &payload_of(&body)["indexes"];
    let second = indexes["lastModified"].as_i64().expect("index stamp after the catalog change");
    assert!(second > first, "a catalog-only change moves the stamp: first {first} second {second}");
    let artist_ids: Vec<String> = indexes["index"]
        .as_array()
        .expect("index groups")
        .iter()
        .flat_map(|group| group["artist"].as_array().expect("group artists").iter())
        .filter_map(|artist| artist["id"].as_str().map(ToString::to_string))
        .collect();
    assert_eq!(artist_ids, vec![fixture.artist_id("Béatrice")], "only the visible artist stays: {body}");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getIndexes?f=json&ifModifiedSince={second}&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["indexes"],
        json!({"lastModified": second, "ignoredArticles": "The"}),
        "the new stamp settles the unchanged check: {body}"
    );

    let (_, body) = call(&state, Method::GET, &format!("/rest/getScanStatus?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["scanStatus"], json!({"scanning": false, "count": 1}));
}

fn view_target(name: &str, id: u16) -> Arc<ConfigTarget> {
    Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id,
        enabled: true,
        name: name.to_string(),
        options: None,
        sort: None,
        filter: tuliprox_core::model::StagedFilter::default(),
        output: vec![tuliprox_core::model::TargetOutput::Subsonic(
            tuliprox_core::model::SubsonicTargetOutput::default(),
        )],
        rename: None,
        mapping_ids: None,
        mapping: Arc::default(),
        favourites: None,
        processing_order: shared::model::ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    })
}

fn view_track(
    path: &str,
    title: &str,
    artist: &str,
    album: &str,
    genre: &str,
    duration: u32,
    track: u32,
) -> MetadataCacheEntry {
    let mut metadata = fixture_track(path, title, artist, artist, album);
    metadata.genre = Some(genre.to_string());
    metadata.duration_secs = Some(duration);
    metadata.track = Some(track);
    metadata.year = Some(2001);
    fixture_entry(path, metadata)
}

/// Three targets over one index: genre-target holds the Rock tracks
/// (a Genre filter), url-target holds the second folder (a Url
/// directory filter) and empty-target holds nothing. The two music
/// sets overlap on Five only where the filters say so.
fn view_test_state(storage: &std::path::Path) -> (Arc<crate::api::model::AppState>, Fixture) {
    let config = Config {
        subsonic: Some(SubsonicConfig { enabled: true, ignored_articles: "The".to_string(), ..Default::default() }),
        user_access_control: true,
        storage_dir: storage.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let state = create_test_app_state(config);
    let sources = SourcesConfig {
        inputs: vec![Arc::new(ConfigInput {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            ..ConfigInput::default()
        })],
        sources: vec![ConfigSource {
            inputs: vec![Arc::from("musicin")],
            targets: vec![view_target("genre-target", 1), view_target("url-target", 2), view_target("empty-target", 3)],
        }],
        ..Default::default()
    };
    state.app_config.sources.store(Arc::new(sources));
    let dto = ApiProxyConfigDto {
        user: vec![
            TargetUserDto {
                target: "genre-target".to_string(),
                credentials: vec![user("genreuser", "genpass", None, true)],
            },
            TargetUserDto {
                target: "url-target".to_string(),
                credentials: vec![user("urluser", "urlpass", None, true)],
            },
            TargetUserDto {
                target: "empty-target".to_string(),
                credentials: vec![user("emptyuser", "emptypass", None, true)],
            },
        ],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    state.subsonic_users.seed_accounts_for_test(&[
        ("genreuser", Some("genreuser-id")),
        ("urluser", Some("urluser-id")),
        ("emptyuser", Some("emptyuser-id")),
    ]);

    let entries = vec![
        view_track("/one/Artist A/Alpha/01 - One.mp3", "One", "Artist A", "Alpha", "Rock", 100, 1),
        view_track("/one/Artist A/Alpha/02 - Two.mp3", "Two", "Artist A", "Alpha", "Rock", 200, 2),
        view_track("/one/Artist A/Alpha/03 - Three.mp3", "Three", "Artist A", "Alpha", "Jazz", 300, 3),
        view_track("/one/Artist B/Beta/01 - Four.mp3", "Four", "Artist B", "Beta", "Jazz", 50, 1),
        view_track("/two/Artist C/Gamma/01 - Five.mp3", "Five", "Artist C", "Gamma", "Rock", 70, 1),
        view_track("/two/Artist C/Gamma/02 - Six.mp3", "Six", "Artist C", "Gamma", "Pop", 80, 2),
    ];
    let dirs = vec![
        MusicScanDir {
            path: "/one".to_string(),
            name: "one".to_string(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        },
        MusicScanDir {
            path: "/two".to_string(),
            name: "two".to_string(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        },
    ];
    let index = MusicIndex::build(&entries, &dirs, "The");
    let fixture = Fixture { index: Arc::new(index.clone()), _storage_dir: None };
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index));
    write_target_tracks(
        &state,
        "genre-target",
        &[fixture.track_id("One"), fixture.track_id("Two"), fixture.track_id("Five")],
    );
    write_target_tracks(&state, "url-target", &[fixture.track_id("Five"), fixture.track_id("Six")]);
    (state, fixture)
}

fn names_of(values: &Value) -> Vec<String> {
    values.as_array().map_or_else(Vec::new, |items| {
        items.iter().filter_map(|item| item["name"].as_str().map(str::to_string)).collect()
    })
}

fn titles_of(values: &Value) -> Vec<String> {
    values.as_array().map_or_else(Vec::new, |items| {
        items.iter().filter_map(|item| item["title"].as_str().map(str::to_string)).collect()
    })
}

fn sorted_ids(values: &Value) -> Vec<String> {
    let mut ids: Vec<String> = values.as_array().map_or_else(Vec::new, |items| {
        items.iter().filter_map(|item| item["id"].as_str().map(str::to_string)).collect()
    });
    ids.sort();
    ids
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn subsonic_view_serves_each_target_its_own_catalog() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = view_test_state(dir.path());
    let genre = auth_query("genreuser", "genpass");
    let url = auth_query("urluser", "urlpass");
    let alpha = fixture.album_id("Alpha");
    let beta = fixture.album_id("Beta");
    let artist_a = fixture.artist_id("Artist A");
    let artist_b = fixture.artist_id("Artist B");

    // Genre target: folders with a Rock track, Rock counts only.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicFolders?f=json&{genre}"), None).await;
    assert_eq!(
        payload_of(&body)["musicFolders"],
        json!({"musicFolder": [{"id": 1, "name": "one"}, {"id": 2, "name": "two"}]}),
        "{body}"
    );
    let (_, body) = call(&state, Method::GET, &format!("/rest/getGenres?f=json&{genre}"), None).await;
    assert_eq!(
        payload_of(&body)["genres"],
        json!({"genre": [{"value": "Rock", "songCount": 3, "albumCount": 2}]}),
        "{body}"
    );

    // Url target: only the second folder, its genres and artist.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicFolders?f=json&{url}"), None).await;
    assert_eq!(payload_of(&body)["musicFolders"], json!({"musicFolder": [{"id": 2, "name": "two"}]}), "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getGenres?f=json&{url}"), None).await;
    assert_eq!(
        payload_of(&body)["genres"],
        json!({"genre": [
            {"value": "Pop", "songCount": 1, "albumCount": 1},
            {"value": "Rock", "songCount": 1, "albumCount": 1}
        ]}),
        "{body}"
    );

    // Artists and indexes: genre sees A and C, url sees C only.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtists?f=json&{genre}"), None).await;
    let mut names: Vec<String> = payload_of(&body)["artists"]["index"]
        .as_array()
        .expect("index groups")
        .iter()
        .flat_map(|group| group["artist"].as_array().expect("artists").iter())
        .map(|artist| artist["name"].as_str().expect("artist name").to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["Artist A".to_string(), "Artist C".to_string()], "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtists?f=json&{url}"), None).await;
    assert_eq!(payload_of(&body)["artists"]["index"][0]["artist"][0]["name"], "Artist C", "{body}");
    assert_eq!(payload_of(&body)["artists"]["index"][0]["artist"][0]["albumCount"], 1, "{body}");

    // Album lists carry visible counts and durations only.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=alphabeticalByName&{genre}"), None).await;
    let albums = &payload_of(&body)["albumList2"]["album"];
    assert_eq!(names_of(albums), vec!["Alpha".to_string(), "Gamma".to_string()], "{body}");
    assert_eq!(albums[0]["songCount"], 2, "Alpha holds 2 of 3 tracks for the genre target: {body}");
    assert_eq!(albums[0]["duration"], 300, "{body}");
    assert_eq!(albums[1]["songCount"], 1, "{body}");
    assert_eq!(albums[1]["duration"], 70, "{body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=alphabeticalByName&{url}"), None).await;
    let albums = &payload_of(&body)["albumList2"]["album"];
    assert_eq!(names_of(albums), vec!["Gamma".to_string()], "{body}");
    assert_eq!(albums[0]["songCount"], 2, "{body}");
    assert_eq!(albums[0]["duration"], 150, "{body}");

    // Album and artist pages filter songs and albums to the view.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbum?f=json&id={alpha}&{genre}"), None).await;
    assert_eq!(payload_of(&body)["album"]["songCount"], 2, "{body}");
    assert_eq!(payload_of(&body)["album"]["duration"], 300, "{body}");
    assert_eq!(titles_of(&payload_of(&body)["album"]["song"]), vec!["One".to_string(), "Two".to_string()], "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbum?f=json&id={beta}&{genre}"), None).await;
    assert_eq!(error_code(&body), 70, "invisible album answers not found: {body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbum?f=json&id={alpha}&{url}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtist?f=json&id={artist_a}&{genre}"), None).await;
    assert_eq!(payload_of(&body)["artist"]["albumCount"], 1, "{body}");
    assert_eq!(payload_of(&body)["artist"]["album"][0]["songCount"], 2, "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtist?f=json&id={artist_b}&{genre}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");

    // Directory browsing: folder one lists only the Artist A branch
    // for the genre target, and the invisible album answers 70.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicDirectory?f=json&id=1&{genre}"), None).await;
    assert_eq!(titles_of(&payload_of(&body)["directory"]["child"]), vec!["Artist A".to_string()], "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicDirectory?f=json&id={beta}&{genre}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getMusicDirectory?f=json&id={alpha}&{genre}"), None).await;
    assert_eq!(
        titles_of(&payload_of(&body)["directory"]["child"]),
        vec!["One".to_string(), "Two".to_string()],
        "{body}"
    );

    // Random, genre songs and search stay inside each view.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getRandomSongs?f=json&size=10&genre=Rock&{genre}"), None).await;
    assert_eq!(
        sorted_ids(&payload_of(&body)["randomSongs"]["song"]),
        {
            let mut ids = vec![fixture.track_id("One"), fixture.track_id("Two"), fixture.track_id("Five")];
            ids.sort();
            ids
        },
        "{body}"
    );
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getSongsByGenre?f=json&genre=Rock&count=10&{genre}"), None).await;
    assert_eq!(
        titles_of(&payload_of(&body)["songsByGenre"]["song"]),
        vec!["Five".to_string(), "One".to_string(), "Two".to_string()],
        "{body}"
    );
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getSongsByGenre?f=json&genre=Jazz&count=10&{genre}"), None).await;
    assert!(payload_of(&body)["songsByGenre"].get("song").is_none(), "Jazz is invisible to the genre target: {body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getRandomSongs?f=json&size=10&{url}"), None).await;
    assert_eq!(
        sorted_ids(&payload_of(&body)["randomSongs"]["song"]),
        {
            let mut ids = vec![fixture.track_id("Five"), fixture.track_id("Six")];
            ids.sort();
            ids
        },
        "{body}"
    );

    let search_all = "artistCount=20&albumCount=20&songCount=20&query=";
    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&{search_all}&{genre}"), None).await;
    assert_eq!(payload_of(&body)["searchResult3"]["artist"].as_array().expect("artists").len(), 2, "{body}");
    assert_eq!(payload_of(&body)["searchResult3"]["album"].as_array().expect("albums").len(), 2, "{body}");
    assert_eq!(payload_of(&body)["searchResult3"]["song"].as_array().expect("songs").len(), 3, "{body}");
    assert_eq!(payload_of(&body)["searchResult3"]["album"][0]["songCount"], 2, "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&{search_all}&{url}"), None).await;
    assert_eq!(payload_of(&body)["searchResult3"]["artist"].as_array().expect("artists").len(), 1, "{body}");
    assert_eq!(payload_of(&body)["searchResult3"]["album"].as_array().expect("albums").len(), 1, "{body}");
    assert_eq!(payload_of(&body)["searchResult3"]["song"].as_array().expect("songs").len(), 2, "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/search2?f=json&query=Beta&{genre}"), None).await;
    assert!(payload_of(&body)["searchResult2"].get("artist").is_none(), "{body}");
    assert!(payload_of(&body)["searchResult2"].get("album").is_none(), "{body}");
    assert!(payload_of(&body)["searchResult2"].get("song").is_none(), "{body}");

    // The folder filter stays on top of the view: it narrows inside
    // the view and answers 70 for a folder outside the view.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/getSongsByGenre?f=json&genre=Rock&count=10&musicFolderId=2&{genre}"),
        None,
    )
    .await;
    assert_eq!(titles_of(&payload_of(&body)["songsByGenre"]["song"]), vec!["Five".to_string()], "{body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getRandomSongs?f=json&size=10&musicFolderId=1&{url}"), None).await;
    assert_eq!(error_code(&body), 70, "folder one is outside the url target view: {body}");
}

#[tokio::test]
async fn subsonic_view_empty_target_and_starred_filter() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = view_test_state(dir.path());
    let genre = auth_query("genreuser", "genpass");
    let empty = auth_query("emptyuser", "emptypass");
    let alpha = fixture.album_id("Alpha");
    let beta = fixture.album_id("Beta");

    // The empty target answers empty lists without errors.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicFolders?f=json&{empty}"), None).await;
    assert_eq!(payload_of(&body)["musicFolders"], json!({}), "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getGenres?f=json&{empty}"), None).await;
    assert_eq!(payload_of(&body)["genres"], json!({}), "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getArtists?f=json&{empty}"), None).await;
    assert!(payload_of(&body)["artists"].get("index").is_none(), "{body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=alphabeticalByName&{empty}"), None).await;
    assert!(payload_of(&body)["albumList2"].get("album").is_none(), "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/search3?f=json&query=&{empty}"), None).await;
    assert_eq!(payload_of(&body)["searchResult3"], json!({}), "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbum?f=json&id={alpha}&{empty}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");

    // Stars of invisible items stay hidden but are not deleted. The
    // hidden stars are set while the genre target still holds them;
    // a star call on an invisible id now answers 70 instead.
    let five = fixture.track_id("Five");
    let three = fixture.track_id("Three");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/star?f=json&id={five}&albumId={alpha}&{genre}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let all_ids: Vec<String> = fixture.index.tracks().iter().map(|track| track.id.to_string()).collect();
    write_target_tracks(&state, "genre-target", &all_ids);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/star?f=json&id={three}&albumId={beta}&{genre}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    write_target_tracks(&state, "genre-target", &[fixture.track_id("One"), fixture.track_id("Two"), five.clone()]);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{genre}"), None).await;
    assert_eq!(titles_of(&payload_of(&body)["starred2"]["song"]), vec!["Five".to_string()], "{body}");
    assert_eq!(names_of(&payload_of(&body)["starred2"]["album"]), vec!["Alpha".to_string()], "{body}");
    assert_eq!(payload_of(&body)["starred2"]["album"][0]["songCount"], 2, "{body}");
    assert!(payload_of(&body)["starred2"].get("artist").is_none(), "{body}");
}

/// Track ids of the fixture titles the main target keeps.
fn kept_ids(fixture: &Fixture, titles: &[&str]) -> Vec<String> {
    titles.iter().map(|title| fixture.track_id(title)).collect()
}

/// Hides every fixture track outside `titles` from the main target.
fn hide_except(state: &Arc<crate::api::model::AppState>, fixture: &Fixture, titles: &[&str]) {
    write_target_tracks(state, "main", &kept_ids(fixture, titles));
}

/// Asserts one invisible id answers exactly like an unknown id.
async fn assert_same_as_unknown(
    state: &Arc<crate::api::model::AppState>,
    invisible_uri: &str,
    unknown_uri: &str,
    label: &str,
) {
    let (status, body) = call(state, Method::GET, invisible_uri, None).await;
    let (unknown_status, unknown_body) = call(state, Method::GET, unknown_uri, None).await;
    assert_eq!(status, unknown_status, "{label}: {body}");
    assert_eq!(body, unknown_body, "{label}");
    assert_eq!(error_code(&body), 70, "{label}: {body}");
}

#[tokio::test]
async fn guessed_ids_answer_like_unknown_on_read_endpoints() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    // Hits keeps Alpha and The Echoes keeps Abbey One; Beta Song,
    // the Zoo album and directory, Artist B and Root Artist are out.
    hide_except(&state, &fixture, &["Alpha Song", "Café Song", "Abbey One"]);
    let beta = fixture.track_id("Beta Song");
    let zoo_album = fixture.album_id("Zoo");
    let artist_b = fixture.artist_id("Artist B");
    let zoo_dir = fixture.dir_id("/lib/The Echoes/Zoo");

    let pairs: Vec<(&str, &str, String, String)> = vec![
        ("getSong", "getSong", format!("id={beta}"), "id=tr-nope".into()),
        ("getAlbum", "getAlbum", format!("id={zoo_album}"), "id=al-nope".into()),
        ("getArtist", "getArtist", format!("id={artist_b}"), "id=ar-nope".into()),
        ("getMusicDirectory", "dir", format!("id={zoo_dir}"), "id=di-nope".into()),
        ("getMusicDirectory", "album", format!("id={zoo_album}"), "id=al-nope".into()),
        ("getMusicDirectory", "artist", format!("id={artist_b}"), "id=ar-nope".into()),
        ("getLyricsBySongId", "getLyricsBySongId", format!("id={beta}"), "id=tr-nope".into()),
        ("getArtistInfo", "getArtistInfo", format!("id={artist_b}"), "id=ar-nope".into()),
        ("getArtistInfo2", "getArtistInfo2", format!("id={artist_b}"), "id=ar-nope".into()),
        ("getAlbumInfo", "getAlbumInfo", format!("id={zoo_album}"), "id=al-nope".into()),
        ("getAlbumInfo2", "getAlbumInfo2", format!("id={zoo_album}"), "id=al-nope".into()),
        ("getSimilarSongs", "getSimilarSongs", format!("id={beta}"), "id=tr-nope".into()),
        ("getSimilarSongs2", "getSimilarSongs2", format!("id={beta}"), "id=tr-nope".into()),
        ("getTopSongs", "getTopSongs", format!("id={artist_b}"), "id=ar-nope".into()),
        ("stream", "stream", format!("id={beta}"), "id=tr-nope".into()),
        ("download", "download", format!("id={beta}"), "id=tr-nope".into()),
        ("getCoverArt", "track", format!("id={beta}"), "id=tr-nope".into()),
        ("getCoverArt", "album", format!("id={zoo_album}"), "id=al-nope".into()),
        ("getCoverArt", "artist", format!("id={artist_b}"), "id=ar-nope".into()),
        ("getCoverArt", "dir", format!("id={zoo_dir}"), "id=di-nope".into()),
    ];
    for (endpoint, kind, invisible, unknown) in pairs {
        assert_same_as_unknown(
            &state,
            &format!("/rest/{endpoint}?f=json&{invisible}&{auth}"),
            &format!("/rest/{endpoint}?f=json&{unknown}&{auth}"),
            &format!("{endpoint} {kind}"),
        )
        .await;
    }

    // XML answers match too, byte for byte.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?id={beta}&{auth}"), None).await;
    let (_, unknown_body) = call(&state, Method::GET, &format!("/rest/getSong?id=tr-nope&{auth}"), None).await;
    assert_eq!(body, unknown_body);
    assert!(body.contains("code=\"70\""), "{body}");

    // getLyrics by artist and title finds no invisible track, like
    // an unknown artist.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyrics?f=json&artist=Artist+B&title=Beta+Song&{auth}"), None)
            .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    assert!(payload_of(&body)["lyrics"].get("value").is_none(), "{body}");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn guessed_ids_write_nothing_on_user_endpoints() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let zoo_album = fixture.album_id("Zoo");
    let artist_b = fixture.artist_id("Artist B");
    let zoo_dir = fixture.dir_id("/lib/The Echoes/Zoo");
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    state.subsonic_users.set_scrobble_hook(Some(Arc::new(RecordedScrobbles { events: Arc::clone(&events) })));

    // Visible starting state: one playlist and one queue entry.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&name=Mix&songId={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let playlist_id = payload_of(&body)["playlist"]["id"].as_str().expect("playlist id").to_string();
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/savePlayQueue?f=json&id={alpha}&current={alpha}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");

    hide_except(&state, &fixture, &["Alpha Song", "Café Song", "Abbey One"]);

    // Star rejects all three id kinds and a mixed call atomically.
    for uri in [
        format!("/rest/star?f=json&id={beta}&{auth}"),
        format!("/rest/star?f=json&albumId={zoo_album}&{auth}"),
        format!("/rest/star?f=json&artistId={artist_b}&{auth}"),
        format!("/rest/star?f=json&id={alpha}&id={beta}&{auth}"),
    ] {
        let (_, body) = call(&state, Method::GET, &uri, None).await;
        assert_eq!(error_code(&body), 70, "{body}");
    }
    assert_same_as_unknown(
        &state,
        &format!("/rest/star?f=json&id={beta}&{auth}"),
        &format!("/rest/star?f=json&id=tr-nope&{auth}"),
        "star",
    )
    .await;
    // Unstar answers like an unknown id and writes nothing.
    let (status, body) = call(&state, Method::GET, &format!("/rest/unstar?f=json&id={beta}&{auth}"), None).await;
    let (unknown_status, unknown_body) =
        call(&state, Method::GET, &format!("/rest/unstar?f=json&id=tr-nope&{auth}"), None).await;
    assert_eq!(status, unknown_status);
    assert_eq!(body, unknown_body);
    assert_eq!(status_field(&body), "ok", "{body}");

    // Rating rejects track, album, artist and directory ids.
    for id in [&beta, &zoo_album, &artist_b, &zoo_dir] {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/setRating?f=json&id={id}&rating=5&{auth}"), None).await;
        assert_eq!(error_code(&body), 70, "{body}");
    }

    // Scrobble rejects both submission modes and fires no event.
    for extra in ["", "&submission=true", "&submission=false&c=PhoneApp"] {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={beta}{extra}&{auth}"), None).await;
        assert_eq!(error_code(&body), 70, "{body}");
    }
    assert_eq!(events.lock().expect("hook lock").len(), 0);

    // Playlist writes reject invisible song ids in every list.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createPlaylist?f=json&name=Nope&songId={beta}&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&playlistId={playlist_id}&songId={beta}&{auth}"),
        None,
    )
    .await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/updatePlaylist?f=json&playlistId={playlist_id}&songIdToAdd={beta}&{auth}"),
        None,
    )
    .await;
    assert_eq!(error_code(&body), 70, "{body}");

    // Queue saves and bookmarks reject invisible ids.
    let (_, body) = call(&state, Method::GET, &format!("/rest/savePlayQueue?f=json&id={beta}&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/savePlayQueueByIndex?f=json&id={beta}&currentIndex=0&{auth}"), None)
            .await;
    assert_eq!(error_code(&body), 70, "{body}");
    assert_same_as_unknown(
        &state,
        &format!("/rest/savePlayQueue?f=json&id={beta}&{auth}"),
        &format!("/rest/savePlayQueue?f=json&id=tr-nope&{auth}"),
        "savePlayQueue",
    )
    .await;
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/createBookmark?f=json&id={beta}&position=10&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");

    // Nothing was written: the stored state still holds only the
    // visible starting state built above.
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert!(data.starred.is_empty(), "starred: {:?}", data.starred);
    assert!(data.ratings.is_empty(), "ratings: {:?}", data.ratings);
    assert!(data.plays.is_empty(), "plays: {:?}", data.plays);
    assert!(data.bookmarks.is_empty(), "bookmarks: {:?}", data.bookmarks);
    assert_eq!(data.playlists.len(), 1);
    assert_eq!(data.playlists[0].entries, vec![alpha.clone()]);
    assert_eq!(
        data.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect::<Vec<_>>(),
        vec![alpha.clone()]
    );
    assert_eq!(
        data.play_queue.current_entry_id.and_then(|id| data
            .play_queue
            .entries
            .iter()
            .find(|entry| entry.entry_id == id)
            .map(|entry| entry.track_id.as_str())),
        Some(alpha.as_str())
    );

    // After the target carries Beta again, no rejected write shows.
    write_visible_tracks(&state, &fixture.index);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={beta}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let song = &payload_of(&body)["song"];
    assert!(song.get("userRating").is_none(), "no rating written: {body}");
    assert!(song.get("playCount").is_none(), "no play counted: {body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    assert!(payload_of(&body)["starred2"].get("song").is_none(), "nothing starred: {body}");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn hidden_entries_stay_stored_and_return() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let cafe = fixture.track_id("Café Song");
    let zoo_album = fixture.album_id("Zoo");
    let root_artist = fixture.artist_id("Root Artist");

    // Build per-user state while every track is visible.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/star?f=json&id={beta}&albumId={zoo_album}&artistId={root_artist}&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/setRating?f=json&id={beta}&rating=4&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={beta}&c=tester&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/scrobble?f=json&id={beta}&submission=false&c=PhoneApp&{auth}"), None)
            .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&name=Mix&songId={alpha}&songId={beta}&songId={cafe}&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let playlist_id = payload_of(&body)["playlist"]["id"].as_str().expect("playlist id").to_string();
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/savePlayQueue?f=json&id={alpha}&id={beta}&current={beta}&position=700&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createBookmark?f=json&id={beta}&position=42000&comment=later&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");

    hide_except(&state, &fixture, &["Alpha Song", "Café Song", "Abbey One", "Abbey Two"]);

    // Readers filter the hidden entries and recompute counts.
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    let starred = &payload_of(&body)["starred2"];
    assert!(starred.get("song").is_none(), "hidden song filtered: {body}");
    assert!(starred.get("album").is_none(), "hidden album filtered: {body}");
    assert!(starred.get("artist").is_none(), "hidden artist filtered: {body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{auth}"), None).await;
    let listed = &payload_of(&body)["playlists"]["playlist"][0];
    assert_eq!(listed["songCount"], 2, "{body}");
    assert_eq!(listed["duration"], 390, "{body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    let playlist = &payload_of(&body)["playlist"];
    assert_eq!(playlist["songCount"], 2, "{body}");
    assert_eq!(playlist["duration"], 390, "{body}");
    assert_eq!(ids_at(&playlist["entry"]), vec![alpha.clone(), cafe.clone()]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueue?f=json&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let queue = &payload_of(&body)["playQueue"];
    assert_eq!(ids_at(&queue["entry"]), vec![alpha.clone()]);
    assert!(queue.get("current").is_none(), "hidden current is omitted: {body}");
    assert!(queue.get("position").is_none(), "no position without a visible current: {body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    let by_index = &payload_of(&body)["playQueueByIndex"];
    assert_eq!(ids_at(&by_index["entry"]), vec![alpha.clone()]);
    assert!(by_index.get("currentIndex").is_none(), "{body}");
    assert!(by_index.get("position").is_none(), "{body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getBookmarks?f=json&{auth}"), None).await;
    assert_eq!(payload_of(&body)["bookmarks"], json!({}), "{body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    assert_eq!(payload_of(&body)["nowPlaying"], json!({}), "hidden entry filtered: {body}");

    // The stored state still holds every hidden entry.
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.starred.len(), 3);
    assert!(data.starred.contains_key(beta.as_str()));
    assert!(data.starred.contains_key(zoo_album.as_str()));
    assert!(data.starred.contains_key(root_artist.as_str()));
    assert_eq!(data.ratings.get(beta.as_str()), Some(&4));
    assert_eq!(data.plays.get(beta.as_str()).map(|stat| stat.count), Some(1));
    assert!(data.bookmarks.contains_key(beta.as_str()));
    assert_eq!(
        data.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect::<Vec<_>>(),
        vec![alpha.clone(), beta.clone()]
    );
    assert_eq!(
        data.play_queue.current_entry_id.and_then(|id| data
            .play_queue
            .entries
            .iter()
            .find(|entry| entry.entry_id == id)
            .map(|entry| entry.track_id.as_str())),
        Some(beta.as_str())
    );
    assert_eq!(data.playlists[0].entries, vec![alpha.clone(), beta.clone(), cafe.clone()]);

    // Deleting a hidden bookmark answers ok and keeps it stored.
    let (_, body) = call(&state, Method::GET, &format!("/rest/deleteBookmark?f=json&id={beta}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert!(data.bookmarks.contains_key(beta.as_str()), "hidden bookmark kept");

    // When the target carries the tracks again, everything returns.
    write_visible_tracks(&state, &fixture.index);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    let starred = &payload_of(&body)["starred2"];
    assert_eq!(ids_at(&starred["song"]), vec![beta.clone()]);
    assert_eq!(ids_at(&starred["album"]), vec![zoo_album.clone()]);
    assert_eq!(ids_at(&starred["artist"]), vec![root_artist.clone()]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    let playlist = &payload_of(&body)["playlist"];
    assert_eq!(playlist["songCount"], 3, "{body}");
    assert_eq!(playlist["duration"], 590, "{body}");
    assert_eq!(ids_at(&playlist["entry"]), vec![alpha.clone(), beta.clone(), cafe.clone()]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueue?f=json&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let queue = &payload_of(&body)["playQueue"];
    assert_eq!(ids_at(&queue["entry"]), vec![alpha.clone(), beta.clone()]);
    assert_eq!(queue["current"], beta.as_str(), "{body}");
    assert_eq!(queue["position"], 700, "the stored offset returns with the visible current: {body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getBookmarks?f=json&{auth}"), None).await;
    let bookmark = &payload_of(&body)["bookmarks"]["bookmark"][0];
    assert_eq!(bookmark["entry"]["id"], beta.as_str(), "{body}");
    assert_eq!(bookmark["position"], 42000, "{body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    assert_eq!(ids_at(&payload_of(&body)["nowPlaying"]["entry"]), vec![beta.clone()], "{body}");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={beta}&{auth}"), None).await;
    let song = &payload_of(&body)["song"];
    assert_eq!(song["userRating"], 4, "{body}");
    assert_eq!(song["playCount"], 1, "{body}");
}

#[tokio::test]
async fn update_playlist_index_addresses_shown_entries() {
    let (state, fixture) = state_with_fixture();
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let cafe = fixture.track_id("Café Song");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&name=Mix&songId={alpha}&songId={beta}&songId={cafe}&{auth}"),
        None,
    )
    .await;
    let playlist_id = payload_of(&body)["playlist"]["id"].as_str().expect("playlist id").to_string();

    hide_except(&state, &fixture, &["Alpha Song", "Café Song", "Abbey One", "Abbey Two", "Zoo Song", "Loose Song"]);
    // Shown entries are Alpha and Café; index 1 removes Café and
    // leaves the hidden Beta slot stored.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/updatePlaylist?f=json&playlistId={playlist_id}&songIndexToRemove=1&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let data = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.playlists[0].entries, vec![alpha.clone(), beta.clone()]);

    write_visible_tracks(&state, &fixture.index);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{auth}"), None).await;
    assert_eq!(ids_at(&payload_of(&body)["playlist"]["entry"]), vec![alpha, beta]);
}

#[tokio::test]
async fn public_playlist_of_other_target_filtered_by_viewer() {
    let (state, fixture) = state_with_fixture();
    let alice = auth_query("alice", "musicpass");
    let mallory = auth_query("mallory", "mallorymusic");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");

    // Mallory in the other target backfills a public playlist while
    // her target still holds both tracks.
    write_target_tracks(&state, "other", &[alpha.clone(), beta.clone()]);
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&name=Shared&songId={alpha}&songId={beta}&{mallory}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let playlist_id = payload_of(&body)["playlist"]["id"].as_str().expect("playlist id").to_string();
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/updatePlaylist?f=json&playlistId={playlist_id}&public=true&{mallory}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");

    // Now the other target holds only Beta and main holds only Alpha.
    write_target_tracks(&state, "other", std::slice::from_ref(&beta));
    hide_except(&state, &fixture, &["Alpha Song", "Café Song", "Abbey One"]);

    // The viewer view decides: Alice sees Alpha, Mallory sees Beta.
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{alice}"), None).await;
    let playlist = &payload_of(&body)["playlist"];
    assert_eq!(playlist["owner"], "mallory", "{body}");
    assert_eq!(playlist["songCount"], 1, "{body}");
    assert_eq!(playlist["duration"], 180, "{body}");
    assert_eq!(ids_at(&playlist["entry"]), vec![alpha.clone()]);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{alice}"), None).await;
    let listed = payload_of(&body)["playlists"]["playlist"]
        .as_array()
        .expect("playlists")
        .iter()
        .find(|item| item["id"] == playlist_id.as_str())
        .expect("public playlist listed")
        .clone();
    assert_eq!(listed["songCount"], 1, "{body}");
    assert_eq!(listed["duration"], 180, "{body}");

    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{mallory}"), None).await;
    let own = &payload_of(&body)["playlist"];
    assert_eq!(own["songCount"], 1, "{body}");
    assert_eq!(own["duration"], 200, "{body}");
    assert_eq!(ids_at(&own["entry"]), vec![beta.clone()]);

    // Showing both tracks again restores the full playlist for both.
    write_visible_tracks(&state, &fixture.index);
    write_target_tracks(&state, "other", &[alpha.clone(), beta.clone()]);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id={playlist_id}&{alice}"), None).await;
    assert_eq!(ids_at(&payload_of(&body)["playlist"]["entry"]), vec![alpha, beta], "{body}");
}

#[tokio::test]
async fn guessed_ids_answer_like_unknown_on_media_endpoints() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let song = media.fixture.track_id("Song One");
    let kept: Vec<String> = media
        .fixture
        .index
        .tracks()
        .iter()
        .filter(|track| track.id.as_ref() != song.as_str())
        .map(|track| track.id.to_string())
        .collect();
    write_target_tracks(&state, "main", &kept);

    for endpoint in ["stream", "download", "getCoverArt"] {
        let (status, _, body) =
            call_parts(&state, Method::GET, &format!("/rest/{endpoint}?id={song}&f=json&{auth}"), &[]).await;
        let (unknown_status, _, unknown_body) =
            call_parts(&state, Method::GET, &format!("/rest/{endpoint}?id=tr-nope&f=json&{auth}"), &[]).await;
        assert_eq!(status, unknown_status, "{endpoint}");
        assert_eq!(body, unknown_body, "{endpoint}");
        assert_eq!(error_code(std::str::from_utf8(&body).expect("utf8")), 70, "{endpoint}");
    }

    let (_, body) = call(&state, Method::GET, &format!("/rest/getLyricsBySongId?f=json&id={song}&{auth}"), None).await;
    assert_eq!(error_code(&body), 70, "{body}");
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyrics?f=json&artist=Artist&title=Song+One&{auth}"), None).await;
    assert!(payload_of(&body)["lyrics"].get("value").is_none(), "hidden lyrics filtered: {body}");

    // With the track visible again the embedded lyrics return.
    write_visible_tracks(&state, &media.fixture.index);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/getLyrics?f=json&artist=Artist&title=Song+One&{auth}"), None).await;
    let value = payload_of(&body)["lyrics"]["value"].as_str().expect("lyrics value").to_string();
    assert!(value.contains("embedded line one"), "{body}");
}

#[tokio::test]
async fn album_list_highest_tie_break_uses_the_visible_sort_name() {
    let mut hidden = fixture_track(
        "/one/Artist A/Shared/01 - Hidden.mp3",
        "Hidden Song",
        "Artist A",
        "Artist A",
        "AAA Hidden Album",
    );
    hidden.mb_album_id = Some("mb-tie-break".to_string());
    hidden.album_sort = Some("AAA Hidden".to_string());
    hidden.track = Some(1);
    let mut visible =
        fixture_track("/two/Artist B/Shared/01 - Visible.mp3", "Visible Song", "Artist B", "Artist B", "ZZZ Visible");
    visible.mb_album_id = Some("mb-tie-break".to_string());
    visible.track = Some(1);
    let mut middle =
        fixture_track("/one/Artist C/MMM Album/01 - Middle.mp3", "Middle Song", "Artist C", "Artist C", "MMM Album");
    middle.track = Some(1);
    let index = MusicIndex::build(
        &[
            fixture_entry("/one/Artist A/Shared/01 - Hidden.mp3", hidden),
            fixture_entry("/two/Artist B/Shared/01 - Visible.mp3", visible),
            fixture_entry("/one/Artist C/MMM Album/01 - Middle.mp3", middle),
        ],
        &[music_dir("/one".to_string()), music_dir("/two".to_string())],
        "The",
    );
    let (state, fixture) = state_with_index(index);
    let visible_track = fixture.track_id("Visible Song");
    let middle_track = fixture.track_id("Middle Song");
    let shared_idx =
        fixture.index.tracks().iter().find(|track| track.title.as_ref() == "Visible Song").expect("track").album_id;
    let shared_album = fixture.index.albums()[shared_idx].id.to_string();
    let mmm_idx =
        fixture.index.tracks().iter().find(|track| track.title.as_ref() == "Middle Song").expect("track").album_id;
    let mmm_album = fixture.index.albums()[mmm_idx].id.to_string();
    // The global album sorts by the hidden track sort tag; the view
    // album sorts by the visible track label.
    assert_eq!(fixture.index.albums()[shared_idx].sort_name.as_ref(), "AAA Hidden");
    let view = crate::api::model::MusicView::build(
        Arc::clone(&fixture.index),
        Arc::new(crate::api::model::TargetMusicSet::new(vec![visible_track.clone(), middle_track.clone()])),
    );
    assert_eq!(view.album_by_id(&shared_album).expect("view album").sort_name.as_ref(), "ZZZ Visible");
    assert_eq!(view.album_by_id(&mmm_album).expect("view album").sort_name.as_ref(), "MMM Album");
    write_target_tracks(&state, "main", &[visible_track, middle_track]);
    let auth = auth_query("alice", "musicpass");
    for album in [&shared_album, &mmm_album] {
        let (_, body) =
            call(&state, Method::GET, &format!("/rest/setRating?f=json&id={album}&rating=5&{auth}"), None).await;
        assert_eq!(status_field(&body), "ok", "{body}");
    }
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=highest&{auth}"), None).await;
    assert_eq!(album_ids_of(&body, "albumList2"), vec![mmm_album, shared_album], "{body}");
}

#[tokio::test]
async fn starred_track_only_artist_matches_its_music_folder() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let artist_a = fixture.artist_id("Artist A");
    let global = fixture.index.artists().iter().find(|artist| artist.name.as_ref() == "Artist A").expect("artist");
    assert!(global.album_ids.is_empty(), "Artist A only appears as a track credit: {:?}", global.album_ids);
    let (_, body) = call(&state, Method::GET, &format!("/rest/star?f=json&artistId={artist_a}&{auth}"), None).await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    assert_eq!(ids_at(&payload_of(&body)["starred2"]["artist"]), vec![artist_a.clone()], "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&musicFolderId=1&{auth}"), None).await;
    assert_eq!(
        ids_at(&payload_of(&body)["starred2"]["artist"]),
        vec![artist_a.clone()],
        "the folder filter keeps the track-only artist: {body}"
    );
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred?f=json&musicFolderId=1&{auth}"), None).await;
    assert_eq!(
        ids_at(&payload_of(&body)["starred"]["artist"]),
        vec![artist_a.clone()],
        "the folder filter keeps the track-only artist: {body}"
    );
}

#[tokio::test]
async fn credited_artist_indices_in_folder_covers_every_fixture_credit() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let index = state.music_index.load();
    let all_ids: Vec<String> = fixture.index.tracks().iter().map(|track| track.id.to_string()).collect();
    let view = crate::api::model::MusicView::build(
        Arc::clone(&index),
        Arc::new(crate::api::model::TargetMusicSet::new(all_ids)),
    );
    let folder = fixture
        .index
        .tracks()
        .iter()
        .find(|track| track.title.as_ref() == "Alpha Song")
        .expect("alpha track")
        .music_folder_id
        .expect("alpha folder");
    let credited = super::user::credited_artist_indices_in_folder(&view, &index, folder);
    let position = |name: &str| {
        fixture.index.artists().iter().position(|artist| artist.name.as_ref() == name).expect("fixture artist")
    };
    let expected: std::collections::HashSet<usize> =
        ["Artist A", "Artist B", "Various Artists", "Béatrice", "The Echoes", "Root Artist"]
            .iter()
            .map(|name| position(name))
            .collect();
    assert_eq!(credited, expected);
}

#[tokio::test]
async fn subsonic_stream_registers_as_local_audio() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (state, media) = media_state(temp.path());
    let auth = auth_query("alice", "musicpass");
    let id = media.fixture.track_id("Song One");
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!("/rest/stream?id={id}&{auth}"))
        .body(Body::empty())
        .expect("request builds");
    let response = router(&state).oneshot(request).await.expect("router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let streams = state.active_users.active_streams().await;
    assert_eq!(streams.len(), 1, "the stream stays registered while its body lives");
    assert_eq!(streams[0].channel.item_type, shared::model::PlaylistItemType::LocalAudio);
    drop(response);
}

async fn persist_radio_station(
    state: &Arc<crate::api::model::AppState>,
    target_name: &str,
    station_name: &str,
    outputs: Vec<tuliprox_core::model::TargetOutput>,
) {
    use shared::model::{PlaylistGroup, PlaylistItem, PlaylistItemHeader, PlaylistItemType, XtreamCluster};
    use std::sync::Arc as StdArc;
    let station_id = shared::model::radio_station_id("test-radio", station_name);
    let url: StdArc<str> = shared::model::radio_station_url(&station_id).into();
    let mut groups = vec![PlaylistGroup {
        id: 0,
        title: StdArc::from("test-radio"),
        channels: vec![PlaylistItem {
            header: PlaylistItemHeader {
                uuid: shared::utils::generate_local_playlist_uuid("test-radio", PlaylistItemType::Live, &url),
                id: station_id.clone().into(),
                name: StdArc::from(station_name),
                title: StdArc::from(station_name),
                group: StdArc::from("test-radio"),
                logo: StdArc::from(""),
                input_url: StdArc::clone(&url),
                url,
                xtream_cluster: XtreamCluster::Live,
                item_type: PlaylistItemType::Live,
                input_name: StdArc::from("test-radio"),
                ..PlaylistItemHeader::default()
            },
        }],
        xtream_cluster: XtreamCluster::Live,
    }];
    let target = Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id: 1,
        enabled: true,
        name: target_name.into(),
        options: None,
        sort: None,
        filter: tuliprox_core::model::StagedFilter::default(),
        output: outputs,
        rename: None,
        mapping_ids: None,
        mapping: Arc::default(),
        favourites: None,
        processing_order: shared::model::ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    });
    tuliprox_repository::persist_playlist(
        &state.app_config,
        &mut groups,
        None,
        &target,
        Some(&state.playlists),
        tuliprox_repository::TargetPlaylistPersistOptions::default(),
    )
    .await
    .expect("radio playlist persists");
}

#[tokio::test]
async fn internet_radio_stations_list_visible_stations_per_target() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let state = test_state_with_storage(true, false, Some(dir.path()));
    let iptv_outputs = || {
        vec![
            tuliprox_core::model::TargetOutput::Xtream(tuliprox_core::model::XtreamTargetOutput::from(
                &shared::model::XtreamTargetOutputDto::default(),
            )),
            tuliprox_core::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::from(
                &shared::model::M3uTargetOutputDto::default(),
            )),
        ]
    };
    persist_radio_station(&state, "main", "Jazz", iptv_outputs()).await;
    persist_radio_station(&state, "other", "Blues", iptv_outputs()).await;

    let auth = auth_query("alice", "musicpass");
    let (status, body) =
        call(&state, Method::GET, &format!("/rest/getInternetRadioStations?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 1, "{body}");
    assert_eq!(stations[0]["id"], "test-radio::Jazz");
    assert_eq!(stations[0]["name"], "Jazz");
    assert_eq!(stations[0]["homePageUrl"], "");
    let stream_url = stations[0]["streamUrl"].as_str().expect("stream url");
    assert!(stream_url.contains("/rest/stream?id="), "music password user live url: {stream_url}");
    assert!(stream_url.contains("&u=alice&"), "stream url carries the username: {stream_url}");
    assert!(!stream_url.contains("alicepass"), "stream url must not leak the IPTV password: {stream_url}");

    let auth = auth_query("mallory", "mallorymusic");
    let (status, body) =
        call(&state, Method::GET, &format!("/rest/getInternetRadioStations?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 1, "{body}");
    assert_eq!(stations[0]["id"], "test-radio::Blues");
    assert_eq!(stations[0]["name"], "Blues");
    assert!(stations[0]["streamUrl"].as_str().unwrap().contains("/rest/stream?id="));
    assert!(!stations[0]["streamUrl"].as_str().unwrap().contains("mallorypass"));

    let auth = auth_query("alice", "musicpass");
    let (status, _) = call(&state, Method::GET, &format!("/rest/createInternetRadioStation?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "create stays unimplemented");
    let (status, _) = call(&state, Method::GET, &format!("/rest/deleteInternetRadioStation?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "delete stays unimplemented");
}

fn remove_subsonic_outputs(state: &Arc<crate::api::model::AppState>) {
    let mut sources = state.app_config.sources.load_full();
    for source in &mut Arc::make_mut(&mut sources).sources {
        for target in &mut source.targets {
            Arc::make_mut(target)
                .output
                .retain(|output| !matches!(output, tuliprox_core::model::TargetOutput::Subsonic(_)));
        }
    }
    state.app_config.sources.store(sources);
}

#[tokio::test]
async fn music_folders_empty_without_the_subsonic_output() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, _fixture) = view_test_state(dir.path());
    let genre = auth_query("genreuser", "genpass");

    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicFolders?f=json&{genre}"), None).await;
    assert_eq!(
        payload_of(&body)["musicFolders"],
        json!({"musicFolder": [{"id": 1, "name": "one"}, {"id": 2, "name": "two"}]}),
        "with subsonic output: {body}"
    );

    remove_subsonic_outputs(&state);

    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicFolders?f=json&{genre}"), None).await;
    assert_eq!(payload_of(&body)["musicFolders"], json!({}), "without subsonic output: {body}");
}

#[tokio::test]
async fn internet_radio_list_follows_the_subsonic_gate() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let state = test_state_with_storage(true, false, Some(dir.path()));
    persist_radio_station(
        &state,
        "main",
        "Jazz",
        vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())],
    )
    .await;

    let auth = auth_query("alice", "musicpass");
    let (status, body) =
        call(&state, Method::GET, &format!("/rest/getInternetRadioStations?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 1, "{body}");
    assert_eq!(stations[0]["id"], "test-radio::Jazz");
    assert_eq!(stations[0]["name"], "Jazz");

    remove_subsonic_outputs(&state);

    let (status, body) =
        call(&state, Method::GET, &format!("/rest/getInternetRadioStations?f=json&{auth}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 0, "without subsonic output: {body}");
}

#[tokio::test]
async fn internet_radio_stations_supports_m3u_only_and_subsonic_only_targets() {
    use tuliprox_core::model::{M3uTargetOutput, SubsonicTargetOutput, TargetOutput};
    let dir = tempfile::TempDir::new().expect("tempdir");
    let state = test_state_with_storage(true, false, Some(dir.path()));

    // M3U-only + Subsonic target: persisted M3U playlist item must produce an HTTP /m3u-stream URL, not radio://.
    let m3u_subsonic_outputs = vec![
        TargetOutput::M3u(M3uTargetOutput::from(&shared::model::M3uTargetOutputDto::default())),
        TargetOutput::Subsonic(SubsonicTargetOutput::default()),
    ];
    let mut sources = state.app_config.sources.load_full();
    {
        let sources_mut = Arc::make_mut(&mut sources);
        let main_target = Arc::make_mut(&mut sources_mut.sources[0].targets[0]);
        main_target.output = m3u_subsonic_outputs.clone();
        let other_target = Arc::make_mut(&mut sources_mut.sources[0].targets[1]);
        other_target.output = vec![TargetOutput::Subsonic(SubsonicTargetOutput::default())];
        sources_mut.sources[0].inputs.push(Arc::from("test-radio"));
    }
    state.app_config.sources.store(sources);
    persist_radio_station(&state, "main", "Jazz", m3u_subsonic_outputs).await;

    let alice_auth = auth_query("alice", "musicpass");
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/rest/getInternetRadioStations?f=json&{alice_auth}"))
        .header("host", "radio.test")
        .body(Body::empty())
        .expect("request builds");
    let resp = router(&state).oneshot(req).await.expect("router answers");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(axum::body::to_bytes(resp.into_body(), 1_000_000).await.unwrap().to_vec()).unwrap();
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 1, "{body}");
    let m3u_url = stations[0]["streamUrl"].as_str().expect("streamUrl");
    assert!(
        m3u_url.starts_with("http://radio.test/rest/stream?") && !m3u_url.starts_with("radio://"),
        "m3u-only target of a music password user must return HTTP /rest/stream URL: {m3u_url}"
    );
    assert!(!m3u_url.contains("alicepass"), "m3u URL must not leak the IPTV password: {m3u_url}");

    // Subsonic-only target (`other`): no IPTV playlist exists; stations resolve from music_radio input and stream via /rest/stream.
    let mallory_auth = auth_query("mallory", "mallorymusic");
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/rest/getInternetRadioStations?f=json&{mallory_auth}"))
        .header("host", "radio.test")
        .body(Body::empty())
        .expect("request builds");
    let resp = router(&state).oneshot(req).await.expect("router answers");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(axum::body::to_bytes(resp.into_body(), 1_000_000).await.unwrap().to_vec()).unwrap();
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 2, "subsonic-only target must list configured radio stations: {body}");
    assert_eq!(stations[0]["id"], "test-radio::Jazz");
    assert_eq!(stations[1]["id"], "test-radio::Blues");
    let subsonic_url = stations[0]["streamUrl"].as_str().expect("streamUrl");
    assert!(subsonic_url.starts_with("http://radio.test/rest/stream?"), "subsonic-only streamUrl: {subsonic_url}");
    let path_and_query = subsonic_url.strip_prefix("http://radio.test").expect("strip host");
    let head_req = Request::builder().method(Method::HEAD).uri(path_and_query).body(Body::empty()).unwrap();
    let head_resp = router(&state).oneshot(head_req).await.expect("router answers");
    assert_eq!(head_resp.status(), StatusCode::OK, "returned subsonic radio URL must answer HEAD 200 OK");
    assert_eq!(head_resp.headers().get("content-type").unwrap(), "audio/mpeg");
    assert_eq!(head_resp.headers().get("icy-name").unwrap(), "Jazz");
}

#[tokio::test]
async fn m3u_radio_url_ignores_web_ui_path_and_percent_encodes_spaces() {
    use tuliprox_core::model::{M3uTargetOutput, SubsonicTargetOutput, TargetOutput, WebUiConfig};
    let dir = tempfile::TempDir::new().expect("tempdir");
    let state = test_state_with_storage(true, false, Some(dir.path()));

    let mut config = (*state.app_config.config.load_full()).clone();
    config.web_ui = Some(WebUiConfig::from(&shared::model::WebUiConfigDto {
        enabled: true,
        user_ui_enabled: true,
        path: Some("ui".to_string()),
        ..Default::default()
    }));
    state.app_config.config.store(Arc::new(config));

    let m3u_subsonic_outputs = vec![
        TargetOutput::M3u(M3uTargetOutput::from(&shared::model::M3uTargetOutputDto::default())),
        TargetOutput::Subsonic(SubsonicTargetOutput::default()),
    ];
    let mut sources = state.app_config.sources.load_full();
    {
        let sources_mut = Arc::make_mut(&mut sources);
        let main_target = Arc::make_mut(&mut sources_mut.sources[0].targets[0]);
        main_target.output = m3u_subsonic_outputs.clone();
    }
    state.app_config.sources.store(sources);

    let mut spaced = user("alice smith", "pass word", None, true);
    spaced.proxy = shared::model::ProxyType::Reverse(None);
    let dto = ApiProxyConfigDto {
        user: vec![TargetUserDto { target: "main".to_string(), credentials: vec![spaced] }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    state.subsonic_users.seed_accounts_for_test(&[("alice smith", Some("spaced-id"))]);
    persist_radio_station(&state, "main", "Jazz", m3u_subsonic_outputs).await;

    let auth = auth_query("alice smith", "pass word").replace("u=alice smith", "u=alice%20smith");
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/rest/getInternetRadioStations?f=json&{auth}"))
        .header("host", "radio.test")
        .body(Body::empty())
        .expect("request builds");
    let resp = router(&state).oneshot(req).await.expect("router answers");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(axum::body::to_bytes(resp.into_body(), 1_000_000).await.unwrap().to_vec()).unwrap();
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 1, "{body}");
    let url = stations[0]["streamUrl"].as_str().expect("streamUrl");
    assert!(
        url.starts_with("http://radio.test/m3u-stream/alice%20smith/pass%20word/"),
        "m3u URL must omit web_ui.path and percent-encode spaces: {url}"
    );
}

#[tokio::test]
async fn internet_radio_url_for_music_password_user_uses_rest_stream_without_iptv_password() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let state = test_state_with_storage(true, false, Some(dir.path()));
    let iptv_outputs = vec![
        tuliprox_core::model::TargetOutput::Xtream(tuliprox_core::model::XtreamTargetOutput::from(
            &shared::model::XtreamTargetOutputDto::default(),
        )),
        tuliprox_core::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::from(
            &shared::model::M3uTargetOutputDto::default(),
        )),
        tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default()),
    ];
    persist_radio_station(&state, "main", "Jazz", iptv_outputs).await;

    let auth = auth_query("alice", "musicpass");
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/rest/getInternetRadioStations?f=json&{auth}"))
        .header("host", "radio.test")
        .body(Body::empty())
        .expect("request builds");
    let resp = router(&state).oneshot(req).await.expect("router answers");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(axum::body::to_bytes(resp.into_body(), 1_000_000).await.unwrap().to_vec()).unwrap();
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 1, "{body}");
    let url = stations[0]["streamUrl"].as_str().expect("streamUrl");
    assert!(url.starts_with("http://radio.test/rest/stream?id="), "music password user routes via /rest/stream: {url}");
    assert!(url.contains("&u=alice&"), "stream url carries the username: {url}");
    assert!(!url.contains("alicepass"), "stream url must not leak the IPTV password: {url}");
    let path_and_query = url.strip_prefix("http://radio.test").expect("strip host");
    let head_req = Request::builder().method(Method::HEAD).uri(path_and_query).body(Body::empty()).unwrap();
    let head_resp = router(&state).oneshot(head_req).await.expect("router answers");
    assert_eq!(head_resp.status(), StatusCode::OK, "returned radio URL must answer HEAD 200 OK");
    assert_eq!(head_resp.headers().get("content-type").unwrap(), "audio/mpeg");
}

#[tokio::test]
async fn xtream_radio_url_omits_web_ui_path_and_percent_encodes_credentials() {
    use tuliprox_core::model::{TargetOutput, WebUiConfig};
    let dir = tempfile::TempDir::new().expect("tempdir");
    let state = test_state_with_storage(true, false, Some(dir.path()));

    let mut config = (*state.app_config.config.load_full()).clone();
    config.web_ui = Some(WebUiConfig::from(&shared::model::WebUiConfigDto {
        enabled: true,
        user_ui_enabled: true,
        path: Some("ui".to_string()),
        auth: Some(shared::model::WebAuthConfigDto {
            enabled: true,
            issuer: "test".to_string(),
            secret: "test-secret".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }));
    state.app_config.config.store(Arc::new(config));

    let iptv_outputs = vec![
        TargetOutput::Xtream(tuliprox_core::model::XtreamTargetOutput::from(
            &shared::model::XtreamTargetOutputDto::default(),
        )),
        TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::from(&shared::model::M3uTargetOutputDto::default())),
        TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default()),
    ];
    let mut sources = state.app_config.sources.load_full();
    {
        let sources_mut = Arc::make_mut(&mut sources);
        let main_target = Arc::make_mut(&mut sources_mut.sources[0].targets[0]);
        main_target.output = iptv_outputs.clone();
    }
    state.app_config.sources.store(sources);

    let mut spaced = user("bob smith", "bob pass", None, true);
    spaced.ui_enabled = true;
    spaced.proxy = shared::model::ProxyType::Reverse(None);
    let dto = ApiProxyConfigDto {
        user: vec![TargetUserDto { target: "main".to_string(), credentials: vec![spaced] }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    state.subsonic_users.seed_accounts_for_test(&[("bob smith", Some("bob-spaced-id"))]);
    persist_radio_station(&state, "main", "Jazz", iptv_outputs).await;

    let auth = auth_query("bob smith", "bob pass").replace("u=bob smith", "u=bob%20smith");
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/rest/getInternetRadioStations?f=json&{auth}"))
        .header("host", "radio.test")
        .body(Body::empty())
        .expect("request builds");
    let resp = router(&state).oneshot(req).await.expect("router answers");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(axum::body::to_bytes(resp.into_body(), 1_000_000).await.unwrap().to_vec()).unwrap();
    let stations =
        payload_of(&body)["internetRadioStations"]["internetRadioStation"].as_array().expect("station list").clone();
    assert_eq!(stations.len(), 1, "{body}");
    let url = stations[0]["streamUrl"].as_str().expect("streamUrl");
    assert!(
        url.starts_with("http://radio.test/live/bob%20smith/bob%20pass/"),
        "xtream URL must omit web_ui.path and percent-encode spaces: {url}"
    );
}

#[tokio::test]
async fn music_view_evicts_target_caches_after_music_output_removed() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let state = test_state_with_storage(true, false, Some(dir.path()));

    let view = state.music_view("main", state.music_index.load()).await;
    assert_eq!(view.index().track_count(), 0, "empty index serves an empty view");
    assert_eq!(state.music_views.cached_views(), 1, "main view cached while music is enabled");
    assert_eq!(state.music_target_catalogs.cached_targets(), 1, "main catalog cached while music is enabled");

    remove_subsonic_outputs(&state);

    let view = state.music_view("main", state.music_index.load()).await;
    assert_eq!(view.index().track_count(), 0, "disabled target serves the empty view");
    assert_eq!(state.music_views.cached_views(), 1, "only the shared empty view stays cached");
    assert_eq!(state.music_target_catalogs.cached_targets(), 0, "disabled target keeps no catalog");
}

const FIXED_T0: i64 = 1_700_000_000_000;
const FIXED_T1: i64 = 1_700_000_060_000;
const FIXED_T2: i64 = 1_700_000_120_000;
const FIXED_T0_ISO: &str = "2023-11-14T22:13:20Z";
const FIXED_T1_ISO: &str = "2023-11-14T22:14:20Z";
const FIXED_T2_ISO: &str = "2023-11-14T22:15:20Z";

fn annotated(mut value: Value, starred: &str, played: &str, rating: i64, average: f64, plays: i64) -> Value {
    let object = value.as_object_mut().expect("entry object");
    object.insert("starred".to_string(), json!(starred));
    object.insert("played".to_string(), json!(played));
    object.insert("userRating".to_string(), json!(rating));
    object.insert("averageRating".to_string(), json!(average));
    object.insert("playCount".to_string(), json!(plays));
    value
}

fn fixed_playlist(id: &str, name: &str, public: bool, entries: Vec<String>) -> crate::api::model::PlaylistData {
    crate::api::model::PlaylistData {
        id: id.to_string(),
        name: name.to_string(),
        comment: Some("note".to_string()),
        public,
        created_ms: FIXED_T0,
        changed_ms: FIXED_T1,
        entries,
        source_url: None,
        order: 0,
        revision: 1,
    }
}

#[tokio::test]
async fn projection_get_playlists_matches_fixed_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    let zoo = fixture.track_id("Zoo Song");
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.upsert_playlist(fixed_playlist("pl-fixed-1", "Mine", false, vec![alpha.clone(), beta.clone()]));
            Ok(())
        })
        .await
        .expect("seed alice playlist");
    state
        .subsonic_users
        .update("music:bob-id", |data| {
            data.upsert_playlist(fixed_playlist("pl-bob-1", "Bobs", true, vec![zoo.clone()]));
            Ok(())
        })
        .await
        .expect("seed bob playlist");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylists?f=json&{auth}"), None).await;
    assert_eq!(
        payload_of(&body)["playlists"],
        json!({"playlist": [
            {"id": "pl-fixed-1", "name": "Mine", "comment": "note", "owner": "alice", "public": false,
             "songCount": 2, "duration": 380, "created": FIXED_T0_ISO, "changed": FIXED_T1_ISO},
            {"id": "pl-bob-1", "name": "Bobs", "comment": "note", "owner": "bob", "public": true,
             "songCount": 1, "duration": 120, "created": FIXED_T0_ISO, "changed": FIXED_T1_ISO},
        ]})
    );
}

#[tokio::test]
async fn projection_get_playlist_own_and_public_match_fixed_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let bob = auth_query("bob", "bobpass");
    let alpha = fixture.track_id("Alpha Song");
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.upsert_playlist(fixed_playlist("pl-fixed-1", "Mine", true, vec![alpha.clone()]));
            data.set_starred(alpha.clone(), FIXED_T0);
            data.set_rating(alpha.clone(), 4);
            data.record_play(&alpha, FIXED_T1);
            data.record_play(&alpha, FIXED_T1);
            Ok(())
        })
        .await
        .expect("seed alice state");
    state
        .subsonic_users
        .update("music:bob-id", |data| {
            data.set_rating(alpha.clone(), 1);
            Ok(())
        })
        .await
        .expect("seed bob rating");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id=pl-fixed-1&{auth}"), None).await;
    let playlist = payload_of(&body)["playlist"].clone();
    assert_eq!(playlist["songCount"], 1);
    assert_eq!(playlist["entry"][0], annotated(expected_alpha(&fixture), FIXED_T0_ISO, FIXED_T1_ISO, 4, 4.0, 2));
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlaylist?f=json&id=pl-fixed-1&{bob}"), None).await;
    let entry = payload_of(&body)["playlist"]["entry"][0].clone();
    assert_eq!(entry["id"], alpha);
    assert_eq!(entry["userRating"], 1);
    assert!(entry.get("starred").is_none() && entry.get("playCount").is_none(), "{entry}");
}

#[tokio::test]
async fn projection_starred_lists_match_fixed_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let hits = fixture.album_id("Hits");
    let artist_a = fixture.artist_id("Artist A");
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.set_starred(alpha.clone(), FIXED_T0);
            data.set_starred(hits.clone(), FIXED_T2);
            data.set_starred(artist_a.clone(), FIXED_T1);
            data.set_rating(alpha.clone(), 4);
            data.record_play(&alpha, FIXED_T1);
            Ok(())
        })
        .await
        .expect("seed alice state");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred?f=json&{auth}"), None).await;
    let starred = payload_of(&body)["starred"].clone();
    assert_eq!(ids_at(&starred["song"]), vec![alpha.clone()]);
    assert_eq!(ids_at(&starred["album"]), vec![hits.clone()]);
    assert_eq!(ids_at(&starred["artist"]), vec![artist_a.clone()]);
    assert_eq!(starred["song"][0], annotated(expected_alpha(&fixture), FIXED_T0_ISO, FIXED_T1_ISO, 4, 4.0, 1));
    assert_eq!(starred["album"][0]["starred"], FIXED_T2_ISO);
    assert_eq!(starred["artist"][0]["starred"], FIXED_T1_ISO);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getStarred2?f=json&{auth}"), None).await;
    let starred2 = payload_of(&body)["starred2"].clone();
    assert_eq!(ids_at(&starred2["song"]), vec![alpha.clone()]);
    assert_eq!(ids_at(&starred2["album"]), vec![hits.clone()]);
    assert_eq!(ids_at(&starred2["artist"]), vec![artist_a.clone()]);
    assert_eq!(starred2["song"][0]["userRating"], 4);
    assert_eq!(starred2["song"][0]["playCount"], 1);
}

#[tokio::test]
async fn projection_now_playing_matches_fixed_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let bob = auth_query("bob", "bobpass");
    let alpha = fixture.track_id("Alpha Song");
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.set_starred(alpha.clone(), FIXED_T0);
            data.set_rating(alpha.clone(), 5);
            data.record_play(&alpha, FIXED_T1);
            Ok(())
        })
        .await
        .expect("seed alice state");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/scrobble?f=json&id={alpha}&submission=false&c=PhoneApp&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{auth}"), None).await;
    let entry = payload_of(&body)["nowPlaying"]["entry"][0].clone();
    assert_eq!(entry["id"], alpha);
    assert_eq!(entry["username"], "alice");
    assert_eq!(entry["playerName"], "PhoneApp");
    assert_eq!(entry["starred"], FIXED_T0_ISO);
    assert_eq!(entry["played"], FIXED_T1_ISO);
    assert_eq!(entry["userRating"], 5);
    assert_eq!(entry["playCount"], 1);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getNowPlaying?f=json&{bob}"), None).await;
    let entry = payload_of(&body)["nowPlaying"]["entry"][0].clone();
    assert_eq!(entry["id"], alpha);
    assert!(entry.get("starred").is_none() && entry.get("userRating").is_none(), "{entry}");
}

#[tokio::test]
async fn projection_play_queue_matches_fixed_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.set_starred(alpha.clone(), FIXED_T0);
            data.set_rating(alpha.clone(), 3);
            data.record_play(&alpha, FIXED_T1);
            Ok(())
        })
        .await
        .expect("seed alice state");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/savePlayQueue?f=json&id={alpha}&id={beta}&current={beta}&position=1500&c=Tester&{auth}"),
        None,
    )
    .await;
    assert_eq!(status_field(&body), "ok", "{body}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueue?f=json&{auth}"), None).await;
    let queue = payload_of(&body)["playQueue"].clone();
    assert_eq!(queue["current"], beta);
    assert_eq!(queue["position"], 1500);
    assert_eq!(queue["username"], "alice");
    assert_eq!(queue["changedBy"], "Tester");
    assert_eq!(queue["entry"][0], annotated(expected_alpha(&fixture), FIXED_T0_ISO, FIXED_T1_ISO, 3, 3.0, 1));
    assert_eq!(queue["entry"][1]["id"], beta);
    assert!(queue["entry"][1].get("userRating").is_none(), "{queue}");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getPlayQueueByIndex?f=json&{auth}"), None).await;
    let by_index = payload_of(&body)["playQueueByIndex"].clone();
    assert_eq!(by_index["currentIndex"], 1);
    assert_eq!(by_index["position"], 1500);
    assert_eq!(by_index["entry"][0]["userRating"], 3);
    assert_eq!(by_index["entry"][0]["playCount"], 1);
}

#[tokio::test]
async fn projection_bookmarks_match_fixed_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.upsert_bookmark(beta.clone(), 2000, "second".to_string(), FIXED_T2);
            data.upsert_bookmark(alpha.clone(), 1000, "first".to_string(), FIXED_T0);
            data.set_rating(alpha.clone(), 2);
            Ok(())
        })
        .await
        .expect("seed alice state");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getBookmarks?f=json&{auth}"), None).await;
    let bookmarks = payload_of(&body)["bookmarks"]["bookmark"].clone();
    assert_eq!(bookmarks.as_array().expect("bookmark list").len(), 2);
    assert_eq!(bookmarks[0]["entry"]["id"], alpha);
    assert_eq!(bookmarks[0]["entry"]["bookmarkPosition"], 1000);
    assert_eq!(bookmarks[0]["entry"]["userRating"], 2);
    assert_eq!(bookmarks[0]["position"], 1000);
    assert_eq!(bookmarks[0]["username"], "alice");
    assert_eq!(bookmarks[0]["comment"], "first");
    assert_eq!(bookmarks[0]["created"], FIXED_T0_ISO);
    assert_eq!(bookmarks[0]["changed"], FIXED_T0_ISO);
    assert_eq!(bookmarks[1]["entry"]["id"], beta);
    assert_eq!(bookmarks[1]["comment"], "second");
    assert_eq!(bookmarks[1]["created"], FIXED_T2_ISO);
}

#[tokio::test]
async fn projection_browsing_annotations_match_fixed_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let hits = fixture.album_id("Hits");
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.set_starred(alpha.clone(), FIXED_T0);
            data.set_starred(hits.clone(), FIXED_T2);
            data.set_rating(alpha.clone(), 4);
            data.set_rating(hits.clone(), 5);
            data.record_play(&alpha, FIXED_T1);
            Ok(())
        })
        .await
        .expect("seed alice state");
    let (_, body) = call(&state, Method::GET, &format!("/rest/getSong?f=json&id={alpha}&{auth}"), None).await;
    assert_eq!(payload_of(&body)["song"], annotated(expected_alpha(&fixture), FIXED_T0_ISO, FIXED_T1_ISO, 4, 4.0, 1));
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList?f=json&type=frequent&{auth}"), None).await;
    let albums = payload_of(&body)["albumList"]["album"].clone();
    assert_eq!(albums.as_array().expect("album list").len(), 1);
    assert_eq!(albums[0]["id"], hits);
    assert_eq!(albums[0]["starred"], FIXED_T2_ISO);
    assert_eq!(albums[0]["userRating"], 5);
    assert_eq!(albums[0]["playCount"], 1);
    assert_eq!(albums[0]["played"], FIXED_T1_ISO);
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbumList2?f=json&type=starred&{auth}"), None).await;
    let albums2 = payload_of(&body)["albumList2"]["album"].clone();
    assert_eq!(albums2[0]["id"], hits);
    assert_eq!(albums2[0]["userRating"], 5);
    let (_, body) =
        call(&state, Method::GET, &format!("/rest/search3?f=json&query=Alpha&songCount=5&{auth}"), None).await;
    let songs = payload_of(&body)["searchResult3"]["song"].clone();
    assert_eq!(ids_at(&songs), vec![alpha.clone()]);
    assert_eq!(songs[0], annotated(expected_alpha(&fixture), FIXED_T0_ISO, FIXED_T1_ISO, 4, 4.0, 1));
    let (_, body) = call(&state, Method::GET, &format!("/rest/getMusicDirectory?f=json&id={hits}&{auth}"), None).await;
    let directory = payload_of(&body)["directory"].clone();
    assert_eq!(directory["id"], hits);
    assert_eq!(directory["starred"], FIXED_T2_ISO);
    assert_eq!(directory["userRating"], 5);
    assert_eq!(directory["playCount"], 1);
    assert_eq!(directory["child"][0], annotated(expected_alpha(&fixture), FIXED_T0_ISO, FIXED_T1_ISO, 4, 4.0, 1));
    let (_, body) = call(&state, Method::GET, &format!("/rest/getAlbum?f=json&id={hits}&{auth}"), None).await;
    let album = payload_of(&body)["album"].clone();
    assert_eq!(album["userRating"], 5);
    assert_eq!(album["song"][0]["playCount"], 1);
}

#[tokio::test]
async fn projection_create_playlist_answer_matches_fixed_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let (state, fixture) = state_with_fixture_in(Some(dir.path()));
    let auth = auth_query("alice", "musicpass");
    let alpha = fixture.track_id("Alpha Song");
    let beta = fixture.track_id("Beta Song");
    state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.set_starred(alpha.clone(), FIXED_T0);
            data.set_rating(alpha.clone(), 4);
            data.record_play(&alpha, FIXED_T1);
            Ok(())
        })
        .await
        .expect("seed alice state");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&name=Fixed&songId={alpha}&songId={beta}&{auth}"),
        None,
    )
    .await;
    let playlist = payload_of(&body)["playlist"].clone();
    let playlist_id = playlist["id"].as_str().expect("playlist id").to_string();
    assert_eq!(playlist["name"], "Fixed");
    assert_eq!(playlist["owner"], "alice");
    assert_eq!(playlist["public"], false);
    assert_eq!(playlist["songCount"], 2);
    assert_eq!(playlist["duration"], 380);
    assert_eq!(playlist["entry"][0], annotated(expected_alpha(&fixture), FIXED_T0_ISO, FIXED_T1_ISO, 4, 4.0, 1));
    assert_eq!(playlist["entry"][1]["id"], beta);
    assert!(playlist["entry"][1].get("userRating").is_none(), "{playlist}");
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/rest/createPlaylist?f=json&playlistId={playlist_id}&songId={beta}&{auth}"),
        None,
    )
    .await;
    let replaced = payload_of(&body)["playlist"].clone();
    assert_eq!(ids_at(&replaced["entry"]), vec![beta.clone()]);
    assert_eq!(replaced["songCount"], 1);
    assert!(replaced["entry"][0].get("userRating").is_none(), "{replaced}");
}
