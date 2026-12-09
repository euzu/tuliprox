use crate::{
    model::{
        proxy_fingerprints, AppConfig, Config, HttpClients, ProxyAssignments, ProxyClientSet, ProxyManager,
        ProxySelection, ProxySnapshot, SourcesConfig,
    },
    utils::request::{
        create_client, create_client_for_selection, create_client_with_redirect,
        create_client_with_redirect_for_selection, PublicIpResolver, ResourceDestinationResolver,
    },
};
use log::error;
use reqwest::Client;
use shared::error::TuliproxError;
use std::{collections::HashMap, sync::Arc, time::Duration};

/// Creates the default HTTP client.
///
/// Fails if proxy configuration is present but the client cannot be built.
pub fn create_http_client(app_config: &AppConfig) -> Result<Client, TuliproxError> {
    let builder = create_client(app_config).http1_only();
    let config = app_config.config.load();
    build_http_client_with_fallback(
        builder,
        &config,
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
    create_no_redirect_client(app_config, None)
}

/// Creates the no-redirect client used for a resource hop that can be reached only from the local
/// network.
///
/// It connects directly, because a configured proxy has no route to such a destination, and its DNS
/// layer refuses addresses local to this host, so a destination cannot resolve to a local address
/// while the connection is built. Private network destinations stay allowed, because self-hosted
/// media servers are the reason this route exists.
pub fn create_resource_http_client_no_redirect(app_config: &AppConfig) -> Result<Client, TuliproxError> {
    let config = app_config.config.load();
    let mut builder = create_client_with_redirect(app_config, reqwest::redirect::Policy::none())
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
    create_no_redirect_client(app_config, Some(Arc::new(ResourceDestinationResolver::allowing_proxy_hosts(app_config))))
}

fn create_no_redirect_client(
    app_config: &AppConfig,
    resolver: Option<Arc<dyn reqwest::dns::Resolve>>,
) -> Result<Client, TuliproxError> {
    let mut builder = create_client_with_redirect(app_config, reqwest::redirect::Policy::none()).http1_only();
    if let Some(resolver) = resolver.clone() {
        builder = builder.dns_resolver(resolver);
    }
    let config = app_config.config.load();
    build_http_client_with_fallback(
        builder,
        &config,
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
    let config = app_config.config.load();
    if config.proxy.is_some() {
        drop(config);
        return create_no_redirect_client(
            app_config,
            Some(Arc::new(ResourceDestinationResolver::public_allowing_proxy_hosts(app_config))),
        );
    }
    let mut builder = create_client_with_redirect(app_config, reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(PublicIpResolver)
        .http1_only();
    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }
    builder.build().map_err(|err| TuliproxError::Config(format!("Failed to create public-only HTTP client: {err}")))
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
    let config = app_config.config.load();
    let mut builder = create_client_with_redirect(app_config, reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .http1_only();
    if config.connect_timeout_secs > 0 {
        builder = builder.connect_timeout(Duration::from_secs(u64::from(config.connect_timeout_secs)));
    }
    builder.build().map_err(|err| TuliproxError::Config(format!("Failed to create plugin HTTP client: {err}")))
}

fn build_http_client_with_fallback(
    mut builder: reqwest::ClientBuilder,
    config: &Arc<Config>,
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

fn create_selection_http_clients(
    app_config: &AppConfig,
    selection: &ProxySelection,
) -> Result<ProxyClientSet, TuliproxError> {
    // The resolvers exempt only the proxy this selection connects through.
    let public_resolver: Arc<dyn reqwest::dns::Resolve> =
        Arc::new(ResourceDestinationResolver::for_selection(app_config, selection, true));
    let resource_resolver: Arc<dyn reqwest::dns::Resolve> =
        Arc::new(ResourceDestinationResolver::for_selection(app_config, selection, false));
    let connect_timeout_secs = app_config.config.load().connect_timeout_secs;
    let default_builder = create_client_for_selection(app_config, selection)?.http1_only();
    let default = build_client_with_timeout(
        default_builder,
        connect_timeout_secs,
        "Failed to build HTTP client for proxy selection",
    )?;
    let no_redirect_builder =
        create_client_with_redirect_for_selection(app_config, selection, reqwest::redirect::Policy::none())?
            .http1_only();
    let no_redirect = build_client_with_timeout(
        no_redirect_builder,
        connect_timeout_secs,
        "Failed to build no-redirect HTTP client for proxy selection",
    )?;
    let public_no_redirect_builder = match selection {
        ProxySelection::Direct => {
            create_client_with_redirect_for_selection(app_config, selection, reqwest::redirect::Policy::none())?
                .dns_resolver(PublicIpResolver)
        }
        ProxySelection::Default if app_config.config.load().proxy.is_none() => {
            create_client_with_redirect_for_selection(app_config, selection, reqwest::redirect::Policy::none())?
                .no_proxy()
                .dns_resolver(PublicIpResolver)
        }
        ProxySelection::Default | ProxySelection::Named(_) => {
            create_client_with_redirect_for_selection(app_config, selection, reqwest::redirect::Policy::none())?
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
        create_client_with_redirect_for_selection(app_config, selection, reqwest::redirect::Policy::none())?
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
fn build_selection_clients(
    app_config: &AppConfig,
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
    map.insert(ProxySelection::Direct, Arc::new(create_selection_http_clients(app_config, &ProxySelection::Direct)?));
    let named: Vec<Arc<str>> = {
        let config = app_config.config.load();
        config.proxies.iter().filter(|proxy| !proxy.direct).map(|proxy| Arc::clone(&proxy.name)).collect()
    };
    for name in named {
        let selection = ProxySelection::Named(Arc::clone(&name));
        let set = create_selection_http_clients(app_config, &selection)?;
        map.insert(selection, Arc::new(set));
    }
    Ok(map)
}

/// Assignments of the current configuration, checked against the loaded sources (or `sources_override`).
fn build_assignments(
    app_config: &AppConfig,
    sources_override: Option<&SourcesConfig>,
    strict: bool,
) -> Result<ProxyAssignments, TuliproxError> {
    let config = app_config.config.load();
    let loaded_sources;
    let sources = if let Some(sources) = sources_override {
        sources
    } else {
        loaded_sources = app_config.sources.load();
        loaded_sources.as_ref()
    };
    ProxyAssignments::from_config(&config, sources, strict)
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

/// Builds the full `HttpClients` bundle, including the proxy assignments and their client sets.
pub fn build_http_clients(app_config: &AppConfig) -> Result<HttpClients, TuliproxError> {
    // The configuration of one load builds the client sets, the assignments and the snapshot's record.
    let config = app_config.config.load_full();
    let default = create_http_client(app_config)?;
    let no_redirect = create_http_client_no_redirect(app_config)?;
    let public_no_redirect = create_public_http_client_no_redirect(app_config)?;
    let resource_no_redirect = create_resource_http_client_no_redirect(app_config)?;
    let resource_public_no_redirect = create_resource_public_http_client_no_redirect(app_config)?;
    let selection_clients =
        build_selection_clients(app_config, &default, &no_redirect, &public_no_redirect, &resource_public_no_redirect)?;
    let sources = app_config.sources.load_full();
    let assignments = ProxyAssignments::from_config(&config, &sources, true)?;
    let manager = Arc::new(ProxyManager::new(snapshot_of(&config, assignments, selection_clients)));
    Ok(HttpClients::new(
        default,
        no_redirect,
        public_no_redirect,
        resource_no_redirect,
        resource_public_no_redirect,
        manager,
    ))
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
    // The configuration of one load builds the client sets, the assignments and the snapshot's record.
    let config = app_config.config.load_full();
    let default = create_http_client(app_config)?;
    let no_redirect = create_http_client_no_redirect(app_config)?;
    let public_no_redirect = create_public_http_client_no_redirect(app_config)?;
    let resource_no_redirect = create_resource_http_client_no_redirect(app_config)?;
    let resource_public_no_redirect = create_resource_public_http_client_no_redirect(app_config)?;
    let selection_clients =
        build_selection_clients(app_config, &default, &no_redirect, &public_no_redirect, &resource_public_no_redirect)?;
    let loaded_sources;
    let sources = if let Some(sources) = sources_override {
        sources
    } else {
        loaded_sources = app_config.sources.load();
        loaded_sources.as_ref()
    };
    let assignments = ProxyAssignments::from_config(&config, sources, true)?;
    clients.default.store(Arc::new(default));
    clients.no_redirect.store(Arc::new(no_redirect));
    clients.public_no_redirect.store(Arc::new(public_no_redirect));
    clients.resource_no_redirect.store(Arc::new(resource_no_redirect));
    clients.resource_public_no_redirect.store(Arc::new(resource_public_no_redirect));
    clients.proxy_manager.store(snapshot_of(&config, assignments, selection_clients));
    Ok(())
}

/// Clients for one long run: frozen at the current snapshot, with the assignments built for the
/// `sources` the run is pinned to. Later reloads reach only runs that start after them.
///
/// The assignments come from the configuration the pinned client sets were built from, never from a
/// configuration that a concurrent reload published after them.
pub fn pin_http_clients(
    clients: &HttpClients,
    app_config: &AppConfig,
    sources: &SourcesConfig,
) -> Result<HttpClients, TuliproxError> {
    let pinned = clients.pinned()?;
    let snapshot = pinned.proxy_manager.snapshot();
    let config = snapshot.config().cloned().unwrap_or_else(|| app_config.config.load_full());
    let assignments = ProxyAssignments::from_config(&config, sources, false)?;
    pinned.proxy_manager.store_assignments(&assignments);
    Ok(pinned)
}

/// Rebuilds the proxy assignments after a sources reload, keeping the client sets.
///
/// A proxy whose assigned input or alias is gone is warned about and dropped; the
/// reload itself still applies.
pub fn reload_proxy_assignments(clients: &HttpClients, app_config: &AppConfig) -> Result<(), TuliproxError> {
    let assignments = build_assignments(app_config, None, false)?;
    clients.proxy_manager.store_assignments(&assignments);
    Ok(())
}
