//! Outgoing proxy assignments and the client sets that serve them.
//!
//! One snapshot carries both, so a request can never route by an assignment and
//! connect through a client set that came from another reload.

use crate::model::{Config, ProxyClientSet, ProxySelection, ResolvedProxy, SourcesConfig};
use arc_swap::ArcSwap;
use log::warn;
use reqwest::Client;
use shared::error::TuliproxError;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Which proxy serves a provider, an input or an alias.
#[derive(Debug, Clone, Default)]
pub struct ProxyAssignments {
    /// Input and alias names. An alias inherits the input assignment when it has none.
    members: HashMap<Arc<str>, ProxySelection>,
    providers: HashMap<Arc<str>, ProxySelection>,
    /// Root accounts of batch inputs. A promoted alias serves that account only, so its selection
    /// never becomes the fallback of the aliases that stay.
    promoted: HashMap<Arc<str>, ProxySelection>,
    /// Input and alias names these assignments were built for. `None` for a context without
    /// proxy configuration, where every name is accepted.
    known: Option<HashSet<Arc<str>>>,
}

impl ProxyAssignments {
    /// Builds the assignment maps from `proxies:` and checks them against the loaded sources.
    ///
    /// A name that does not exist is an error while a configuration is loaded and only a
    /// warning while sources are reloaded, where the stale assignment is dropped.
    pub fn from_config(config: &Config, sources: &SourcesConfig, strict: bool) -> Result<Self, TuliproxError> {
        let mut seen_proxy_names: HashSet<&str> = HashSet::with_capacity(config.proxies.len());
        for proxy in &config.proxies {
            if !seen_proxy_names.insert(proxy.name.as_ref()) {
                return Err(TuliproxError::ConfigProxy(format!("Duplicate proxy name '{}'", proxy.name)));
            }
        }

        let input_names: HashSet<&str> = sources.inputs.iter().map(|input| input.name.as_ref()).collect();
        let mut alias_names: HashSet<&str> = HashSet::new();
        for input in &sources.inputs {
            for alias in input.aliases.iter().flatten() {
                let alias_name = alias.name.trim();
                if alias_name.is_empty() {
                    return Err(TuliproxError::ConfigProxy(format!(
                        "Input '{}' has an alias without a name",
                        input.name
                    )));
                }
                if !alias_names.insert(alias.name.as_ref()) || input_names.contains(alias.name.as_ref()) {
                    return Err(TuliproxError::ConfigProxy(format!("Duplicate alias name '{}'", alias.name)));
                }
            }
            if let Some(promoted) = input.batch_promoted_alias.as_ref() {
                if !alias_names.insert(promoted.as_ref()) || input_names.contains(promoted.as_ref()) {
                    return Err(TuliproxError::ConfigProxy(format!("Duplicate alias name '{promoted}'")));
                }
            }
        }
        let provider_names: HashSet<&str> = sources.provider.iter().map(|provider| provider.name.as_ref()).collect();

        let mut input_assignments: HashMap<Arc<str>, ProxySelection> = HashMap::new();
        let mut alias_assignments: HashMap<Arc<str>, ProxySelection> = HashMap::new();
        let mut provider_assignments: HashMap<Arc<str>, ProxySelection> = HashMap::new();
        let mut input_owners: HashMap<Arc<str>, Arc<str>> = HashMap::new();
        let mut alias_owners: HashMap<Arc<str>, Arc<str>> = HashMap::new();
        let mut provider_owners: HashMap<Arc<str>, Arc<str>> = HashMap::new();

        for proxy in &config.proxies {
            let selection = proxy.selection();
            for name in &proxy.providers {
                if validate_assignment(
                    "provider",
                    name,
                    proxy.name.as_ref(),
                    &provider_names,
                    strict,
                    &mut provider_owners,
                )? {
                    provider_assignments.insert(Arc::clone(name), selection.clone());
                }
            }
            for name in &proxy.inputs {
                if validate_assignment("input", name, proxy.name.as_ref(), &input_names, strict, &mut input_owners)? {
                    input_assignments.insert(Arc::clone(name), selection.clone());
                }
            }
            for name in &proxy.aliases {
                if validate_assignment("alias", name, proxy.name.as_ref(), &alias_names, strict, &mut alias_owners)? {
                    alias_assignments.insert(Arc::clone(name), selection.clone());
                }
            }
        }

        let mut members = HashMap::with_capacity(input_names.len() + alias_names.len());
        let mut promoted = HashMap::new();
        for input in &sources.inputs {
            let inherited = input_assignments.get(&input.name).cloned();
            if let Some(selection) = inherited.as_ref() {
                members.insert(Arc::clone(&input.name), selection.clone());
            }
            // A promoted batch alias is the root account now, so its assignment takes the level
            // the alias had over the assignment of the input. It serves that account only.
            if let Some(promoted_name) = input.batch_promoted_alias.as_ref() {
                if let Some(selection) = alias_assignments.get(promoted_name.as_ref()) {
                    members.insert(Arc::clone(promoted_name), selection.clone());
                    promoted.insert(Arc::clone(&input.name), selection.clone());
                }
            }
            for alias in input.aliases.iter().flatten() {
                if let Some(selection) = alias_assignments.get(&alias.name).or(inherited.as_ref()) {
                    members.insert(Arc::clone(&alias.name), selection.clone());
                }
            }
        }

        let known = sources
            .inputs
            .iter()
            .flat_map(|input| {
                std::iter::once(Arc::clone(&input.name))
                    .chain(input.aliases.iter().flatten().map(|alias| Arc::clone(&alias.name)))
                    .chain(input.batch_promoted_alias.iter().cloned())
            })
            .collect();

        Ok(Self { members, providers: provider_assignments, promoted, known: Some(known) })
    }

    /// Whether `name` is an input or alias of the sources these assignments were built for.
    ///
    /// An input that is not known here was removed by a reload or is not applied yet; it has no
    /// route, and resolving it as unassigned would send it over the default route.
    #[must_use]
    pub fn knows(&self, name: &str) -> bool { self.known.as_ref().is_none_or(|known| known.contains(name)) }

    /// Most specific level that is set wins: alias, input, provider, then the global `proxy:`.
    #[must_use]
    pub fn resolve(&self, input_name: &str, alias_name: Option<&str>, provider_name: Option<&str>) -> ProxySelection {
        // A promoted alias serves the root account of its batch, so its selection applies there
        // and nowhere else. A caller that names the root with the input's own name means the
        // input row, not an alias of it.
        if alias_name.is_none_or(|name| name == input_name) {
            if let Some(selection) = self.promoted.get(input_name) {
                return selection.clone();
            }
        }
        if let Some(alias) = alias_name {
            if let Some(selection) = self.members.get(alias) {
                return selection.clone();
            }
        }
        if let Some(selection) = self.members.get(input_name) {
            return selection.clone();
        }
        if let Some(provider) = provider_name {
            if let Some(selection) = self.providers.get(provider) {
                return selection.clone();
            }
        }
        ProxySelection::Default
    }

    #[must_use]
    pub fn is_empty(&self) -> bool { self.members.is_empty() && self.providers.is_empty() && self.promoted.is_empty() }
}

fn validate_assignment(
    kind: &str,
    name: &Arc<str>,
    proxy_name: &str,
    known: &HashSet<&str>,
    strict: bool,
    owners: &mut HashMap<Arc<str>, Arc<str>>,
) -> Result<bool, TuliproxError> {
    if name.is_empty() || !known.contains(name.as_ref()) {
        if strict {
            return Err(TuliproxError::ConfigProxy(format!("proxy '{proxy_name}' assigns unknown {kind} '{name}'")));
        }
        warn!("proxy '{proxy_name}' assigns unknown {kind} '{name}'; the assignment is ignored");
        return Ok(false);
    }
    if let Some(owner) = owners.get(name) {
        if owner.as_ref() != proxy_name {
            return Err(TuliproxError::ConfigProxy(format!(
                "{kind} '{name}' is assigned to proxy '{owner}' and proxy '{proxy_name}'"
            )));
        }
        return Ok(true);
    }
    owners.insert(Arc::clone(name), Arc::from(proxy_name));
    Ok(true)
}

/// The route one request takes: the selection, its client set and the identity of the proxy
/// definition behind it, all read from the same snapshot.
#[derive(Debug, Clone)]
pub struct ProxyRoute {
    pub selection: ProxySelection,
    pub clients: Arc<ProxyClientSet>,
    /// Non-reversible identity of the proxy definition (url and credentials). It changes when the
    /// definition does, so a cache keyed by it never pairs a client with another definition.
    pub fingerprint: Arc<str>,
    /// The configuration the route's clients were built from. A request that needs a client of its
    /// own (an HTTPS attempt with DNS overrides) rebuilds it from here, never from a later reload.
    pub config: Option<Arc<Config>>,
}

impl ProxyRoute {
    #[must_use]
    pub fn client(&self) -> &Client { &self.clients.default }
}

/// Assignments, client sets and proxy identities as they were built by one configuration reload.
#[derive(Debug, Default)]
pub struct ProxySnapshot {
    assignments: ProxyAssignments,
    clients: HashMap<ProxySelection, Arc<ProxyClientSet>>,
    fingerprints: HashMap<ProxySelection, Arc<str>>,
    /// The configuration the client sets were built from. A run pinned to this snapshot rebuilds
    /// its assignments from it, never from a configuration published after the clients.
    config: Option<Arc<Config>>,
}

impl ProxySnapshot {
    #[must_use]
    pub fn new(assignments: ProxyAssignments, clients: HashMap<ProxySelection, Arc<ProxyClientSet>>) -> Self {
        Self { assignments, clients, fingerprints: HashMap::new(), config: None }
    }

    /// Records the configuration this snapshot's client sets and fingerprints belong to.
    #[must_use]
    pub fn with_config(mut self, config: Arc<Config>) -> Self {
        self.config = Some(config);
        self
    }

    /// The configuration the client sets were built from, when the snapshot carries it.
    #[must_use]
    pub fn config(&self) -> Option<&Arc<Config>> { self.config.as_ref() }

    /// Adds the identity of each proxy definition this snapshot's client sets were built from.
    #[must_use]
    pub fn with_fingerprints(mut self, fingerprints: HashMap<ProxySelection, Arc<str>>) -> Self {
        self.fingerprints = fingerprints;
        self
    }

    /// Keeps the client sets of this snapshot and applies freshly built assignments.
    #[must_use]
    pub fn with_assignments(&self, assignments: ProxyAssignments) -> Self {
        Self {
            assignments,
            clients: self.clients.clone(),
            fingerprints: self.fingerprints.clone(),
            config: self.config.clone(),
        }
    }

    #[must_use]
    pub const fn assignments(&self) -> &ProxyAssignments { &self.assignments }

    /// The client sets of this snapshot, one per selection it serves.
    #[must_use]
    pub const fn clients_by_selection(&self) -> &HashMap<ProxySelection, Arc<ProxyClientSet>> { &self.clients }

    /// Keeps the assignments and proxy identities and replaces the client sets.
    #[must_use]
    pub fn with_clients(&self, clients: HashMap<ProxySelection, Arc<ProxyClientSet>>) -> Self {
        Self {
            assignments: self.assignments.clone(),
            clients,
            fingerprints: self.fingerprints.clone(),
            config: self.config.clone(),
        }
    }

    /// Most specific level that is set wins: alias, input, provider, then the global `proxy:`.
    #[must_use]
    pub fn resolve(&self, input_name: &str, alias_name: Option<&str>, provider_name: Option<&str>) -> ProxySelection {
        self.assignments.resolve(input_name, alias_name, provider_name)
    }

    /// Route for the account that serves `input`, using the provider of its url.
    #[must_use]
    pub fn resolve_input(&self, input: &crate::model::ConfigInput) -> ProxySelection {
        self.resolve_for_url(input, &input.url)
    }

    /// Route for `input` with a specific request URL (used when the URL selects a provider).
    #[must_use]
    pub fn resolve_for_url(&self, input: &crate::model::ConfigInput, url: &str) -> ProxySelection {
        let provider = input.get_resolve_provider(url);
        self.resolve(&input.name, None, provider.as_ref().map(|p| p.name.as_ref()))
    }

    /// Route for one account of `input`; `account_name` is the root or an alias.
    #[must_use]
    pub fn resolve_account(&self, input: &crate::model::ConfigInput, account_name: Option<&str>) -> ProxySelection {
        let url = account_name
            .and_then(|name| input.alias_by_name(name))
            .map_or(input.url.as_str(), |alias| alias.url.as_str());
        let provider = input.get_resolve_provider(url);
        self.resolve(&input.name, account_name, provider.as_ref().map(|p| p.name.as_ref()))
    }

    /// Route for one account of `input`, preferring the provider selected by `request_url`.
    #[must_use]
    pub fn resolve_account_for_url(
        &self,
        input: &crate::model::ConfigInput,
        account_name: Option<&str>,
        request_url: &str,
    ) -> ProxySelection {
        if let Some(provider) = input.get_resolve_provider(request_url) {
            return self.resolve(&input.name, account_name, Some(provider.name.as_ref()));
        }
        self.resolve_account(input, account_name)
    }

    /// Client set for `selection`; a selection without one is an error, never a fallback.
    pub fn clients(&self, selection: &ProxySelection) -> Result<Arc<ProxyClientSet>, TuliproxError> {
        self.clients.get(selection).map(Arc::clone).ok_or_else(|| missing_client_set(selection))
    }

    /// Client set and proxy identity of `selection`.
    pub fn route(&self, selection: ProxySelection) -> Result<ProxyRoute, TuliproxError> {
        let clients = self.clients(&selection)?;
        let fingerprint = self.fingerprints.get(&selection).map_or_else(
            || match &selection {
                ProxySelection::Default => Arc::from("default"),
                ProxySelection::Direct => Arc::from("direct"),
                ProxySelection::Named(name) => Arc::from(format!("named:{name}")),
            },
            Arc::clone,
        );
        Ok(ProxyRoute { selection, clients, fingerprint, config: self.config.clone() })
    }

    /// Route for one account of `input`. An input that is not part of this snapshot is refused
    /// instead of being treated as unassigned. A synthetic input is not part of the sources by
    /// design, so it takes the global route.
    pub fn route_for_account(
        &self,
        input: &crate::model::ConfigInput,
        account_name: Option<&str>,
    ) -> Result<ProxyRoute, TuliproxError> {
        if input.origin.is_request() {
            return self.route(ProxySelection::Default);
        }
        self.ensure_known(input, account_name)?;
        self.route(self.resolve_account(input, account_name))
    }

    /// Route for the account that serves `input` with a request URL that may select a provider.
    pub fn route_for_url(&self, input: &crate::model::ConfigInput, url: &str) -> Result<ProxyRoute, TuliproxError> {
        if input.origin.is_request() {
            return self.route(ProxySelection::Default);
        }
        self.ensure_known(input, None)?;
        self.route(self.resolve_for_url(input, url))
    }

    /// Route for one account of `input`, preferring the provider selected by `request_url`.
    pub fn route_for_account_url(
        &self,
        input: &crate::model::ConfigInput,
        account_name: Option<&str>,
        request_url: &str,
    ) -> Result<ProxyRoute, TuliproxError> {
        if input.origin.is_request() {
            return self.route(ProxySelection::Default);
        }
        self.ensure_known(input, account_name)?;
        self.route(self.resolve_account_for_url(input, account_name, request_url))
    }

    /// Route for `provider_name`, for a caller that has no configured input of its own.
    ///
    /// Only a provider assignment can match, so this never hands out an input or alias route.
    pub fn route_for_provider(&self, provider_name: &str) -> Result<ProxyRoute, TuliproxError> {
        self.route(self.resolve("", None, Some(provider_name)))
    }

    /// Route for a named input and alias, for callers that hold names instead of a `ConfigInput`.
    pub fn route_for_name(
        &self,
        input_name: &str,
        alias_name: Option<&str>,
        provider_name: Option<&str>,
    ) -> Result<ProxyRoute, TuliproxError> {
        if !self.assignments.knows(input_name) || alias_name.is_some_and(|name| !self.assignments.knows(name)) {
            return Err(TuliproxError::ConfigProxy(format!(
                "Input '{input_name}' has no proxy route in the current configuration"
            )));
        }
        self.route(self.resolve(input_name, alias_name, provider_name))
    }

    fn ensure_known(&self, input: &crate::model::ConfigInput, account_name: Option<&str>) -> Result<(), TuliproxError> {
        if self.assignments.knows(&input.name) && account_name.is_none_or(|name| self.assignments.knows(name)) {
            Ok(())
        } else {
            Err(TuliproxError::ConfigProxy(format!(
                "Input '{}' has no proxy route in the current configuration",
                input.name
            )))
        }
    }
}

/// Holds the current proxy snapshot and swaps it as a whole on reload.
#[derive(Debug, Default)]
pub struct ProxyManager {
    current: ArcSwap<ProxySnapshot>,
}

impl ProxyManager {
    #[must_use]
    pub fn new(snapshot: ProxySnapshot) -> Self { Self { current: ArcSwap::from_pointee(snapshot) } }

    pub fn store(&self, snapshot: ProxySnapshot) { self.current.store(Arc::new(snapshot)); }

    /// Stores `snapshot` only when it was built from `current`, the configuration that is current
    /// at publish time. A snapshot of an older configuration is dropped, because a newer reload
    /// publishes its own. Returns whether the snapshot was stored.
    pub fn store_for_config(&self, current: &Arc<Config>, snapshot: ProxySnapshot) -> bool {
        let matches = snapshot.config().is_some_and(|built| Arc::ptr_eq(built, current));
        if !matches {
            return false;
        }
        let snapshot = Arc::new(snapshot);
        let mut stored = false;
        self.current.rcu(|_| {
            stored = true;
            Arc::clone(&snapshot)
        });
        stored
    }

    /// The current snapshot. A caller that needs the selection, the client and the proxy identity
    /// of one operation reads all three from this one value.
    #[must_use]
    pub fn snapshot(&self) -> Arc<ProxySnapshot> { self.current.load_full() }

    /// A manager frozen at the current snapshot, for work that must not follow later reloads.
    #[must_use]
    pub fn pinned(&self) -> Self { Self::at(self.snapshot()) }

    /// A manager frozen at `snapshot`, for work that already holds the snapshot it belongs to.
    #[must_use]
    pub fn at(snapshot: Arc<ProxySnapshot>) -> Self { Self { current: ArcSwap::new(snapshot) } }

    /// Snapshot for a context without proxy configuration: the default and direct routes share `clients`.
    #[must_use]
    pub fn direct_only(clients: ProxyClientSet) -> Self {
        let mut map = HashMap::new();
        let set = Arc::new(clients);
        map.insert(ProxySelection::Default, Arc::clone(&set));
        map.insert(ProxySelection::Direct, set);
        Self::new(ProxySnapshot::new(ProxyAssignments::default(), map))
    }

    /// Replaces the client sets of the current snapshot, keeping its assignments and identities.
    pub fn store_clients(&self, clients: &HashMap<ProxySelection, Arc<ProxyClientSet>>) {
        // rcu keeps a concurrent assignment update of the same snapshot.
        self.current.rcu(|current| Arc::new(current.with_clients(clients.clone())));
    }

    /// Applies new assignments while keeping the current client sets.
    pub fn store_assignments(&self, assignments: &ProxyAssignments) {
        // rcu retries when a full reload swapped the snapshot in between, so its clients are kept.
        self.current.rcu(|current| Arc::new(current.with_assignments(assignments.clone())));
    }

    /// Applies assignments built from `config` to the snapshot of that configuration.
    ///
    /// A full reload that published its own snapshot in between keeps its own assignments: they
    /// belong to the configuration its client sets were built from, so assignments and clients
    /// never come from different generations.
    pub fn store_assignments_for_config(&self, config: &Arc<Config>, assignments: &ProxyAssignments) {
        self.current.rcu(|current| match current.config() {
            Some(current_config) if !Arc::ptr_eq(current_config, config) => Arc::clone(current),
            _ => Arc::new(current.with_assignments(assignments.clone())),
        });
    }
}

/// Selection of a context without a client bundle, where only the default route exists.
const DEFAULT_ROUTE_SELECTION: ProxySelection = ProxySelection::Default;

/// The selection of `route`, or the default route when the context has no route.
#[must_use]
pub fn selection_of(route: Option<&ProxyRoute>) -> &ProxySelection {
    route.map_or(&DEFAULT_ROUTE_SELECTION, |route| &route.selection)
}

/// Identity of the proxy definition behind every selection of `config`.
#[must_use]
pub fn proxy_fingerprints(config: &Config) -> HashMap<ProxySelection, Arc<str>> {
    let mut selections = vec![ProxySelection::Default, ProxySelection::Direct];
    selections.extend(
        config.proxies.iter().filter(|named| !named.direct).map(|named| ProxySelection::Named(Arc::clone(&named.name))),
    );
    selections
        .into_iter()
        .filter_map(|selection| {
            let fingerprint: Arc<str> = match config.resolve_proxy(&selection).ok()? {
                ResolvedProxy::Proxy(proxy) => Arc::from(shared::utils::short_hash(&format!(
                    "proxy:{}\n{}\n{}",
                    proxy.url,
                    proxy.username.as_deref().unwrap_or_default(),
                    proxy.password.as_deref().unwrap_or_default(),
                ))),
                ResolvedProxy::Default => Arc::from("default"),
                ResolvedProxy::Direct => Arc::from("direct"),
            };
            Some((selection, fingerprint))
        })
        .collect()
}

fn missing_client_set(selection: &ProxySelection) -> TuliproxError {
    match selection {
        ProxySelection::Default => TuliproxError::ConfigProxy("Default HTTP client set is not initialized".to_string()),
        ProxySelection::Direct => TuliproxError::ConfigProxy("Direct HTTP client set is not initialized".to_string()),
        ProxySelection::Named(name) => {
            TuliproxError::ConfigProxy(format!("Configured proxy '{name}' has no HTTP client set"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{proxy_fingerprints, ProxyAssignments, ProxyManager, ProxySnapshot};
    use crate::model::{
        Config, ConfigInput, ConfigInputAlias, ConfigProvider, NamedProxyConfig, ProxyClientSet, ProxyConfig,
        ProxySelection, SourcesConfig,
    };
    use shared::model::ProviderUrlSelectionPolicy;
    use std::sync::Arc;

    fn proxy(name: &str) -> NamedProxyConfig {
        NamedProxyConfig {
            name: Arc::from(name),
            direct: false,
            proxy: Some(ProxyConfig { url: format!("http://127.0.0.1:9{name}"), username: None, password: None }),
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

    fn input(name: &str, alias: Option<&str>) -> ConfigInput {
        let aliases = alias.map(|alias| {
            vec![ConfigInputAlias {
                id: 2,
                name: Arc::from(alias),
                url: "http://provider.example/alias".to_string(),
                username: None,
                password: None,
                priority: 0,
                max_connections: 1,
                exp_date: None,
                enabled: true,
                stalker: None,
                account_disabled_reason: None,
            }]
        });
        ConfigInput {
            id: 1,
            name: Arc::from(name),
            url: "http://provider.example".to_string(),
            aliases,
            ..ConfigInput::default()
        }
    }

    fn provider(name: &str) -> Arc<ConfigProvider> {
        Arc::new(ConfigProvider::from(&shared::model::ConfigProviderDto {
            name: Arc::from(name),
            urls: vec![Arc::from("http://provider.example")],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
            dns: None,
        }))
    }

    fn sources(inputs: Vec<ConfigInput>, providers: &[&str]) -> SourcesConfig {
        SourcesConfig {
            inputs: inputs.into_iter().map(Arc::new).collect(),
            provider: providers.iter().map(|name| provider(name)).collect(),
            ..SourcesConfig::default()
        }
    }

    fn assignments(proxies: Vec<NamedProxyConfig>, sources: &SourcesConfig, strict: bool) -> super::ProxyAssignments {
        ProxyAssignments::from_config(&Config { proxies, ..Config::default() }, sources, strict)
            .expect("assignments are valid")
    }

    #[test]
    fn assignments_reject_duplicate_proxy_names() {
        let err = ProxyAssignments::from_config(
            &Config { proxies: vec![proxy("a"), proxy("a")], ..Config::default() },
            &sources(vec![], &[]),
            true,
        )
        .expect_err("duplicate proxy names must fail");
        assert!(err.to_string().contains("Duplicate proxy name 'a'"), "{err}");
    }

    #[test]
    fn assignments_reject_unknown_names_when_strict() {
        let mut named = proxy("a");
        named.inputs = vec![Arc::from("ghost")];
        let err = ProxyAssignments::from_config(
            &Config { proxies: vec![named], ..Config::default() },
            &sources(vec![input("input_a", None)], &[]),
            true,
        )
        .expect_err("an unknown input must fail");
        assert!(err.to_string().contains("unknown input 'ghost'"), "{err}");

        let mut named = proxy("a");
        named.aliases = vec![Arc::from("ghost")];
        let err = ProxyAssignments::from_config(
            &Config { proxies: vec![named], ..Config::default() },
            &sources(vec![input("input_a", Some("alias_a"))], &[]),
            true,
        )
        .expect_err("an unknown alias must fail");
        assert!(err.to_string().contains("unknown alias 'ghost'"), "{err}");

        let mut named = proxy("a");
        named.providers = vec![Arc::from("ghost")];
        let err = ProxyAssignments::from_config(
            &Config { proxies: vec![named], ..Config::default() },
            &sources(vec![input("input_a", None)], &["provider_a"]),
            true,
        )
        .expect_err("an unknown provider must fail");
        assert!(err.to_string().contains("unknown provider 'ghost'"), "{err}");
    }

    #[test]
    fn assignments_ignore_unknown_names_when_not_strict() {
        let mut named = proxy("a");
        named.inputs = vec![Arc::from("ghost_input"), Arc::from("input_a")];
        named.aliases = vec![Arc::from("ghost_alias"), Arc::from("alias_a")];
        named.providers = vec![Arc::from("ghost_provider"), Arc::from("provider_a")];
        let assignments =
            assignments(vec![named], &sources(vec![input("input_a", Some("alias_a"))], &["provider_a"]), false);
        assert_eq!(assignments.resolve("input_a", None, None), ProxySelection::Named(Arc::from("a")));
        assert_eq!(assignments.resolve("input_a", Some("alias_a"), None), ProxySelection::Named(Arc::from("a")));
        assert_eq!(assignments.resolve("other", None, Some("provider_a")), ProxySelection::Named(Arc::from("a")));
        assert_eq!(assignments.resolve("ghost_input", None, None), ProxySelection::Default);
        assert_eq!(assignments.resolve("other", Some("ghost_alias"), None), ProxySelection::Default);
        assert_eq!(assignments.resolve("other", None, Some("ghost_provider")), ProxySelection::Default);
    }

    #[test]
    fn assignments_reject_one_object_in_two_proxies() {
        let mut first = proxy("a");
        first.inputs = vec![Arc::from("input_a")];
        let mut second = proxy("b");
        second.inputs = vec![Arc::from("input_a")];
        let err = ProxyAssignments::from_config(
            &Config { proxies: vec![first, second], ..Config::default() },
            &sources(vec![input("input_a", None)], &[]),
            true,
        )
        .expect_err("one input in two proxies must fail");
        assert!(err.to_string().contains("assigned to proxy 'a' and proxy 'b'"), "{err}");

        let mut first = direct_proxy("a");
        first.aliases = vec![Arc::from("alias_a")];
        let mut second = proxy("b");
        second.aliases = vec![Arc::from("alias_a")];
        let err = ProxyAssignments::from_config(
            &Config { proxies: vec![first, second], ..Config::default() },
            &sources(vec![input("input_a", Some("alias_a"))], &[]),
            true,
        )
        .expect_err("one alias in two proxies must fail");
        assert!(err.to_string().contains("assigned to proxy 'a' and proxy 'b'"), "{err}");

        let mut first = proxy("a");
        first.providers = vec![Arc::from("provider_a")];
        let mut second = direct_proxy("b");
        second.providers = vec![Arc::from("provider_a")];
        let err = ProxyAssignments::from_config(
            &Config { proxies: vec![first, second], ..Config::default() },
            &sources(vec![input("input_a", None)], &["provider_a"]),
            true,
        )
        .expect_err("one provider in two proxies must fail");
        assert!(err.to_string().contains("assigned to proxy 'a' and proxy 'b'"), "{err}");
    }

    #[test]
    fn assignments_reject_empty_and_duplicate_alias_names() {
        let err =
            ProxyAssignments::from_config(&Config::default(), &sources(vec![input("input_a", Some("  "))], &[]), true)
                .expect_err("an alias without a name must fail");
        assert!(err.to_string().contains("without a name"), "{err}");

        let err = ProxyAssignments::from_config(
            &Config::default(),
            &sources(vec![input("input_a", Some("dup")), input("input_b", Some("dup"))], &[]),
            true,
        )
        .expect_err("duplicate alias names must fail");
        assert!(err.to_string().contains("Duplicate alias name 'dup'"), "{err}");
    }

    #[test]
    fn alias_beats_input_beats_provider_beats_default() {
        let mut named = proxy("by_provider");
        named.providers = vec![Arc::from("provider_a")];
        let named = {
            let mut all = vec![named];
            let mut by_input = proxy("by_input");
            by_input.inputs = vec![Arc::from("input_a")];
            all.push(by_input);
            let mut by_alias = direct_proxy("by_alias");
            by_alias.aliases = vec![Arc::from("alias_a")];
            all.push(by_alias);
            assignments(all, &sources(vec![input("input_a", Some("alias_a"))], &["provider_a"]), true)
        };

        // alias level
        assert_eq!(named.resolve("input_a", Some("alias_a"), Some("provider_a")), ProxySelection::Direct);
        // input level
        assert_eq!(named.resolve("input_a", None, Some("provider_a")), ProxySelection::Named(Arc::from("by_input")));
        // provider level: an input without an assignment
        assert_eq!(
            named.resolve("other_input", None, Some("provider_a")),
            ProxySelection::Named(Arc::from("by_provider"))
        );
        // no level set
        assert_eq!(named.resolve("other_input", None, None), ProxySelection::Default);
        assert_eq!(named.resolve("other_input", None, Some("other_provider")), ProxySelection::Default);
    }

    #[test]
    fn alias_without_its_own_assignment_inherits_the_input() {
        let mut named = proxy("by_input");
        named.inputs = vec![Arc::from("input_a")];
        let assignments = assignments(vec![named], &sources(vec![input("input_a", Some("alias_a"))], &[]), true);
        assert_eq!(assignments.resolve("input_a", Some("alias_a"), None), ProxySelection::Named(Arc::from("by_input")));
    }

    #[test]
    fn a_promoted_batch_alias_keeps_its_proxy_assignment() {
        // The promoted alias takes its own route at the root account only; the aliases that stay
        // keep the input assignment and the provider fallback.
        let alias = |id, name: &str, username: &str| shared::model::ConfigInputAliasDto {
            id,
            name: Arc::from(name),
            url: "http://provider.example".to_string(),
            username: Some(username.to_string()),
            password: Some(format!("{username}-pw")),
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        };
        let mut dto = shared::model::ConfigInputDto {
            id: 1,
            name: Arc::from("pool"),
            input_type: shared::model::InputType::XtreamBatch,
            aliases: Some(vec![alias(1, "a", "sub_a"), alias(2, "b", "sub_b")]),
            enabled: true,
            ..Default::default()
        };
        dto.prepare(0, false, &std::collections::HashSet::new(), None).expect("the batch prepares");
        let mut input = ConfigInput::from(&dto);
        input.prepare(&[]).expect("the runtime input prepares");
        assert_eq!(input.batch_promoted_alias.as_deref(), Some("a"), "the promoted alias keeps its name");

        let mut by_alias = proxy("vpn");
        by_alias.aliases = vec![Arc::from("a")];
        let assignments = assignments(vec![by_alias], &sources(vec![input], &[]), true);
        assert_eq!(
            assignments.resolve("pool", None, None),
            ProxySelection::Named(Arc::from("vpn")),
            "the promoted account still takes the route its alias was assigned"
        );
        assert_eq!(
            assignments.resolve("pool", Some("pool"), None),
            ProxySelection::Named(Arc::from("vpn")),
            "the root account keeps the route when a caller names it"
        );
        assert_eq!(
            assignments.resolve("pool", Some("b"), None),
            ProxySelection::Default,
            "a sibling alias does not inherit the route of the promoted account"
        );
    }

    #[test]
    fn assignments_of_an_older_configuration_do_not_replace_a_newer_snapshot() {
        let old_config = Arc::new(Config::default());
        let old_sources = sources(vec![input("old_input", None)], &[]);
        let stale = ProxyAssignments::from_config(&old_config, &old_sources, false).expect("old assignments");

        let new_config = Arc::new(Config::default());
        let new_sources = sources(vec![input("new_input", None)], &[]);
        let fresh = ProxyAssignments::from_config(&new_config, &new_sources, false).expect("new assignments");

        let manager = ProxyManager::new(
            ProxySnapshot::new(stale.clone(), std::collections::HashMap::new()).with_config(old_config.clone()),
        );
        // A full reload publishes the newer configuration and its own assignments in between.
        manager.store(ProxySnapshot::new(fresh, std::collections::HashMap::new()).with_config(Arc::clone(&new_config)));
        manager.store_assignments_for_config(&old_config, &stale);

        let snapshot = manager.snapshot();
        assert!(snapshot.assignments().knows("new_input"));
        assert!(
            !snapshot.assignments().knows("old_input"),
            "a store from an older configuration must not replace the assignments of a newer snapshot"
        );
    }

    fn snapshot_for(proxies: Vec<NamedProxyConfig>, sources: &SourcesConfig) -> ProxySnapshot {
        let config = Config { proxies, ..Config::default() };
        let assignments = ProxyAssignments::from_config(&config, sources, true).expect("assignments are valid");
        let mut clients = std::collections::HashMap::new();
        for selection in [ProxySelection::Default, ProxySelection::Direct, ProxySelection::Named(Arc::from("vpn"))] {
            clients.insert(selection, Arc::new(ProxyClientSet::direct().expect("client set")));
        }
        ProxySnapshot::new(assignments, clients).with_fingerprints(proxy_fingerprints(&config))
    }

    fn vpn_at(port: &str, input_name: &str) -> NamedProxyConfig {
        let mut named = proxy("vpn");
        named.proxy = Some(ProxyConfig { url: format!("http://127.0.0.1:{port}"), username: None, password: None });
        named.inputs = vec![Arc::from(input_name)];
        named
    }

    #[test]
    fn one_snapshot_keeps_route_clients_and_proxy_identity_together() {
        let sources = sources(vec![input("input_a", None)], &[]);
        let manager = ProxyManager::new(snapshot_for(vec![vpn_at("8001", "input_a")], &sources));
        let pinned = manager.snapshot();

        // A reload redefines the proxy and drops the assignment.
        let mut redefined = vpn_at("8002", "input_a");
        redefined.inputs = Vec::new();
        manager.store(snapshot_for(vec![redefined], &sources));

        let route = pinned.route_for_account(&input("input_a", None), None).expect("route");
        assert_eq!(route.selection, ProxySelection::Named(Arc::from("vpn")));
        let current = manager.snapshot().route_for_account(&input("input_a", None), None).expect("route");
        assert_eq!(current.selection, ProxySelection::Default);
        let redefined_route = manager.snapshot().route(ProxySelection::Named(Arc::from("vpn"))).expect("route");
        assert_ne!(route.fingerprint, redefined_route.fingerprint, "the pinned identity is the old definition");
        assert!(!Arc::ptr_eq(&route.clients, &redefined_route.clients));
    }

    #[test]
    fn pinned_manager_ignores_later_reloads() {
        let sources = sources(vec![input("input_a", None)], &[]);
        let manager = ProxyManager::new(snapshot_for(vec![vpn_at("8001", "input_a")], &sources));
        let pinned = manager.pinned();

        manager.store(snapshot_for(vec![], &sources));
        manager.store_assignments(&ProxyAssignments::default());

        assert_eq!(pinned.snapshot().resolve("input_a", None, None), ProxySelection::Named(Arc::from("vpn")));
        assert_eq!(manager.snapshot().resolve("input_a", None, None), ProxySelection::Default);
    }

    #[test]
    fn input_missing_from_the_snapshot_has_no_route() {
        let after = sources(vec![input("input_b", None)], &[]);
        let snapshot = snapshot_for(vec![vpn_at("8001", "input_b")], &after);

        let err = snapshot.route_for_account(&input("input_a", None), None).expect_err("removed input must fail");
        assert!(err.to_string().contains("input_a"), "{err}");
        assert!(snapshot.route_for_url(&input("input_a", None), "http://provider.example").is_err());
        assert!(snapshot.route_for_account(&input("input_b", None), None).is_ok());
        // An alias that is gone fails as well.
        assert!(snapshot.route_for_account(&input("input_b", None), Some("alias_gone")).is_err());
        // A context without proxy configuration accepts every name.
        let direct_only = ProxyManager::direct_only(ProxyClientSet::direct().expect("client set"));
        assert!(direct_only.snapshot().route_for_account(&input("input_a", None), None).is_ok());
    }

    #[test]
    fn synthetic_input_takes_the_global_route() {
        let sources = sources(vec![input("input_a", None)], &[]);
        let snapshot = snapshot_for(vec![vpn_at("8001", "input_a")], &sources);
        let preview = ConfigInput {
            name: Arc::from("m3u_req"),
            url: "http://preview.example/playlist.m3u".to_string(),
            origin: crate::model::InputOrigin::Request,
            ..ConfigInput::default()
        };

        assert_eq!(
            snapshot.route_for_account(&preview, None).expect("a request-built input has a route").selection,
            ProxySelection::Default
        );
        assert_eq!(
            snapshot.route_for_url(&preview, &preview.url).expect("a request-built input has a route").selection,
            ProxySelection::Default
        );
        // A configured input removed by a reload is still refused.
        let removed = ConfigInput { name: Arc::from("input_gone"), ..ConfigInput::default() };
        assert!(snapshot.route_for_account(&removed, None).is_err());
    }

    fn snapshot_for_config(config: &Arc<Config>, sources: &SourcesConfig) -> ProxySnapshot {
        let assignments = ProxyAssignments::from_config(config, sources, true).expect("assignments are valid");
        let mut clients = std::collections::HashMap::new();
        for selection in [ProxySelection::Default, ProxySelection::Direct, ProxySelection::Named(Arc::from("vpn"))] {
            clients.insert(selection, Arc::new(ProxyClientSet::direct().expect("client set")));
        }
        ProxySnapshot::new(assignments, clients)
            .with_fingerprints(proxy_fingerprints(config))
            .with_config(Arc::clone(config))
    }

    #[test]
    fn store_for_config_drops_a_snapshot_of_an_older_configuration() {
        let old_config = Arc::new(Config { proxies: vec![vpn_at("8001", "old_input")], ..Config::default() });
        let old_sources = sources(vec![input("old_input", None)], &[]);
        let new_config = Arc::new(Config { proxies: vec![vpn_at("8002", "new_input")], ..Config::default() });
        let new_sources = sources(vec![input("new_input", None)], &[]);

        let manager = ProxyManager::new(snapshot_for_config(&new_config, &new_sources));
        // The older reload finishes last: its snapshot belongs to the old configuration.
        let stored = manager.store_for_config(&new_config, snapshot_for_config(&old_config, &old_sources));
        assert!(!stored);

        let snapshot = manager.snapshot();
        assert!(snapshot.config().is_some_and(|current| Arc::ptr_eq(current, &new_config)));
        assert!(snapshot.assignments().knows("new_input"));
        assert!(!snapshot.assignments().knows("old_input"));
        let fingerprints = proxy_fingerprints(&new_config);
        let expected = fingerprints.get(&ProxySelection::Named(Arc::from("vpn"))).expect("new fingerprint");
        let route = snapshot.route(ProxySelection::Named(Arc::from("vpn"))).expect("new route");
        assert_eq!(&route.fingerprint, expected);

        // A snapshot of the current configuration is stored.
        let stored = manager.store_for_config(&new_config, snapshot_for_config(&new_config, &new_sources));
        assert!(stored);
        assert!(manager.snapshot().config().is_some_and(|current| Arc::ptr_eq(current, &new_config)));
    }
}
