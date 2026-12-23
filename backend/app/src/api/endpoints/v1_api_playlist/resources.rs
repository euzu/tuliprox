use super::playlist_webplayer;
use crate::{
    api::{
        api_utils::{resource_input_match, resource_proxy_response_with_selection, RedirectSigningItem},
        endpoints::api_playlist_utils::STALKER_RESOURCE_SCHEME,
        model::AppState,
    },
    iptv::stalker::client::validate_public_playable_url,
    model::{ConfigInput, ConfigInputFlags, ConfigInputOptions, SourcesConfig},
    processing::processor::re_resolve_stalker_url,
};
use axum::response::IntoResponse;
use log::{error, warn};
use shared::{
    model::{stalker::StalkerStreamKind, InputType, PlaylistRequest, PlaylistUrlResolveRequest, XtreamCluster},
    utils::{open_web_ui_resource_url, sanitize_sensitive_info, Internable},
};
use std::sync::Arc;
use url::Url;

pub(super) fn create_config_input_for_m3u(url: &str) -> ConfigInput {
    ConfigInput {
        id: 0,
        name: "m3u_req".intern(),
        input_type: InputType::M3u,
        url: String::from(url),
        enabled: true,
        options: Some(ConfigInputOptions {
            flags: ConfigInputFlags::XtreamLiveStreamUsePrefix | ConfigInputFlags::ResolveBackground,
            ..ConfigInputOptions::defaults().clone()
        }),
        origin: crate::model::InputOrigin::Request,
        ..Default::default()
    }
}

pub(super) fn create_config_input_for_xtream(username: &str, password: &str, host: &str) -> ConfigInput {
    ConfigInput {
        id: 0,
        name: "xc_req".intern(),
        input_type: InputType::Xtream,
        url: String::from(host),
        username: Some(String::from(username)),
        password: Some(String::from(password)),
        enabled: true,
        options: Some(ConfigInputOptions {
            flags: ConfigInputFlags::XtreamLiveStreamUsePrefix | ConfigInputFlags::ResolveBackground,
            ..ConfigInputOptions::defaults().clone()
        }),
        origin: crate::model::InputOrigin::Request,
        ..Default::default()
    }
}

pub(super) fn resolve_provider_url_with_input(input: &ConfigInput, url: &str) -> String {
    match input.resolve_url(url) {
        Ok(resolved) => resolved.into_owned(),
        Err(err) => {
            let sanitized_url = sanitize_sensitive_info(url);
            let err_text = err.to_string();
            let sanitized_err = sanitize_sensitive_info(&err_text);
            error!("resolve_provider_url_with_input failed for url '{sanitized_url}': {sanitized_err}");
            url.to_string()
        }
    }
}

pub(super) fn resolve_provider_url_for_request(
    sources: &SourcesConfig,
    playlist_request: &PlaylistRequest,
    url: &str,
) -> String {
    if !url.starts_with(shared::utils::PROVIDER_SCHEME_PREFIX) {
        return url.to_string();
    }

    match playlist_request {
        PlaylistRequest::Input(input_name) => sources
            .get_input_by_name(&input_name.intern())
            .map_or_else(|| url.to_string(), |input| resolve_provider_url_with_input(input.as_ref(), url)),
        PlaylistRequest::Target(target_id) => sources
            .get_target_by_id(*target_id)
            .and_then(|target| sources.get_source_inputs_by_target_by_name(&target.name))
            .and_then(|input_names| {
                let mut matches = sources
                    .inputs
                    .iter()
                    .filter(|input| input_names.contains(&input.name) && input.get_resolve_provider(url).is_some());
                let first = matches.next()?;
                if matches.next().is_some() {
                    return None;
                }
                Some(resolve_provider_url_with_input(first.as_ref(), url))
            })
            .unwrap_or_else(|| url.to_string()),
        PlaylistRequest::CustomXtream(_) | PlaylistRequest::CustomM3u(_) => url.to_string(),
    }
}

/// Headers of a Web UI image request that may reach the provider. The browser's own User-Agent is
/// dropped: providers that only serve players answer it with 403, which left most posters empty.
/// The input's configured headers or the configured default User-Agent apply instead.
fn web_ui_resource_headers(req_headers: &axum::http::HeaderMap) -> axum::http::HeaderMap {
    let mut headers = req_headers.clone();
    headers.remove(axum::http::header::USER_AGENT);
    headers
}

/// Credential headers. A Web UI resource token carries only the URL, not the input it came from,
/// so an origin match may come from any playlist URL; credentials are never sent on that basis.
fn is_credential_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "authorization" | "proxy-authorization" | "cookie")
        || ["auth", "token", "secret", "api-key", "apikey"].iter().any(|part| name.contains(part))
}

/// The input whose server hosts `resource_url`, so its configured headers (User-Agent, ...) are sent,
/// together with the proxy route resolved before the URL is rewritten to the HTTP origin.
/// A credential match owns the URL and beats an origin-only match; on a tie the earlier
/// input wins. The route is resolved for the owner only.
fn web_ui_resource_input(
    app_state: &Arc<AppState>,
    resource_url: &str,
) -> Result<Option<(Arc<ConfigInput>, crate::model::ProxyRoute)>, shared::error::TuliproxError> {
    let Some(url) = shared::model::persisted_resource_url(resource_url) else {
        return Ok(None);
    };
    let Ok(resource) = Url::parse(url.as_ref()) else {
        return Ok(None);
    };
    let sources = app_state.app_config.sources.load();
    let mut best: Option<(bool, Arc<ConfigInput>, String, Option<String>)> = None;
    for input in &sources.inputs {
        let Some(matched) = resource_input_match(input, &resource) else {
            continue;
        };
        let replaces = best.as_ref().is_none_or(|(credential_match, ..)| matched.credential_match && !credential_match);
        if replaces {
            best = Some((
                matched.credential_match,
                Arc::clone(input),
                matched.origin,
                matched.account_name.map(ToString::to_string),
            ));
        }
        if matched.credential_match {
            break;
        }
    }
    let Some((_, input, origin, account_name)) = best else {
        return Ok(None);
    };
    let route = app_state.route_for_account(&input, account_name.as_deref())?;
    // Aliases share the parent's headers and method (`ConfigInput::as_input`).
    let mut prepared = input.as_ref().clone();
    prepared.url = origin;
    prepared.method = shared::model::InputFetchMethod::GET;
    prepared.headers.retain(|name, _| !is_credential_header(name));
    Ok(Some((Arc::new(prepared), route)))
}

pub(super) async fn playlist_resource(
    req_headers: axum::http::HeaderMap,
    axum::extract::Path(resource): axum::extract::Path<String>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let encrypt_secret = app_state.get_encrypt_secret();
    if let Ok(resource_url) = open_web_ui_resource_url(&encrypt_secret, &resource) {
        if let Some((input_id, cluster, provider_id)) = parse_stalker_resource(&resource_url) {
            return stalker_resource_response(&app_state, input_id, cluster, provider_id).await;
        }
        // This route serves every icon the Web UI shows, so it is classified like the player routes:
        // a public destination goes out through the proxy-aware fetch, which honours a configured
        // proxy, while one that is not provably public is fetched directly so the request cannot leave
        // through a proxy that has no route to it.
        let headers = web_ui_resource_headers(&req_headers);
        let matched = web_ui_resource_input(&app_state, &resource_url);
        let (input, route) = match matched {
            Ok(Some((input, route))) => (Some(input), Some(route)),
            Ok(None) => (None, None),
            Err(err) => {
                warn!(
                    "Web UI resource input has no proxy route: {}",
                    shared::utils::sanitize_sensitive_info(&err.to_string())
                );
                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        resource_proxy_response_with_selection(&app_state, &resource_url, &headers, input.as_deref(), route.as_ref())
            .await
            .into_response()
    } else {
        axum::http::StatusCode::BAD_REQUEST.into_response()
    }
}

fn parse_stalker_resource(resource: &str) -> Option<(u16, XtreamCluster, u32)> {
    let mut parts = resource.strip_prefix(STALKER_RESOURCE_SCHEME)?.split('/');
    let input_id = parts.next()?.parse().ok()?;
    let cluster = parts.next()?.parse().ok()?;
    let provider_id = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((input_id, cluster, provider_id))
}

/// Resolves a Stalker preview link for the input's own account and redirects to it after the public URL check.
async fn stalker_resource_response(
    app_state: &Arc<AppState>,
    input_id: u16,
    cluster: XtreamCluster,
    provider_id: u32,
) -> axum::response::Response {
    let Some(input) = app_state.app_config.get_input_by_id(input_id).filter(|input| input.input_type.is_stalker())
    else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    let kind = match cluster {
        XtreamCluster::Live => StalkerStreamKind::Live,
        XtreamCluster::Video => StalkerStreamKind::Movie,
        XtreamCluster::Series => StalkerStreamKind::Episode,
    };
    let Ok(route) = app_state.http_clients.proxy_manager.snapshot().route_for_account(&input, None) else {
        return axum::http::StatusCode::BAD_GATEWAY.into_response();
    };
    match re_resolve_stalker_url(
        &app_state.app_config,
        route.client(),
        &route.fingerprint,
        &input,
        &input.name,
        provider_id,
        kind,
        false,
    )
    .await
    {
        Ok(Some(resolved_url)) => {
            let Ok(url) = Url::parse(&resolved_url) else {
                return axum::http::StatusCode::BAD_GATEWAY.into_response();
            };
            if validate_public_playable_url(&url).await.is_err() {
                return axum::http::StatusCode::BAD_GATEWAY.into_response();
            }
            // A preview has no proxy user or proven client IP; the stream identity still binds
            // the token to this channel, and a signing failure fails closed.
            let item = RedirectSigningItem {
                input_name: &input.name,
                provider_id: Some(provider_id),
                virtual_id: provider_id,
                username: "",
                client_ip: "",
            };
            match item.sign(&input, url.as_str()) {
                Ok(signed_url) => axum::response::Redirect::temporary(&signed_url).into_response(),
                Err(status) => status.into_response(),
            }
        }
        Ok(None) => axum::http::StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            error!("Failed to resolve Stalker preview stream: {}", sanitize_sensitive_info(&err.to_string()));
            axum::http::StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

pub(super) async fn playlist_resolve_url(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Json(request): axum::extract::Json<PlaylistUrlResolveRequest>,
) -> impl IntoResponse + Send {
    match request {
        PlaylistUrlResolveRequest::Webplayer { target_id, virtual_id, cluster } => {
            let sources = match app_state.playlist_sources_for_request(&headers) {
                Ok(sources) => sources,
                Err(status) => return status.into_response(),
            };
            if sources.get_target_by_id(target_id).is_none() {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
            playlist_webplayer(axum::extract::State(app_state), target_id, virtual_id, cluster).into_response()
        }
        PlaylistUrlResolveRequest::Provider { playlist_request, url } => {
            let sources = if matches!(playlist_request, PlaylistRequest::Target(_)) {
                match app_state.playlist_sources_for_request(&headers) {
                    Ok(sources) => sources,
                    Err(status) => return status.into_response(),
                }
            } else {
                app_state.app_config.sources.load_full()
            };
            resolve_provider_url_for_request(&sources, &playlist_request, &url).into_response()
        }
    }
}

#[cfg(test)]
mod web_ui_resource_tests {
    use super::{web_ui_resource_headers, web_ui_resource_input};
    use crate::{
        api::api_utils::resource_input_for_url,
        model::{ConfigInput, ConfigProvider, ProviderDnsCache, SourcesConfig},
    };
    use axum::http::{header, HeaderMap, HeaderValue};
    use shared::{
        model::{InputFetchMethod, InputType, ProviderUrlSelectionPolicy},
        utils::Internable,
    };
    use std::{collections::HashMap, sync::Arc};

    #[test]
    fn browser_user_agent_is_not_forwarded_to_the_provider() {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, HeaderValue::from_static("Mozilla/5.0 Chrome/140"));
        headers.insert(header::ACCEPT, HeaderValue::from_static("image/avif,image/webp"));
        let forwarded = web_ui_resource_headers(&headers);
        assert!(forwarded.get(header::USER_AGENT).is_none());
        assert_eq!(forwarded.get(header::ACCEPT).and_then(|v| v.to_str().ok()), Some("image/avif,image/webp"));
    }

    #[tokio::test]
    async fn provider_scheme_input_resolves_origins_and_sanitizes_for_web_ui() {
        let provider = Arc::new(ConfigProvider {
            name: "demo".into(),
            urls: vec!["http://10.0.0.1:8080".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
            current_url_index: std::sync::atomic::AtomicUsize::new(0),
            dns: None,
            dns_cache: Arc::new(ProviderDnsCache::default()),
        });

        let mut headers = HashMap::new();
        headers.insert("user-agent".to_string(), "DemoPlayer/1.0".to_string());
        headers.insert("authorization".to_string(), "Bearer secret-token".to_string());
        headers.insert("cookie".to_string(), "session=abc".to_string());
        headers.insert("x-api-key".to_string(), "key-123".to_string());

        let input = Arc::new(ConfigInput {
            id: 1,
            name: "provider-input".intern(),
            input_type: InputType::Xtream,
            url: "provider://demo".to_string(),
            provider_configs: Some(vec![provider]),
            headers,
            method: InputFetchMethod::POST,
            enabled: true,
            ..Default::default()
        });

        let app_state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let sources = SourcesConfig { inputs: vec![Arc::clone(&input)], ..Default::default() };
        app_state.app_config.sources.store(Arc::new(sources));

        let logo_url = "http://10.0.0.1:8080/logo.png";
        let (matched, _) = web_ui_resource_input(&app_state, logo_url)
            .expect("input lookup")
            .expect("provider input should resolve and match");

        // Finding 2: Origin is resolved so resource_input_for_url also matches
        assert!(resource_input_for_url(Some(&matched), logo_url).is_some());
        assert_eq!(matched.headers.get("user-agent").map(String::as_str), Some("DemoPlayer/1.0"));

        // Finding 3: Auth headers stripped
        assert!(!matched.headers.contains_key("authorization"));
        assert!(!matched.headers.contains_key("cookie"));
        assert!(!matched.headers.contains_key("x-api-key"));

        // Finding 4: Method is GET even though input was POST
        assert_eq!(matched.method, InputFetchMethod::GET);
    }

    #[tokio::test]
    async fn http_scheme_input_sanitizes_auth_headers_and_forces_get_method() {
        let mut headers = HashMap::new();
        headers.insert("user-agent".to_string(), "CustomUA/2.0".to_string());
        headers.insert("authorization".to_string(), "Basic dXNlcjpwYXNz".to_string());
        headers.insert("cookie".to_string(), "token=xyz".to_string());

        let input = Arc::new(ConfigInput {
            id: 2,
            name: "http-input".intern(),
            input_type: InputType::M3u,
            url: "http://example.com:8080/playlist.m3u8".to_string(),
            headers,
            method: InputFetchMethod::POST,
            enabled: true,
            ..Default::default()
        });

        let app_state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let sources = SourcesConfig { inputs: vec![Arc::clone(&input)], ..Default::default() };
        app_state.app_config.sources.store(Arc::new(sources));

        let logo_url = "http://example.com:8080/logo.png";
        let (matched, _) = web_ui_resource_input(&app_state, logo_url)
            .expect("input lookup")
            .expect("http input should match by origin");

        assert!(resource_input_for_url(Some(&matched), logo_url).is_some());
        assert_eq!(matched.headers.get("user-agent").map(String::as_str), Some("CustomUA/2.0"));
        assert!(!matched.headers.contains_key("authorization"));
        assert!(!matched.headers.contains_key("cookie"));
        assert_eq!(matched.method, InputFetchMethod::GET);
    }

    fn alias(id: u16, url: &str, enabled: bool) -> crate::model::ConfigInputAlias {
        crate::model::ConfigInputAlias {
            id,
            name: format!("alias-{id}").intern(),
            url: url.to_string(),
            username: None,
            password: None,
            priority: 0,
            max_connections: 0,
            exp_date: None,
            enabled,
            stalker: None,
            account_disabled_reason: None,
        }
    }

    #[tokio::test]
    async fn enabled_alias_origin_keeps_the_input_user_agent() {
        let provider = Arc::new(ConfigProvider {
            name: "mirror".into(),
            urls: vec!["http://10.0.0.9:8080".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
            current_url_index: std::sync::atomic::AtomicUsize::new(0),
            dns: None,
            dns_cache: Arc::new(ProviderDnsCache::default()),
        });
        let input = Arc::new(ConfigInput {
            id: 3,
            name: "aliased-input".intern(),
            input_type: InputType::Xtream,
            url: "http://primary.example:8080".to_string(),
            provider_configs: Some(vec![provider]),
            headers: HashMap::from([("user-agent".to_string(), "AliasUA/1.0".to_string())]),
            aliases: Some(vec![
                alias(4, "http://backup.example:8080", true),
                alias(5, "provider://mirror", true),
                alias(6, "http://disabled.example:8080", false),
            ]),
            enabled: true,
            ..Default::default()
        });
        let app_state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let sources = SourcesConfig { inputs: vec![Arc::clone(&input)], ..Default::default() };
        app_state.app_config.sources.store(Arc::new(sources));

        for logo_url in ["http://backup.example:8080/logo.png", "http://10.0.0.9:8080/logo.png"] {
            let (matched, _) = web_ui_resource_input(&app_state, logo_url).expect("input lookup").expect(logo_url);
            assert!(resource_input_for_url(Some(&matched), logo_url).is_some(), "{logo_url}");
            assert_eq!(matched.headers.get("user-agent").map(String::as_str), Some("AliasUA/1.0"), "{logo_url}");
        }
        assert!(web_ui_resource_input(&app_state, "http://disabled.example:8080/logo.png")
            .expect("input lookup")
            .is_none());
    }

    fn credential_alias(id: u16, name: &str, username: &str, password: &str) -> crate::model::ConfigInputAlias {
        crate::model::ConfigInputAlias {
            id,
            name: name.intern(),
            url: "http://provider.example:8080".to_string(),
            username: Some(username.to_string()),
            password: Some(password.to_string()),
            priority: 0,
            max_connections: 0,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }
    }

    fn shared_credential_input() -> Arc<ConfigInput> {
        Arc::new(ConfigInput {
            id: 10,
            name: "input_shared".intern(),
            input_type: InputType::Xtream,
            url: "http://provider.example:8080".to_string(),
            username: Some("sub_1".to_string()),
            password: Some("pw1".to_string()),
            aliases: Some(vec![credential_alias(11, "alias_shared", "sub_2", "pw2")]),
            enabled: true,
            ..Default::default()
        })
    }

    fn proxy_config(proxies: Vec<crate::model::NamedProxyConfig>) -> crate::model::Config {
        crate::model::Config {
            proxy: Some(crate::model::ProxyConfig {
                url: "http://127.0.0.1:9".to_string(),
                username: None,
                password: None,
            }),
            proxies,
            ..crate::model::Config::default()
        }
    }

    fn named_proxy(name: &str, inputs: Vec<Arc<str>>, aliases: Vec<Arc<str>>) -> crate::model::NamedProxyConfig {
        crate::model::NamedProxyConfig {
            name: Arc::from(name),
            direct: false,
            proxy: Some(crate::model::ProxyConfig {
                url: "http://127.0.0.1:9".to_string(),
                username: None,
                password: None,
            }),
            providers: Vec::new(),
            inputs,
            aliases,
        }
    }

    #[tokio::test]
    async fn alias_credentials_on_a_shared_origin_select_the_alias_route() {
        let input = shared_credential_input();
        let cfg = proxy_config(vec![named_proxy("alias_proxy", Vec::new(), vec![Arc::from("alias_shared")])]);
        let app_state = crate::api::model::create_test_app_state(cfg);
        app_state
            .app_config
            .sources
            .store(Arc::new(SourcesConfig { inputs: vec![Arc::clone(&input)], ..Default::default() }));
        crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config)
            .expect("reload http clients");

        let (_, route) = web_ui_resource_input(&app_state, "http://provider.example:8080/movie/sub_2/pw2/logo.png")
            .expect("input lookup")
            .expect("alias url matches");
        assert_eq!(route.selection, crate::model::ProxySelection::Named(Arc::from("alias_proxy")));

        let (_, route) = web_ui_resource_input(&app_state, "http://provider.example:8080/movie/sub_1/pw1/logo.png")
            .expect("input lookup")
            .expect("root url matches");
        assert_eq!(route.selection, crate::model::ProxySelection::Default);
    }

    #[tokio::test]
    async fn credential_owner_beats_an_earlier_origin_only_input_without_a_route() {
        let first = Arc::new(ConfigInput {
            id: 20,
            name: "first_origin".intern(),
            input_type: InputType::Xtream,
            url: "http://provider.example:8080".to_string(),
            username: Some("other".to_string()),
            password: Some("otherpw".to_string()),
            enabled: true,
            ..Default::default()
        });
        let second = shared_credential_input();
        let cfg = proxy_config(vec![named_proxy("alias_proxy", Vec::new(), vec![Arc::from("alias_shared")])]);
        let app_state = crate::api::model::create_test_app_state(cfg);
        // The snapshot knows only the second input; the first one has no route in it.
        app_state
            .app_config
            .sources
            .store(Arc::new(SourcesConfig { inputs: vec![Arc::clone(&second)], ..Default::default() }));
        crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config)
            .expect("reload http clients");
        app_state
            .app_config
            .sources
            .store(Arc::new(SourcesConfig { inputs: vec![first, Arc::clone(&second)], ..Default::default() }));

        let (matched, route) =
            web_ui_resource_input(&app_state, "http://provider.example:8080/movie/sub_2/pw2/logo.png")
                .expect("input lookup")
                .expect("credential owner matches");
        assert_eq!(matched.name.as_ref(), "input_shared");
        assert_eq!(route.selection, crate::model::ProxySelection::Named(Arc::from("alias_proxy")));
    }

    #[tokio::test]
    async fn origin_only_tie_keeps_the_first_input() {
        let first = Arc::new(ConfigInput {
            id: 20,
            name: "first_origin".intern(),
            input_type: InputType::Xtream,
            url: "http://provider.example:8080".to_string(),
            username: Some("other".to_string()),
            password: Some("otherpw".to_string()),
            enabled: true,
            ..Default::default()
        });
        let second = shared_credential_input();
        let cfg = proxy_config(vec![
            named_proxy("proxy_first", vec![Arc::from("first_origin")], Vec::new()),
            named_proxy("proxy_second", vec![Arc::from("input_shared")], Vec::new()),
        ]);
        let app_state = crate::api::model::create_test_app_state(cfg);
        app_state
            .app_config
            .sources
            .store(Arc::new(SourcesConfig { inputs: vec![first, Arc::clone(&second)], ..Default::default() }));
        crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config)
            .expect("reload http clients");

        let (matched, route) = web_ui_resource_input(&app_state, "http://provider.example:8080/logo.png")
            .expect("input lookup")
            .expect("origin matches");
        assert_eq!(matched.name.as_ref(), "first_origin");
        assert_eq!(route.selection, crate::model::ProxySelection::Named(Arc::from("proxy_first")));
    }

    #[tokio::test]
    async fn web_ui_resource_keeps_provider_proxy_after_origin_rewrite() {
        use axum::response::IntoResponse;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        async fn spawn_proxy() -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>, tokio::task::JoinHandle<()>)
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
            let addr = listener.local_addr().expect("proxy addr");
            let reqs = Arc::new(std::sync::Mutex::new(Vec::new()));
            let reqs_clone = Arc::clone(&reqs);
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    let reqs = Arc::clone(&reqs_clone);
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                            let mut chunk = [0_u8; 512];
                            match socket.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => raw.extend_from_slice(&chunk[..n]),
                            }
                        }
                        if let Some(first) = String::from_utf8_lossy(&raw).lines().next() {
                            reqs.lock().expect("lock").push(first.to_string());
                        }
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\npng";
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
            (addr, reqs, handle)
        }

        let (global_addr, global_reqs, global_task) = spawn_proxy().await;
        let (provider_addr, provider_reqs, provider_task) = spawn_proxy().await;

        let provider = Arc::new(ConfigProvider {
            name: "demo_prov".into(),
            urls: vec!["http://origin-prov.invalid:8080".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
            current_url_index: std::sync::atomic::AtomicUsize::new(0),
            dns: None,
            dns_cache: Arc::new(ProviderDnsCache::default()),
        });
        let input = Arc::new(ConfigInput {
            id: 1,
            name: "provider-input".intern(),
            input_type: InputType::Xtream,
            url: "provider://demo_prov".to_string(),
            provider_configs: Some(vec![Arc::clone(&provider)]),
            enabled: true,
            ..Default::default()
        });
        let proxy_prov = crate::model::NamedProxyConfig {
            name: Arc::from("proxy_prov"),
            direct: false,
            proxy: Some(crate::model::ProxyConfig {
                url: format!("http://{provider_addr}"),
                username: None,
                password: None,
            }),
            providers: vec![Arc::from("demo_prov")],
            inputs: Vec::new(),
            aliases: Vec::new(),
        };
        let cfg = crate::model::Config {
            proxy: Some(crate::model::ProxyConfig {
                url: format!("http://{global_addr}"),
                username: None,
                password: None,
            }),
            proxies: vec![proxy_prov],
            ..crate::model::Config::default()
        };
        let app_state = crate::api::model::create_test_app_state(cfg);
        app_state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: vec![input],
            provider: vec![provider],
            ..Default::default()
        }));
        crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config)
            .expect("reload http clients");

        let token = shared::utils::seal_web_ui_resource_url(
            &app_state.get_encrypt_secret(),
            "http://origin-prov.invalid:8080/logo.png",
        );
        let resp = super::playlist_resource(
            HeaderMap::new(),
            axum::extract::Path(token),
            axum::extract::State(Arc::clone(&app_state)),
        )
        .await
        .into_response();

        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert_eq!(provider_reqs.lock().expect("lock").len(), 1);
        assert!(global_reqs.lock().expect("lock").is_empty());

        global_task.abort();
        provider_task.abort();
    }
}
