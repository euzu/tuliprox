use log::warn;
use shared::{error::TuliproxError, model::PlaylistGroup};
use std::sync::Arc;
use tuliprox_core::{
    model::{client_for_route, AppConfig, Config, ConfigInput, HttpClients, InputSource},
    utils::{prepare_file_path, request},
};
use tuliprox_parser::m3u;

pub async fn download_m3u_playlist(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    cfg: &Arc<Config>,
    input: &ConfigInput,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    download_m3u_playlist_from_source(app_config, client, cfg, input, None).await
}

pub async fn download_m3u_playlist_with_clients(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    cfg: &Arc<Config>,
    input: &ConfigInput,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    match download_reader(app_config, client, http_clients, cfg, input, None).await {
        Ok(reader) => (m3u::parse_m3u(cfg, input, reader).await, vec![]),
        Err(err) => (vec![], vec![err]),
    }
}

pub async fn download_m3u_playlist_from_source(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    cfg: &Arc<Config>,
    input: &ConfigInput,
    explicit_source: Option<InputSource>,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    match download_reader(app_config, client, None, cfg, input, explicit_source).await {
        Ok(reader) => (m3u::parse_m3u(cfg, input, reader).await, vec![]),
        Err(err) => (vec![], vec![err]),
    }
}

pub(crate) async fn download_m3u_playlist_for_update_with_clients(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    cfg: &Arc<Config>,
    input: &ConfigInput,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    match download_reader(app_config, client, http_clients, cfg, input, None).await {
        Ok(reader) => match m3u::parse_m3u_for_update(cfg, input, reader).await {
            Ok(groups) => (groups, vec![]),
            Err(error) => (vec![], vec![TuliproxError::Download(format!("M3U update parsing failed: {error}"))]),
        },
        Err(error) => (vec![], vec![error]),
    }
}

async fn download_reader(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    cfg: &Config,
    input: &ConfigInput,
    explicit_source: Option<InputSource>,
) -> Result<request::DynReader, TuliproxError> {
    let storage_dir = &cfg.storage_dir;
    let persist_file_path = prepare_file_path(input.persist.as_deref(), storage_dir, "");
    let proxy_manager = http_clients.map(|clients| clients.proxy_manager.as_ref());
    if let Some(source) = explicit_source {
        let account_client = client_for_route(source.proxy_route(), client);
        return request::get_input_text_content_as_stream(
            app_config,
            &account_client,
            &source,
            storage_dir,
            persist_file_path,
        )
        .await;
    }

    // Only a refusal of the account itself (HTTP 401 or 403) hands over to the next usable account of the
    // input. Every other failure would hit each account of the provider the same way, so it stops at once.
    let mut accounts = input.playlist_accounts();
    let Some(mut account) = accounts.next() else {
        return Err(TuliproxError::ConfigInput(format!("No available provider account for {}", input.name)));
    };
    let mut refused = Vec::new();
    loop {
        let source = InputSource::for_input(account.as_ref(), proxy_manager)?;
        let account_client = client_for_route(source.proxy_route(), client);
        match request::get_input_text_content_as_stream(
            app_config,
            &account_client,
            &source,
            storage_dir,
            persist_file_path.clone(),
        )
        .await
        {
            Ok(reader) => return Ok(reader),
            Err(err) if !is_refused_account(&err) => return Err(err),
            Err(err) => {
                warn!("M3U download refused on account '{}', trying next usable account: {err}", account.name);
                refused.push(account.account_identity());
                let Some(next) = accounts.find(|next| !refused.contains(&next.account_identity())) else {
                    return Err(err);
                };
                account = next;
            }
        }
    }
}

/// Whether the provider refused this account itself (HTTP 401 or 403).
fn is_refused_account(error: &TuliproxError) -> bool {
    request::request_failed_status(error.message())
        .is_some_and(|status| matches!(status, reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_swap::{ArcSwap, ArcSwapOption};
    use shared::model::{ConfigPaths, InputType};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use tokio::io::AsyncReadExt;
    use tuliprox_core::{
        model::{ConfigInputAlias, MediaToolCapabilities, ResourceRetryConfig, ReverseProxyConfig, SourcesConfig},
        utils::FileLockManager,
    };

    /// Serves one fixed HTTP response on a loopback port and counts the requests it got.
    /// The listener thread is detached; it ends with the test process.
    fn start_test_server(status_line: &str, body: &str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("test server addr").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let response =
            format!("HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut socket) = stream else { continue };
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                let mut request = Vec::new();
                let mut chunk = [0_u8; 2048];
                loop {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            request.extend_from_slice(&chunk[..read]);
                            if request.windows(4).any(|window| window == b"\r\n\r\n") || request.len() >= 16 * 1024 {
                                break;
                            }
                        }
                    }
                }
                let _ = socket.write_all(response.as_bytes());
                let _ = socket.shutdown(std::net::Shutdown::Write);
            }
        });
        (format!("http://127.0.0.1:{port}/playlist.m3u"), requests)
    }

    fn test_app_config() -> Arc<AppConfig> {
        let config = Config {
            connect_timeout_secs: 1,
            reverse_proxy: Some(ReverseProxyConfig {
                resource_rewrite_disabled: false,
                rewrite_secret: [0; 16],
                resource_retry: ResourceRetryConfig {
                    max_attempts: 1,
                    backoff_millis: 1,
                    backoff_multiplier: 1.0,
                    ..ResourceRetryConfig::default()
                },
                disabled_header: None,
                stream: None,
                cache: None,
                rate_limit: None,
                geoip: None,
                stream_history: None,
                qos_aggregation: None,
                hls_cache: None,
                hls_origin_telemetry: None,
                trusted_proxies: vec![],
            }),
            ..Config::default()
        };
        Arc::new(AppConfig {
            config: Arc::new(ArcSwap::from_pointee(config)),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: Arc::new(ArcSwapOption::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapOption::default()),
            file_locks: Arc::new(FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
                home_path: String::new(),
                config_path: String::new(),
                storage_path: String::new(),
                config_file_path: String::new(),
                sources_file_path: String::new(),
                mapping_file_path: None,
                mapping_files_used: None,
                template_file_path: None,
                template_files_used: None,
                failover_file_path: None,
                api_proxy_file_path: String::new(),
                custom_stream_response_path: None,
            })),
            custom_stream_response: Arc::new(ArcSwapOption::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        })
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().expect("test client")
    }

    fn alias(id: u16, name: &str, url: String) -> ConfigInputAlias {
        ConfigInputAlias {
            id,
            name: name.into(),
            url,
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            priority: 0,
            max_connections: 0,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }
    }

    fn m3u_input(root_url: String, aliases: Vec<ConfigInputAlias>) -> ConfigInput {
        ConfigInput {
            id: 1,
            name: "root".into(),
            input_type: InputType::M3u,
            url: root_url,
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            enabled: true,
            aliases: Some(aliases),
            ..ConfigInput::default()
        }
    }

    async fn download_text(input: &ConfigInput) -> Result<String, TuliproxError> {
        let app_config = test_app_config();
        let cfg = Config::default();
        let mut reader = download_reader(&app_config, &test_client(), None, &cfg, input, None).await?;
        let mut text = String::new();
        reader.read_to_string(&mut text).await.expect("read playlist");
        Ok(text)
    }

    #[test]
    fn only_http_401_and_403_count_as_account_refusals() {
        for status in [reqwest::StatusCode::UNAUTHORIZED, reqwest::StatusCode::FORBIDDEN] {
            let message = request::request_failed_message(status, "http://127.0.0.1:9/playlist.m3u");
            let error = TuliproxError::RepositoryNetwork(format!("Failed to download input 'root': {message}"));
            assert!(is_refused_account(&error), "{status} must count as a refusal");
        }
        for status in [
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::BAD_GATEWAY,
        ] {
            let message = request::request_failed_message(status, "http://127.0.0.1:9/playlist.m3u");
            let error = TuliproxError::RepositoryNetwork(format!("Failed to download input 'root': {message}"));
            assert!(!is_refused_account(&error), "{status} must not count as a refusal");
        }
        let unreachable = TuliproxError::RepositoryNetwork("Failed to download input 'root': connection refused");
        assert!(!is_refused_account(&unreachable), "an unreachable provider must not count as a refusal");
    }

    #[tokio::test]
    async fn m3u_download_uses_alias_after_root_refusal() {
        let (root_url, root_requests) = start_test_server("403 Forbidden", "refused");
        let (alias_url, alias_requests) = start_test_server("200 OK", "#EXTM3U\nalias-playlist\n");
        let input = m3u_input(root_url, vec![alias(2, "alias_root", alias_url)]);

        let text = download_text(&input).await.expect("alias playlist downloads");

        assert_eq!(text, "#EXTM3U\nalias-playlist\n");
        assert_eq!(root_requests.load(Ordering::SeqCst), 1);
        assert_eq!(alias_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn m3u_download_stops_after_root_server_error() {
        let (root_url, root_requests) = start_test_server("500 Internal Server Error", "broken");
        let (alias_url, alias_requests) = start_test_server("200 OK", "#EXTM3U\nalias-playlist\n");
        let input = m3u_input(root_url, vec![alias(2, "alias_root", alias_url)]);

        let err = download_text(&input).await.expect_err("server error must stop the download");

        assert_eq!(request::request_failed_status(err.message()), Some(reqwest::StatusCode::INTERNAL_SERVER_ERROR));
        assert_eq!(root_requests.load(Ordering::SeqCst), 1);
        assert_eq!(alias_requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn m3u_download_skips_alias_with_refused_identity() {
        let (root_url, root_requests) = start_test_server("403 Forbidden", "refused");
        let (alias_url, alias_requests) = start_test_server("200 OK", "#EXTM3U\nsecond-alias\n");
        let refused_url = root_url.clone();
        let input = m3u_input(root_url, vec![alias(2, "alias_same", refused_url), alias(3, "alias_other", alias_url)]);

        let text = download_text(&input).await.expect("second alias playlist downloads");

        assert_eq!(text, "#EXTM3U\nsecond-alias\n");
        assert_eq!(root_requests.load(Ordering::SeqCst), 1);
        assert_eq!(alias_requests.load(Ordering::SeqCst), 1);
    }
}
