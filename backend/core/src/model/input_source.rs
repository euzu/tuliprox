use crate::model::{ConfigInput, ConfigProvider, ProxyManager, ProxyRoute, ProxySelection, ProxySnapshot};
use shared::{error::TuliproxError, model::InputFetchMethod};
use std::{collections::HashMap, sync::Arc};

/// How the request of an [`InputSource`] leaves this host.
#[derive(Clone, Debug, Default)]
pub enum InputRoute {
    /// A context without a client bundle: the default route, with the client the caller supplies.
    #[default]
    Unrouted,
    /// A selection whose client the caller supplies, as a runtime that holds only the selection has.
    Selection(ProxySelection),
    /// Selection, client set and proxy identity, all from one proxy snapshot.
    Pinned(Arc<ProxyRoute>),
}

impl InputRoute {
    #[must_use]
    pub fn selection(&self) -> &ProxySelection {
        match self {
            Self::Unrouted => crate::model::selection_of(None),
            Self::Selection(selection) => selection,
            Self::Pinned(route) => &route.selection,
        }
    }

    #[must_use]
    pub fn pinned(&self) -> Option<&ProxyRoute> {
        match self {
            Self::Pinned(route) => Some(route),
            Self::Unrouted | Self::Selection(_) => None,
        }
    }
}

/// Represents an input source for fetching content.
///
/// When created from a `ConfigInput` that uses the `provider://` scheme,
/// the provider context is preserved to enable URL failover on errors.
#[derive(Clone, Debug)]
pub struct InputSource {
    pub name: Arc<str>,
    pub url: String,
    /// The provider associated with this input, if the URL uses `provider://` scheme.
    /// This enables failover to alternative URLs when the current URL fails.
    pub provider: Option<Arc<ConfigProvider>>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub method: InputFetchMethod,
    pub headers: HashMap<String, String>,
    /// Route of the account this source stands for. Pinned by the snapshot that built this source,
    /// so selection, client set and proxy identity cannot come from different reloads.
    pub route: InputRoute,
}

impl InputSource {
    /// Creates a new `InputSource` with a different URL while preserving provider context.
    ///
    /// The provider is preserved so that failover can occur even when the URL
    /// is derived from the original (e.g., adding query parameters, changing paths).
    pub fn with_url(&self, url: String) -> Self {
        Self {
            name: self.name.clone(),
            url,
            provider: self.provider.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            method: self.method,
            headers: self.headers.clone(),
            route: self.route.clone(),
        }
    }

    /// Binds a route that was resolved for this source's account; `None` leaves it unrouted.
    #[must_use]
    pub fn with_route(mut self, route: Option<&ProxyRoute>) -> Self {
        self.route = route.map_or(InputRoute::Unrouted, |route| InputRoute::Pinned(Arc::new(route.clone())));
        self
    }

    /// Binds a selection whose client the caller supplies, as a runtime holding only the selection does.
    #[must_use]
    pub fn with_selection(mut self, selection: ProxySelection) -> Self {
        self.route = InputRoute::Selection(selection);
        self
    }

    /// The outgoing proxy selection of this source.
    #[must_use]
    pub fn proxy_selection(&self) -> &ProxySelection { self.route.selection() }

    /// The pinned route of this source, when it was built from a proxy snapshot.
    #[must_use]
    pub fn proxy_route(&self) -> Option<&ProxyRoute> { self.route.pinned() }

    /// Returns the provider for this input source, if available.
    ///
    /// This can be used to pass to `send_with_retry_and_provider` for failover support.
    #[inline]
    pub fn get_provider(&self) -> Option<&Arc<ConfigProvider>> { self.provider.as_ref() }

    /// Creates an `InputSource` for the account this `ConfigInput` stands for.
    ///
    /// Without a proxy manager the default route is the only one this context can use.
    pub fn for_input(input: &ConfigInput, proxies: Option<&ProxyManager>) -> Result<Self, TuliproxError> {
        Self::for_input_in(input, proxies.map(ProxyManager::snapshot).as_deref())
    }

    /// Like [`Self::for_input`], routed by `snapshot`. A caller that also needs the client for the
    /// route takes it from the same snapshot, so both belong to one reload. An input that is not
    /// part of the snapshot has no route and is refused.
    pub fn for_input_in(input: &ConfigInput, snapshot: Option<&ProxySnapshot>) -> Result<Self, TuliproxError> {
        let provider = input.get_resolve_provider(&input.url);
        let route = snapshot
            .map(|snapshot| snapshot.route_for_account(input, None))
            .transpose()?
            .map_or(InputRoute::Unrouted, |route| InputRoute::Pinned(Arc::new(route)));
        Ok(Self {
            name: input.name.clone(),
            url: input.url.clone(),
            provider,
            username: input.username.clone(),
            password: input.password.clone(),
            method: input.method,
            headers: input.headers.clone(),
            route,
        })
    }

    /// Creates an `InputSource` from a `ConfigInput` and a concrete request URL.
    ///
    /// If `request_url` uses the `provider://` scheme, the provider is resolved
    /// specifically for that URL from `input.get_resolve_provider(&request_url)`.
    /// If the profile is unknown, `provider` will be `None` (it never borrows an unrelated
    /// playlist profile).
    /// Plain HTTP URLs keep the provider context from the input if present.
    pub fn for_request_url(
        input: &ConfigInput,
        request_url: String,
        proxies: Option<&ProxyManager>,
    ) -> Result<Self, TuliproxError> {
        Self::for_request_url_for_account(input, request_url, proxies, None)
    }

    /// Creates an `InputSource` from a `ConfigInput`, a concrete request URL, and the serving account name.
    pub fn for_request_url_for_account(
        input: &ConfigInput,
        request_url: String,
        proxies: Option<&ProxyManager>,
        account_name: Option<&str>,
    ) -> Result<Self, TuliproxError> {
        Self::for_request_url_for_account_in(
            input,
            request_url,
            proxies.map(ProxyManager::snapshot).as_deref(),
            account_name,
        )
    }

    /// Like [`Self::for_request_url`], routed by `snapshot`.
    pub fn for_request_url_in(
        input: &ConfigInput,
        request_url: String,
        snapshot: Option<&ProxySnapshot>,
    ) -> Result<Self, TuliproxError> {
        Self::for_request_url_for_account_in(input, request_url, snapshot, None)
    }

    /// Like [`Self::for_request_url_for_account`], routed by `snapshot`.
    ///
    /// The route is the one of the account that serves `request_url`, so a URL that selects a
    /// provider is routed by that provider, and a request for an input or account that is not part
    /// of the snapshot is refused.
    pub fn for_request_url_for_account_in(
        input: &ConfigInput,
        request_url: String,
        snapshot: Option<&ProxySnapshot>,
        account_name: Option<&str>,
    ) -> Result<Self, TuliproxError> {
        let mut source = Self::for_input_in(input, snapshot)?;
        source.url = request_url;
        if source.url.starts_with(shared::utils::PROVIDER_SCHEME_PREFIX) {
            source.provider = input.get_resolve_provider(&source.url);
        }
        if let Some(snapshot) = snapshot {
            let route = snapshot.route_for_account_url(input, account_name, &source.url)?;
            source.route = InputRoute::Pinned(Arc::new(route));
        }
        Ok(source)
    }
}

#[cfg(test)]
mod tests {
    use super::InputSource;
    use crate::model::{
        proxy_fingerprints, Config, ConfigInput, ProxyAssignments, ProxyClientSet, ProxySelection, ProxySnapshot,
        SourcesConfig,
    };
    use std::{collections::HashMap, sync::Arc};

    fn snapshot_with_input(input_name: &str) -> ProxySnapshot {
        let sources = SourcesConfig {
            inputs: vec![Arc::new(ConfigInput { name: input_name.into(), ..ConfigInput::default() })],
            ..SourcesConfig::default()
        };
        let config = Config::default();
        let assignments = ProxyAssignments::from_config(&config, &sources, true).expect("assignments");
        let mut clients = HashMap::new();
        for selection in [ProxySelection::Default, ProxySelection::Direct] {
            clients.insert(selection, Arc::new(ProxyClientSet::direct().expect("client set")));
        }
        ProxySnapshot::new(assignments, clients).with_fingerprints(proxy_fingerprints(&config))
    }

    #[test]
    fn preview_input_gets_a_source_with_the_global_route() {
        let snapshot = snapshot_with_input("input_a");
        let preview = ConfigInput {
            name: "m3u_req".into(),
            url: "http://preview.example/playlist.m3u".to_string(),
            origin: crate::model::InputOrigin::Request,
            ..ConfigInput::default()
        };

        let source = InputSource::for_input_in(&preview, Some(&snapshot)).expect("a preview has a route");
        assert_eq!(source.proxy_selection(), &ProxySelection::Default);
        assert!(source.proxy_route().is_some());
    }
}
