use crate::{
    model::{
        proxy_fingerprints, AppConfig, Config, HttpClients, ProxyAssignments, ProxyClientSet, ProxyManager,
        ProxySelection, ProxySnapshot, SourcesConfig,
    },
    utils::request::{
        create_client_for_selection_in, create_client_in, create_client_with_redirect_for_selection_in,
        create_client_with_redirect_in, guarded_redirect_policy_excluding, proxy_hosts_for_selection_in,
        PublicIpResolver, ResourceDestinationResolver,
    },
};
use log::{error, warn};
use reqwest::Client;
use shared::error::TuliproxError;
use std::{collections::HashMap, sync::Arc, time::Duration};

/// Creates the default HTTP client.
///
/// Fails if proxy configuration is present but the client cannot be built.
pub fn create_http_client(app_config: &AppConfig) -> Result<Client, TuliproxError> {
    let config = app_config.config.load_full();
    create_http_client_in(&config)
}

fn create_http_client_in(config: &Config) -> Result<Client, TuliproxError> {
    let builder = create_client_in(config).http1_only();
    build_http_client_with_fallback(
        builder,
        config,
        "Failed to create HTTP client with proxy configuration; refusing to fall back to unconfigured client",
        "HTTP client creation failed with proxy configured",
        "Failed to create HTTP client, using unconfigured http client",
        Client::new,
    )
}

/// Creates a no-redirect HTTP client.
///
/// Fails if proxy configuration is present but the client cannot be built.
///
/// Handling Streaming and Proxy with http/2 is hard, so we strictly use only http/1.1
pub fn create_http_client_no_redirect(app_config: &AppConfig) -> Result<Client, TuliproxError> {
    let config = app_config.config.load_full();
    create_http_client_no_redirect_in(&config)
}

fn create_http_client_no_redirect_in(config: &Config) -> Result<Client, TuliproxError> {
    create_no_redirect_client_in(config, None)
}

/// Creates the no-redirect client used for a resource hop that can be reached only from the local
/// network.
///
/// It connects directly, because a configured proxy has no route to such a destination, and its DNS
/// layer refuses addresses local to this host, so a destination cannot resolve to a local address
/// while the connection is built. Private network destinations stay allowed, because self-hosted
/// media servers are the reason this route exists.
pub fn create_resource_http_client_no_redirect(app_config: &AppConfig) -> Result<Client, TuliproxError> {
    let config = app_config.config.load_full();
    create_resource_http_client_no_redirect_in(&config)
}

fn create_resource_http_client_no_redirect_in(config: &Config) -> Result<Client, TuliproxError> {
    let mut builder = create_client_with_redirect_in(config, reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(ResourceDestinationResolver::default())
        .http1_only();
    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }
    builder.build().map_err(|err| TuliproxError::Config(format!("Failed to create resource HTTP client: {err}")))
}

/// Creates the no-redirect client used for a resource hop that can leave the local network.
///
/// It honours the configured proxy, because a resource fetch must not disclose this host's address to
/// a destination that a proxy was configured to hide it from. Its DNS layer additionally refuses
/// addresses local to this host, so a name that was classified as public cannot resolve to a local
/// address while the connection is built.
pub fn create_resource_public_http_client_no_redirect(app_config: &AppConfig) -> Result<Client, TuliproxError> {
    let config = app_config.config.load_full();
    create_resource_public_http_client_no_redirect_in(&config)
}

fn create_resource_public_http_client_no_redirect_in(config: &Config) -> Result<Client, TuliproxError> {
    create_no_redirect_client_in(config, Some(Arc::new(ResourceDestinationResolver::allowing_proxy_hosts_in(config))))
}

fn create_no_redirect_client_in(
    config: &Config,
    resolver: Option<Arc<dyn reqwest::dns::Resolve>>,
) -> Result<Client, TuliproxError> {
    let mut builder = create_client_with_redirect_in(config, reqwest::redirect::Policy::none()).http1_only();
    if let Some(resolver) = resolver.clone() {
        builder = builder.dns_resolver(resolver);
    }
    build_http_client_with_fallback(
        builder,
        config,
        "Failed to create HTTP client (no redirect) with proxy configuration; refusing to fall back to unconfigured client",
        "HTTP client (no redirect) creation failed with proxy configured",
        "Failed to create HTTP client (no redirect), using unconfigured http client",
        move || {
            let mut fallback = Client::builder().redirect(reqwest::redirect::Policy::none());
            if let Some(resolver) = resolver {
                fallback = fallback.dns_resolver(resolver);
            }
            fallback.build().unwrap_or_else(|err| {
                error!("Failed to create fallback HTTP client (no redirect): {err}");
                Client::new()
            })
        },
    )
}

/// Creates a no-redirect client whose connection-time resolver rejects non-public destinations.
///
/// When a global proxy is configured, it routes through that proxy and exempts configured proxy
/// hosts from the public-address check; otherwise it connects directly with `PublicIpResolver`.
pub fn create_public_http_client_no_redirect(app_config: &AppConfig) -> Result<Client, TuliproxError> {
    let config = app_config.config.load_full();
    create_public_http_client_no_redirect_in(&config)
}

fn create_public_http_client_no_redirect_in(config: &Config) -> Result<Client, TuliproxError> {
    if config.proxy.is_some() {
        return create_no_redirect_client_in(
            config,
            Some(Arc::new(ResourceDestinationResolver::public_allowing_proxy_hosts_in(config))),
        );
    }
    let mut builder = create_client_with_redirect_in(config, reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(PublicIpResolver)
        .http1_only();
    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }
    builder.build().map_err(|err| TuliproxError::Config(format!("Failed to create public-only HTTP client: {err}")))
}

/// Builder of the client for a URL a user typed into the Web UI.
///
/// One client serves every hop, so a redirect cannot leave the guard: the redirect policy refuses
/// local address literals and proxy hostnames, and the resolver pins the connection to the
/// addresses it has checked. A configured proxy is honoured and resolves the target itself.
pub fn custom_url_client_builder(config: &Config) -> Result<reqwest::ClientBuilder, TuliproxError> {
    custom_url_client_builder_for_selection(config, &ProxySelection::Default)
}

/// Builder of the custom URL client for an explicit proxy `selection`.
pub fn custom_url_client_builder_for_selection(
    config: &Config,
    selection: &ProxySelection,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    custom_url_client_builder_with_overrides(config, selection, None, None)
}

/// Builder of the custom URL client for an explicit proxy `selection` and initial `url`,
/// exempting a proxy host only when `url` will actually be routed through that proxy.
pub fn custom_url_client_builder_for_url(
    config: &Config,
    selection: &ProxySelection,
    url: &url::Url,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    custom_url_client_builder_with_overrides(config, selection, Some(url), None)
}

#[cfg(test)]
pub(crate) fn custom_url_client_builder_with_resolver_overrides(
    config: &Config,
    selection: &ProxySelection,
    overrides: std::collections::HashMap<String, Vec<std::net::SocketAddr>>,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    custom_url_client_builder_with_overrides(config, selection, None, Some(overrides))
}

#[cfg(test)]
pub(crate) fn custom_url_client_builder_for_url_with_env_and_overrides(
    config: &Config,
    selection: &ProxySelection,
    url: &url::Url,
    env: Vec<(String, String)>,
    overrides: std::collections::HashMap<String, Vec<std::net::SocketAddr>>,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    let resolver = ResourceDestinationResolver::for_url_in_with_env(config, selection, url, false, env)
        .with_host_overrides(overrides);
    build_custom_url_client_builder(config, selection, resolver)
}

fn custom_url_client_builder_with_overrides(
    config: &Config,
    selection: &ProxySelection,
    url: Option<&url::Url>,
    overrides: Option<std::collections::HashMap<String, Vec<std::net::SocketAddr>>>,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    let mut resolver = match url {
        Some(url) => ResourceDestinationResolver::for_url_in(config, selection, url, false),
        None => ResourceDestinationResolver::for_selection_in(config, selection, false),
    };
    if let Some(overrides) = overrides {
        resolver = resolver.with_host_overrides(overrides);
    }
    build_custom_url_client_builder(config, selection, resolver)
}

fn build_custom_url_client_builder(
    config: &Config,
    selection: &ProxySelection,
    resolver: ResourceDestinationResolver,
) -> Result<reqwest::ClientBuilder, TuliproxError> {
    // Exempt any proxy host only for the proxy connection itself, never for redirect destinations.
    let redirect_blocked: Arc<[Arc<str>]> = proxy_hosts_for_selection_in(config, selection).into();
    let mut builder = create_client_with_redirect_for_selection_in(
        config,
        selection,
        guarded_redirect_policy_excluding(redirect_blocked),
    )?
    .dns_resolver(resolver)
    .http1_only();
    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }
    Ok(builder)
}

/// Creates the no-redirect client that plugin outbound traffic uses.
///
/// It inherits the application's configured proxy, TLS settings (including the insecure-certificate
/// switch), user agent policy and connection pool, exactly like the other no-redirect clients, so
/// plugin requests leave the host the way operator-configured traffic does.
///
/// It deliberately has **no** `ResourceDestinationResolver` and no `PublicIpResolver`: plugin
/// destinations are unrestricted by design. The admin grants a plugin the `network` capability, and a
/// plugin may then reach public, private and loopback hosts alike; destination authorization is not
/// the transport's job (plugin design, section 9). The resource clients above must never be used for
/// plugin traffic, and this one must never be used for provider or EPG resource URLs, which are
/// untrusted input that the resolver exists to constrain.
///
/// Redirects are not followed here: the caller drives them through the manual redirect loop, which
/// strips credentials on a cross-origin hop. The client's own retry is off, because retry is owned by
/// the caller. Unlike the general clients it never falls back to an unconfigured client: if the
/// configured proxy or TLS setup cannot be built, construction fails.
pub fn create_plugin_http_client_no_redirect(app_config: &AppConfig) -> Result<Client, TuliproxError> {
    let config = app_config.config.load_full();
    let mut builder = create_client_with_redirect_in(&config, reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .http1_only();
    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }
    builder.build().map_err(|err| TuliproxError::Config(format!("Failed to create plugin HTTP client: {err}")))
}

fn build_http_client_with_fallback(
    mut builder: reqwest::ClientBuilder,
    config: &Config,
    proxy_error_log: &str,
    proxy_error_msg: &str,
    fallback_log: &str,
    fallback_client: impl FnOnce() -> Client,
) -> Result<Client, TuliproxError> {
    let proxy_configured = config.proxy.is_some();

    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }

    if let Ok(client) = builder.build() {
        return Ok(client);
    }

    if proxy_configured {
        error!("{proxy_error_log}");
        return Err(TuliproxError::Config(proxy_error_msg.to_string()));
    }

    error!("{fallback_log}");
    Ok(fallback_client())
}

fn build_client_with_timeout(
    mut builder: reqwest::ClientBuilder,
    connect_timeout_secs: u32,
    err_context: &str,
) -> Result<Client, TuliproxError> {
    if connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(connect_timeout_secs)));
    }
    builder.build().map_err(|err| TuliproxError::ConfigProxy(format!("{err_context}: {err}")))
}

fn create_selection_http_clients_in(
    config: &Config,
    selection: &ProxySelection,
) -> Result<ProxyClientSet, TuliproxError> {
    // The resolvers exempt only the proxy this selection connects through.
    let public_resolver: Arc<dyn reqwest::dns::Resolve> =
        Arc::new(ResourceDestinationResolver::for_selection_in(config, selection, true));
    let resource_resolver: Arc<dyn reqwest::dns::Resolve> =
        Arc::new(ResourceDestinationResolver::for_selection_in(config, selection, false));
    let connect_timeout_secs = config.connect_timeout_secs;
    let default_builder = create_client_for_selection_in(config, selection)?.http1_only();
    let default = build_client_with_timeout(
        default_builder,
        connect_timeout_secs,
        "Failed to build HTTP client for proxy selection",
    )?;
    let no_redirect_builder =
        create_client_with_redirect_for_selection_in(config, selection, reqwest::redirect::Policy::none())?
            .http1_only();
    let no_redirect = build_client_with_timeout(
        no_redirect_builder,
        connect_timeout_secs,
        "Failed to build no-redirect HTTP client for proxy selection",
    )?;
    let public_no_redirect_builder = match selection {
        ProxySelection::Direct => {
            create_client_with_redirect_for_selection_in(config, selection, reqwest::redirect::Policy::none())?
                .dns_resolver(PublicIpResolver)
        }
        ProxySelection::Default if config.proxy.is_none() => {
            create_client_with_redirect_for_selection_in(config, selection, reqwest::redirect::Policy::none())?
                .no_proxy()
                .dns_resolver(PublicIpResolver)
        }
        ProxySelection::Default | ProxySelection::Named(_) => {
            create_client_with_redirect_for_selection_in(config, selection, reqwest::redirect::Policy::none())?
                .dns_resolver(public_resolver)
        }
    }
    .http1_only();
    let public_no_redirect = build_client_with_timeout(
        public_no_redirect_builder,
        connect_timeout_secs,
        "Failed to build public HTTP client for proxy selection",
    )?;
    let resource_public_builder =
        create_client_with_redirect_for_selection_in(config, selection, reqwest::redirect::Policy::none())?
            .dns_resolver(resource_resolver)
            .http1_only();
    let resource_public_no_redirect = build_client_with_timeout(
        resource_public_builder,
        connect_timeout_secs,
        "Failed to build public resource HTTP client for proxy selection",
    )?;
    Ok(ProxyClientSet { default, no_redirect, public_no_redirect, resource_public_no_redirect })
}

/// Builds the client sets of every selection: the default route, direct, and each named proxy.
fn build_selection_clients_in(
    config: &Config,
    default: &Client,
    no_redirect: &Client,
    public_no_redirect: &Client,
    resource_public_no_redirect: &Client,
) -> Result<HashMap<ProxySelection, Arc<ProxyClientSet>>, TuliproxError> {
    let mut map = HashMap::new();
    // The default route keeps the general clients, so both share one connection pool.
    map.insert(
        ProxySelection::Default,
        Arc::new(ProxyClientSet {
            default: default.clone(),
            no_redirect: no_redirect.clone(),
            public_no_redirect: public_no_redirect.clone(),
            resource_public_no_redirect: resource_public_no_redirect.clone(),
        }),
    );
    map.insert(ProxySelection::Direct, Arc::new(create_selection_http_clients_in(config, &ProxySelection::Direct)?));
    let named: Vec<Arc<str>> =
        config.proxies.iter().filter(|proxy| !proxy.direct).map(|proxy| Arc::clone(&proxy.name)).collect();
    for name in named {
        let selection = ProxySelection::Named(Arc::clone(&name));
        let set = create_selection_http_clients_in(config, &selection)?;
        map.insert(selection, Arc::new(set));
    }
    Ok(map)
}

/// One snapshot of the assignments, the client sets and the identity of the proxies they were built
/// from, together with the configuration all of them belong to.
fn snapshot_of(
    config: &Arc<Config>,
    assignments: ProxyAssignments,
    clients: HashMap<ProxySelection, Arc<ProxyClientSet>>,
) -> ProxySnapshot {
    ProxySnapshot::new(assignments, clients)
        .with_fingerprints(proxy_fingerprints(config))
        .with_config(Arc::clone(config))
}

/// The general clients and the selection client sets, all built from one configuration.
struct BuiltHttpClients {
    default: Client,
    no_redirect: Client,
    public_no_redirect: Client,
    resource_no_redirect: Client,
    resource_public_no_redirect: Client,
    selection_clients: HashMap<ProxySelection, Arc<ProxyClientSet>>,
}

/// Builds every client from `config` alone, so no client follows a later reload.
fn build_http_clients_in(config: &Config) -> Result<BuiltHttpClients, TuliproxError> {
    let default = create_http_client_in(config)?;
    let no_redirect = create_http_client_no_redirect_in(config)?;
    let public_no_redirect = create_public_http_client_no_redirect_in(config)?;
    let resource_no_redirect = create_resource_http_client_no_redirect_in(config)?;
    let resource_public_no_redirect = create_resource_public_http_client_no_redirect_in(config)?;
    let selection_clients =
        build_selection_clients_in(config, &default, &no_redirect, &public_no_redirect, &resource_public_no_redirect)?;
    Ok(BuiltHttpClients {
        default,
        no_redirect,
        public_no_redirect,
        resource_no_redirect,
        resource_public_no_redirect,
        selection_clients,
    })
}

/// Builds the full `HttpClients` bundle, including the proxy assignments and their client sets.
pub fn build_http_clients(app_config: &AppConfig) -> Result<HttpClients, TuliproxError> {
    // The configuration of one load builds the client sets, the assignments and the snapshot's record.
    let config = app_config.config.load_full();
    let built = build_http_clients_in(&config)?;
    let sources = app_config.sources.load_full();
    let assignments = ProxyAssignments::from_config(&config, &sources, true)?;
    Ok(bundle(&config, assignments, built))
}

fn bundle(config: &Arc<Config>, assignments: ProxyAssignments, built: BuiltHttpClients) -> HttpClients {
    HttpClients::new(
        built.default,
        built.no_redirect,
        built.public_no_redirect,
        built.resource_no_redirect,
        built.resource_public_no_redirect,
        Arc::new(ProxyManager::new(snapshot_of(config, assignments, built.selection_clients))),
    )
}

/// Publishes one built generation: the snapshot first, then the general clients inside the same
/// gated section. Returns `false` without touching any field when `config` is no longer current.
fn publish_http_clients(
    clients: &HttpClients,
    app_config: &AppConfig,
    config: &Arc<Config>,
    built: BuiltHttpClients,
    assignments: ProxyAssignments,
) -> bool {
    let current = app_config.config.load_full();
    if !Arc::ptr_eq(config, &current) {
        warn!("Dropping HTTP client reload built from a superseded configuration");
        return false;
    }
    let snapshot = snapshot_of(config, assignments, built.selection_clients);
    if !clients.proxy_manager.store_for_config(&current, snapshot) {
        return false;
    }
    clients.default.store(Arc::new(built.default));
    clients.no_redirect.store(Arc::new(built.no_redirect));
    clients.public_no_redirect.store(Arc::new(built.public_no_redirect));
    clients.resource_no_redirect.store(Arc::new(built.resource_no_redirect));
    clients.resource_public_no_redirect.store(Arc::new(built.resource_public_no_redirect));
    true
}

/// Rebuilds every HTTP client and the proxy snapshot, then swaps them in.
pub fn reload_http_clients(clients: &HttpClients, app_config: &AppConfig) -> Result<(), TuliproxError> {
    reload_http_clients_with_sources(clients, app_config, None)
}

/// Rebuilds every HTTP client and the proxy snapshot against `sources_override` when given, then swaps them in.
pub fn reload_http_clients_with_sources(
    clients: &HttpClients,
    app_config: &AppConfig,
    sources_override: Option<&SourcesConfig>,
) -> Result<(), TuliproxError> {
    // One gate serializes reloads: build and publish never interleave with another reload.
    let _reload_guard = clients.reload_guard();
    // The configuration of one load builds the client sets, the assignments and the snapshot's record.
    let config = app_config.config.load_full();
    let built = build_http_clients_in(&config)?;
    let loaded_sources;
    let sources = if let Some(sources) = sources_override {
        sources
    } else {
        loaded_sources = app_config.sources.load_full();
        &loaded_sources
    };
    let assignments = ProxyAssignments::from_config(&config, sources, true)?;
    publish_http_clients(clients, app_config, &config, built, assignments);
    Ok(())
}

/// The clients of one playlist update, frozen at the current proxy snapshot and `sources`.
///
/// They are built anew and share no connections with the server. A connection is driven by the runtime
/// that opened it, and a stream must not depend on the low priority threads of an update.
pub fn pin_http_clients(
    clients: &HttpClients,
    app_config: &AppConfig,
    sources: &SourcesConfig,
) -> Result<HttpClients, TuliproxError> {
    let config = clients.proxy_manager.snapshot().config().cloned().unwrap_or_else(|| app_config.config.load_full());
    let assignments = ProxyAssignments::from_config(&config, sources, false)?;
    Ok(bundle(&config, assignments, build_http_clients_in(&config)?))
}

/// Rebuilds the proxy assignments after a sources reload, keeping the client sets.
///
/// A proxy whose assigned input or alias is gone is warned about and dropped; the
/// reload itself still applies.
pub fn reload_proxy_assignments(clients: &HttpClients, app_config: &AppConfig) -> Result<(), TuliproxError> {
    // The assignments belong to the configuration they were built from. A full reload that
    // publishes its own snapshot in between keeps its own assignments.
    let config = app_config.config.load_full();
    let sources = app_config.sources.load_full();
    let assignments = ProxyAssignments::from_config(&config, &sources, false)?;
    clients.proxy_manager.store_assignments_for_config(&config, &assignments);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{build_http_clients_in, publish_http_clients, snapshot_of};
    use crate::{
        model::{
            proxy_fingerprints, AppConfig, Config, ConfigInput, MediaToolCapabilities, NamedProxyConfig, ProxyConfig,
            ProxySelection, SourcesConfig,
        },
        utils::FileLockManager,
    };
    use arc_swap::{ArcSwap, ArcSwapOption};
    use shared::model::ConfigPaths;
    use std::sync::Arc;

    fn named(name: &str, port: u16, inputs: &[&str]) -> NamedProxyConfig {
        NamedProxyConfig {
            name: Arc::from(name),
            direct: false,
            proxy: Some(ProxyConfig { url: format!("http://127.0.0.1:{port}"), username: None, password: None }),
            providers: Vec::new(),
            inputs: inputs.iter().map(|input| Arc::from(*input)).collect(),
            aliases: Vec::new(),
        }
    }

    fn sources_with(inputs: &[&str]) -> SourcesConfig {
        SourcesConfig {
            inputs: inputs
                .iter()
                .map(|name| Arc::new(ConfigInput { name: Arc::from(*name), ..ConfigInput::default() }))
                .collect(),
            ..SourcesConfig::default()
        }
    }

    fn app_config_with(config: Config, sources: SourcesConfig) -> AppConfig {
        AppConfig {
            config: Arc::new(ArcSwap::from_pointee(config)),
            sources: Arc::new(ArcSwap::from_pointee(sources)),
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
        }
    }

    fn fingerprint_of(config: &Config, selection: &ProxySelection) -> Arc<str> {
        Arc::clone(&proxy_fingerprints(config)[selection])
    }

    #[test]
    fn reload_with_several_named_proxies_publishes_the_current_snapshot() {
        let app_config = app_config_with(
            Config {
                proxies: vec![named("vpn1", 18081, &["input_a"]), named("vpn2", 18082, &["input_b"])],
                ..Config::default()
            },
            sources_with(&["input_a", "input_b"]),
        );
        let clients = super::build_http_clients(&app_config).expect("build clients");
        super::reload_http_clients(&clients, &app_config).expect("reload clients");

        let stored = app_config.config.load_full();
        let snapshot = clients.proxy_manager.snapshot();
        assert!(snapshot.config().is_some_and(|current| Arc::ptr_eq(current, &stored)));
        assert_eq!(snapshot.clients_by_selection().len(), 4);
        for selection in [
            ProxySelection::Default,
            ProxySelection::Direct,
            ProxySelection::Named(Arc::from("vpn1")),
            ProxySelection::Named(Arc::from("vpn2")),
        ] {
            let route = snapshot.route(selection.clone()).expect("route of the current snapshot");
            assert_eq!(route.selection, selection);
            assert_eq!(route.fingerprint, fingerprint_of(&stored, &selection));
        }
    }

    #[test]
    fn clients_are_built_from_the_pinned_config_not_the_live_one() {
        let pinned = Arc::new(Config { proxies: vec![named("vpn", 18083, &["input_a"])], ..Config::default() });
        let live = Arc::new(Config {
            proxies: vec![named("vpn", 18084, &["input_a"]), named("live_only", 18085, &["input_b"])],
            ..Config::default()
        });
        let app_config = app_config_with((*live).clone(), sources_with(&["input_a", "input_b"]));
        app_config.config.store(Arc::clone(&live));

        let sources = sources_with(&["input_a"]);
        let built = build_http_clients_in(&pinned).expect("build from the pinned config");
        let assignments =
            crate::model::ProxyAssignments::from_config(&pinned, &sources, true).expect("pinned assignments");
        let snapshot = snapshot_of(&pinned, assignments, built.selection_clients);

        assert_eq!(snapshot.clients_by_selection().len(), 3);
        let selection = ProxySelection::Named(Arc::from("vpn"));
        let route = snapshot.route(selection.clone()).expect("pinned route");
        assert_eq!(route.fingerprint, fingerprint_of(&pinned, &selection));
        assert_ne!(route.fingerprint, fingerprint_of(&live, &selection));
        assert!(snapshot.clients(&ProxySelection::Named(Arc::from("live_only"))).is_err());
    }

    #[test]
    fn stale_publish_does_not_overwrite_the_newer_snapshot() {
        let old_config = Arc::new(Config { proxies: vec![named("vpn", 18086, &["input_a"])], ..Config::default() });
        let new_config = Arc::new(Config { proxies: vec![named("vpn", 18087, &["input_a"])], ..Config::default() });
        let sources = sources_with(&["input_a"]);
        let app_config = app_config_with((*new_config).clone(), sources.clone());
        app_config.config.store(Arc::clone(&new_config));
        let clients = super::build_http_clients(&app_config).expect("build clients from the new config");
        let default_before = clients.default.load_full();

        // The older reload finishes last: its build belongs to the old configuration.
        let built_old = build_http_clients_in(&old_config).expect("build from the old config");
        let assignments_old =
            crate::model::ProxyAssignments::from_config(&old_config, &sources, true).expect("old assignments");
        let published = publish_http_clients(&clients, &app_config, &old_config, built_old, assignments_old);
        assert!(!published);

        let snapshot = clients.proxy_manager.snapshot();
        assert!(snapshot.config().is_some_and(|current| Arc::ptr_eq(current, &new_config)));
        let selection = ProxySelection::Named(Arc::from("vpn"));
        let route = snapshot.route(selection.clone()).expect("new route");
        assert_eq!(route.fingerprint, fingerprint_of(&new_config, &selection));
        assert_ne!(route.fingerprint, fingerprint_of(&old_config, &selection));
        assert!(Arc::ptr_eq(&clients.default.load_full(), &default_before));

        // A publish of the current configuration still applies.
        let built_new = build_http_clients_in(&new_config).expect("build from the new config");
        let assignments_new =
            crate::model::ProxyAssignments::from_config(&new_config, &sources, true).expect("new assignments");
        let published = publish_http_clients(&clients, &app_config, &new_config, built_new, assignments_new);
        assert!(published);
        assert!(!Arc::ptr_eq(&clients.default.load_full(), &default_before));
    }
}
