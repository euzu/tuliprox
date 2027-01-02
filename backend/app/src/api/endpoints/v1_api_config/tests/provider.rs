use super::{
    super::{
        provider::{build_xtream_login_input_source, xtream_login_route},
        routes::v1_api_config_register_with_permissions,
    },
    config_endpoint_app, CONFIG_ENDPOINT_SOURCE_YAML,
};
use crate::model::ConfigProvider;
use axum::http::StatusCode;
use shared::model::{ConfigProviderDto, Permission, XtreamLoginRequest};
use std::sync::Arc;

#[test]
fn build_xtream_login_input_source_preserves_provider_context_for_provider_urls() {
    let provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
        name: "b1g".into(),
        urls: vec!["http://48392071.xyz".into(), "http://48392244.xyz".into()],
        provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
        dns: None,
    }));
    let request = XtreamLoginRequest {
        url: "provider://b1g".to_string(),
        username: "demo".to_string(),
        password: "secret".to_string(),
        providers: None,
    };

    let input_source = build_xtream_login_input_source(&request, std::slice::from_ref(&provider))
        .expect("provider url should resolve against runtime providers");

    assert_eq!(input_source.url, "provider://b1g/player_api.php?username=demo&password=secret");
    assert_eq!(input_source.provider.as_ref().map(|provider| provider.name.as_ref()), Some("b1g"));
}

fn snapshot_with_provider_proxy() -> (crate::model::ProxySnapshot, Arc<ConfigProvider>) {
    use crate::model::{
        proxy_fingerprints, Config, NamedProxyConfig, ProxyAssignments, ProxyClientSet, ProxyConfig, ProxySelection,
        ProxySnapshot, SourcesConfig,
    };
    use std::collections::HashMap;

    let provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
        name: "b1g".into(),
        urls: vec!["http://48392071.xyz".into()],
        provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
        dns: None,
    }));
    let sources = SourcesConfig { provider: vec![Arc::clone(&provider)], ..SourcesConfig::default() };
    let config = Config {
        proxies: vec![NamedProxyConfig {
            name: Arc::from("vpn"),
            direct: false,
            proxy: Some(ProxyConfig { url: "http://127.0.0.1:3128".to_string(), username: None, password: None }),
            providers: vec![Arc::from("b1g")],
            inputs: Vec::new(),
            aliases: Vec::new(),
        }],
        ..Config::default()
    };
    let assignments = ProxyAssignments::from_config(&config, &sources, true).expect("assignments");
    let mut clients = HashMap::new();
    for selection in [ProxySelection::Default, ProxySelection::Direct, ProxySelection::Named(Arc::from("vpn"))] {
        clients.insert(selection, Arc::new(ProxyClientSet::direct().expect("client set")));
    }
    let snapshot = ProxySnapshot::new(assignments, clients).with_fingerprints(proxy_fingerprints(&config));
    (snapshot, provider)
}

#[test]
fn xtream_login_route_sends_a_plain_url_through_the_global_route() {
    use crate::model::ProxySelection;

    let (snapshot, _provider) = snapshot_with_provider_proxy();
    let route = xtream_login_route(&snapshot, None).expect("a login keeps a route");
    assert_eq!(route.selection, ProxySelection::Default);
}

#[test]
fn xtream_login_source_keeps_the_provider_proxy_route() {
    use crate::model::ProxySelection;

    let (snapshot, provider) = snapshot_with_provider_proxy();
    let request = XtreamLoginRequest {
        url: "provider://b1g".to_string(),
        username: "demo".to_string(),
        password: "secret".to_string(),
        providers: None,
    };
    let input_source =
        build_xtream_login_input_source(&request, std::slice::from_ref(&provider)).expect("provider url resolves");
    let route = xtream_login_route(&snapshot, input_source.provider.as_ref()).expect("route");
    assert_eq!(route.selection, ProxySelection::Named(Arc::from("vpn")));

    // A retry that rebuilds the client for a DNS override reads this selection.
    assert_eq!(input_source.with_route(Some(&route)).proxy_selection(), &ProxySelection::Named(Arc::from("vpn")));
}

#[test]
fn build_xtream_login_input_source_uses_request_providers_when_runtime_providers_are_missing() {
    let request = XtreamLoginRequest {
        url: "provider://strong".to_string(),
        username: "bubble".to_string(),
        password: "gum".to_string(),
        providers: Some(vec![ConfigProviderDto {
            name: "strong".into(),
            urls: vec!["http://strong.example".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
            dns: None,
        }]),
    };

    let input_source = build_xtream_login_input_source(&request, &[]).expect("request-scoped provider should resolve");

    assert_eq!(input_source.url, "provider://strong/player_api.php?username=bubble&password=gum");
    assert_eq!(input_source.provider.as_ref().map(|provider| provider.name.as_ref()), Some("strong"));
}

#[test]
fn build_xtream_login_input_source_prefers_request_provider_when_names_collide() {
    let runtime_provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
        name: "strong".into(),
        urls: vec!["http://runtime.example".into()],
        provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
        dns: None,
    }));
    let request = XtreamLoginRequest {
        url: "provider://strong".to_string(),
        username: "bubble".to_string(),
        password: "gum".to_string(),
        providers: Some(vec![ConfigProviderDto {
            name: "strong".into(),
            urls: vec!["http://request.example".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
            dns: None,
        }]),
    };

    let input_source = build_xtream_login_input_source(&request, &[runtime_provider])
        .expect("request-scoped provider should take precedence over runtime provider");

    assert_eq!(input_source.url, "provider://strong/player_api.php?username=bubble&password=gum");
    assert_eq!(input_source.provider.as_ref().map(|provider| provider.name.as_ref()), Some("strong"));
    assert_eq!(
        input_source.provider.as_ref().and_then(|provider| provider.urls.first()).map(std::convert::AsRef::as_ref),
        Some("http://request.example")
    );
}

/// Configures an Xtream input with one alias and stores one alias check observation for it.
fn seed_alias_observation(app: &crate::api::model::AppState) {
    use shared::model::{ProviderAccountIdentity, ProviderAccountInfoSource, ProxyUserStatus};
    use tuliprox_core::model::{ConfigInput, ConfigInputAlias, SourcesConfig};
    use tuliprox_repository::ProviderAccountObservationCommit;

    let alias = ConfigInputAlias {
        id: 2,
        name: Arc::from("backup_alias"),
        url: "http://provider.example".to_string(),
        username: Some("secret-user".to_string()),
        password: Some("secret-pass".to_string()),
        priority: 1,
        max_connections: 3,
        exp_date: Some(1_800_000_000),
        enabled: true,
        account_disabled_reason: None,
        stalker: None,
    };
    let input = Arc::new(ConfigInput {
        id: 1,
        name: Arc::from("xtream_main"),
        url: "http://provider.example".to_string(),
        username: Some("root-user".to_string()),
        password: Some("root-pass".to_string()),
        max_connections: 2,
        enabled: true,
        aliases: Some(vec![alias]),
        ..Default::default()
    });
    let sources = SourcesConfig { inputs: vec![input], ..Default::default() };
    app.app_config.sources.store(Arc::new(sources));

    let alias_identity =
        ProviderAccountIdentity::new("http://provider.example", Some("secret-user"), Some("secret-pass"));
    assert!(app
        .provider_account_info
        .mark_alias_check_attempt(&app.app_config.sources, "xtream_main", "backup_alias", alias_identity, 1_700_000_100)
        .unwrap());
    let outcome = app
        .provider_account_info
        .commit_observation(
            &app.app_config.sources,
            Some("xtream_main"),
            "backup_alias",
            alias_identity,
            ProviderAccountObservationCommit {
                status: Some(ProxyUserStatus::Active),
                exp_date: Some(1_800_000_500),
                max_connections: Some(1),
                active_connections: Some(1),
                source: ProviderAccountInfoSource::AliasCheck,
                observed_at: 1_700_000_200,
            },
        )
        .unwrap();
    assert!(outcome.committed);
}

async fn provider_account_info_request(router: axum::Router, method: &str, token: &str) -> axum::response::Response {
    use tower::ServiceExt;

    let request = axum::http::Request::builder()
        .method(method)
        .uri("/config/provider-account-info")
        .header("Authorization", format!("Bearer {token}"))
        .body(axum::body::Body::empty())
        .unwrap();
    router.oneshot(request).await.unwrap()
}

#[tokio::test]
async fn provider_account_info_endpoint_returns_fields_without_credentials_or_head_side_effects() {
    use crate::auth::create_jwt_web_user;
    use axum::body::to_bytes;
    use shared::model::{
        ProviderAccountInfoDto, ProviderAccountInfoSource, ProxyUserStatus, UserId, WebAuthConfigDto, WebUiConfigDto,
    };

    let temp = tempfile::tempdir().unwrap();
    let app = config_endpoint_app(temp.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;

    let web_ui_dto = WebUiConfigDto {
        enabled: true,
        auth: Some(WebAuthConfigDto {
            enabled: true,
            issuer: "tuliprox-test".to_string(),
            secret: "test-secret-0123456789abcdef0123".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let web_ui: tuliprox_core::model::WebUiConfig = (&web_ui_dto).into();
    let web_auth = web_ui.auth.as_ref().unwrap().clone();
    let mut cfg = (*app.app_config.config.load_full()).clone();
    cfg.web_ui = Some(web_ui);
    app.app_config.config.store(Arc::new(cfg));

    seed_alias_observation(&app);
    let snapshot_before = app.provider_account_info.snapshot();

    let source_token =
        create_jwt_web_user(&web_auth, "reader", Permission::SourceRead.into(), 0, UserId::from("web:reader")).unwrap();
    let playlist_token =
        create_jwt_web_user(&web_auth, "playlist", Permission::PlaylistRead.into(), 0, UserId::from("web:playlist"))
            .unwrap();

    let router = v1_api_config_register_with_permissions(&app).with_state(Arc::clone(&app));

    let forbidden = provider_account_info_request(router.clone(), "GET", &playlist_token).await;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    let head_resp = provider_account_info_request(router.clone(), "HEAD", &source_token).await;
    assert_eq!(head_resp.status(), StatusCode::OK);
    let head_body = to_bytes(head_resp.into_body(), usize::MAX).await.unwrap();
    assert!(head_body.is_empty());
    assert_eq!(app.provider_account_info.snapshot(), snapshot_before);

    let ok_resp = provider_account_info_request(router, "GET", &source_token).await;
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(
        ok_resp.headers().get(axum::http::header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    let bytes = to_bytes(ok_resp.into_body(), usize::MAX).await.unwrap();
    let raw_json = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(!raw_json.contains("identity_hash"));
    assert!(!raw_json.contains("secret-user"));
    assert!(!raw_json.contains("secret-pass"));
    assert!(!raw_json.contains("root-pass"));

    let parsed: Vec<ProviderAccountInfoDto> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parsed.len(), 1);
    let entry = &parsed[0];
    assert_eq!(entry.input_name, "xtream_main");
    assert_eq!(entry.account_name, "backup_alias");
    assert_eq!(entry.status, Some(ProxyUserStatus::Active));
    assert_eq!(entry.exp_date, Some(1_800_000_500));
    assert_eq!(entry.max_connections, Some(1));
    assert_eq!(entry.active_connections, Some(1));
    assert_eq!(entry.source, Some(ProviderAccountInfoSource::AliasCheck));
    assert_eq!(entry.observed_at, Some(1_700_000_200));
    assert_eq!(entry.last_check_at, Some(1_700_000_100));
    assert_eq!(entry.last_check_error, None);
}
