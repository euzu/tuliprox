use super::create_config_input_for_xtream;
use crate::{
    api::model::{custom_url_client_builder_for_url, AppState},
    iptv::xtream,
    model::{AppConfig, InputSource, ProxySelection},
};
use axum::response::IntoResponse;
use serde_json::json;
use shared::{
    model::{PlaylistRequestXtream, XtreamCluster},
    utils::sanitize_sensitive_info,
};
use std::sync::Arc;
use tuliprox_core::utils::request::{is_allowed_guarded_url, resolve_resource_socket_addrs, url_uses_proxy};
use url::Url;

pub(super) async fn validate_custom_playlist_url(
    app_state: &AppState,
    raw_url: &str,
) -> Result<Url, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    validate_custom_playlist_url_for_selection(app_state, raw_url, &ProxySelection::Default).await
}

pub(super) async fn validate_custom_playlist_url_for_selection(
    app_state: &AppState,
    raw_url: &str,
    selection: &ProxySelection,
) -> Result<Url, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    let Ok(parsed) = Url::parse(raw_url) else {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "Invalid url scheme; only http/https are allowed"})),
        ));
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "Invalid url scheme; only http/https are allowed"})),
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err((axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Invalid url host"}))));
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    // A proxy may know names this host cannot resolve. A connection that still goes direct is guarded by the
    // resolver of the client.
    let proxied = url_uses_proxy(&app_state.app_config.config.load(), selection, &parsed);
    let allowed =
        if proxied { is_allowed_guarded_url(&parsed) } else { resolve_resource_socket_addrs(host, port).await.is_ok() };
    if !allowed {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "Destination host is not allowed"})),
        ));
    }
    Ok(parsed)
}

/// The guarded client for a validated custom URL. Fails closed when the configured proxy is unusable.
pub(super) fn custom_url_client(
    app_state: &AppState,
    url: &Url,
) -> Result<reqwest::Client, Box<axum::response::Response>> {
    custom_url_client_for_selection(app_state, &ProxySelection::Default, url)
}

pub(super) fn custom_url_client_for_selection(
    app_state: &AppState,
    selection: &ProxySelection,
    url: &Url,
) -> Result<reqwest::Client, Box<axum::response::Response>> {
    let config = app_state.app_config.config.load();
    let client = custom_url_client_builder_for_url(&config, selection, url)
        .map_err(|err| err.to_string())
        .and_then(|builder| builder.build().map_err(|err| err.to_string()));
    client.map_err(|err| {
        log::error!("Failed to create the HTTP client for a custom URL: {}", sanitize_sensitive_info(&err));
        let body = axum::Json(json!({"error": "Failed to create HTTP client"}));
        Box::new((axum::http::StatusCode::INTERNAL_SERVER_ERROR, body).into_response())
    })
}

/// Series details from the Xtream API of a login a user typed in.
pub(super) async fn fetch_custom_series_info(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    request: &PlaylistRequestXtream,
    provider_id: u32,
) -> Option<String> {
    let input = create_config_input_for_xtream(&request.username, &request.password, &request.url);
    let info_url = xtream::get_xtream_player_api_info_url(&input, XtreamCluster::Series, provider_id)?;
    // A custom login has no configured input, so the default route is the only one it has.
    let source = InputSource::for_request_url(&input, info_url, None).ok()?;
    xtream::get_xtream_stream_info_content(app_config, client, &source, false).await.ok()
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            content::playlist_content, create_config_input_for_m3u, create_config_input_for_xtream, epg::playlist_epg,
        },
        fetch_custom_series_info,
    };
    use crate::{
        api::{
            endpoints::{
                api_playlist_utils::get_playlist_for_custom_provider, extract_accept_header::ExtractAcceptHeader,
            },
            model::{create_test_app_state, custom_url_client_builder, AppState},
        },
        model::Config,
    };
    use axum::{
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
    };
    use shared::model::{
        PlaylistEpgRequest, PlaylistRequest, PlaylistRequestM3u, PlaylistRequestXtream, XtreamCluster,
    };
    use std::{
        net::SocketAddr,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    const PLAYLIST: &str = "#EXTM3U\n#EXTINF:-1,One\nhttp://one.invalid/1.ts\n";

    struct Server {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Server {
        fn hits(&self) -> usize { self.hits.load(Ordering::SeqCst) }
    }

    impl Drop for Server {
        fn drop(&mut self) { self.task.abort(); }
    }

    async fn serve(response: String) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        Server { addr, hits, task }
    }

    fn ok(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    fn found(location: &str) -> String {
        format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    /// The guarded client with `.invalid` names pinned to the local test servers.
    fn client(state: &AppState, names: &[(&str, SocketAddr)]) -> reqwest::Client {
        let mut builder = custom_url_client_builder(&state.app_config.config.load()).expect("builder").no_proxy();
        for (name, addr) in names {
            builder = builder.resolve(name, *addr);
        }
        builder.build().expect("client")
    }

    async fn preview(state: &Arc<AppState>, client: &reqwest::Client, url: &str) -> Response {
        let input = Arc::new(create_config_input_for_m3u(url));
        get_playlist_for_custom_provider(client, Some(&input), state, XtreamCluster::Live, None).await.into_response()
    }

    #[tokio::test]
    async fn custom_playlist_rejects_loopback_and_link_local() {
        let state = create_test_app_state(Config::default());
        let target = serve(ok(PLAYLIST)).await;
        let blocked = [
            format!("http://127.0.0.1:{}/playlist.m3u", target.addr.port()),
            format!("http://[::1]:{}/playlist.m3u", target.addr.port()),
            "http://169.254.169.254/latest/meta-data".to_string(),
        ];
        for url in &blocked {
            let requests = [
                PlaylistRequest::CustomM3u(PlaylistRequestM3u { url: url.clone() }),
                PlaylistRequest::CustomXtream(PlaylistRequestXtream {
                    url: url.clone(),
                    username: "u".to_string(),
                    password: "p".to_string(),
                }),
            ];
            for request in &requests {
                let response = playlist_content(None, &state, &HeaderMap::new(), request, XtreamCluster::Live, false)
                    .await
                    .into_response();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{url}");
            }
        }
        assert_eq!(target.hits(), 0);
    }

    #[tokio::test]
    async fn custom_playlist_accepts_lan_addresses() {
        let state = create_test_app_state(Config::default());
        for host in ["10.0.0.1", "172.16.0.1", "192.168.1.50", "[fc00::1]"] {
            let url = format!("http://{host}/list.m3u");
            assert!(super::validate_custom_playlist_url(&state, &url).await.is_ok(), "{host}");
        }
    }

    #[tokio::test]
    async fn custom_playlist_follows_a_redirect_to_an_allowed_host() {
        let state = create_test_app_state(Config::default());
        let target = serve(ok(PLAYLIST)).await;
        let redirector = serve(found(&format!("http://cdn.invalid:{}/list.m3u", target.addr.port()))).await;
        let client = client(&state, &[("provider.invalid", redirector.addr), ("cdn.invalid", target.addr)]);

        let response = preview(&state, &client, &format!("http://provider.invalid:{}/x", redirector.addr.port())).await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        let items: Vec<serde_json::Value> = serde_json::from_slice(&body).expect("json");
        assert_eq!(items.len(), 1);
        assert_eq!((redirector.hits(), target.hits()), (1, 1));
    }

    #[tokio::test]
    async fn custom_playlist_refuses_a_redirect_to_loopback() {
        let state = create_test_app_state(Config::default());
        let target = serve(ok(PLAYLIST)).await;
        let redirector = serve(found(&format!("http://127.0.0.1:{}/secret.m3u", target.addr.port()))).await;
        let client = client(&state, &[("provider.invalid", redirector.addr)]);

        let response = preview(&state, &client, &format!("http://provider.invalid:{}/x", redirector.addr.port())).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!((redirector.hits(), target.hits()), (1, 0));
    }

    #[tokio::test]
    async fn custom_xtream_playlist_refuses_a_redirect_to_loopback() {
        let state = create_test_app_state(Config::default());
        let target = serve(ok("{}")).await;
        let redirector = serve(found(&format!("http://127.0.0.1:{}/player_api.php", target.addr.port()))).await;
        let client = client(&state, &[("provider.invalid", redirector.addr)]);
        let url = format!("http://provider.invalid:{}", redirector.addr.port());
        let input = Arc::new(create_config_input_for_xtream("u", "p", &url));

        let response = get_playlist_for_custom_provider(&client, Some(&input), &state, XtreamCluster::Live, None)
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // The login request and its account info fallback, both refused at the redirect.
        assert_eq!((redirector.hits(), target.hits()), (2, 0));
    }

    #[tokio::test]
    async fn custom_series_info_follows_a_redirect_to_an_allowed_host() {
        let state = create_test_app_state(Config::default());
        let target = serve(ok("{\"info\":{}}")).await;
        let redirector = serve(found(&format!("http://cdn.invalid:{}/info", target.addr.port()))).await;
        let client = client(&state, &[("provider.invalid", redirector.addr), ("cdn.invalid", target.addr)]);
        let request = PlaylistRequestXtream {
            url: format!("http://provider.invalid:{}", redirector.addr.port()),
            username: "u".to_string(),
            password: "p".to_string(),
        };

        let content = fetch_custom_series_info(&state.app_config, &client, &request, 7).await;

        assert_eq!(content.as_deref(), Some("{\"info\":{}}"));
        assert_eq!((redirector.hits(), target.hits()), (1, 1));
    }

    #[tokio::test]
    async fn custom_epg_rejects_loopback() {
        let state = create_test_app_state(Config::default());
        let target = serve(ok("<tv></tv>")).await;

        let response = playlist_epg(
            ExtractAcceptHeader(None),
            axum::extract::State(Arc::clone(&state)),
            HeaderMap::new(),
            axum::extract::Json(PlaylistEpgRequest::Custom(format!("http://127.0.0.1:{}/epg.xml", target.addr.port()))),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(target.hits(), 0);
    }

    async fn serve_proxy_redirector(target_addr: SocketAddr) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or_default();
                if first_line.contains("127.0.0.1") {
                    if let Ok(mut upstream) = tokio::net::TcpStream::connect(target_addr).await {
                        let _ = upstream
                            .write_all(b"GET /secret HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                            .await;
                        let mut reply = Vec::new();
                        let _ = upstream.read_to_end(&mut reply).await;
                        let _ = stream.write_all(&reply).await;
                    }
                } else {
                    let resp = found(&format!("http://127.0.0.1:{}/secret", target_addr.port()));
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
                let _ = stream.shutdown().await;
            }
        });
        Server { addr, hits, task }
    }

    #[tokio::test]
    async fn custom_epg_refuses_a_redirect_to_loopback() {
        let target = serve(ok("<tv></tv>")).await;
        let proxy = serve_proxy_redirector(target.addr).await;
        let config = Config {
            proxy: Some(crate::model::ProxyConfig {
                url: format!("http://127.0.0.1:{}", proxy.addr.port()),
                username: None,
                password: None,
            }),
            ..Default::default()
        };
        let state = create_test_app_state(config);
        state
            .http_clients
            .default
            .store(Arc::new(crate::api::model::create_http_client(&state.app_config).expect("default")));

        let response = playlist_epg(
            ExtractAcceptHeader(None),
            axum::extract::State(Arc::clone(&state)),
            HeaderMap::new(),
            axum::extract::Json(PlaylistEpgRequest::Custom("http://192.0.2.1:8080/epg.xml".to_string())),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!((proxy.hits(), target.hits()), (1, 0));
    }

    #[tokio::test]
    async fn custom_epg_leaves_name_resolution_to_the_proxy() {
        let proxy = serve(ok("<tv></tv>")).await;
        let config = Config {
            proxy: Some(crate::model::ProxyConfig {
                url: format!("http://127.0.0.1:{}", proxy.addr.port()),
                username: None,
                password: None,
            }),
            ..Default::default()
        };
        let state = create_test_app_state(config);
        let request = |url: &str| {
            playlist_epg(
                ExtractAcceptHeader(None),
                axum::extract::State(Arc::clone(&state)),
                HeaderMap::new(),
                axum::extract::Json(PlaylistEpgRequest::Custom(url.to_string())),
            )
        };

        let blocked = [
            "http://127.0.0.1/epg.xml",
            "http://[::1]/epg.xml",
            "http://169.254.169.254/epg.xml",
            "http://localhost/epg.xml",
            "http://api.localhost./epg.xml",
            "ftp://only-the-proxy.invalid/epg.xml",
        ];
        for url in blocked {
            assert_eq!(request(url).await.into_response().status(), StatusCode::BAD_REQUEST, "{url}");
        }
        assert_eq!(proxy.hits(), 0);

        let response = request("http://only-the-proxy.invalid/epg.xml").await.into_response();

        assert_ne!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(proxy.hits(), 1);
    }

    #[tokio::test]
    async fn custom_url_without_proxy_rejects_an_unresolvable_name() {
        let state = create_test_app_state(Config::default());

        let response = super::super::epg::playlist_epg_with_selection(
            ExtractAcceptHeader(None),
            axum::extract::State(Arc::clone(&state)),
            HeaderMap::new(),
            axum::extract::Json(PlaylistEpgRequest::Custom("http://only-the-proxy.invalid/epg.xml".to_string())),
            &crate::model::ProxySelection::Direct,
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn custom_series_info_refuses_a_redirect_to_loopback() {
        use super::super::content::playlist_series_info;

        let target = serve(ok("{\"info\":{}}")).await;
        let proxy = serve_proxy_redirector(target.addr).await;
        let config = Config {
            proxy: Some(crate::model::ProxyConfig {
                url: format!("http://127.0.0.1:{}", proxy.addr.port()),
                username: None,
                password: None,
            }),
            ..Default::default()
        };
        let state = create_test_app_state(config);
        state
            .http_clients
            .default
            .store(Arc::new(crate::api::model::create_http_client(&state.app_config).expect("default")));
        let req = PlaylistRequest::CustomXtream(PlaylistRequestXtream {
            url: "http://192.0.2.1:8080".to_string(),
            username: "u".to_string(),
            password: "p".to_string(),
        });

        let response = playlist_series_info(
            axum::extract::Path(("1".to_string(), "7".to_string())),
            axum::extract::State(Arc::clone(&state)),
            HeaderMap::new(),
            axum::extract::Json(req),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!((proxy.hits(), target.hits()), (1, 0));
    }

    #[tokio::test]
    async fn custom_playlist_refuses_a_redirect_to_an_inactive_proxy_host_resolving_to_loopback() {
        let target = serve(ok(PLAYLIST)).await;
        let redirector = serve(found(&format!("http://proxy.invalid:{}/secret.m3u", target.addr.port()))).await;
        let config = Config {
            proxy: Some(crate::model::ProxyConfig {
                url: "http://proxy.invalid:8118".to_string(),
                username: None,
                password: None,
            }),
            ..Default::default()
        };
        let state = create_test_app_state(config.clone());
        let overrides = std::collections::HashMap::from([(
            "proxy.invalid".to_string(),
            vec![SocketAddr::from(([127, 0, 0, 1], target.addr.port()))],
        )]);
        let expected_hits = [(crate::model::ProxySelection::Direct, 3), (crate::model::ProxySelection::Default, 1)];
        let mut total_redirector_hits = 0;
        for (selection, expected_new_hits) in expected_hits {
            let client = crate::api::model::custom_url_client_builder_with_resolver_overrides(
                &config,
                &selection,
                overrides.clone(),
            )
            .expect("builder")
            .no_proxy()
            .resolve("provider.invalid", redirector.addr)
            .build()
            .expect("client");

            let response =
                preview(&state, &client, &format!("http://provider.invalid:{}/x", redirector.addr.port())).await;

            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{selection:?}");
            total_redirector_hits += expected_new_hits;
            assert_eq!((redirector.hits(), target.hits()), (total_redirector_hits, 0), "{selection:?}");
        }
    }

    #[tokio::test]
    async fn custom_playlist_refuses_initial_url_when_http_proxy_or_no_proxy_goes_direct() {
        let target = serve(ok(PLAYLIST)).await;
        let config = Config::default();
        let state = create_test_app_state(config.clone());
        let overrides = std::collections::HashMap::from([(
            "proxy.invalid".to_string(),
            vec![SocketAddr::from(([127, 0, 0, 1], target.addr.port()))],
        )]);

        let cases = [
            (
                format!("https://proxy.invalid:{}/playlist.m3u", target.addr.port()),
                vec![("HTTP_PROXY".to_string(), "http://proxy.invalid:8118".to_string())],
            ),
            (
                format!("http://proxy.invalid:{}/playlist.m3u", target.addr.port()),
                vec![
                    ("HTTP_PROXY".to_string(), "http://proxy.invalid:8118".to_string()),
                    ("NO_PROXY".to_string(), "proxy.invalid".to_string()),
                ],
            ),
        ];

        for (raw_url, env) in cases {
            let parsed = url::Url::parse(&raw_url).expect("url");
            assert!(!tuliprox_core::utils::request::url_uses_proxy_with_env(
                &config,
                &crate::model::ProxySelection::Default,
                &parsed,
                env.clone(),
            ));
            let client = crate::api::model::custom_url_client_builder_for_url_with_env_and_overrides(
                &config,
                &crate::model::ProxySelection::Default,
                &parsed,
                env,
                overrides.clone(),
            )
            .expect("builder")
            .no_proxy()
            .build()
            .expect("client");

            let response = preview(&state, &client, &raw_url).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{raw_url}");
        }
        assert_eq!(target.hits(), 0);
    }
}
