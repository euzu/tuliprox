use crate::model::{macros, CompiledMappings, CompiledTargetMappings, ConfigInput, ConfigTarget, ProcessTargets};
use indexmap::IndexMap;
use log::warn;
use parking_lot::RwLock;
use shared::{
    error::TuliproxError,
    model::{
        provider_saturation::build_group_lookup, ConfigProviderDto, ConfigSourceDto, DnsPrefer, DnsScheme,
        OnConnectErrorPolicy, OnResolveErrorPolicy, PatternTemplate, PlaylistUpdateInputDto, PlaylistUpdateScopeDto,
        PlaylistUpdateSourceDto, PlaylistUpdateTargetDto, ProviderUrlSelectionPolicy, SourcesConfigDto, TargetType,
    },
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    net::IpAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::SystemTime,
};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDnsConfig {
    pub enabled: bool,
    pub refresh_secs: u64,
    pub prefer: DnsPrefer,
    pub max_addrs: Option<usize>,
    pub schemes: Vec<DnsScheme>,
    pub keep_vhost: bool,
    pub overrides: HashMap<String, Vec<IpAddr>>,
    pub on_resolve_error: OnResolveErrorPolicy,
    pub on_connect_error: OnConnectErrorPolicy,
}

impl ProviderDnsConfig {
    pub fn supports_scheme(&self, scheme: &str) -> bool {
        if !self.enabled {
            return false;
        }
        match scheme.to_ascii_lowercase().as_str() {
            "http" => self.schemes.contains(&DnsScheme::Http),
            "https" => self.schemes.contains(&DnsScheme::Https),
            _ => false,
        }
    }
}

impl From<&shared::model::ProviderDnsDto> for ProviderDnsConfig {
    fn from(dto: &shared::model::ProviderDnsDto) -> Self {
        Self {
            enabled: dto.enabled,
            refresh_secs: dto.refresh_secs,
            prefer: dto.prefer,
            max_addrs: dto.max_addrs,
            schemes: dto
                .schemes
                .as_ref()
                .filter(|list| !list.is_empty())
                .cloned()
                .unwrap_or_else(|| vec![DnsScheme::Http, DnsScheme::Https]),
            keep_vhost: dto.keep_vhost,
            overrides: dto.overrides.clone().unwrap_or_default(),
            on_resolve_error: dto.on_resolve_error,
            on_connect_error: dto.on_connect_error,
        }
    }
}

#[derive(Debug, Default)]
pub struct ProviderDnsCacheEntry {
    pub ips: Vec<IpAddr>,
    pub rr_index: AtomicUsize,
    pub last_ok: Option<SystemTime>,
    pub last_err: Option<String>,
}

impl Clone for ProviderDnsCacheEntry {
    fn clone(&self) -> Self {
        Self {
            ips: self.ips.clone(),
            rr_index: AtomicUsize::new(self.rr_index.load(Ordering::Relaxed)),
            last_ok: self.last_ok,
            last_err: self.last_err.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub struct ProviderDnsCache {
    by_host: RwLock<HashMap<String, ProviderDnsCacheEntry>>,
}

impl ProviderDnsCache {
    pub fn preview_ip_from(&self, host: &str, ips: &[IpAddr]) -> Option<IpAddr> {
        if ips.is_empty() {
            return None;
        }
        let len = ips.len();
        let guard = self.by_host.read();
        let idx = guard.get(&host.to_ascii_lowercase()).map_or(0, |entry| entry.rr_index.load(Ordering::Relaxed) % len);
        Some(ips[idx])
    }

    pub fn select_ip_from(&self, host: &str, ips: &[IpAddr]) -> Option<IpAddr> {
        if ips.is_empty() {
            return None;
        }
        let len = ips.len();
        let mut guard = self.by_host.write();
        let entry = guard.entry(host.to_ascii_lowercase()).or_default();
        // `% len` guards against a stale index when the override list changed length.
        let idx = entry
            .rr_index
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |i| Some((i + 1) % len))
            .unwrap_or_else(|i| i)
            % len;
        Some(ips[idx])
    }

    pub fn select_cached_ip(&self, host: &str) -> Option<IpAddr> {
        let guard = self.by_host.read();
        let entry = guard.get(&host.to_ascii_lowercase())?;
        if entry.ips.is_empty() {
            return None;
        }
        let len = entry.ips.len();
        let idx = entry
            .rr_index
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |i| Some((i + 1) % len))
            .unwrap_or_else(|i| i)
            % len;
        Some(entry.ips[idx])
    }

    pub fn preview_cached_ip(&self, host: &str) -> Option<IpAddr> {
        let guard = self.by_host.read();
        let entry = guard.get(&host.to_ascii_lowercase())?;
        if entry.ips.is_empty() {
            return None;
        }
        let len = entry.ips.len();
        let idx = entry.rr_index.load(Ordering::Relaxed) % len;
        Some(entry.ips[idx])
    }

    pub fn store_resolved(&self, host: &str, ips: Vec<IpAddr>) {
        let mut guard = self.by_host.write();
        let entry = guard.entry(host.to_ascii_lowercase()).or_default();
        let new_len = ips.len();
        entry.ips = ips;
        if new_len == 0 {
            entry.rr_index.store(0, Ordering::Relaxed);
        } else {
            entry.rr_index.try_update(Ordering::Relaxed, Ordering::Relaxed, |i| Some(i % new_len)).ok();
        }
        entry.last_ok = Some(SystemTime::now());
        entry.last_err = None;
    }

    pub fn clear_resolved(&self, host: &str) {
        let mut guard = self.by_host.write();
        if let Some(entry) = guard.get_mut(&host.to_ascii_lowercase()) {
            entry.ips.clear();
            entry.rr_index.store(0, Ordering::Relaxed);
            entry.last_ok = None;
        }
    }

    pub fn mark_resolve_error(&self, host: &str, err: impl Into<String>) {
        let mut guard = self.by_host.write();
        let entry = guard.entry(host.to_ascii_lowercase()).or_default();
        entry.last_err = Some(err.into());
    }

    pub fn snapshot_resolved(&self) -> HashMap<String, Vec<IpAddr>> {
        let guard = self.by_host.read();
        guard
            .iter()
            .filter_map(|(host, entry)| (!entry.ips.is_empty()).then_some((host.clone(), entry.ips.clone())))
            .collect()
    }

    pub fn ip_count(&self, host: &str) -> usize {
        let guard = self.by_host.read();
        guard.get(&host.to_ascii_lowercase()).map_or(0, |entry| entry.ips.len())
    }
}

#[derive(Debug)]
pub struct ConfigProvider {
    pub name: Arc<str>,
    pub urls: Vec<Arc<str>>,
    pub provider_url_selection_policy: ProviderUrlSelectionPolicy,
    pub current_url_index: AtomicUsize,
    pub dns: Option<ProviderDnsConfig>,
    pub dns_cache: Arc<ProviderDnsCache>,
}

impl Clone for ConfigProvider {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            urls: self.urls.clone(),
            provider_url_selection_policy: self.provider_url_selection_policy,
            current_url_index: AtomicUsize::new(self.current_url_index.load(Ordering::Relaxed)),
            dns: self.dns.clone(),
            dns_cache: Arc::clone(&self.dns_cache),
        }
    }
}

macros::from_impl!(ConfigProvider);
impl From<&ConfigProviderDto> for ConfigProvider {
    fn from(dto: &ConfigProviderDto) -> Self {
        let dns_cfg = dto.dns.as_ref().map(ProviderDnsConfig::from);
        let dns_cache = Arc::new(ProviderDnsCache::default());
        Self {
            name: dto.name.clone(),
            urls: dto.urls.clone(),
            provider_url_selection_policy: dto.provider_url_selection_policy,
            current_url_index: AtomicUsize::new(0),
            dns: dns_cfg,
            dns_cache,
        }
    }
}

impl ConfigProvider {
    /// Gets the current URL from the provider
    pub fn get_current_url(&self) -> Option<&Arc<str>> {
        let len = self.urls.len();
        if len == 0 {
            return None;
        }
        let index = self.current_url_index.load(Ordering::Relaxed) % len;
        self.urls.get(index)
    }

    /// Resets the current URL index to 0
    pub fn reset_index(&self) { self.current_url_index.store(0, Ordering::Relaxed); }

    /// Gets the current URL index
    #[inline]
    pub fn get_current_index(&self) -> usize {
        let len = self.urls.len();
        if len == 0 {
            0
        } else {
            self.current_url_index.load(Ordering::Relaxed) % len
        }
    }

    /// Sets the preferred URL index for future requests.
    pub fn set_current_index(&self, index: usize) {
        let normalized = if self.urls.is_empty() { 0 } else { index % self.urls.len() };
        self.current_url_index.store(normalized, Ordering::Relaxed);
    }

    pub const fn provider_url_selection_policy(&self) -> ProviderUrlSelectionPolicy {
        self.provider_url_selection_policy
    }

    pub fn get_dns_config(&self) -> Option<&ProviderDnsConfig> { self.dns.as_ref() }

    pub fn dns_enabled_for_scheme(&self, scheme: &str) -> bool {
        self.dns.as_ref().is_some_and(|cfg| cfg.supports_scheme(scheme))
    }

    pub fn select_ip_for_host(&self, host: &str) -> Option<IpAddr> {
        let dns = self.dns.as_ref()?;
        let normalized = host.trim().to_ascii_lowercase();
        if let Some(ips) = dns.overrides.get(&normalized) {
            return self.dns_cache.select_ip_from(&normalized, ips);
        }
        self.dns_cache.select_cached_ip(&normalized)
    }

    pub fn preview_ip_for_host(&self, host: &str) -> Option<IpAddr> {
        let dns = self.dns.as_ref()?;
        let normalized = host.trim().to_ascii_lowercase();
        if let Some(ips) = dns.overrides.get(&normalized) {
            return self.dns_cache.preview_ip_from(&normalized, ips);
        }
        self.dns_cache.preview_cached_ip(&normalized)
    }

    pub fn ip_count_for_host(&self, host: &str) -> usize {
        let Some(dns) = self.dns.as_ref() else {
            return 0;
        };
        let normalized = host.trim().to_ascii_lowercase();
        if let Some(ips) = dns.overrides.get(&normalized) {
            return ips.len();
        }
        self.dns_cache.ip_count(&normalized)
    }

    pub fn hostnames_from_urls(&self) -> Vec<String> {
        let mut hostnames = Vec::new();
        let mut seen = HashSet::new();
        for raw in &self.urls {
            let raw = raw.as_ref();
            let candidate = if raw.contains("://") { raw.to_string() } else { format!("http://{raw}") };
            let Ok(parsed) = Url::parse(&candidate) else {
                continue;
            };
            let Some(host) = parsed.host_str() else {
                continue;
            };
            if host.parse::<IpAddr>().is_ok() {
                continue;
            }
            let normalized = host.to_ascii_lowercase();
            if seen.insert(normalized.clone()) {
                hostnames.push(normalized);
            }
        }
        hostnames
    }

    pub fn store_resolved(&self, host: &str, ips: Vec<IpAddr>) { self.dns_cache.store_resolved(host, ips); }

    pub fn clear_resolved(&self, host: &str) { self.dns_cache.clear_resolved(host); }

    pub fn mark_resolve_error(&self, host: &str, err: impl Into<String>) {
        self.dns_cache.mark_resolve_error(host, err);
    }

    pub fn snapshot_resolved(&self) -> HashMap<String, Vec<IpAddr>> { self.dns_cache.snapshot_resolved() }

    pub fn snapshot_resolved_ordered(&self) -> IndexMap<String, Vec<IpAddr>> {
        let mut remaining = self.snapshot_resolved();
        if remaining.is_empty() {
            return IndexMap::new();
        }

        let mut ordered = IndexMap::new();
        for host in self.hostnames_from_urls() {
            if let Some(ips) = remaining.remove(&host) {
                ordered.insert(host, ips);
            }
        }

        let mut extras: Vec<_> = remaining.into_iter().collect();
        extras.sort_by(|left, right| left.0.cmp(&right.0));
        for (host, ips) in extras {
            ordered.insert(host, ips);
        }
        ordered
    }

    /// Rotates to next URL, checking if a full cycle has been completed.
    /// Returns None if we've cycled back to the `start_index`, indicating all URLs were tried.
    ///
    /// Use this method when you need to try all URLs exactly once before failing.
    /// Call `get_current_index()` at the start of a failover session to get the `start_index`.
    pub fn rotate_to_next_url_with_cycle_check(&self, start_index: usize) -> Option<&Arc<str>> {
        let len = self.urls.len();
        if len == 0 {
            return None;
        }

        let previous = self
            .current_url_index
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                let next = (current + 1) % len;
                // If we've cycled back to start, we've tried all URLs.
                (next != start_index).then_some(next)
            })
            .ok()?;
        let next = (previous + 1) % len;
        self.urls.get(next)
    }
}

#[derive(Debug, Clone)]
pub struct ConfigSource {
    pub inputs: Vec<Arc<str>>,
    pub targets: Vec<Arc<ConfigTarget>>,
}

impl ConfigSource {
    // Determines whether this source should be processed for the given user targets.
    //
    // Returns `true` if:
    // - `user_targets.enabled` is false (no CLI `-t` filter active) AND source has any targets, OR
    // - `user_targets.enabled` is true AND at least one target in this source matches an ID in `user_targets.targets`
    //
    // Returns `false` otherwise.
    pub fn should_process_for_user_targets(&self, user_targets: &ProcessTargets) -> bool {
        // Process if:
        // - User targets not enabled (no CLI/target filters) AND source has any targets
        // - OR user targets enabled AND source matches at least one user target
        (!user_targets.enabled && !self.targets.is_empty())
            || (user_targets.enabled && self.targets.iter().any(|t| user_targets.targets.contains(&t.id)))
    }
}

impl From<&ConfigSourceDto> for ConfigSource {
    fn from(dto: &ConfigSourceDto) -> Self {
        Self {
            inputs: dto.inputs.clone(),
            targets: dto.targets.iter().map(|c| Arc::new(ConfigTarget::from(c))).collect(),
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct SourcesConfig {
    pub batch_files: Vec<PathBuf>,
    pub templates: Option<Vec<PatternTemplate>>,
    pub provider: Vec<Arc<ConfigProvider>>,
    pub inputs: Vec<Arc<ConfigInput>>,
    pub sources: Vec<ConfigSource>,
    /// Member name (input or alias) mapped to its main input name. Derived
    /// from `inputs` when the config is loaded; rebuild it after changing `inputs`.
    pub group_lookup: HashMap<Arc<str>, Arc<str>>,
}

macros::try_from_impl!(SourcesConfig);
impl TryFrom<&SourcesConfigDto> for SourcesConfig {
    type Error = TuliproxError;
    fn try_from(dto: &SourcesConfigDto) -> Result<Self, TuliproxError> {
        let mut inputs = Vec::<ConfigInput>::new();
        let mut batch_files = Vec::<PathBuf>::new();
        let mut input_names = HashSet::new();
        let provider: Vec<_> = dto
            .provider
            .as_ref()
            .map(|list| list.iter().map(ConfigProvider::from).map(Arc::new).collect())
            .unwrap_or_default();

        for input_dto in &dto.inputs {
            let mut input = ConfigInput::from(input_dto);
            // Prepare input
            if let Some(path) = input.prepare(&provider)? {
                batch_files.push(path);
            }
            input_names.insert(input.name.clone());
            inputs.push(input);
        }

        // Resolve staged playlist inputs to their configured download type.
        // The provider link is kept for overlay routing and must not affect staged playlist fetching.
        if inputs.iter().any(|input| input.input_type.is_staged()) {
            for input in &mut inputs {
                if !input.input_type.is_staged() {
                    continue;
                }
                input.resolve_staged_download_type();
            }
        }

        check_unique_member_names(&inputs)?;

        let inputs: Vec<Arc<ConfigInput>> = inputs.into_iter().map(Arc::new).collect();
        let group_lookup = build_group_lookup(&inputs);

        let mut sources = Vec::new();
        for source_dto in &dto.sources {
            // Validate that all input references exist
            for input_name in &source_dto.inputs {
                if !input_names.contains(input_name) {
                    return Err(TuliproxError::ConfigSource(format!("Source references unknown input: {input_name}")));
                }
            }
            sources.push(ConfigSource::from(source_dto));
        }

        Ok(Self { batch_files, templates: dto.templates.clone(), provider, inputs, sources, group_lookup })
    }
}

/// Rejects duplicate input and alias names.
///
/// Input names and alias names share one namespace: both name a member in `group_lookup`, and that map
/// decides which input a member belongs to. A duplicate would silently resolve to whichever member was
/// inserted last, so a request would run against another input's playlist, credentials, and limits.
/// Such a configuration is a load error, and it must be reported while the sources are read - a reload
/// that returns an error leaves the running configuration in place.
fn check_unique_member_names(inputs: &[ConfigInput]) -> Result<(), TuliproxError> {
    let mut seen: HashMap<&str, &str> = HashMap::with_capacity(inputs.len());
    for input in inputs {
        if seen.insert(input.name.as_ref(), "input").is_some() {
            return Err(TuliproxError::ConfigSource(format!("input names should be unique: {}", input.name)));
        }
    }
    for input in inputs {
        for alias in input.aliases.iter().flatten() {
            if let Some(owner) = seen.get(alias.name.as_ref()) {
                return Err(TuliproxError::ConfigSource(format!(
                    "input alias names should be unique: '{}' of input '{}' already names an {owner}",
                    alias.name, input.name
                )));
            }
            seen.insert(alias.name.as_ref(), "alias");
        }
    }
    Ok(())
}

impl SourcesConfig {
    /// Identity used to resolve an ID-scoped update against the loaded sources.
    #[must_use]
    pub fn playlist_update_scope(&self) -> PlaylistUpdateScopeDto {
        let inputs = self
            .inputs
            .iter()
            .map(|input| PlaylistUpdateInputDto {
                id: input.id,
                name: input.name.to_string(),
                input_type: input.playlist_update_input_type(),
                enabled: input.enabled,
            })
            .collect();
        let sources = self
            .sources
            .iter()
            .map(|source| PlaylistUpdateSourceDto {
                inputs: source.inputs.iter().map(ToString::to_string).collect(),
                targets: source
                    .targets
                    .iter()
                    .map(|target| PlaylistUpdateTargetDto {
                        id: target.id,
                        name: target.name.clone(),
                        enabled: target.enabled,
                        xtream_only: target.is_xtream_only(),
                    })
                    .collect(),
            })
            .collect();
        PlaylistUpdateScopeDto { inputs, sources }
    }

    pub fn get_source_at(&self, idx: usize) -> Option<&ConfigSource> { self.sources.get(idx) }

    pub fn get_staged_input_for_provider(&self, provider_name: &Arc<str>) -> Option<&Arc<ConfigInput>> {
        self.inputs.iter().find(|input| {
            input.staged.as_ref().and_then(|staged| staged.for_input.as_ref()).is_some_and(|name| name == provider_name)
        })
    }

    pub fn get_target_by_id(&self, target_id: u16) -> Option<Arc<ConfigTarget>> {
        for source in &self.sources {
            for target in &source.targets {
                if target.id == target_id {
                    return Some(Arc::clone(target));
                }
            }
        }
        None
    }

    /// Gives every target the compiled mappings it names, in the order of its mapping list.
    pub fn attach_mappings(&self, mappings_cfg: &CompiledMappings) {
        for source in &self.sources {
            for target in &source.targets {
                if let Some(mapping_ids) = &target.mapping_ids {
                    let mut target_mappings = Vec::with_capacity(128);
                    for mapping_id in mapping_ids {
                        let mapping = mappings_cfg.get_mapping(mapping_id);
                        if let Some(mappings) = mapping {
                            target_mappings.push(mappings);
                        } else {
                            warn!(
                                "Target '{}' references unknown mapping '{}'; the mapping will not be applied",
                                target.name, mapping_id
                            );
                        }
                    }
                    target.mapping.store(if target_mappings.is_empty() {
                        None
                    } else {
                        Some(Arc::new(CompiledTargetMappings::new(target_mappings)))
                    });
                }
            }
        }
    }

    /// The target called `name`; `SourcesConfigDto::prepare` rejects duplicate target names across sources.
    pub fn get_target_by_name(&self, name: &str) -> Option<&Arc<ConfigTarget>> {
        self.sources.iter().flat_map(|source| &source.targets).find(|target| target.name == name)
    }

    /// Whether `id_or_name` refers to `target`: matches by target name first,
    /// otherwise if no target has `id_or_name` as its name, matches by numeric target id.
    #[must_use]
    pub fn target_ref_is(&self, target: &ConfigTarget, id_or_name: &str) -> bool {
        if id_or_name == target.name {
            true
        } else if self.get_target_by_name(id_or_name).is_some() {
            false
        } else {
            id_or_name.parse::<u16>() == Ok(target.id)
        }
    }

    pub fn get_source_inputs_by_target_by_name(&self, target_name: &str) -> Option<Vec<Arc<str>>> {
        for source in &self.sources {
            for target in &source.targets {
                if target.name == target_name {
                    return Some(source.inputs.clone());
                }
            }
        }
        None
    }

    /// Whether the named target's music is visible through the music
    /// APIs: the target carries a `subsonic` output and at least one of
    /// its source inputs is a music input.
    pub fn target_has_music(&self, target_name: &str) -> bool {
        let Some(target) = self.get_target_by_name(target_name) else {
            return false;
        };
        if !target.has_output(TargetType::Subsonic) {
            return false;
        }
        let Some(input_names) = self.get_source_inputs_by_target_by_name(target_name) else {
            return false;
        };
        self.inputs
            .iter()
            .filter(|input| input_names.contains(&input.name))
            .any(|input| input.input_type.feeds_subsonic())
    }

    /// Whether any target carries visible music. The music index
    /// exists only while this holds.
    pub fn any_target_has_music(&self) -> bool {
        self.sources.iter().flat_map(|source| &source.targets).any(|target| self.target_has_music(&target.name))
    }

    /// Returns the targets that were specified as parameters.
    /// If invalid targets are found, the program will be terminated.
    /// The return value has `enabled` set to true, if selective targets should be processed, otherwise false.
    ///
    /// * `target_args` the program parameters given with `-target` parameter.
    /// * `sources` configured sources in config file
    ///
    pub fn validate_targets(&self, target_args: Option<&Vec<String>>) -> Result<ProcessTargets, TuliproxError> {
        let mut enabled = true;
        let inputs: Vec<u16> = self.inputs.iter().map(|i| i.id).collect();
        let mut targets: Vec<u16> = vec![];
        let mut target_names: Vec<String> = vec![];
        if let Some(user_targets) = target_args {
            let mut check_targets: HashMap<String, u16> = user_targets.iter().map(|t| (t.to_lowercase(), 0)).collect();
            for source in &self.sources {
                for target in &source.targets {
                    for user_target in user_targets {
                        let key = user_target.to_lowercase();
                        if target.name.eq_ignore_ascii_case(key.as_str()) {
                            targets.push(target.id);
                            target_names.push(target.name.clone());
                            if let Some(value) = check_targets.get(key.as_str()) {
                                check_targets.insert(key, value.saturating_add(1));
                            }
                        }
                    }
                }
            }

            let missing_targets: Vec<String> =
                check_targets.iter().filter(|&(_, v)| *v == 0).map(|(k, _)| k.clone()).collect();
            if !missing_targets.is_empty() {
                return Err(TuliproxError::ConfigSource(format!("No target found for {}", missing_targets.join(", "))));
            }
            // let processing_targets: Vec<String> = check_targets.iter().filter(|&(_, v)| *v != 0).map(|(k, _)| k.to_string()).collect();
            // info!("Processing targets {}", processing_targets.join(", "));
        } else {
            enabled = false;
        }

        Ok(ProcessTargets { enabled, inputs, targets, target_names })
    }

    pub fn get_unique_target_names(&self) -> HashSet<Cow<'_, str>> {
        let mut seen_names = HashSet::new();
        for source in &self.sources {
            for target in &source.targets {
                // check the target name is unique
                let target_name = Cow::Borrowed(target.name.as_str());
                seen_names.insert(target_name);
            }
        }
        seen_names
    }

    pub fn get_input_files(&self) -> HashSet<PathBuf> {
        let mut file_names = HashSet::new();
        for file in &self.batch_files {
            file_names.insert(file.clone());
        }
        file_names
    }

    pub fn get_input_by_name(&self, name: &Arc<str>) -> Option<&Arc<ConfigInput>> {
        self.inputs.iter().find(|i| &i.name == name)
    }

    /// Resolves a member name, an input name or one of its alias names, to the owning input.
    ///
    /// A playlist item carries the name of the account that fetched it, so an item fetched through an
    /// alias names the alias. Only the owning input holds the configuration the item inherits.
    pub fn get_input_by_member_name(&self, member_name: &str) -> Option<&Arc<ConfigInput>> {
        let owner = self.group_lookup.get(member_name).map_or(member_name, AsRef::as_ref);
        self.inputs.iter().find(|input| input.name.as_ref() == owner).or_else(|| {
            // The lookup only holds accounts that are switched on.
            let has_alias = |input: &&Arc<ConfigInput>| {
                input.aliases.iter().flatten().any(|alias| alias.name.as_ref() == member_name)
            };
            self.inputs.iter().find(has_alias)
        })
    }

    pub fn get_provider_by_name(&self, name: &str) -> Option<&Arc<ConfigProvider>> {
        self.provider.iter().find(|p| p.name.as_ref() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigProvider, SourcesConfig};
    use shared::model::{
        ConfigInputAliasDto, ConfigInputDto, ConfigProviderDto, ConfigSourceDto, ConfigTargetDto,
        ProviderUrlSelectionPolicy, SourcesConfigDto,
    };
    use std::net::IpAddr;

    fn sources_dto() -> SourcesConfigDto {
        SourcesConfigDto {
            templates: None,
            epg_sources: None,
            provider: None,
            inputs: vec![ConfigInputDto {
                name: "first-input".into(),
                url: "https://provider.example/playlist.m3u".to_string(),
                ..ConfigInputDto::default()
            }],
            sources: Vec::new(),
        }
    }

    #[test]
    fn get_target_by_name_finds_targets_of_every_source() {
        let mut dto = sources_dto();
        let target = |id: u16, name: &str| ConfigTargetDto { id, name: name.to_string(), ..ConfigTargetDto::default() };
        dto.sources = vec![
            ConfigSourceDto { inputs: vec!["first-input".into()], targets: vec![target(1, "Main TV")] },
            ConfigSourceDto {
                inputs: vec!["first-input".into()],
                targets: vec![target(2, "Kids"), target(3, "Sport")],
            },
        ];
        let sources = SourcesConfig::try_from(&dto).expect("sources load");

        assert_eq!(sources.get_target_by_name("Main TV").map(|found| found.id), Some(1));
        assert_eq!(sources.get_target_by_name("Sport").map(|found| found.id), Some(3));
        assert!(sources.get_target_by_name("sport").is_none());
        assert!(sources.get_target_by_name("Unknown").is_none());
    }

    /// A duplicate member name silently resolves to whichever entry was inserted last, so a request
    /// would run against another input.
    #[test]
    fn duplicate_input_names_fail_the_config_load() {
        let mut dto = sources_dto();
        dto.inputs.push(ConfigInputDto {
            name: "first-input".into(),
            url: "https://other.example/playlist.m3u".to_string(),
            ..ConfigInputDto::default()
        });

        let error = SourcesConfig::try_from(&dto).expect_err("duplicate input name must be rejected");

        assert!(error.to_string().contains("input names should be unique"), "{error}");
    }

    #[test]
    fn duplicate_alias_names_fail_the_config_load() {
        let mut dto = sources_dto();
        dto.inputs[0].aliases = Some(vec![ConfigInputAliasDto {
            name: "shared-alias".into(),
            url: "https://provider.example/alias.m3u".to_string(),
            ..ConfigInputAliasDto::default()
        }]);
        dto.inputs.push(ConfigInputDto {
            name: "second-input".into(),
            url: "https://second.example/playlist.m3u".to_string(),
            aliases: Some(vec![ConfigInputAliasDto {
                name: "shared-alias".into(),
                url: "https://second.example/alias.m3u".to_string(),
                ..ConfigInputAliasDto::default()
            }]),
            ..ConfigInputDto::default()
        });

        let error = SourcesConfig::try_from(&dto).expect_err("duplicate alias name must be rejected");

        assert!(error.to_string().contains("input alias names should be unique"), "{error}");
    }

    #[test]
    fn an_alias_name_colliding_with_an_input_name_fails_the_config_load() {
        let mut dto = sources_dto();
        dto.inputs.push(ConfigInputDto {
            name: "second-input".into(),
            url: "https://second.example/playlist.m3u".to_string(),
            aliases: Some(vec![ConfigInputAliasDto {
                name: "first-input".into(),
                url: "https://second.example/alias.m3u".to_string(),
                ..ConfigInputAliasDto::default()
            }]),
            ..ConfigInputDto::default()
        });

        let error = SourcesConfig::try_from(&dto).expect_err("alias shadowing an input name must be rejected");

        assert!(error.to_string().contains("already names an input"), "{error}");
    }

    #[test]
    fn distinct_member_names_load() {
        let mut dto = sources_dto();
        dto.inputs.push(ConfigInputDto {
            name: "second-input".into(),
            url: "https://second.example/playlist.m3u".to_string(),
            aliases: Some(vec![ConfigInputAliasDto {
                name: "second-alias".into(),
                url: "https://second.example/alias.m3u".to_string(),
                ..ConfigInputAliasDto::default()
            }]),
            ..ConfigInputDto::default()
        });

        let sources = SourcesConfig::try_from(&dto).expect("distinct member names must load");

        assert_eq!(sources.inputs.len(), 2);
        assert!(sources.group_lookup.contains_key("first-input"));
        assert!(sources.group_lookup.contains_key("second-input"));
    }

    #[test]
    fn hostnames_from_urls_preserve_definition_order() {
        let provider = ConfigProvider::from(&ConfigProviderDto {
            name: "p1".into(),
            urls: vec![
                "http://cdn-b.example.net".into(),
                "https://cdn-a.example.net/live".into(),
                "http://cdn-b.example.net/redundant".into(),
                "http://203.0.113.10".into(),
            ],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
            dns: None,
        });

        assert_eq!(
            provider.hostnames_from_urls(),
            vec!["cdn-b.example.net".to_string(), "cdn-a.example.net".to_string()]
        );
    }

    #[test]
    fn snapshot_resolved_ordered_matches_url_order_and_stable_extras() {
        let provider = ConfigProvider::from(&ConfigProviderDto {
            name: "p1".into(),
            urls: vec![
                "http://cdn-a.example.net".into(),
                "http://cdn-b.example.net".into(),
                "http://cdn-c.example.net".into(),
            ],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
            dns: None,
        });

        provider
            .store_resolved("cdn-c.example.net", vec!["203.0.113.30".parse::<IpAddr>().expect("ip parse should work")]);
        provider
            .store_resolved("cdn-a.example.net", vec!["203.0.113.10".parse::<IpAddr>().expect("ip parse should work")]);
        provider.store_resolved(
            "extra-b.example.net",
            vec!["203.0.113.50".parse::<IpAddr>().expect("ip parse should work")],
        );
        provider.store_resolved(
            "extra-a.example.net",
            vec!["203.0.113.40".parse::<IpAddr>().expect("ip parse should work")],
        );

        let ordered = provider.snapshot_resolved_ordered();
        let keys: Vec<_> = ordered.keys().cloned().collect();
        assert_eq!(
            keys,
            vec![
                "cdn-a.example.net".to_string(),
                "cdn-c.example.net".to_string(),
                "extra-a.example.net".to_string(),
                "extra-b.example.net".to_string(),
            ]
        );
    }

    #[test]
    fn provider_preserves_url_selection_policy_from_dto() {
        let provider = ConfigProvider::from(&ConfigProviderDto {
            name: "p1".into(),
            urls: vec!["http://primary.example.net".into(), "http://backup.example.net".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::RestartFromFirst,
            dns: None,
        });

        assert_eq!(provider.provider_url_selection_policy(), ProviderUrlSelectionPolicy::RestartFromFirst);
    }

    #[test]
    fn target_ref_is_resolution_semantics() {
        let mut dto = sources_dto();
        let target = |id: u16, name: &str| ConfigTargetDto { id, name: name.to_string(), ..ConfigTargetDto::default() };
        dto.sources = vec![ConfigSourceDto {
            inputs: vec!["first-input".into()],
            targets: vec![target(1, "target-a"), target(2, "target-b"), target(3, "2"), target(42, "target-d")],
        }];
        let sources = SourcesConfig::try_from(&dto).expect("sources load");
        let target_b = sources.get_target_by_name("target-b").expect("target-b exists");
        let target_d = sources.get_target_by_name("target-d").expect("target-d exists");

        // 1. Name match
        assert!(sources.target_ref_is(target_b, "target-b"));

        // 2. Other name
        assert!(!sources.target_ref_is(target_b, "target-a"));

        // 3. Numeric id match
        assert!(sources.target_ref_is(target_d, "42"));

        // 4. Numeric id of another target
        assert!(!sources.target_ref_is(target_d, "1"));

        // 5. Numeric string that is also a name of another target
        // "2" is the unique name of target id 3; target_b has id 2, but name takes precedence
        assert!(!sources.target_ref_is(target_b, "2"));

        // 6. Garbage
        assert!(!sources.target_ref_is(target_d, "not-a-valid-target-id-or-name"));
    }

    #[test]
    fn validate_targets_saturates_duplicate_match_counts() {
        let mut dto = sources_dto();
        dto.sources = vec![ConfigSourceDto {
            inputs: vec!["first-input".into()],
            targets: vec![ConfigTargetDto { id: 1, name: "Main TV".to_string(), ..ConfigTargetDto::default() }],
        }];
        let sources = SourcesConfig::try_from(&dto).expect("sources load");
        let count = usize::from(u16::MAX) + 1;
        let requested = vec!["Main TV".to_string(); count];

        let resolved = sources.validate_targets(Some(&requested)).expect("duplicate target count must not overflow");
        assert_eq!(resolved.targets.len(), count);
        assert_eq!(resolved.target_names.len(), count);
    }
}
