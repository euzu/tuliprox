use crate::model::{ProxyManager, ProxyRoute, ProxySelection};
use arc_swap::ArcSwap;
use reqwest::Client;
use shared::error::TuliproxError;
use std::{
    borrow::Cow,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// Provider-facing HTTP client variants bound to one outgoing proxy selection.
#[derive(Debug, Clone)]
pub struct ProxyClientSet {
    pub default: Client,
    pub no_redirect: Client,
    pub public_no_redirect: Client,
    pub resource_public_no_redirect: Client,
}

impl ProxyClientSet {
    /// Builds a set of direct clients. Fails closed: an unbuildable client is an error, never
    /// an unconfigured client that would honour environment proxies.
    pub fn direct() -> Result<Self, TuliproxError> {
        let build = |policy| {
            Client::builder()
                .no_proxy()
                .redirect(policy)
                .build()
                .map_err(|err| TuliproxError::ConfigProxy(format!("Failed to create direct HTTP client: {err}")))
        };
        Ok(Self {
            default: build(reqwest::redirect::Policy::limited(10))?,
            no_redirect: build(reqwest::redirect::Policy::none())?,
            public_no_redirect: build(reqwest::redirect::Policy::none())?,
            resource_public_no_redirect: build(reqwest::redirect::Policy::none())?,
        })
    }
}

/// The outbound HTTP clients, each swapped in place when the proxy or network
/// configuration is reloaded. Proxy assignments and the client sets they select
/// live in the same [`ProxyManager`] snapshot, so both come from the same reload.
pub struct HttpClients {
    /// General purpose client, honours the configured proxy.
    pub default: ArcSwap<Client>,
    /// No-redirect client, honours the configured proxy.
    pub no_redirect: ArcSwap<Client>,
    /// No-redirect client for a stream target that must stay public: connects directly and
    /// refuses addresses local to this host.
    pub public_no_redirect: ArcSwap<Client>,
    /// No-redirect client for a resource hop that can be reached only from the local network.
    /// Connects directly.
    pub resource_no_redirect: ArcSwap<Client>,
    /// No-redirect client for a resource hop that can leave the local network: honours the configured
    /// proxy and refuses addresses local to this host.
    pub resource_public_no_redirect: ArcSwap<Client>,
    pub proxy_manager: Arc<ProxyManager>,
    reload_gate: Arc<Mutex<()>>,
}

impl HttpClients {
    pub fn new(
        default: Client,
        no_redirect: Client,
        public_no_redirect: Client,
        resource_no_redirect: Client,
        resource_public_no_redirect: Client,
        proxy_manager: Arc<ProxyManager>,
    ) -> Self {
        Self {
            default: ArcSwap::from_pointee(default),
            no_redirect: ArcSwap::from_pointee(no_redirect),
            public_no_redirect: ArcSwap::from_pointee(public_no_redirect),
            resource_no_redirect: ArcSwap::from_pointee(resource_no_redirect),
            resource_public_no_redirect: ArcSwap::from_pointee(resource_public_no_redirect),
            proxy_manager,
            reload_gate: Arc::new(Mutex::new(())),
        }
    }

    /// Gate that serializes client reloads, so two reloads never interleave build and publish.
    pub fn reload_guard(&self) -> MutexGuard<'_, ()> { self.reload_gate.lock().unwrap_or_else(PoisonError::into_inner) }

    /// A copy frozen at one proxy snapshot, so a long run keeps one consistent view of its routes
    /// and the clients they use while later reloads only affect new runs.
    ///
    /// The general clients come from that snapshot as well, so they cannot predate or postdate the
    /// routing they are used with. Only `resource_no_redirect` is copied live: it is a direct-only
    /// client that no route selects.
    pub fn pinned(&self) -> Result<Self, TuliproxError> {
        let snapshot = self.proxy_manager.snapshot();
        let default = snapshot.route(ProxySelection::Default)?.clients;
        Ok(Self {
            default: ArcSwap::new(Arc::new(default.default.clone())),
            no_redirect: ArcSwap::new(Arc::new(default.no_redirect.clone())),
            public_no_redirect: ArcSwap::new(Arc::new(default.public_no_redirect.clone())),
            resource_no_redirect: ArcSwap::new(self.resource_no_redirect.load_full()),
            resource_public_no_redirect: ArcSwap::new(Arc::new(default.resource_public_no_redirect.clone())),
            proxy_manager: Arc::new(ProxyManager::at(Arc::clone(&snapshot))),
            reload_gate: Arc::clone(&self.reload_gate),
        })
    }

    /// Unconfigured clients for contexts built without a server. Every client connects directly,
    /// and the default and direct selections resolve to them.
    pub fn unconfigured() -> Result<Self, TuliproxError> {
        let build = |policy| {
            Client::builder()
                .no_proxy()
                .redirect(policy)
                .build()
                .map_err(|err| TuliproxError::ConfigProxy(format!("Failed to create HTTP client: {err}")))
        };
        let default = build(reqwest::redirect::Policy::limited(10))?;
        let no_redirect = build(reqwest::redirect::Policy::none())?;
        let public_no_redirect = build(reqwest::redirect::Policy::none())?;
        let resource_no_redirect = build(reqwest::redirect::Policy::none())?;
        let resource_public_no_redirect = build(reqwest::redirect::Policy::none())?;
        let manager = Arc::new(ProxyManager::direct_only(ProxyClientSet {
            default: default.clone(),
            no_redirect: no_redirect.clone(),
            public_no_redirect: public_no_redirect.clone(),
            resource_public_no_redirect: resource_public_no_redirect.clone(),
        }));
        Ok(Self::new(
            default,
            no_redirect,
            public_no_redirect,
            resource_no_redirect,
            resource_public_no_redirect,
            manager,
        ))
    }
}

/// Client of `route` when a snapshot supplied one, else the caller's own client.
///
/// A context without a client bundle routes every request through the client it was given, so the
/// default route is the only one it can reach; this keeps that client beside the route decision.
pub fn client_for_route<'a>(route: Option<&ProxyRoute>, fallback: &'a Client) -> Cow<'a, Client> {
    route.map_or(Cow::Borrowed(fallback), |route| Cow::Owned(route.client().clone()))
}

#[cfg(test)]
mod tests {
    use super::{HttpClients, ProxyClientSet};
    use crate::model::{ProxyAssignments, ProxyManager, ProxySelection, ProxySnapshot};
    use reqwest::Client;
    use std::{collections::HashMap, sync::Arc};

    fn clients_with(sets: Vec<(ProxySelection, ProxyClientSet)>) -> HttpClients {
        let map: HashMap<ProxySelection, Arc<ProxyClientSet>> =
            sets.into_iter().map(|(selection, set)| (selection, Arc::new(set))).collect();
        let manager = Arc::new(ProxyManager::new(ProxySnapshot::new(ProxyAssignments::default(), map)));
        HttpClients::new(Client::new(), Client::new(), Client::new(), Client::new(), Client::new(), manager)
    }

    #[test]
    fn route_resolves_default_direct_named_and_errors_on_unknown() {
        let clients = clients_with(vec![
            (ProxySelection::Default, ProxyClientSet::direct().expect("default set")),
            (ProxySelection::Direct, ProxyClientSet::direct().expect("direct set")),
            (ProxySelection::Named(Arc::from("proxy_a")), ProxyClientSet::direct().expect("named set")),
        ]);

        assert!(clients.proxy_manager.snapshot().route(ProxySelection::Default).is_ok());
        assert!(clients.proxy_manager.snapshot().route(ProxySelection::Direct).is_ok());
        assert!(clients.proxy_manager.snapshot().route(ProxySelection::Named(Arc::from("proxy_a"))).is_ok());
        let err = clients
            .proxy_manager
            .snapshot()
            .route(ProxySelection::Named(Arc::from("missing")))
            .expect_err("unknown proxy name must fail");
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn client_for_route_uses_the_callers_client_without_a_snapshot() {
        let default = Client::new();
        assert!(matches!(super::client_for_route(None, &default), std::borrow::Cow::Borrowed(_)));

        let clients = clients_with(vec![(ProxySelection::Default, ProxyClientSet::direct().expect("default set"))]);
        let route = clients.proxy_manager.snapshot().route(ProxySelection::Default).expect("route");
        assert!(matches!(super::client_for_route(Some(&route), &default), std::borrow::Cow::Owned(_)));
    }

    #[tokio::test]
    async fn unconfigured_no_redirect_clients_do_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0_u8; 512];
                    let _ = socket.read(&mut buf).await;
                    let req = String::from_utf8_lossy(&buf);
                    let resp = if req.contains("GET /redirect ") {
                        "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    };
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let clients = HttpClients::unconfigured().expect("unconfigured clients");
        let url = format!("http://{addr}/redirect");
        assert_eq!(clients.default.load().get(&url).send().await.expect("default").status().as_u16(), 200);
        for client in [
            clients.no_redirect.load_full(),
            clients.public_no_redirect.load_full(),
            clients.resource_no_redirect.load_full(),
            clients.resource_public_no_redirect.load_full(),
        ] {
            assert_eq!(client.get(&url).send().await.expect("no_redirect").status().as_u16(), 302);
        }
        let direct_set = clients.proxy_manager.snapshot().route(ProxySelection::Direct).expect("direct set").clients;
        assert_eq!(direct_set.no_redirect.get(&url).send().await.expect("set no_redirect").status().as_u16(), 302);
        assert_eq!(
            direct_set.public_no_redirect.get(&url).send().await.expect("set public_no_redirect").status().as_u16(),
            302
        );
        assert_eq!(
            direct_set
                .resource_public_no_redirect
                .get(&url)
                .send()
                .await
                .expect("set resource_public")
                .status()
                .as_u16(),
            302
        );

        handle.abort();
    }
}
