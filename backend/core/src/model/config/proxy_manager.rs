//! Outgoing proxy assignments and the client sets that serve them.
//!
//! One snapshot carries both, so a request can never route by an assignment and
//! connect through a client set that came from another reload.

use crate::model::{Config, ProxyClientSet, ProxySelection, SourcesConfig};
use arc_swap::ArcSwap;
use log::warn;
use reqwest::Client;
use shared::error::TuliproxError;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Which proxy serves a provider, an input or an alias.
#[derive(Debug, Clone, Default)]
pub struct ProxyAssignments {
    /// Input and alias names. An alias inherits the input assignment when it has none.
    members: HashMap<Arc<str>, ProxySelection>,
    providers: HashMap<Arc<str>, ProxySelection>,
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
        for input in &sources.inputs {
            let inherited = input_assignments.get(&input.name).cloned();
            if let Some(selection) = &inherited {
                members.insert(Arc::clone(&input.name), selection.clone());
            }
            for alias in input.aliases.iter().flatten() {
                if let Some(selection) = alias_assignments.get(&alias.name).or(inherited.as_ref()) {
                    members.insert(Arc::clone(&alias.name), selection.clone());
                }
            }
        }

        Ok(Self { members, providers: provider_assignments })
    }

    /// Most specific level that is set wins: alias, input, provider, then the global `proxy:`.
    #[must_use]
    pub fn resolve(&self, input_name: &str, alias_name: Option<&str>, provider_name: Option<&str>) -> ProxySelection {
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
    pub fn is_empty(&self) -> bool { self.members.is_empty() && self.providers.is_empty() }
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

/// Assignments and client sets as they were built by one configuration reload.
#[derive(Debug, Default)]
pub struct ProxySnapshot {
    assignments: ProxyAssignments,
    clients: HashMap<ProxySelection, Arc<ProxyClientSet>>,
}

impl ProxySnapshot {
    #[must_use]
    pub fn new(assignments: ProxyAssignments, clients: HashMap<ProxySelection, Arc<ProxyClientSet>>) -> Self {
        Self { assignments, clients }
    }

    /// Keeps the client sets of this snapshot and applies freshly built assignments.
    #[must_use]
    pub fn with_assignments(&self, assignments: ProxyAssignments) -> Self {
        Self { assignments, clients: self.clients.clone() }
    }

    #[must_use]
    pub const fn assignments(&self) -> &ProxyAssignments { &self.assignments }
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

    /// Snapshot for a context without proxy configuration: the default and direct routes share `clients`.
    #[must_use]
    pub fn direct_only(clients: ProxyClientSet) -> Self {
        let mut map = HashMap::new();
        let set = Arc::new(clients);
        map.insert(ProxySelection::Default, Arc::clone(&set));
        map.insert(ProxySelection::Direct, set);
        Self::new(ProxySnapshot::new(ProxyAssignments::default(), map))
    }

    /// Applies new assignments while keeping the current client sets.
    pub fn store_assignments(&self, assignments: &ProxyAssignments) {
        // rcu retries when a full reload swapped the snapshot in between, so its clients are kept.
        self.current.rcu(|current| Arc::new(current.with_assignments(assignments.clone())));
    }

    /// Resolves the route for the account that serves a request.
    #[must_use]
    pub fn resolve(&self, input_name: &str, alias_name: Option<&str>, provider_name: Option<&str>) -> ProxySelection {
        self.current.load().assignments.resolve(input_name, alias_name, provider_name)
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
    pub fn for_selection(&self, selection: &ProxySelection) -> Result<Arc<ProxyClientSet>, TuliproxError> {
        let snapshot = self.current.load();
        snapshot.clients.get(selection).map(Arc::clone).ok_or_else(|| missing_client_set(selection))
    }

    /// Client set for the account that serves a request, resolved from one snapshot.
    pub fn clients_for(
        &self,
        input_name: &str,
        alias_name: Option<&str>,
        provider_name: Option<&str>,
    ) -> Result<Arc<ProxyClientSet>, TuliproxError> {
        let snapshot = self.current.load();
        let selection = snapshot.assignments.resolve(input_name, alias_name, provider_name);
        snapshot.clients.get(&selection).map(Arc::clone).ok_or_else(|| missing_client_set(&selection))
    }

    /// The client for `selection`: the caller's client for the default route, a stored one otherwise.
    pub fn client_or<'a>(
        &self,
        default_client: &'a Client,
        selection: &ProxySelection,
    ) -> Result<Cow<'a, Client>, TuliproxError> {
        if matches!(selection, ProxySelection::Default) {
            Ok(Cow::Borrowed(default_client))
        } else {
            Ok(Cow::Owned(self.for_selection(selection)?.default.clone()))
        }
    }
}

/// Route for `input`, or the default route when no assignments are available.
#[must_use]
pub fn selection_for_input(proxies: Option<&ProxyManager>, input: &crate::model::ConfigInput) -> ProxySelection {
    proxies.map_or(ProxySelection::Default, |proxies| proxies.resolve_input(input))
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
    use super::ProxyAssignments;
    use crate::model::{
        Config, ConfigInput, ConfigInputAlias, ConfigProvider, NamedProxyConfig, ProxyConfig, ProxySelection,
        SourcesConfig,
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
}
