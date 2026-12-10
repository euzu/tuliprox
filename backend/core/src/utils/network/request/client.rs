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
    create_client_with_redirect_in(&config, redirect_policy)
}

/// Builds a client builder from one configuration, for work that keeps the proxy definitions it
/// was routed with rather than following later reloads.
pub fn create_client_with_redirect_in(config: &Config, redirect_policy: Policy) -> reqwest::ClientBuilder {
    configured_client(config, config.proxy.as_ref(), redirect_policy)
}

/// Builds a client builder for a resolved outgoing `ProxySelection`.
pub fn create_client_for_selection(
    cfg: &AppConfig,
    selection: &ProxySelection,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    let config = cfg.config.load();
    create_client_for_selection_in(&config, selection)
}

/// Builds a client builder for `selection` from one configuration.
pub fn create_client_for_selection_in(
    config: &Config,
    selection: &ProxySelection,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    create_client_with_redirect_for_selection_in(config, selection, Policy::limited(10))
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
        ProxySelection::Default => try_configured_client(config, config.proxy.as_ref(), redirect_policy),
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

// Error text names only scheme, host, and port so proxy credentials stay out of logs.
fn proxy_target_for_error(url: &Url) -> String {
    match url.host_str() {
        Some(host) => match url.port_or_known_default() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        },
        None => url.scheme().to_string(),
    }
}

fn build_reqwest_proxy(proxy_cfg: &ProxyConfig) -> Result<reqwest::Proxy, String> {
    let mut url = Url::parse(&proxy_cfg.url).map_err(|err| format!("Invalid proxy URL: {err}"))?;
    let scheme = url.scheme().to_ascii_lowercase();
    let target = proxy_target_for_error(&url);

    match scheme.as_str() {
        "socks5" | "socks5h" => {
            if let Some(user) = &proxy_cfg.username {
                url.set_username(user).map_err(|()| format!("Invalid username for SOCKS proxy {target}"))?;
            }
            if let Some(pass) = &proxy_cfg.password {
                url.set_password(Some(pass)).map_err(|()| format!("Invalid password for SOCKS proxy {target}"))?;
            }
            reqwest::Proxy::all(url.as_str()).map_err(|err| format!("Failed to create SOCKS proxy {target}: {err}"))
        }
        "http" | "https" => {
            let proxy = reqwest::Proxy::all(url.as_str())
                .map_err(|err| format!("Failed to create HTTP proxy {target}: {err}"))?;
            if let (Some(username), Some(password)) = (&proxy_cfg.username, &proxy_cfg.password) {
                Ok(proxy.basic_auth(username, password))
            } else {
                Ok(proxy)
            }
        }
        _ => Err(format!("Unsupported proxy scheme '{scheme}' in URL: {target}")),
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
    let config = cfg.config.load();
    create_client_in(&config)
}

/// Builds the default client builder from one configuration.
pub fn create_client_in(config: &Config) -> reqwest::ClientBuilder {
    create_client_with_redirect_in(config, Policy::limited(10))
}

/// Dedicated discovery profile. Callers must propagate construction failure, never
/// fall back to an unconfigured client. Builder access permits local CA/DNS fixtures.
pub fn create_tmdb_client(cfg: &AppConfig) -> Result<reqwest::ClientBuilder, TuliproxError> {
    let config = cfg.config.load();
    let invalid_proxy = || TuliproxError::Config("TMDB HTTP profile has invalid proxy configuration".to_string());
    // The general factory historically logs malformed proxies and continues. TMDB
    // must fail closed, using the same snapshot and proxy transformations instead.
    let mut builder = try_configured_client(&config, config.proxy.as_ref(), Policy::none())
        .map_err(|_| invalid_proxy())?
        // Discovery carries its own Bearer credential: never inherit the generic TLS bypass.
        // Keep configured proxy/auth and trusted roots, including hostname verification.
        .danger_accept_invalid_certs(false)
        .retry(reqwest::retry::never())
        .http1_only();
    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::{build_reqwest_proxy, create_client_with_redirect_for_selection_in};
    use crate::model::{Config, ProxyConfig, ProxySelection};
    use reqwest::redirect::Policy;
    use shared::error::ErrorKind;

    #[test]
    fn default_selection_with_invalid_global_proxy_fails_closed() {
        let config = Config {
            proxy: Some(ProxyConfig { url: "http://proxy.local:99999".to_string(), username: None, password: None }),
            ..Config::default()
        };
        let result =
            create_client_with_redirect_for_selection_in(&config, &ProxySelection::Default, Policy::limited(10));
        let Err(err) = result else {
            panic!("invalid global proxy must fail closed for the Default selection");
        };
        assert_eq!(err.kind(), ErrorKind::ConfigProxy);
        assert_eq!(err.message(), "Invalid proxy URL: invalid port number");
    }

    #[test]
    fn proxy_error_messages_hide_credentials() {
        let unsupported =
            ProxyConfig { url: "ftp://alice:s3cr3tpass@proxy.local:2121".to_string(), username: None, password: None };
        let err = build_reqwest_proxy(&unsupported).expect_err("unsupported scheme must fail");
        assert_eq!(err, "Unsupported proxy scheme 'ftp' in URL: ftp://proxy.local:2121");

        let unparseable =
            ProxyConfig { url: "socks5://alice:s3cr3tpass@:1080".to_string(), username: None, password: None };
        let err = build_reqwest_proxy(&unparseable).expect_err("unparseable proxy must fail");
        assert_eq!(err, "Invalid proxy URL: empty host");

        let bad_username = ProxyConfig {
            url: "socks5:opaque".to_string(),
            username: Some("alice".to_string()),
            password: Some("s3cr3tpass".to_string()),
        };
        let err = build_reqwest_proxy(&bad_username).expect_err("unusable SOCKS credentials must fail");
        assert_eq!(err, "Invalid username for SOCKS proxy socks5");
    }
}
