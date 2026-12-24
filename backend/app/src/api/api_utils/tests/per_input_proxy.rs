use super::{
    create_test_app_config, create_test_app_state_for_config, create_test_fingerprint, create_test_local_channel,
    create_test_provider_app_config, force_provider_stream_response, resource_response, ForceStreamRequestContext,
    ResourceFetchPolicy,
};
use crate::{
    api::model::{build_http_clients, reload_http_clients, ConnectionKind, UserSession},
    model::{
        Config, ConfigInput, ConfigInputAlias, ConfigProvider, HttpClients, NamedProxyConfig, ProxyClientSet,
        ProxyConfig, ProxySelection, ProxyUserCredentials, SourcesConfig,
    },
};
use axum::{http::HeaderMap, response::IntoResponse};
use http_body_util::BodyExt;
use shared::{
    model::{InputFetchMethod, InputType, PlaylistItemType, UserConnectionPermission, XtreamCluster},
    utils::Internable,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

async fn spawn_counting_http_server(
    content_type: &'static str,
    body: &'static [u8],
) -> (SocketAddr, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock server");
    let addr = listener.local_addr().expect("mock server local_addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_clone = Arc::clone(&requests);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let requests = Arc::clone(&requests_clone);
            tokio::spawn(async move {
                let Some(req_text) = read_request_head(&mut socket).await else { return };
                if let Ok(mut guard) = requests.lock() {
                    guard.push(first_line(&req_text));
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (addr, requests, handle)
}

/// Answers the first hop with a redirect to a second host and every other hop with `200 OK`.
async fn spawn_redirecting_proxy(
    redirect_host: &'static str,
    redirect_target: &'static str,
) -> (SocketAddr, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock proxy");
    let addr = listener.local_addr().expect("mock proxy local_addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_clone = Arc::clone(&requests);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let requests = Arc::clone(&requests_clone);
            tokio::spawn(async move {
                let Some(req_text) = read_request_head(&mut socket).await else { return };
                let line = first_line(&req_text);
                let redirect = line.contains(redirect_host);
                if let Ok(mut guard) = requests.lock() {
                    guard.push(line);
                }
                let head = if redirect {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {redirect_target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        .to_string()
                };
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (addr, requests, handle)
}

async fn read_request_head(socket: &mut tokio::net::TcpStream) -> Option<String> {
    let mut raw = Vec::new();
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut chunk = [0_u8; 1024];
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
        }
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn first_line(req_text: &str) -> String { req_text.lines().next().unwrap_or_default().to_string() }

fn proxy_config_for(addr: SocketAddr) -> ProxyConfig {
    ProxyConfig { url: format!("http://{addr}"), username: None, password: None }
}

fn named_proxy(name: &str, addr: SocketAddr) -> NamedProxyConfig {
    NamedProxyConfig {
        name: Arc::from(name),
        direct: false,
        proxy: Some(proxy_config_for(addr)),
        providers: Vec::new(),
        inputs: Vec::new(),
        aliases: Vec::new(),
    }
}

fn direct_proxy(name: &str) -> NamedProxyConfig {
    NamedProxyConfig {
        name: Arc::from(name),
        direct: true,
        proxy: None,
        providers: Vec::new(),
        inputs: Vec::new(),
        aliases: Vec::new(),
    }
}

fn config_with_proxies(global: SocketAddr, proxies: Vec<NamedProxyConfig>, storage_dir: String) -> Config {
    Config { storage_dir, proxy: Some(proxy_config_for(global)), proxies, ..Config::default() }
}

fn input_with(
    addr: SocketAddr,
    name: &str,
    input_type: InputType,
    aliases: Option<Vec<ConfigInputAlias>>,
) -> ConfigInput {
    ConfigInput {
        id: 1,
        name: name.intern(),
        input_type,
        url: format!("http://{addr}"),
        enabled: true,
        aliases,
        ..ConfigInput::default()
    }
}

fn alias_with(addr: SocketAddr, id: u16, name: &str) -> ConfigInputAlias {
    ConfigInputAlias {
        id,
        name: name.intern(),
        url: format!("http://{addr}"),
        username: None,
        password: None,
        priority: 0,
        max_connections: 1,
        exp_date: None,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    }
}

fn sources_with(inputs: Vec<ConfigInput>) -> SourcesConfig {
    SourcesConfig { inputs: inputs.into_iter().map(Arc::new).collect(), ..SourcesConfig::default() }
}

/// Builds the state for `config`, stores `sources`, and refreshes the proxy snapshot.
fn state_with(config: Config, sources: SourcesConfig) -> Arc<crate::api::model::AppState> {
    let app_config = create_test_app_config();
    app_config.config.store(Arc::new(config));
    app_config.sources.store(Arc::new(sources));
    let app_state = create_test_app_state_for_config(Arc::new(app_config));
    reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload http clients");
    app_state
}

/// Client set of `selection`, read from the snapshot the clients belong to.
fn clients_for(
    http_clients: &HttpClients,
    selection: &ProxySelection,
) -> Result<Arc<ProxyClientSet>, shared::error::TuliproxError> {
    http_clients.proxy_manager.snapshot().route(selection.clone()).map(|route| route.clients)
}

async fn get_text(app_state: &crate::api::model::AppState, url: &str, selection: &ProxySelection) -> bool {
    clients_for(&app_state.http_clients, selection)
        .expect("selected client set")
        .default
        .get(url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .is_ok_and(|response| response.status().is_success())
}

#[tokio::test]
async fn client_sets_and_reload_follow_the_configured_proxies() {
    let (origin_addr, origin_reqs, origin_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (named_addr, named_reqs, named_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (spare_addr, spare_reqs, spare_task) = spawn_counting_http_server("text/plain", b"ok").await;

    let app_config = create_test_app_config();
    app_config.config.store(Arc::new(config_with_proxies(
        global_addr,
        vec![named_proxy("proxy_a", named_addr), direct_proxy("direct_b")],
        String::new(),
    )));
    let http_clients = build_http_clients(&app_config).expect("build_http_clients");
    let url = format!("http://{origin_addr}/probe");

    assert!(clients_for(&http_clients, &ProxySelection::Default)
        .expect("default set")
        .default
        .get(&url)
        .send()
        .await
        .is_ok());
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);
    assert!(origin_reqs.lock().expect("lock").is_empty());

    assert!(clients_for(&http_clients, &ProxySelection::Direct)
        .expect("direct set")
        .default
        .get(&url)
        .send()
        .await
        .is_ok());
    assert_eq!(origin_reqs.lock().expect("lock").len(), 1);
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);

    assert!(clients_for(&http_clients, &ProxySelection::Named(Arc::from("proxy_a")))
        .expect("named set")
        .default
        .get(&url)
        .send()
        .await
        .is_ok());
    assert_eq!(named_reqs.lock().expect("lock").len(), 1);
    assert_eq!(origin_reqs.lock().expect("lock").len(), 1);

    let err = clients_for(&http_clients, &ProxySelection::Named(Arc::from("missing")))
        .expect_err("unknown proxy name must error");
    assert!(err.to_string().contains("missing"), "{err}");

    app_config.config.store(Arc::new(config_with_proxies(
        global_addr,
        vec![named_proxy("proxy_b", spare_addr)],
        String::new(),
    )));
    reload_http_clients(&http_clients, &app_config).expect("reload_http_clients");

    assert!(clients_for(&http_clients, &ProxySelection::Named(Arc::from("proxy_a"))).is_err());
    assert!(clients_for(&http_clients, &ProxySelection::Named(Arc::from("proxy_b")))
        .expect("reloaded proxy_b set")
        .default
        .get(&url)
        .send()
        .await
        .is_ok());
    assert_eq!(spare_reqs.lock().expect("lock").len(), 1);

    origin_task.abort();
    global_task.abort();
    named_task.abort();
    spare_task.abort();
}

#[tokio::test]
async fn playlist_download_routes_via_the_assigned_proxy() {
    const M3U_BODY: &[u8] = b"#EXTM3U\n#EXTINF:-1,Test Channel\nhttp://127.0.0.1:9/live/1.ts\n";
    let (origin_addr, origin_reqs, origin_task) = spawn_counting_http_server("audio/x-mpegurl", M3U_BODY).await;
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("audio/x-mpegurl", M3U_BODY).await;
    let (proxy_a_addr, proxy_a_reqs, proxy_a_task) = spawn_counting_http_server("audio/x-mpegurl", M3U_BODY).await;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let mut named = named_proxy("proxy_a", proxy_a_addr);
    named.inputs = vec!["input_named".intern()];
    let mut direct = direct_proxy("direct_input");
    direct.inputs = vec!["input_direct".intern()];
    let cfg =
        Arc::new(config_with_proxies(global_addr, vec![named, direct], temp_dir.path().to_string_lossy().into_owned()));
    let inputs = vec![
        input_with(origin_addr, "input_named", InputType::M3u, None),
        input_with(origin_addr, "input_direct", InputType::M3u, None),
        input_with(origin_addr, "input_default", InputType::M3u, None),
    ];
    let app_config = create_test_app_config();
    app_config.config.store(Arc::clone(&cfg));
    app_config.sources.store(Arc::new(sources_with(inputs.clone())));
    let app_config = Arc::new(app_config);
    let http_clients = Arc::new(build_http_clients(&app_config).expect("build_http_clients"));
    let default_client = http_clients.default.load_full();

    // Counts are cumulative: proxy_a, origin (direct), global.
    for (input, expected) in [
        (&inputs[0], (1_usize, 0_usize, 0_usize)),
        (&inputs[1], (1_usize, 1_usize, 0_usize)),
        (&inputs[2], (1_usize, 1_usize, 1_usize)),
    ] {
        let (groups, errs) = tuliprox_iptv::m3u::download_m3u_playlist_with_clients(
            &app_config,
            &default_client,
            Some(&http_clients),
            &cfg,
            input,
        )
        .await;
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(groups.len(), 1);
        let counts = (
            proxy_a_reqs.lock().expect("lock").len(),
            origin_reqs.lock().expect("lock").len(),
            global_reqs.lock().expect("lock").len(),
        );
        assert_eq!(counts, expected, "unexpected routing for {}", input.name);
    }

    origin_task.abort();
    global_task.abort();
    proxy_a_task.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn streaming_path_routes_via_the_assigned_proxy() {
    const STREAM_BYTES: &[u8] = b"stream-data";
    let (origin_addr, origin_reqs, origin_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;
    let (proxy_a_addr, proxy_a_reqs, proxy_a_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;

    let cases = [
        ("input_proxy_a", (1usize, 0usize, 0usize)),
        ("input_direct", (1usize, 1usize, 0usize)),
        ("input_default", (1usize, 1usize, 1usize)),
    ];
    let all_inputs: Vec<Arc<ConfigInput>> = cases
        .iter()
        .enumerate()
        .map(|(idx, (name, _))| {
            Arc::new(ConfigInput {
                id: u16::try_from(idx + 1).expect("small test id"),
                name: name.intern(),
                input_type: InputType::Xtream,
                url: format!("http://{origin_addr}"),
                enabled: true,
                priority: 0,
                max_connections: 2,
                method: InputFetchMethod::default(),
                ..ConfigInput::default()
            })
        })
        .collect();

    for (idx, (name, expected_counts)) in cases.into_iter().enumerate() {
        let origin_url = format!("http://{origin_addr}/live/{idx}.ts");
        let input = Arc::clone(&all_inputs[idx]);
        let mut named = named_proxy("proxy_a", proxy_a_addr);
        named.inputs = vec!["input_proxy_a".intern()];
        let mut direct = direct_proxy("direct_input");
        direct.inputs = vec!["input_direct".intern()];
        let app_config = create_test_provider_app_config();
        app_config.config.store(Arc::new(config_with_proxies(global_addr, vec![named, direct], String::new())));
        app_config.sources.store(Arc::new(SourcesConfig { inputs: all_inputs.clone(), ..SourcesConfig::default() }));
        let app_state = create_test_app_state_for_config(Arc::new(app_config));
        reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload test clients");

        let client_addr = SocketAddr::from(([127, 0, 0, 1], 46000 + u16::try_from(idx).expect("port offset")));
        let fingerprint = create_test_fingerprint(client_addr);
        let mut user = ProxyUserCredentials::default();
        user.username = "viewer".to_string();
        let session = UserSession {
            token: format!("proxy-routing-token-{idx}"),
            transition_version: 1,
            virtual_id: 41,
            provider: Arc::clone(&input.name),
            stream_url: origin_url.as_str().intern(),
            provider_session_headers: HashMap::new(),
            provider_session_headers_host: None,
            media_started: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            user_agent_stream_index: None,
            addr: client_addr,
            socket_bound: false,
            active_addrs: vec![client_addr],
            ts: 1,
            started_at: 1,
            permission: UserConnectionPermission::Allowed,
            connection_kind: Some(crate::api::model::ConnectionKind::Normal),
            lifecycle: crate::api::model::PlaybackLifecycle::Active,
            ..Default::default()
        };
        let mut stream_channel = create_test_local_channel(&origin_url);
        stream_channel.provider_id = u32::from(input.id);
        stream_channel.input_name = Arc::clone(&input.name);
        stream_channel.item_type = PlaylistItemType::Catchup;
        stream_channel.cluster = XtreamCluster::Live;
        stream_channel.url = origin_url.as_str().intern();

        let response = force_provider_stream_response(
            &fingerprint,
            &app_state,
            &session,
            stream_channel,
            ForceStreamRequestContext {
                is_head: false,
                req_headers: &HeaderMap::new(),
                input: &input,
                user: &user,
                session_reservation_ttl_secs: 0,
                content_representation: crate::api::model::ProviderContentRepresentationMode::Identity,
            },
            None,
        )
        .await
        .into_response();

        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = response.into_body().collect().await.expect("collect stream body").to_bytes();
        assert_eq!(body.as_ref(), STREAM_BYTES);

        assert_eq!(
            (
                proxy_a_reqs.lock().expect("lock").len(),
                origin_reqs.lock().expect("lock").len(),
                global_reqs.lock().expect("lock").len(),
            ),
            expected_counts,
            "unexpected routing counts for {name}"
        );
    }

    origin_task.abort();
    global_task.abort();
    proxy_a_task.abort();
}

/// Failover changes the account that serves the stream, and the route follows that account.
#[tokio::test]
async fn the_serving_alias_decides_the_route() {
    let (origin_addr, origin_reqs, origin_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (global_addr, _global_reqs, global_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (left_addr, left_reqs, left_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (right_addr, right_reqs, right_task) = spawn_counting_http_server("text/plain", b"ok").await;

    let aliases = Some(vec![alias_with(origin_addr, 2, "alias_a"), alias_with(origin_addr, 3, "alias_b")]);
    let input = input_with(origin_addr, "input_failover", InputType::Xtream, aliases);
    let mut proxy_x = named_proxy("proxy_x", left_addr);
    proxy_x.aliases = vec!["alias_a".intern()];
    let mut proxy_y = named_proxy("proxy_y", right_addr);
    proxy_y.aliases = vec!["alias_b".intern()];
    let app_state = state_with(
        config_with_proxies(global_addr, vec![proxy_x, proxy_y], String::new()),
        sources_with(vec![input.clone()]),
    );
    let url = format!("http://{origin_addr}/probe");

    let via_a = app_state.route_for_account(&input, Some("alias_a")).expect("alias_a route");
    assert_eq!(via_a.selection, ProxySelection::Named(Arc::from("proxy_x")));
    assert!(get_text(&app_state, &url, &via_a.selection).await);
    assert_eq!(left_reqs.lock().expect("lock").len(), 1);
    assert!(right_reqs.lock().expect("lock").is_empty());

    // Alias A is exhausted, so alias B serves the next request.
    let via_b = app_state.route_for_account(&input, Some("alias_b")).expect("alias_b route");
    assert_eq!(via_b.selection, ProxySelection::Named(Arc::from("proxy_y")));
    assert!(get_text(&app_state, &url, &via_b.selection).await);
    assert_eq!(right_reqs.lock().expect("lock").len(), 1);
    assert_eq!(left_reqs.lock().expect("lock").len(), 1);
    assert!(origin_reqs.lock().expect("lock").is_empty());

    origin_task.abort();
    global_task.abort();
    left_task.abort();
    right_task.abort();
}

#[tokio::test]
async fn a_redirect_hop_keeps_the_assigned_proxy() {
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let redirect_target = "http://origin2.invalid/two";
    let (proxy_addr, proxy_reqs, proxy_task) = spawn_redirecting_proxy("origin1.invalid", redirect_target).await;

    let input = ConfigInput {
        id: 1,
        name: "input_redirect".intern(),
        input_type: InputType::M3u,
        url: "http://origin1.invalid/one".to_string(),
        enabled: true,
        ..ConfigInput::default()
    };
    let mut named = named_proxy("proxy_redirect", proxy_addr);
    named.inputs = vec!["input_redirect".intern()];
    let app_state =
        state_with(config_with_proxies(global_addr, vec![named], String::new()), sources_with(vec![input.clone()]));

    let response = resource_response(
        &app_state,
        ResourceFetchPolicy::Public,
        "http://origin1.invalid/one",
        &HeaderMap::new(),
        Some(&input),
    )
    .await
    .into_response();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = response.into_body().collect().await.expect("collect resource body").to_bytes();
    assert_eq!(body.as_ref(), b"ok");

    let requests = proxy_reqs.lock().expect("lock").clone();
    assert_eq!(
        requests,
        vec![
            "GET http://origin1.invalid/one HTTP/1.1".to_string(),
            "GET http://origin2.invalid/two HTTP/1.1".to_string(),
        ],
        "both redirect hops must use the assigned proxy in order"
    );
    assert!(global_reqs.lock().expect("lock").is_empty());

    global_task.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn reloading_the_assignments_changes_the_route_of_the_next_request() {
    let (origin_addr, origin_reqs, origin_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (left_addr, left_reqs, left_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (right_addr, right_reqs, right_task) = spawn_counting_http_server("text/plain", b"ok").await;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let storage_dir = temp_dir.path().join("storage");
    let config_yml = temp_dir.path().join("config.yml");
    let sources_yml = temp_dir.path().join("source.yml");
    std::fs::write(
        &sources_yml,
        format!(
            "inputs:\n  - name: input_reload\n    type: xtream\n    url: http://{origin_addr}\nsources:\n  - inputs:\n      - input_reload\n    targets:\n      - name: Main\n        filter: 'Group ~ \".*\"'\n        output:\n          - type: xtream\n"
        ),
    )
    .expect("write source.yml");
    let render_config = |proxy_name: &str, proxy_addr: SocketAddr| {
        format!(
            "api:\n  host: localhost\n  port: 8901\n  web_root: ./web\nstorage_dir: {}\nproxy:\n  url: http://{global_addr}\nproxies:\n  - name: {proxy_name}\n    url: http://{proxy_addr}\n    inputs:\n      - input_reload\n",
            storage_dir.display()
        )
    };
    std::fs::write(&config_yml, render_config("proxy_x", left_addr)).expect("write initial config.yml");

    let input = input_with(origin_addr, "input_reload", InputType::Xtream, None);
    let mut proxy_x = named_proxy("proxy_x", left_addr);
    proxy_x.inputs = vec!["input_reload".intern()];
    let app_state = state_with(
        config_with_proxies(global_addr, vec![proxy_x], storage_dir.to_string_lossy().into_owned()),
        sources_with(vec![input.clone()]),
    );
    let mut paths = (*app_state.app_config.paths.load_full()).clone();
    paths.config_path = temp_dir.path().to_string_lossy().into_owned();
    paths.config_file_path = config_yml.to_string_lossy().into_owned();
    paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
    app_state.app_config.paths.store(Arc::new(paths));

    let url = format!("http://{origin_addr}/probe");

    let first = app_state.route_for_account(&input, None).expect("route");
    assert_eq!(first.selection, ProxySelection::Named(Arc::from("proxy_x")));
    assert!(get_text(&app_state, &url, &first.selection).await);
    assert_eq!(left_reqs.lock().expect("lock").len(), 1);

    std::fs::write(&config_yml, render_config("proxy_y", right_addr)).expect("write reloaded config.yml");
    crate::api::config_file::ConfigFile::Config
        .reload(&config_yml, &app_state)
        .await
        .expect("reload config through ConfigFile");

    let second = app_state.route_for_account(&input, None).expect("route");
    assert_eq!(second.selection, ProxySelection::Named(Arc::from("proxy_y")));
    assert!(get_text(&app_state, &url, &second.selection).await);
    assert_eq!(right_reqs.lock().expect("lock").len(), 1);
    assert_eq!(left_reqs.lock().expect("lock").len(), 1);
    assert!(global_reqs.lock().expect("lock").is_empty());
    assert!(origin_reqs.lock().expect("lock").is_empty());

    origin_task.abort();
    global_task.abort();
    left_task.abort();
    right_task.abort();
}

#[tokio::test]
async fn precedence_matrix_routes_alias_input_provider_and_default() {
    let (origin_addr, origin_reqs, origin_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (provider_addr, provider_reqs, provider_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (input_addr, input_reqs, input_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let (alias_addr, alias_reqs, alias_task) = spawn_counting_http_server("text/plain", b"ok").await;

    let provider_cfg = Arc::new(ConfigProvider::from(&shared::model::ConfigProviderDto {
        name: "prov_a".intern(),
        urls: vec![Arc::from(format!("http://{origin_addr}"))],
        provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
        dns: None,
    }));

    let mut alias_a = alias_with(origin_addr, 2, "alias_a");
    alias_a.url = "provider://prov_a/alias".to_string();

    let mut input_a = input_with(origin_addr, "input_a", InputType::Xtream, Some(vec![alias_a]));
    input_a.id = 1;
    input_a.url = "provider://prov_a/input".to_string();
    input_a.provider_configs = Some(vec![Arc::clone(&provider_cfg)]);

    let mut input_prov = input_with(origin_addr, "input_prov", InputType::Xtream, None);
    input_prov.id = 3;
    input_prov.url = "provider://prov_a/input".to_string();
    input_prov.provider_configs = Some(vec![Arc::clone(&provider_cfg)]);

    let mut input_default = input_with(origin_addr, "input_default", InputType::Xtream, None);
    input_default.id = 4;

    let mut p_alias = named_proxy("p_alias", alias_addr);
    p_alias.aliases = vec!["alias_a".intern()];
    let mut p_input = named_proxy("p_input", input_addr);
    p_input.inputs = vec!["input_a".intern()];
    let mut p_provider = named_proxy("p_provider", provider_addr);
    p_provider.providers = vec!["prov_a".intern()];

    let sources = SourcesConfig {
        inputs: vec![Arc::new(input_a.clone()), Arc::new(input_prov.clone()), Arc::new(input_default.clone())],
        provider: vec![provider_cfg],
        ..SourcesConfig::default()
    };
    let app_state =
        state_with(config_with_proxies(global_addr, vec![p_alias, p_input, p_provider], String::new()), sources);
    let url = format!("http://{origin_addr}/probe");

    let sel_alias = app_state.route_for_account(&input_a, Some("alias_a")).expect("alias route");
    assert_eq!(sel_alias.selection, ProxySelection::Named(Arc::from("p_alias")));
    assert!(get_text(&app_state, &url, &sel_alias.selection).await);

    let sel_input = app_state.route_for_account(&input_a, None).expect("input route");
    assert_eq!(sel_input.selection, ProxySelection::Named(Arc::from("p_input")));
    assert!(get_text(&app_state, &url, &sel_input.selection).await);

    let sel_provider = app_state.route_for_account(&input_prov, None).expect("provider route");
    assert_eq!(sel_provider.selection, ProxySelection::Named(Arc::from("p_provider")));
    assert!(get_text(&app_state, &url, &sel_provider.selection).await);

    let sel_default = app_state.route_for_account(&input_default, None).expect("default route");
    assert_eq!(sel_default.selection, ProxySelection::Default);
    assert!(get_text(&app_state, &url, &sel_default.selection).await);

    assert_eq!(alias_reqs.lock().expect("lock").len(), 1);
    assert_eq!(input_reqs.lock().expect("lock").len(), 1);
    assert_eq!(provider_reqs.lock().expect("lock").len(), 1);
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);
    assert!(origin_reqs.lock().expect("lock").is_empty());

    origin_task.abort();
    global_task.abort();
    provider_task.abort();
    input_task.abort();
    alias_task.abort();
}

#[tokio::test]
async fn streaming_failover_to_second_alias_routes_via_its_proxy() {
    const STREAM_BYTES: &[u8] = b"failover-stream-bytes";
    let (origin_addr, origin_reqs, origin_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;
    let (left_addr, left_reqs, left_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;
    let (right_addr, right_reqs, right_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;

    let mut alias_a = alias_with(origin_addr, 2, "alias_a");
    alias_a.username = Some("user_a".to_string());
    alias_a.password = Some("pass_a".to_string());
    let mut alias_b = alias_with(origin_addr, 3, "alias_b");
    alias_b.username = Some("user_b".to_string());
    alias_b.password = Some("pass_b".to_string());
    let aliases = Some(vec![alias_a, alias_b]);
    let mut raw_input = input_with(origin_addr, "input_failover", InputType::Xtream, aliases);
    raw_input.username = Some("user_root".to_string());
    raw_input.password = Some("pass_root".to_string());
    raw_input.account_disabled = true;
    raw_input.max_connections = 1;
    let input = Arc::new(raw_input);

    let mut proxy_x = named_proxy("proxy_x", left_addr);
    proxy_x.aliases = vec!["alias_a".intern()];
    let mut proxy_y = named_proxy("proxy_y", right_addr);
    proxy_y.aliases = vec!["alias_b".intern()];

    let app_config = create_test_provider_app_config();
    app_config.config.store(Arc::new(config_with_proxies(global_addr, vec![proxy_x, proxy_y], String::new())));
    app_config.sources.store(Arc::new(SourcesConfig { inputs: vec![Arc::clone(&input)], ..SourcesConfig::default() }));
    let app_state = create_test_app_state_for_config(Arc::new(app_config));
    reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload test clients");

    // Occupy alias_a's single connection slot so allocation fails over to alias_b.
    let holder_addr = SocketAddr::from(([127, 0, 0, 1], 46100));
    let held = app_state.active_provider.acquire_connection(&input.name, &holder_addr, 0, ConnectionKind::Normal);
    assert!(held.is_some(), "first alias slot must be acquired");

    let client_addr = SocketAddr::from(([127, 0, 0, 1], 46101));
    let fingerprint = create_test_fingerprint(client_addr);
    let mut user = ProxyUserCredentials::default();
    user.username = "viewer".to_string();
    let origin_url = format!("http://{origin_addr}/live/user_root/pass_root/1.ts");
    let session = UserSession {
        token: "proxy-failover-token".to_string(),
        transition_version: 1,
        virtual_id: 42,
        provider: Arc::clone(&input.name),
        stream_url: origin_url.as_str().intern(),
        provider_session_headers: HashMap::new(),
        provider_session_headers_host: None,
        media_started: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        user_agent_stream_index: None,
        addr: client_addr,
        socket_bound: false,
        active_addrs: vec![client_addr],
        ts: 1,
        started_at: 1,
        permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        lifecycle: crate::api::model::PlaybackLifecycle::Active,
        ..Default::default()
    };
    let mut stream_channel = create_test_local_channel(&origin_url);
    stream_channel.provider_id = 1;
    stream_channel.input_name = Arc::clone(&input.name);
    stream_channel.item_type = PlaylistItemType::Live;
    stream_channel.cluster = XtreamCluster::Live;
    stream_channel.url = origin_url.as_str().intern();

    let response = force_provider_stream_response(
        &fingerprint,
        &app_state,
        &session,
        stream_channel,
        ForceStreamRequestContext {
            is_head: false,
            req_headers: &HeaderMap::new(),
            input: &input,
            user: &user,
            session_reservation_ttl_secs: 0,
            content_representation: crate::api::model::ProviderContentRepresentationMode::Identity,
        },
        None,
    )
    .await
    .into_response();

    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = response.into_body().collect().await.expect("collect stream body").to_bytes();
    assert_eq!(body.as_ref(), STREAM_BYTES);

    assert_eq!(right_reqs.lock().expect("lock").len(), 1);
    assert!(left_reqs.lock().expect("lock").is_empty());
    assert!(global_reqs.lock().expect("lock").is_empty());
    assert!(origin_reqs.lock().expect("lock").is_empty());

    origin_task.abort();
    global_task.abort();
    left_task.abort();
    right_task.abort();
}

#[tokio::test]
async fn provider_stream_redirect_keeps_the_assigned_proxy() {
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("text/plain", b"ok").await;
    let redirect_target = "http://origin2.invalid/live/two.ts";
    let (proxy_addr, proxy_reqs, proxy_task) = spawn_redirecting_proxy("origin1.invalid", redirect_target).await;

    let input = Arc::new(ConfigInput {
        id: 1,
        name: "input_stream_redirect".intern(),
        input_type: InputType::Xtream,
        url: "http://origin1.invalid".to_string(),
        enabled: true,
        max_connections: 2,
        ..ConfigInput::default()
    });
    let mut named = named_proxy("proxy_stream_redirect", proxy_addr);
    named.inputs = vec!["input_stream_redirect".intern()];
    let app_config = create_test_provider_app_config();
    app_config.config.store(Arc::new(config_with_proxies(global_addr, vec![named], String::new())));
    app_config.sources.store(Arc::new(SourcesConfig { inputs: vec![Arc::clone(&input)], ..SourcesConfig::default() }));
    let app_state = create_test_app_state_for_config(Arc::new(app_config));
    reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload test clients");

    let origin_url = "http://origin1.invalid/live/one.ts".to_string();
    let client_addr = SocketAddr::from(([127, 0, 0, 1], 46102));
    let fingerprint = create_test_fingerprint(client_addr);
    let mut user = ProxyUserCredentials::default();
    user.username = "viewer".to_string();
    let session = UserSession {
        token: "proxy-redirect-token".to_string(),
        transition_version: 1,
        virtual_id: 43,
        provider: Arc::clone(&input.name),
        stream_url: origin_url.as_str().intern(),
        provider_session_headers: HashMap::new(),
        provider_session_headers_host: None,
        media_started: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        user_agent_stream_index: None,
        addr: client_addr,
        socket_bound: false,
        active_addrs: vec![client_addr],
        ts: 1,
        started_at: 1,
        permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        lifecycle: crate::api::model::PlaybackLifecycle::Active,
        ..Default::default()
    };
    let mut stream_channel = create_test_local_channel(&origin_url);
    stream_channel.provider_id = u32::from(input.id);
    stream_channel.input_name = Arc::clone(&input.name);
    stream_channel.item_type = PlaylistItemType::Catchup;
    stream_channel.cluster = XtreamCluster::Live;
    stream_channel.url = origin_url.as_str().intern();

    let response = force_provider_stream_response(
        &fingerprint,
        &app_state,
        &session,
        stream_channel,
        ForceStreamRequestContext {
            is_head: false,
            req_headers: &HeaderMap::new(),
            input: &input,
            user: &user,
            session_reservation_ttl_secs: 0,
            content_representation: crate::api::model::ProviderContentRepresentationMode::Identity,
        },
        None,
    )
    .await
    .into_response();

    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = response.into_body().collect().await.expect("collect stream body").to_bytes();
    assert_eq!(body.as_ref(), b"ok");

    let requests = proxy_reqs.lock().expect("lock").clone();
    assert_eq!(
        requests,
        vec![
            "GET http://origin1.invalid/live/one.ts HTTP/1.1".to_string(),
            "GET http://origin2.invalid/live/two.ts HTTP/1.1".to_string(),
        ],
        "both provider stream redirect hops must use the assigned proxy"
    );
    assert!(global_reqs.lock().expect("lock").is_empty());

    global_task.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn player_resource_proxy_resolves_provider_scheme_and_alias_origins() {
    use super::{resource_proxy_response, resource_redirect_or_proxy};

    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("image/png", b"global").await;
    let (prov_proxy_addr, prov_proxy_reqs, prov_proxy_task) = spawn_counting_http_server("image/png", b"prov").await;
    let (alias_proxy_addr, alias_proxy_reqs, alias_proxy_task) =
        spawn_counting_http_server("image/png", b"alias").await;

    let provider_cfg = Arc::new(ConfigProvider::from(&shared::model::ConfigProviderDto {
        name: "prov_a".intern(),
        urls: vec![Arc::from("http://prov-cdn.invalid:8080")],
        provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
        dns: None,
    }));

    let alias_b = ConfigInputAlias {
        id: 2,
        name: "alias_b".intern(),
        url: "http://alias-cdn.invalid:8080".to_string(),
        username: None,
        password: None,
        priority: 0,
        max_connections: 1,
        exp_date: None,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    };

    let input = ConfigInput {
        id: 1,
        name: "in_res".intern(),
        input_type: InputType::Xtream,
        url: "provider://prov_a".to_string(),
        provider_configs: Some(vec![Arc::clone(&provider_cfg)]),
        aliases: Some(vec![alias_b]),
        enabled: true,
        ..ConfigInput::default()
    };

    let mut proxy_a = named_proxy("proxy_a", prov_proxy_addr);
    proxy_a.providers = vec!["prov_a".intern()];
    let mut proxy_b = named_proxy("proxy_b", alias_proxy_addr);
    proxy_b.aliases = vec!["alias_b".intern()];

    let sources =
        SourcesConfig { inputs: vec![Arc::new(input.clone())], provider: vec![provider_cfg], ..Default::default() };
    let app_state = state_with(config_with_proxies(global_addr, vec![proxy_a, proxy_b], String::new()), sources);

    let resp_prov =
        resource_proxy_response(&app_state, "http://prov-cdn.invalid:8080/logo.png", &HeaderMap::new(), Some(&input))
            .await;
    assert_eq!(resp_prov.status(), axum::http::StatusCode::OK);
    assert_eq!(resp_prov.into_body().collect().await.expect("prov body").to_bytes().as_ref(), b"prov");
    assert_eq!(prov_proxy_reqs.lock().expect("lock").len(), 1);
    assert!(global_reqs.lock().expect("lock").is_empty());

    let resp_alias = resource_redirect_or_proxy(
        &app_state,
        "http://alias-cdn.invalid:8080/logo.png",
        &HeaderMap::new(),
        Some(&input),
        None,
    )
    .await;
    assert_eq!(resp_alias.status(), axum::http::StatusCode::OK);
    assert_eq!(resp_alias.into_body().collect().await.expect("alias body").to_bytes().as_ref(), b"alias");
    assert_eq!(alias_proxy_reqs.lock().expect("lock").len(), 1);
    assert!(global_reqs.lock().expect("lock").is_empty());

    let resp_other =
        resource_proxy_response(&app_state, "http://other-cdn.invalid:8080/logo.png", &HeaderMap::new(), Some(&input))
            .await;
    assert_eq!(resp_other.status(), axum::http::StatusCode::OK);
    assert_eq!(resp_other.into_body().collect().await.expect("other body").to_bytes().as_ref(), b"global");
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);

    global_task.abort();
    prov_proxy_task.abort();
    alias_proxy_task.abort();
}

#[tokio::test]
async fn provider_scheme_stream_url_on_http_input_routes_via_provider_proxy() {
    const STREAM_BYTES: &[u8] = b"cdn-stream-bytes";
    let (origin_addr, origin_reqs, origin_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;
    let (cdn_proxy_addr, cdn_proxy_reqs, cdn_proxy_task) = spawn_counting_http_server("video/mp2t", STREAM_BYTES).await;

    let provider_cfg = Arc::new(ConfigProvider::from(&shared::model::ConfigProviderDto {
        name: "cdn_a".intern(),
        urls: vec![Arc::from(format!("http://{origin_addr}"))],
        provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
        dns: None,
    }));

    let input = Arc::new(ConfigInput {
        id: 1,
        name: "in_m3u".intern(),
        input_type: InputType::M3u,
        url: format!("http://{origin_addr}/list.m3u"),
        provider_configs: Some(vec![Arc::clone(&provider_cfg)]),
        enabled: true,
        max_connections: 2,
        ..ConfigInput::default()
    });
    let mut proxy_cdn = named_proxy("proxy_cdn", cdn_proxy_addr);
    proxy_cdn.providers = vec!["cdn_a".intern()];

    let app_config = create_test_provider_app_config();
    app_config.config.store(Arc::new(config_with_proxies(global_addr, vec![proxy_cdn], String::new())));
    app_config.sources.store(Arc::new(SourcesConfig {
        inputs: vec![Arc::clone(&input)],
        provider: vec![provider_cfg],
        ..SourcesConfig::default()
    }));
    let app_state = create_test_app_state_for_config(Arc::new(app_config));
    reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload test clients");

    let stream_url = "provider://cdn_a/live/1.ts".to_string();
    let client_addr = SocketAddr::from(([127, 0, 0, 1], 46103));
    let fingerprint = create_test_fingerprint(client_addr);
    let mut user = ProxyUserCredentials::default();
    user.username = "viewer".to_string();
    let session = UserSession {
        token: "provider-url-token".to_string(),
        transition_version: 1,
        virtual_id: 44,
        provider: Arc::clone(&input.name),
        stream_url: stream_url.as_str().intern(),
        provider_session_headers: HashMap::new(),
        provider_session_headers_host: None,
        media_started: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        user_agent_stream_index: None,
        addr: client_addr,
        socket_bound: false,
        active_addrs: vec![client_addr],
        ts: 1,
        started_at: 1,
        permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        lifecycle: crate::api::model::PlaybackLifecycle::Active,
        ..Default::default()
    };
    let mut stream_channel = create_test_local_channel(&stream_url);
    stream_channel.provider_id = 1;
    stream_channel.input_name = Arc::clone(&input.name);
    stream_channel.item_type = PlaylistItemType::Live;
    stream_channel.cluster = XtreamCluster::Live;
    stream_channel.url = stream_url.as_str().intern();

    let response = force_provider_stream_response(
        &fingerprint,
        &app_state,
        &session,
        stream_channel,
        ForceStreamRequestContext {
            is_head: false,
            req_headers: &HeaderMap::new(),
            input: &input,
            user: &user,
            session_reservation_ttl_secs: 0,
            content_representation: crate::api::model::ProviderContentRepresentationMode::Identity,
        },
        None,
    )
    .await
    .into_response();

    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = response.into_body().collect().await.expect("collect stream body").to_bytes();
    assert_eq!(body.as_ref(), STREAM_BYTES);
    assert_eq!(cdn_proxy_reqs.lock().expect("lock").len(), 1);
    assert!(global_reqs.lock().expect("lock").is_empty());
    assert!(origin_reqs.lock().expect("lock").is_empty());

    origin_task.abort();
    global_task.abort();
    cdn_proxy_task.abort();
}

async fn run_stalker_stream_request(
    app_state: &Arc<crate::api::model::AppState>,
    input: &Arc<ConfigInput>,
    stream_url: &str,
    token: &str,
    port: u16,
) -> axum::response::Response {
    let client_addr = SocketAddr::from(([127, 0, 0, 1], port));
    let fingerprint = create_test_fingerprint(client_addr);
    let mut user = ProxyUserCredentials::default();
    user.username = "viewer".to_string();
    let session = UserSession {
        token: token.to_string(),
        transition_version: 1,
        virtual_id: u32::from(port),
        provider: Arc::clone(&input.name),
        stream_url: stream_url.intern(),
        provider_session_headers: HashMap::new(),
        provider_session_headers_host: None,
        media_started: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        user_agent_stream_index: None,
        addr: client_addr,
        socket_bound: false,
        active_addrs: vec![client_addr],
        ts: 1,
        started_at: 1,
        permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        lifecycle: crate::api::model::PlaybackLifecycle::Active,
        ..Default::default()
    };
    let mut stream_channel = create_test_local_channel(stream_url);
    stream_channel.provider_id = 1;
    stream_channel.input_name = Arc::clone(&input.name);
    stream_channel.item_type = PlaylistItemType::Live;
    stream_channel.cluster = XtreamCluster::Live;
    stream_channel.url = stream_url.intern();

    force_provider_stream_response(
        &fingerprint,
        app_state,
        &session,
        stream_channel,
        ForceStreamRequestContext {
            is_head: false,
            req_headers: &HeaderMap::new(),
            input,
            user: &user,
            session_reservation_ttl_secs: 0,
            content_representation: crate::api::model::ProviderContentRepresentationMode::Identity,
        },
        None,
    )
    .await
    .into_response()
}

#[tokio::test]
async fn stalker_stream_routes_via_assigned_named_or_global_proxy_and_direct_checks_public_destination() {
    const NAMED_BYTES: &[u8] = b"stalker-named-bytes";
    const GLOBAL_BYTES: &[u8] = b"stalker-global-bytes";
    const LOCAL_BYTES: &[u8] = b"local-origin-bytes";
    let (global_addr, global_reqs, global_task) = spawn_counting_http_server("video/mp2t", GLOBAL_BYTES).await;
    let (named_addr, named_reqs, named_task) = spawn_counting_http_server("video/mp2t", NAMED_BYTES).await;
    let (local_addr, local_reqs, local_task) = spawn_counting_http_server("video/mp2t", LOCAL_BYTES).await;

    let mut named = named_proxy("stalker_named", named_addr);
    named.inputs = vec!["stalker_with_named".intern()];
    let mut direct = direct_proxy("stalker_direct");
    direct.inputs = vec!["stalker_with_direct".intern()];

    let mut input_named = input_with(local_addr, "stalker_with_named", InputType::Stalker, None);
    input_named.id = 1;
    input_named.max_connections = 2;
    let input_named = Arc::new(input_named);
    let mut input_direct = input_with(local_addr, "stalker_with_direct", InputType::Stalker, None);
    input_direct.id = 2;
    input_direct.max_connections = 2;
    let input_direct = Arc::new(input_direct);
    let mut input_default = input_with(local_addr, "stalker_default", InputType::Stalker, None);
    input_default.id = 3;
    input_default.max_connections = 2;
    let input_default = Arc::new(input_default);

    let mut config = config_with_proxies(global_addr, vec![named, direct], String::new());
    config.connect_timeout_secs = 1;
    let rp_dto = shared::model::ReverseProxyConfigDto {
        resource_retry: Some(shared::model::ResourceRetryConfigDto {
            max_attempts: 1,
            ..shared::model::ResourceRetryConfigDto::default()
        }),
        ..shared::model::ReverseProxyConfigDto::default()
    };
    config.reverse_proxy = Some(crate::model::ReverseProxyConfig::from(&rp_dto));

    let app_config = create_test_provider_app_config();
    app_config.config.store(Arc::new(config));
    app_config.sources.store(Arc::new(SourcesConfig {
        inputs: vec![Arc::clone(&input_named), Arc::clone(&input_direct), Arc::clone(&input_default)],
        ..SourcesConfig::default()
    }));
    let app_state = create_test_app_state_for_config(Arc::new(app_config));
    reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload test clients");

    let public_stream_url = "http://93.184.216.34/live/stalker/1.ts";

    // 1. Stalker input assigned to a named proxy streams via that proxy.
    let resp_named =
        run_stalker_stream_request(&app_state, &input_named, public_stream_url, "stalker-named-token", 46110).await;
    assert_eq!(resp_named.status(), axum::http::StatusCode::OK);
    let body_named = resp_named.into_body().collect().await.expect("named body").to_bytes();
    assert_eq!(body_named.as_ref(), NAMED_BYTES);
    assert_eq!(named_reqs.lock().expect("lock").len(), 1);
    assert!(global_reqs.lock().expect("lock").is_empty());

    // 2. Stalker input without proxy assignment uses the global proxy when set.
    let resp_global =
        run_stalker_stream_request(&app_state, &input_default, public_stream_url, "stalker-global-token", 46111).await;
    assert_eq!(resp_global.status(), axum::http::StatusCode::OK);
    let body_global = resp_global.into_body().collect().await.expect("global body").to_bytes();
    assert_eq!(body_global.as_ref(), GLOBAL_BYTES);
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);
    assert_eq!(named_reqs.lock().expect("lock").len(), 1);

    // 3. Stalker input assigned to direct connects directly and never uses the global proxy.
    let resp_direct_public = run_stalker_stream_request(
        &app_state,
        &input_direct,
        "http://93.184.216.34:1/live/stalker/3.ts",
        "stalker-direct-token",
        46112,
    )
    .await;
    assert_eq!(resp_direct_public.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);

    // 4. Direct stalker route still refuses loopback and private stream targets.
    let loopback_url = format!("http://{local_addr}/live/stalker/4.ts");
    let resp_loopback =
        run_stalker_stream_request(&app_state, &input_direct, &loopback_url, "stalker-loopback-token", 46113).await;
    assert_eq!(resp_loopback.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert!(local_reqs.lock().expect("lock").is_empty());
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);

    let resp_private = run_stalker_stream_request(
        &app_state,
        &input_direct,
        "http://10.0.0.1/live/stalker/5.ts",
        "stalker-private-token",
        46114,
    )
    .await;
    assert_eq!(resp_private.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);

    // 5. Missing client set for the assigned proxy fails closed without falling back.
    let missing_clients = crate::model::ProxySnapshot::new(
        crate::model::ProxyAssignments::from_config(
            &app_state.app_config.config.load(),
            &app_state.app_config.sources.load(),
            true,
        )
        .expect("assignments"),
        HashMap::new(),
    );
    app_state.http_clients.proxy_manager.store(missing_clients);
    let resp_missing =
        run_stalker_stream_request(&app_state, &input_named, public_stream_url, "stalker-missing-token", 46115).await;
    assert_eq!(resp_missing.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert_eq!(named_reqs.lock().expect("lock").len(), 1);
    assert_eq!(global_reqs.lock().expect("lock").len(), 1);

    global_task.abort();
    named_task.abort();
    local_task.abort();
}

#[tokio::test]
async fn an_update_opens_its_own_connections() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let origin = listener.local_addr().expect("addr");
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let opened = Arc::clone(&connections);
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                let mut request = [0_u8; 2048];
                while socket.read(&mut request).await.is_ok_and(|read| read > 0) {
                    let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
                }
            });
        }
    });
    let input = input_with(origin, "input_a", InputType::M3u, None);
    let app_state = state_with(Config::default(), sources_with(vec![input]));
    let run_sources = app_state.app_config.sources.load_full();
    let pinned = crate::api::model::pin_http_clients(&app_state.http_clients, &app_state.app_config, &run_sources)
        .expect("pinned clients");
    let get = |client: Arc<reqwest::Client>| async move {
        client.get(format!("http://{origin}/")).send().await.expect("answer").text().await.expect("text")
    };
    get(app_state.http_clients.default.load_full()).await;
    get(app_state.http_clients.default.load_full()).await;
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1, "the server keeps its connection");
    get(pinned.default.load_full()).await;
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2, "the update does not take it");
    server.abort();
}

#[tokio::test]
async fn pinned_run_keeps_routes_and_proxy_identity_across_reloads() {
    let global: SocketAddr = "127.0.0.1:9000".parse().expect("addr");
    let old_vpn: SocketAddr = "127.0.0.1:9001".parse().expect("addr");
    let new_vpn: SocketAddr = "127.0.0.1:9002".parse().expect("addr");
    let origin: SocketAddr = "127.0.0.1:9003".parse().expect("addr");
    let input = input_with(origin, "input_a", InputType::M3u, None);

    let mut vpn = named_proxy("vpn", old_vpn);
    vpn.inputs = vec![Arc::from("input_a")];
    let app_state =
        state_with(config_with_proxies(global, vec![vpn], String::new()), sources_with(vec![input.clone()]));
    let run_sources = app_state.app_config.sources.load_full();
    let pinned = crate::api::model::pin_http_clients(&app_state.http_clients, &app_state.app_config, &run_sources)
        .expect("pinned clients");
    let before = pinned.proxy_manager.snapshot().route_for_account(&input, None).expect("pinned route");
    assert_eq!(before.selection, ProxySelection::Named(Arc::from("vpn")));

    // A reload moves the proxy to another endpoint and removes the input.
    app_state.app_config.config.store(Arc::new(config_with_proxies(
        global,
        vec![named_proxy("vpn", new_vpn)],
        String::new(),
    )));
    app_state.app_config.sources.store(Arc::new(sources_with(vec![])));
    reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload http clients");

    let after = pinned.proxy_manager.snapshot().route_for_account(&input, None).expect("pinned route");
    assert_eq!(after.selection, ProxySelection::Named(Arc::from("vpn")), "the run keeps its assignment");
    assert_eq!(after.fingerprint, before.fingerprint, "the run keeps the identity of the proxy its client uses");

    let live = app_state.http_clients.proxy_manager.snapshot();
    assert!(live.route_for_account(&input, None).is_err(), "a removed input has no route in the live snapshot");
    let live_vpn = live.route(ProxySelection::Named(Arc::from("vpn"))).expect("live route");
    assert_ne!(live_vpn.fingerprint, before.fingerprint);
}
