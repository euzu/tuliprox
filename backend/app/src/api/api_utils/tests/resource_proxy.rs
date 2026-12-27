use super::{
    acquire_resource_host_permit, create_test_app_state, fetch_resource_with_timeout, get_resource_host_semaphore,
    media_server_image_error_status, resource_input_for_url, resource_proxy_response, resource_redirect_or_proxy,
    resource_response, spawn_legacy_hls_test_origin, ResourceFetchPolicy, RESOURCE_ATTEMPT_TIMEOUT,
    RESOURCE_HOST_CONCURRENCY_LIMIT, RESOURCE_HOST_MAP_PRUNE_THRESHOLD,
};
use crate::{
    media_server::{MediaServerError, MediaServerErrorKind},
    model::{Config, ConfigInput},
    utils::LRUResourceCache,
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use bytes::Bytes;
use http_body_util::BodyExt;
use std::{
    collections::HashMap,
    fmt::Write as _,
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{oneshot, RwLock},
};
use url::Url;

/// Installs `client` as the public resource client of the default route. Routing reads that client
/// from the proxy snapshot, so a client swapped into the live bundle would not serve a proxied hop.
fn install_public_resource_client(app_state: &crate::api::model::AppState, client: reqwest::Client) {
    use crate::model::{ProxyClientSet, ProxySelection};
    let snapshot = app_state.proxy_snapshot();
    let mut clients = snapshot.clients_by_selection().clone();
    let mut set = clients
        .get(&ProxySelection::Default)
        .map_or_else(ProxyClientSet::direct, |set| Ok((**set).clone()))
        .expect("default client set");
    set.resource_public_no_redirect = client;
    clients.insert(ProxySelection::Default, Arc::new(set));
    app_state.http_clients.proxy_manager.store_clients(&clients);
}

#[test]
fn media_server_image_error_status_classifies_client_and_upstream_failures() {
    let parse_error = MediaServerError::new(MediaServerErrorKind::MediaServerStreamOpenFailed)
        .detail("media server image URL is missing required path parts");
    assert_eq!(media_server_image_error_status(&parse_error), StatusCode::BAD_REQUEST);

    let not_found = MediaServerError::new(MediaServerErrorKind::MediaServerItemNotFound)
        .detail("plex media-server image URL is missing image_path");
    assert_eq!(media_server_image_error_status(&not_found), StatusCode::NOT_FOUND);

    let upstream = MediaServerError::new(MediaServerErrorKind::MediaServerStreamOpenFailed)
        .detail("media-server image request failed");
    assert_eq!(media_server_image_error_status(&upstream), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn resource_cache_is_used_only_by_matching_public_fetch_policy() {
    const CACHED_BODY: &[u8] = b"cached image";
    const UPSTREAM_BODY: &[u8] = b"upstream image";

    let app_state = create_test_app_state();
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let cache_dir = temp_dir.path().to_string_lossy();
    let mut cache = LRUResourceCache::new(1024, cache_dir.as_ref());
    let resource_url = "http://1.1.1.1/icon.png";
    let cached_path = cache.store_path(resource_url, Some("image/png"));
    tokio::fs::write(&cached_path, CACHED_BODY).await.expect("write cached image");
    cache.add_content(resource_url, Some("image/png".to_string()), CACHED_BODY.len()).expect("register cached image");
    app_state.cache.store(Some(Arc::new(RwLock::new(cache))));

    let response_head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        UPSTREAM_BODY.len()
    );
    let (upstream_addr, upstream_task) = spawn_legacy_hls_test_origin(response_head, UPSTREAM_BODY.to_vec()).await;
    let proxy = reqwest::Proxy::http(format!("http://{upstream_addr}")).expect("mock proxy URL");
    let mock_client = Arc::new(reqwest::Client::builder().proxy(proxy).build().expect("mock upstream client"));
    // The destination is public, so the hop is fetched through the public resource client; both resource
    // clients are mocked so the assertion below is about the cache, not about which client performed the
    // request.
    install_public_resource_client(&app_state, mock_client.as_ref().clone());
    app_state.http_clients.resource_no_redirect.store(mock_client);

    let public_response =
        resource_response(&app_state, ResourceFetchPolicy::Public, resource_url, &HeaderMap::new(), None)
            .await
            .into_response();
    assert_eq!(public_response.status(), StatusCode::OK);
    let public_body = public_response.into_body().collect().await.expect("read cached image").to_bytes();
    assert_eq!(public_body, Bytes::from_static(CACHED_BODY));

    let response = resource_response(&app_state, ResourceFetchPolicy::NonPublic, resource_url, &HeaderMap::new(), None)
        .await
        .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    let response_body = response.into_body().collect().await.expect("read upstream image").to_bytes();
    assert_eq!(response_body, Bytes::from_static(UPSTREAM_BODY));
    assert_ne!(response_body, Bytes::from_static(CACHED_BODY));

    let upstream_request = upstream_task.await.expect("mock upstream task completes");
    assert!(upstream_request.starts_with("GET http://1.1.1.1/icon.png HTTP/1.1\r\n"));
}

#[tokio::test]
async fn no_redirect_resource_ignores_configured_proxy() {
    let app_state = create_test_app_state();
    let response_head =
        "HTTP/1.1 302 Found\r\nLocation: http://10.0.0.2/other.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let (proxy_addr, proxy_task) = spawn_legacy_hls_test_origin(response_head.to_string(), Vec::new()).await;
    app_state.app_config.config.store(Arc::new(Config {
        proxy: Some(crate::model::ProxyConfig { url: format!("http://{proxy_addr}"), username: None, password: None }),
        ..Config::default()
    }));
    let client = crate::api::model::create_resource_http_client_no_redirect(&app_state.app_config)
        .expect("resource HTTP client");
    // 192.0.2.1 (TEST-NET-1) is not routable, so a direct attempt fails by timing out or refusing the
    // connection. A response would mean the request was answered by the proxy after all.
    let result = client.get("http://192.0.2.1/icon.png").timeout(std::time::Duration::from_millis(100)).send().await;
    assert!(
        result.as_ref().is_err_and(|err| err.is_timeout() || err.is_connect()),
        "the direct path must be attempted: {result:?}"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), proxy_task).await.is_err(),
        "resource client must not send requests through the configured proxy"
    );
}

#[tokio::test]
async fn public_resource_client_honours_the_configured_proxy() {
    // Counterpart of `no_redirect_resource_ignores_configured_proxy`: a resource hop that can leave the
    // local network must go through the configured proxy, or the fetch discloses this host's address.
    let app_state = create_test_app_state();
    let response_head = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\n";
    let (proxy_addr, proxy_task) = spawn_legacy_hls_test_origin(response_head.to_string(), b"png".to_vec()).await;
    app_state.app_config.config.store(Arc::new(Config {
        proxy: Some(crate::model::ProxyConfig { url: format!("http://{proxy_addr}"), username: None, password: None }),
        ..Config::default()
    }));
    let client = crate::api::model::create_resource_public_http_client_no_redirect(&app_state.app_config)
        .expect("resource HTTP client");

    let response = client.get("http://8.8.8.8/icon.png").send().await.expect("request reaches the proxy");

    assert_eq!(response.status(), StatusCode::OK);
    let request = tokio::time::timeout(std::time::Duration::from_secs(2), proxy_task)
        .await
        .expect("request must reach proxy")
        .expect("proxy task");
    assert!(request.starts_with("GET http://8.8.8.8/icon.png HTTP/1.1\r\n"), "{request}");
}

#[tokio::test]
async fn an_unresolved_resource_name_is_fetched_through_the_configured_proxy() {
    // A resource name that does not resolve locally is still resolvable through a configured proxy (for
    // example with remote DNS), so the fetch must not be pinned to the direct client.
    let app_state = create_test_app_state();
    let response_head = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\n";
    let (proxy_addr, proxy_task) = spawn_legacy_hls_test_origin(response_head.to_string(), b"png".to_vec()).await;
    app_state.app_config.config.store(Arc::new(Config {
        proxy: Some(crate::model::ProxyConfig { url: format!("http://{proxy_addr}"), username: None, password: None }),
        ..Config::default()
    }));
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock proxy client");
    install_public_resource_client(&app_state, client);

    let response =
        resource_proxy_response(&app_state, "http://unresolved.invalid/logo.png", &HeaderMap::new(), None).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.into_body().collect().await.expect("image body").to_bytes(), Bytes::from_static(b"png"));
    let request = tokio::time::timeout(std::time::Duration::from_secs(2), proxy_task)
        .await
        .expect("request must reach proxy")
        .expect("proxy task");
    assert!(request.starts_with("GET http://unresolved.invalid/logo.png HTTP/1.1\r\n"), "{request}");
}

#[tokio::test]
async fn public_resource_client_reaches_a_proxy_on_loopback() {
    // A proxy is commonly configured on the loopback interface (`http://localhost:8118`), so the
    // connect-time guard of the public resource client must not reject the proxy host itself.
    let app_state = create_test_app_state();
    let response_head = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\n";
    let (proxy_addr, proxy_task) = spawn_legacy_hls_test_origin(response_head.to_string(), b"png".to_vec()).await;
    app_state.app_config.config.store(Arc::new(Config {
        proxy: Some(crate::model::ProxyConfig {
            url: format!("http://localhost:{}", proxy_addr.port()),
            username: None,
            password: None,
        }),
        ..Config::default()
    }));
    let client = crate::api::model::create_resource_public_http_client_no_redirect(&app_state.app_config)
        .expect("resource HTTP client");

    let response = client.get("http://8.8.8.8/icon.png").send().await.expect("request reaches the proxy");

    assert_eq!(response.status(), StatusCode::OK);
    let request = tokio::time::timeout(std::time::Duration::from_secs(2), proxy_task)
        .await
        .expect("request must reach proxy")
        .expect("proxy task");
    assert!(request.starts_with("GET http://8.8.8.8/icon.png HTTP/1.1\r\n"), "{request}");
}

#[tokio::test]
async fn no_redirect_resource_refuses_destinations_local_to_this_host() {
    let app_state = create_test_app_state();
    let (proxy_addr, proxy_task) =
        spawn_legacy_hls_test_origin("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_string(), Vec::new()).await;
    app_state.app_config.config.store(Arc::new(Config {
        proxy: Some(crate::model::ProxyConfig { url: format!("http://{proxy_addr}"), username: None, password: None }),
        ..Config::default()
    }));
    let client = crate::api::model::create_resource_http_client_no_redirect(&app_state.app_config)
        .expect("resource HTTP client");
    app_state.http_clients.resource_no_redirect.store(Arc::new(client));

    for local_only in ["http://127.0.0.1/icon.png", "http://169.254.169.254/latest/meta-data/", "http://[::1]/icon.png"]
    {
        let response =
            resource_response(&app_state, ResourceFetchPolicy::NonPublic, local_only, &HeaderMap::new(), None)
                .await
                .into_response();

        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{local_only}");
    }

    // The guard rejects before a request is built, so nothing may reach the configured proxy.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), proxy_task).await.is_err(),
        "no request may reach the proxy for local-only destinations"
    );
}

#[tokio::test]
async fn resource_redirect_hides_private_destination_and_upstream_location() {
    let app_state = create_test_app_state();
    let response_head = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nLocation: http://10.0.0.2/private\r\nContent-Length: 3\r\nConnection: close\r\n\r\n";
    let (proxy_addr, proxy_task) = spawn_legacy_hls_test_origin(response_head.to_string(), b"png".to_vec()).await;
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock upstream client");
    app_state.http_clients.resource_no_redirect.store(Arc::new(client));

    let private =
        resource_redirect_or_proxy(&app_state, "http://10.0.0.1/icon.png", &HeaderMap::new(), None, None).await;
    assert_eq!(private.status(), StatusCode::OK);
    assert!(private.headers().get("location").is_none());
    assert_eq!(private.into_body().collect().await.expect("private icon body").to_bytes(), Bytes::from_static(b"png"));
    let request = proxy_task.await.expect("mock request");
    assert!(request.starts_with("GET http://10.0.0.1/icon.png HTTP/1.1\r\n"));

    let public = resource_redirect_or_proxy(&app_state, "http://8.8.8.8/icon.png", &HeaderMap::new(), None, None).await;
    assert_eq!(public.status(), StatusCode::FOUND);
    assert_eq!(public.headers().get("location").and_then(|value| value.to_str().ok()), Some("http://8.8.8.8/icon.png"));

    let local_thumbnail =
        resource_redirect_or_proxy(&app_state, "/api/v1/library/thumbnail/item", &HeaderMap::new(), None, None).await;
    assert_eq!(local_thumbnail.status(), StatusCode::FOUND);
    assert_eq!(
        local_thumbnail.headers().get("location").and_then(|value| value.to_str().ok()),
        Some("/api/v1/library/thumbnail/item")
    );

    let blocked =
        resource_redirect_or_proxy(&app_state, "http://127.0.0.1/icon.png", &HeaderMap::new(), None, None).await;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    assert!(blocked.headers().get("location").is_none());
}

#[tokio::test]
async fn only_resources_of_the_input_itself_get_a_signed_redirect() {
    let app_state = create_test_app_state();
    let input = ConfigInput {
        name: Arc::from("signed"),
        url: "http://8.8.8.8:8080/playlist.m3u".to_string(),
        options: Some(
            (&shared::model::ConfigInputOptionsDto {
                redirect_signing: Some(shared::model::RedirectSigningDto {
                    secret: "signing-secret".to_string(),
                    template: Some("https://cdn.example/{stream_id}/{token}".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            })
                .into(),
        ),
        ..ConfigInput::default()
    };
    let item = crate::api::api_utils::RedirectSigningItem {
        input_name: "signed",
        provider_id: Some(7),
        virtual_id: 1,
        username: "alice",
        client_ip: "192.0.2.10",
    };
    let location = async |url: &str| {
        let response = resource_redirect_or_proxy(&app_state, url, &HeaderMap::new(), Some(&input), Some(item)).await;
        assert_eq!(response.status(), StatusCode::FOUND);
        response.headers()["location"].to_str().expect("location").to_string()
    };

    assert!(location("http://8.8.8.8:8080/logo.png").await.starts_with("http://8.8.8.8:8080/logo.png?token="));
    // Another host must never see a token that is valid at the origin of the input.
    assert_eq!(location("http://1.1.1.1/logo.png").await, "http://1.1.1.1/logo.png");
}

#[test]
fn configured_resource_headers_are_limited_to_the_input_origin() {
    let input = ConfigInput { url: "http://10.0.0.1:8080/playlist.m3u".to_string(), ..ConfigInput::default() };
    assert!(resource_input_for_url(Some(&input), "http://10.0.0.1:8080/logo.png").is_some());
    assert!(resource_input_for_url(Some(&input), "http://10.0.0.2:8080/logo.png").is_none());
    assert!(resource_input_for_url(Some(&input), "http://10.0.0.1:8081/logo.png").is_none());
    assert!(resource_input_for_url(Some(&input), "https://10.0.0.1:8080/logo.png").is_none());
}

#[tokio::test]
async fn public_resource_is_fetched_through_the_configured_proxy() {
    // Regression lock: a resource fetch that leaves the local network must use the configured proxy,
    // otherwise it discloses the operator's address to the resource host. The Web UI resource route
    // reaches this path, because it wraps every icon of a public destination into a proxy link.
    let app_state = create_test_app_state();
    let response_head = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\n";
    let (proxy_addr, proxy_task) = spawn_legacy_hls_test_origin(response_head.to_string(), b"png".to_vec()).await;
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy_addr}")).expect("test proxy"))
        .build()
        .expect("mock proxy client");
    install_public_resource_client(&app_state, client);

    let response = resource_proxy_response(&app_state, "http://8.8.8.8/logo.png", &HeaderMap::new(), None).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.into_body().collect().await.expect("image body").to_bytes(), Bytes::from_static(b"png"));
    let request = tokio::time::timeout(std::time::Duration::from_secs(2), proxy_task)
        .await
        .expect("request must reach proxy")
        .expect("proxy task");
    assert!(request.starts_with("GET http://8.8.8.8/logo.png HTTP/1.1\r\n"), "{request}");
}

#[tokio::test]
async fn proxied_resource_follows_a_redirect_into_the_public_network_through_the_configured_proxy() {
    // Regression lock: the hop decides which client is used. A network-internal destination that
    // redirects to a public host must not make the follow-up request directly, or the redirect would
    // disclose the operator's address to that host despite a configured proxy.
    let app_state = create_test_app_state();
    let redirect_head =
        "HTTP/1.1 302 Found\r\nLocation: http://8.8.8.8/logo.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let (private_proxy_addr, private_proxy_task) =
        spawn_legacy_hls_test_origin(redirect_head.to_string(), Vec::new()).await;
    let private_client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{private_proxy_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock private client");
    app_state.http_clients.resource_no_redirect.store(Arc::new(private_client));

    let response_head = "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\n";
    let (public_proxy_addr, public_proxy_task) =
        spawn_legacy_hls_test_origin(response_head.to_string(), b"png".to_vec()).await;
    let public_client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{public_proxy_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock public client");
    install_public_resource_client(&app_state, public_client);

    let response = resource_proxy_response(&app_state, "http://10.0.0.1/logo.png", &HeaderMap::new(), None).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.into_body().collect().await.expect("image body").to_bytes(), Bytes::from_static(b"png"));
    let first_hop = private_proxy_task.await.expect("first hop request");
    assert!(first_hop.starts_with("GET http://10.0.0.1/logo.png HTTP/1.1\r\n"), "{first_hop}");
    let second_hop = tokio::time::timeout(std::time::Duration::from_secs(2), public_proxy_task)
        .await
        .expect("public hop must be fetched")
        .expect("public hop request");
    assert!(second_hop.starts_with("GET http://8.8.8.8/logo.png HTTP/1.1\r\n"), "{second_hop}");
}

#[tokio::test]
async fn public_resource_redirect_to_a_destination_local_to_this_host_is_refused() {
    // Regression lock: a public host that redirects to loopback, link-local, or a cloud metadata
    // endpoint must not turn the resource route into a reader for this host. The redirect target is
    // never requested, and its location is never relayed to the client.
    let app_state = create_test_app_state();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock proxy binds");
    let proxy_addr = listener.local_addr().expect("mock proxy address");
    let proxy_task = tokio::spawn(async move {
        let mut requests = Vec::new();
        loop {
            let Ok(accepted) = tokio::time::timeout(std::time::Duration::from_millis(500), listener.accept()).await
            else {
                break;
            };
            let Ok((mut socket, _)) = accepted else { break };
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut chunk = [0_u8; 1024];
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            requests.push(String::from_utf8_lossy(&request).into_owned());
            let head = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(head.as_bytes()).await;
        }
        requests
    });
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock client");
    install_public_resource_client(&app_state, client);

    let response = resource_proxy_response(&app_state, "http://8.8.8.8/logo.png", &HeaderMap::new(), None).await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(response.headers().get("location").is_none(), "the local destination must not be relayed");
    let requests = proxy_task.await.expect("mock proxy task");
    assert_eq!(requests.len(), 1, "the local destination must not be requested: {requests:?}");
}

#[tokio::test]
async fn no_redirect_resource_does_not_relay_upstream_error_details() {
    let app_state = create_test_app_state();
    let body = b"<html>internal service error</html>".to_vec();
    let response_head =
        format!("HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n", body.len());
    let (proxy_addr, proxy_task) = spawn_legacy_hls_test_origin(response_head, body.clone()).await;
    app_state.app_config.config.store(Arc::new(Config {
        proxy: Some(crate::model::ProxyConfig { url: format!("http://{proxy_addr}"), username: None, password: None }),
        ..Config::default()
    }));
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock upstream client");
    app_state.http_clients.resource_no_redirect.store(Arc::new(client));

    let response = resource_response(
        &app_state,
        ResourceFetchPolicy::NonPublic,
        "http://10.0.0.1/icon.png",
        &HeaderMap::new(),
        None,
    )
    .await
    .into_response();

    // The client learns that the fetch failed, not what the destination answered.
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let relayed = response.into_body().collect().await.expect("response body").to_bytes();
    assert!(relayed.is_empty(), "upstream error body must not be relayed: {relayed:?}");

    let request = tokio::time::timeout(std::time::Duration::from_secs(2), proxy_task)
        .await
        .expect("request must reach proxy")
        .expect("proxy task");
    assert!(request.starts_with("GET http://10.0.0.1/icon.png HTTP/1.1\r\n"), "{request}");
}

#[tokio::test]
async fn resource_client_refuses_names_that_resolve_to_local_addresses() {
    let app_state = create_test_app_state();
    let (origin_addr, _origin_task) =
        spawn_legacy_hls_test_origin("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_string(), Vec::new()).await;
    let guarded = crate::api::model::create_resource_http_client_no_redirect(&app_state.app_config)
        .expect("resource HTTP client");

    // `localhost` resolves to loopback on the client's DNS layer, so the request must fail while the
    // name is resolved and never reach the origin that is listening on that loopback address.
    let error = guarded
        .get(format!("http://localhost:{}/icon.png", origin_addr.port()))
        .send()
        .await
        .expect_err("a name resolving to a local address must be refused");

    // reqwest only reports the outer failure, so the cause chain has to be walked to see the refusal.
    let mut causes = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        let _ = write!(causes, " | {cause}");
        source = cause.source();
    }
    assert!(causes.contains("local to this host"), "{causes}");
}

#[tokio::test]
async fn upstream_502_fails_fast_without_retrying() {
    let app_state = create_test_app_state();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock origin binds");
    let origin_addr = listener.local_addr().expect("mock origin address");
    let request_count = Arc::new(AtomicUsize::new(0));
    let request_count_task = Arc::clone(&request_count);

    let origin_task = tokio::spawn(async move {
        loop {
            let Ok(accepted) = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await else {
                break;
            };
            let Ok((mut socket, _)) = accepted else { break };
            request_count_task.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut chunk = [0_u8; 1024];
                let Ok(read) = socket.read(&mut chunk).await else { break };
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            let head = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(head.as_bytes()).await;
        }
    });

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{origin_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock client");
    install_public_resource_client(&app_state, client);

    let response =
        resource_response(&app_state, ResourceFetchPolicy::Public, "http://8.8.8.8/icon.png", &HeaderMap::new(), None)
            .await
            .into_response();

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let _ = origin_task.await;
    assert_eq!(request_count.load(Ordering::SeqCst), 1, "failing upstream resource request must not be retried");
}

#[tokio::test]
async fn unresponsive_upstream_fails_after_attempt_timeout() {
    let app_state = create_test_app_state();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock origin binds");
    let origin_addr = listener.local_addr().expect("mock origin address");

    let origin_task = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut chunk = [0_u8; 1024];
            let _ = socket.read(&mut chunk).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{origin_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock client");
    install_public_resource_client(&app_state, client);

    let url = Url::parse("http://8.8.8.8/unresponsive.png").expect("valid url");
    let start = std::time::Instant::now();
    let resp = fetch_resource_with_timeout(
        &app_state,
        &url,
        ResourceFetchPolicy::Public,
        "http://8.8.8.8/unresponsive.png",
        &HashMap::new(),
        None,
        Duration::from_millis(100),
    )
    .await;

    assert!(resp.is_none(), "fetch must fail after attempt timeout");
    assert!(start.elapsed() < Duration::from_secs(5), "fetch should time out quickly based on attempt timeout");
    origin_task.abort();
}

#[tokio::test]
async fn resource_fetch_timeout_covers_headers_only_and_delivers_delayed_body() {
    let app_state = create_test_app_state();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock origin binds");
    let origin_addr = listener.local_addr().expect("mock origin address");

    let origin_task = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut chunk = [0_u8; 1024];
            let _ = socket.read(&mut chunk).await;
            let response_headers =
                b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 10\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(response_headers).await;
            let _ = socket.flush().await;
            // Delay body longer than the attempt timeout (100ms attempt timeout, delay 250ms)
            tokio::time::sleep(Duration::from_millis(250)).await;
            let _ = socket.write_all(b"0123456789").await;
            let _ = socket.flush().await;
        }
    });

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{origin_addr}")).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock client");
    install_public_resource_client(&app_state, client);

    let url = Url::parse("http://8.8.8.8/delayed_body.png").expect("valid url");
    let resp = fetch_resource_with_timeout(
        &app_state,
        &url,
        ResourceFetchPolicy::Public,
        "http://8.8.8.8/delayed_body.png",
        &HashMap::new(),
        None,
        Duration::from_millis(100),
    )
    .await;

    assert!(resp.is_some(), "fetch must succeed when headers arrive immediately");
    let response = resp.expect("valid response");
    assert_eq!(response.status(), StatusCode::OK);

    let body_bytes = response.into_body().collect().await.expect("reading response body must succeed").to_bytes();
    assert_eq!(&body_bytes[..], b"0123456789", "full body must be delivered despite body delay");
    origin_task.abort();
}

#[tokio::test]
async fn resource_limiter_blocks_excess_permits_on_same_host_without_blocking_other_hosts() {
    use futures::FutureExt as _;
    use std::pin::pin;

    let host_a = "limiter-host-a.invalid";
    let host_b = "limiter-host-b.invalid";

    let mut permits_a = Vec::new();
    for _ in 0..RESOURCE_HOST_CONCURRENCY_LIMIT {
        let permit = acquire_resource_host_permit(host_a).await;
        assert!(permit.is_some(), "must acquire permit up to capacity");
        permits_a.push(permit.expect("permit"));
    }

    // Another host is not blocked
    let permit_b = acquire_resource_host_permit(host_b).await;
    assert!(permit_b.is_some(), "another host must not be blocked when host A is at capacity");

    // With all permits taken for host A, the next acquire waits
    let mut next_acquire = pin!(acquire_resource_host_permit(host_a));
    assert!(next_acquire.as_mut().now_or_never().is_none(), "next acquire on host A must wait");

    // Release one permit
    drop(permits_a.pop());

    // Now it completes
    let acquired = tokio::time::timeout(Duration::from_secs(1), next_acquire)
        .await
        .expect("must resolve after permit is released");
    assert!(acquired.is_some(), "must acquire permit once one is released");
}

#[tokio::test]
async fn resource_limiter_prunes_idle_entries_above_threshold_while_keeping_active_host() {
    use futures::FutureExt as _;
    use std::pin::pin;

    let active_host = "limiter-prune-active.invalid";
    let held_permit = acquire_resource_host_permit(active_host).await;
    assert!(held_permit.is_some(), "must acquire permit on active host");
    let active_semaphore = get_resource_host_semaphore(active_host).expect("active host semaphore must exist");

    for i in 0..=RESOURCE_HOST_MAP_PRUNE_THRESHOLD {
        let idle_host = format!("limiter-prune-idle-{i}.invalid");
        let permit = acquire_resource_host_permit(&idle_host).await;
        assert!(permit.is_some(), "must acquire permit on idle host");
        drop(permit);
    }

    let new_host = "limiter-prune-new.invalid";
    let new_permit = acquire_resource_host_permit(new_host).await;
    assert!(new_permit.is_some(), "must acquire permit on new host");

    // Idle host was pruned
    assert!(
        get_resource_host_semaphore("limiter-prune-idle-0.invalid").is_none(),
        "idle entries above threshold must be pruned"
    );

    // Active host kept its semaphore (same Arc and permits still counted)
    let current_active_semaphore =
        get_resource_host_semaphore(active_host).expect("active host semaphore must still be present");
    assert!(Arc::ptr_eq(&active_semaphore, &current_active_semaphore), "active host must keep the same semaphore Arc");
    assert_eq!(
        current_active_semaphore.available_permits(),
        RESOURCE_HOST_CONCURRENCY_LIMIT - 1,
        "active host permit count must still reflect held permit"
    );

    // Remaining capacity on active host can be acquired
    let mut more_permits = Vec::new();
    for _ in 0..(RESOURCE_HOST_CONCURRENCY_LIMIT - 1) {
        let permit = acquire_resource_host_permit(active_host).await;
        assert!(permit.is_some(), "must acquire remaining capacity on active host");
        more_permits.push(permit.expect("permit"));
    }

    // Now active host is saturated and waits
    let mut next_acquire = pin!(acquire_resource_host_permit(active_host));
    assert!(next_acquire.as_mut().now_or_never().is_none(), "next acquire on active host must wait");

    drop(held_permit);
    let acquired = tokio::time::timeout(Duration::from_secs(1), next_acquire)
        .await
        .expect("must resolve after permit is released");
    assert!(acquired.is_some(), "must acquire permit once one is released");
    drop(new_permit);
    drop(more_permits);
}

/// Origin that sends response headers at once and holds each body until the test releases it.
struct HoldingOrigin {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
    releases: Arc<Mutex<Vec<oneshot::Sender<()>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl HoldingOrigin {
    async fn wait_for_requests(&self, expected: usize) {
        while self.requests.load(Ordering::SeqCst) < expected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn release_one(&self) -> bool {
        let mut releases = self.releases.lock().expect("release registry lock");
        if releases.is_empty() {
            return false;
        }
        releases.remove(0).send(()).is_ok()
    }

    fn release_all(&self) {
        let mut releases = self.releases.lock().expect("release registry lock");
        for release in releases.drain(..) {
            let _ = release.send(());
        }
    }
}

async fn spawn_holding_origin() -> HoldingOrigin {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock origin binds");
    let addr = listener.local_addr().expect("mock origin address");
    let requests = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(Mutex::new(Vec::new()));
    let task = tokio::spawn({
        let requests = Arc::clone(&requests);
        let releases = Arc::clone(&releases);
        async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let requests = Arc::clone(&requests);
                let releases = Arc::clone(&releases);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        let mut chunk = [0_u8; 1024];
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let (sender, receiver) = oneshot::channel();
                    releases.lock().expect("release registry lock").push(sender);
                    requests.fetch_add(1, Ordering::SeqCst);
                    let head =
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 10\r\nConnection: close\r\n\r\n";
                    if socket.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                    let _ = receiver.await;
                    let _ = socket.write_all(b"0123456789").await;
                    let _ = socket.flush().await;
                });
            }
        }
    });
    HoldingOrigin { addr, requests, releases, task }
}

fn holding_origin_client(app_state: &crate::api::model::AppState, origin: &HoldingOrigin) {
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{}", origin.addr)).expect("test proxy"))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock client");
    install_public_resource_client(app_state, client);
}

async fn fetch_holding_response(
    app_state: &Arc<crate::api::model::AppState>,
    host: &str,
    name: &str,
) -> axum::response::Response {
    let resource_url = format!("http://{host}/{name}.png");
    let url = Url::parse(&resource_url).expect("valid url");
    fetch_resource_with_timeout(
        app_state,
        &url,
        ResourceFetchPolicy::Public,
        &resource_url,
        &HashMap::new(),
        None,
        Duration::from_secs(5),
    )
    .await
    .expect("response headers arrive")
}

#[tokio::test]
async fn resource_permit_is_held_until_response_body_ends() {
    let origin = spawn_holding_origin().await;
    let app_state = create_test_app_state();
    holding_origin_client(&app_state, &origin);
    let host = "8.8.8.21";

    let mut fetch_tasks = Vec::new();
    for index in 0..RESOURCE_HOST_CONCURRENCY_LIMIT {
        let app_state = Arc::clone(&app_state);
        fetch_tasks
            .push(tokio::spawn(async move { fetch_holding_response(&app_state, host, &format!("img{index}")).await }));
    }
    let mut responses = Vec::new();
    for fetch_task in fetch_tasks {
        responses.push(fetch_task.await.expect("fetch task"));
    }
    assert_eq!(origin.requests.load(Ordering::SeqCst), RESOURCE_HOST_CONCURRENCY_LIMIT);
    let semaphore = get_resource_host_semaphore(host).expect("host semaphore");
    assert_eq!(semaphore.available_permits(), 0, "unfinished bodies hold every permit of the host");

    let (done_tx, mut done_rx) = tokio::sync::mpsc::channel::<Bytes>(RESOURCE_HOST_CONCURRENCY_LIMIT);
    for response in responses {
        let done_tx = done_tx.clone();
        tokio::spawn(async move {
            let body = response.into_body().collect().await.expect("response body").to_bytes();
            let _ = done_tx.send(body).await;
        });
    }
    drop(done_tx);

    let seventh_app_state = Arc::clone(&app_state);
    let seventh = tokio::spawn(async move { fetch_holding_response(&seventh_app_state, host, "img7").await });
    let seventh_reached = tokio::time::timeout(Duration::from_millis(300), origin.wait_for_requests(7)).await;
    assert!(
        seventh_reached.is_err(),
        "seventh request must not reach the origin while six bodies are unfinished, requests={}",
        origin.requests.load(Ordering::SeqCst)
    );

    assert!(origin.release_one(), "one held body is released");
    let body = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
        .await
        .expect("one body ends")
        .expect("body report");
    assert_eq!(body, Bytes::from_static(b"0123456789"));
    tokio::time::timeout(Duration::from_secs(2), origin.wait_for_requests(7))
        .await
        .expect("seventh request reaches the origin after one body ended");
    assert_eq!(origin.requests.load(Ordering::SeqCst), 7);
    assert_eq!(semaphore.available_permits(), 0, "the seventh body holds the freed permit");

    origin.release_all();
    let seventh_response = seventh.await.expect("seventh fetch task");
    assert_eq!(
        seventh_response.into_body().collect().await.expect("seventh body").to_bytes(),
        Bytes::from_static(b"0123456789")
    );
    for _ in 1..RESOURCE_HOST_CONCURRENCY_LIMIT {
        assert!(done_rx.recv().await.is_some(), "remaining bodies end");
    }
    origin.task.abort();
}

#[tokio::test]
async fn dropping_unfinished_resource_response_releases_host_permit() {
    let origin = spawn_holding_origin().await;
    let app_state = create_test_app_state();
    holding_origin_client(&app_state, &origin);
    let host = "8.8.8.22";

    let mut responses = Vec::new();
    for index in 0..RESOURCE_HOST_CONCURRENCY_LIMIT {
        responses.push(fetch_holding_response(&app_state, host, &format!("img{index}")).await);
    }
    assert_eq!(origin.requests.load(Ordering::SeqCst), RESOURCE_HOST_CONCURRENCY_LIMIT);
    let semaphore = get_resource_host_semaphore(host).expect("host semaphore");
    assert_eq!(semaphore.available_permits(), 0, "unfinished bodies hold every permit of the host");

    drop(responses.pop());
    tokio::time::timeout(Duration::from_secs(2), async {
        while semaphore.available_permits() != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("dropping one response releases its permit");
    assert_eq!(semaphore.available_permits(), 1);

    origin.release_all();
    drop(responses);
    origin.task.abort();
}

#[tokio::test(start_paused = true)]
async fn unread_resource_body_releases_host_permit_after_attempt_timeout() {
    let origin = spawn_holding_origin().await;
    let app_state = create_test_app_state();
    holding_origin_client(&app_state, &origin);
    let host = "8.8.8.23";

    let mut responses = Vec::new();
    for index in 0..RESOURCE_HOST_CONCURRENCY_LIMIT {
        responses.push(fetch_holding_response(&app_state, host, &format!("img{index}")).await);
    }
    let semaphore = get_resource_host_semaphore(host).expect("host semaphore");
    assert_eq!(semaphore.available_permits(), 0, "unread bodies hold every permit of the host");

    tokio::time::advance(RESOURCE_ATTEMPT_TIMEOUT + Duration::from_secs(1)).await;
    // Advance in steps: the paused clock may jump while the responses are fetched, so a holder can start later.
    for _ in 0..60 {
        if semaphore.available_permits() == RESOURCE_HOST_CONCURRENCY_LIMIT {
            break;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(
        semaphore.available_permits(),
        RESOURCE_HOST_CONCURRENCY_LIMIT,
        "unread bodies release their permits after the attempt timeout"
    );

    origin.release_all();
    drop(responses);
    origin.task.abort();
}

#[tokio::test]
async fn cached_download_keeps_permit_after_client_disconnect() {
    let origin = spawn_holding_origin().await;
    let app_state = create_test_app_state();
    holding_origin_client(&app_state, &origin);
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let cache = LRUResourceCache::new(1024, temp_dir.path().to_string_lossy().as_ref());
    app_state.cache.store(Some(Arc::new(RwLock::new(cache))));
    let host = "8.8.8.24";

    let response = fetch_holding_response(&app_state, host, "imgcache").await;
    let semaphore = get_resource_host_semaphore(host).expect("host semaphore");
    assert_eq!(semaphore.available_permits(), 5, "one download holds one permit");

    // The client goes away; the cache download continues in the background.
    drop(response);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(semaphore.available_permits(), 5, "cache download keeps its permit after the client disconnect");

    origin.release_all();
    tokio::time::timeout(Duration::from_secs(2), async {
        while semaphore.available_permits() != 6 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("finished cache download releases its permit");
    origin.task.abort();
}
