use super::{get_request_headers, log_proxy_diagnostics};
use crate::model::{AppConfig, Config, ProxyConfig, ProxySelection, ReverseProxyDisabledHeaderConfig};
use log::error;
use reqwest::redirect::Policy;
use shared::{error::TuliproxError, model::InputFetchMethod};
use std::{collections::HashMap, time::Duration};
use url::Url;

pub fn get_client_request<S: ::std::hash::BuildHasher + Default>(
    client: &reqwest::Client,
    method: InputFetchMethod,
    headers: Option<&HashMap<String, String, S>>,
    url: &Url,
    custom_headers: Option<&HashMap<String, Vec<u8>, S>>,
    disabled_headers: Option<&ReverseProxyDisabledHeaderConfig>,
    default_user_agent: Option<&str>,
) -> reqwest::RequestBuilder {
    let request = match method {
        InputFetchMethod::GET => client.get(url.clone()),
        InputFetchMethod::POST => {
            // let base_url = url[..url::Position::BeforePath].to_string() + url.path();
            let mut params: HashMap<String, String, S> = HashMap::default();
            for (key, value) in url.query_pairs() {
                params.insert(key.to_string(), value.to_string());
            }
            // we could cut the params but we leave them as query and add them as form.
            client.post(url.clone()).form(&params)
        }
    };
    let headers = get_request_headers(headers, custom_headers, disabled_headers, default_user_agent);
    request.headers(headers)
}

pub fn create_client_with_redirect(cfg: &AppConfig, redirect_policy: Policy) -> reqwest::ClientBuilder {
    let config = cfg.config.load();
    configured_client(&config, config.proxy.as_ref(), redirect_policy)
}

/// Builds a client builder for a resolved outgoing `ProxySelection`.
pub fn create_client_for_selection(
    cfg: &AppConfig,
    selection: &ProxySelection,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    create_client_with_redirect_for_selection(cfg, selection, Policy::limited(10))
}

/// Builds a client builder for `selection` with an explicit redirect policy.
pub fn create_client_with_redirect_for_selection(
    cfg: &AppConfig,
    selection: &ProxySelection,
    redirect_policy: Policy,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    let config = cfg.config.load();
    create_client_with_redirect_for_selection_in(&config, selection, redirect_policy)
}

/// Builds a client builder for `selection` from one configuration, for work that keeps the proxy
/// definitions it was routed with rather than following later reloads.
pub fn create_client_with_redirect_for_selection_in(
    config: &Config,
    selection: &ProxySelection,
    redirect_policy: Policy,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    match selection {
        ProxySelection::Default => Ok(configured_client(config, config.proxy.as_ref(), redirect_policy)),
        ProxySelection::Direct => Ok(base_client_builder(config, redirect_policy).no_proxy()),
        ProxySelection::Named(name) => {
            let proxy = config
                .find_proxy(name)
                .ok_or_else(|| TuliproxError::ConfigProxy(format!("Configured proxy '{name}' does not exist")))?;
            try_configured_client(config, Some(proxy), redirect_policy)
        }
    }
}

fn base_client_builder(config: &Config, redirect_policy: Policy) -> reqwest::ClientBuilder {
    log_proxy_diagnostics(config);
    let mut client = reqwest::Client::builder()
        .redirect(redirect_policy)
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(10)
        .danger_accept_invalid_certs(config.accept_insecure_ssl_certificates);

    if let Some(rp_config) = config.reverse_proxy.as_ref() {
        if rp_config.disabled_header.as_ref().is_some_and(|d| d.referer_header) {
            client = client.referer(false);
        }
    }

    client
}

fn build_reqwest_proxy(proxy_cfg: &ProxyConfig) -> Result<reqwest::Proxy, String> {
    let mut url = Url::parse(&proxy_cfg.url).map_err(|err| format!("Invalid proxy URL '{}': {err}", proxy_cfg.url))?;
    let scheme = url.scheme().to_ascii_lowercase();

    match scheme.as_str() {
        "socks5" | "socks5h" => {
            if let Some(user) = &proxy_cfg.username {
                url.set_username(user).map_err(|()| format!("Invalid username for SOCKS proxy {url}"))?;
            }
            if let Some(pass) = &proxy_cfg.password {
                url.set_password(Some(pass)).map_err(|()| format!("Invalid password for SOCKS proxy {url}"))?;
            }
            reqwest::Proxy::all(url.as_str()).map_err(|err| format!("Failed to create SOCKS proxy {url}: {err}"))
        }
        "http" | "https" => {
            let proxy =
                reqwest::Proxy::all(url.as_str()).map_err(|err| format!("Failed to create HTTP proxy {url}: {err}"))?;
            if let (Some(username), Some(password)) = (&proxy_cfg.username, &proxy_cfg.password) {
                Ok(proxy.basic_auth(username, password))
            } else {
                Ok(proxy)
            }
        }
        _ => Err(format!("Unsupported proxy scheme '{scheme}' in URL: {url}")),
    }
}

fn try_configured_client(
    config: &Config,
    proxy: Option<&ProxyConfig>,
    redirect_policy: Policy,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    let mut client = base_client_builder(config, redirect_policy);
    if let Some(proxy_cfg) = proxy {
        let built = build_reqwest_proxy(proxy_cfg).map_err(TuliproxError::ConfigProxy)?;
        client = client.proxy(built);
    }
    Ok(client)
}

fn configured_client(config: &Config, proxy: Option<&ProxyConfig>, redirect_policy: Policy) -> reqwest::ClientBuilder {
    let mut client = base_client_builder(config, redirect_policy);

    if let Some(proxy_cfg) = proxy {
        match build_reqwest_proxy(proxy_cfg) {
            Ok(built) => {
                client = client.proxy(built);
            }
            Err(err) => error!("{err}"),
        }
    }

    client
}

pub fn create_client(cfg: &AppConfig) -> reqwest::ClientBuilder {
    create_client_with_redirect(cfg, Policy::limited(10))
}

/// Dedicated discovery profile. Callers must propagate construction failure, never
/// fall back to an unconfigured client. Builder access permits local CA/DNS fixtures.
pub fn create_tmdb_client(cfg: &AppConfig) -> Result<reqwest::ClientBuilder, TuliproxError> {
    let config = cfg.config.load();
    let invalid_proxy = || TuliproxError::Config("TMDB HTTP profile has invalid proxy configuration".to_string());
    // The general factory historically logs malformed proxies and continues. TMDB
    // must fail closed, using the same snapshot and proxy transformations instead.
    if let Some(proxy) = &config.proxy {
        build_reqwest_proxy(proxy).map_err(|_| invalid_proxy())?;
    }
    // Discovery carries its own Bearer credential: never inherit the generic TLS bypass.
    // Keep configured proxy/auth and trusted roots, including hostname verification.
    let mut builder = configured_client(&config, config.proxy.as_ref(), Policy::none())
        .danger_accept_invalid_certs(false)
        .retry(reqwest::retry::never())
        .http1_only();
    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }
    Ok(builder)
}
