use crate::EventManager;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use log::{debug, log_enabled};
use shared::{
    model::{
        EventMessage, ProviderAccountIdentity, ProviderPoolEntry, ProviderPoolExhausted, ProviderPoolStrategy,
        ProviderPriorityFallback,
    },
    utils::{display_vec, sanitize_sensitive_info},
};
use std::{
    collections::HashMap,
    fmt,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
};
use tuliprox_core::{
    model::{
        is_input_expired, ConfigInput, ConfigInputFlags, GracePeriodOptions, ProviderAllocation, ProviderConfig,
        ProviderConfigConnection, ProviderConfigWrapper, ProviderConnectionChangeCallback,
    },
    utils::debug_if_enabled,
};
use tuliprox_repository::{provider_max_connections_for_account, ProviderAccountInfoSnapshot};

macro_rules! gen_provider_search {
    ($fn_name:ident, $field: ident, $crit_type:ty) => {
        fn $fn_name<'a>(
            criteria: $crit_type,
            providers: &'a [ProviderLineup],
        ) -> Option<(&'a ProviderLineup, &'a ProviderConfigWrapper)> {
            for lineup in providers {
                match lineup {
                    ProviderLineup::Single(single) => {
                        if &single.provider.$field == criteria {
                            return Some((lineup, &single.provider));
                        }
                    }
                    ProviderLineup::Multi(multi) => {
                        for group in &multi.providers {
                            match group {
                                ProviderPriorityGroup::SingleProviderGroup(single) => {
                                    if &single.$field == criteria {
                                        return Some((lineup, single));
                                    }
                                }
                                ProviderPriorityGroup::MultiProviderGroup(_, configs) => {
                                    for config in configs {
                                        if &config.$field == criteria {
                                            return Some((lineup, config));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            None
        }
    };
}

/// Connections in use and the connection limit, for `LeastConnections`. An unlimited account (limit 0)
/// counts as idle, so it is tried before limited accounts that are already loaded.
fn connection_share(provider: &ProviderConfigWrapper) -> (usize, usize) {
    let max = provider.max_connections();
    if max == 0 {
        (0, 1)
    } else {
        (provider.get_current_connections(), max)
    }
}

/// Orders two `(in use, limit)` shares by their fraction, exactly, without floating point.
fn compare_connection_share(a: (usize, usize), b: (usize, usize)) -> std::cmp::Ordering {
    (a.0 as u128 * b.1 as u128).cmp(&(b.0 as u128 * a.1 as u128))
}

/// Orders a priority group's accounts by the pool strategy. Round-robin keeps the declaration
/// order; the other strategies snapshot their ordering key once, before any account is tried.
fn ordered_providers(
    providers: &[ProviderConfigWrapper],
    strategy: ProviderPoolStrategy,
) -> Vec<&ProviderConfigWrapper> {
    match strategy {
        ProviderPoolStrategy::RoundRobin => providers.iter().collect(),
        ProviderPoolStrategy::LeastConnections => {
            // Snapshot every share once; the live counters change while the pool sorts.
            let mut shares: Vec<((usize, usize), &ProviderConfigWrapper)> =
                providers.iter().map(|p| (connection_share(p), p)).collect();
            shares.sort_by(|a, b| compare_connection_share(a.0, b.0));
            shares.into_iter().map(|(_, p)| p).collect()
        }
        ProviderPoolStrategy::EarliestExpiryFirst => {
            let mut order: Vec<&ProviderConfigWrapper> = providers.iter().collect();
            order.sort_by_key(|p| p.exp_date().unwrap_or(i64::MAX));
            order
        }
    }
}

/// Adds an account's live connections under the account's own name. Accounts with no
/// connections are skipped so the map only lists active accounts.
fn get_or_create_provider_connection(
    provider_connections: &DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>>,
    provider_name: &Arc<str>,
) -> Arc<std::sync::RwLock<ProviderConfigConnection>> {
    provider_connections
        .entry(provider_name.clone())
        .or_insert_with(|| Arc::new(std::sync::RwLock::new(ProviderConfigConnection::default())))
        .clone()
}

/// This manages different types of provider lineups:
///
/// `Single(SingleProviderLineup)`: A single provider.
/// `Multi(MultiProviderLineup)`: A set of providers grouped by priority.
#[derive(Debug)]
enum ProviderLineup {
    Single(SingleProviderLineup),
    Multi(MultiProviderLineup),
}

impl fmt::Display for ProviderLineup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderLineup::Single(lineup) => {
                write!(f, "SingleProviderLineup: {{ {} }}", lineup.provider)
            }
            ProviderLineup::Multi(lineup) => {
                write!(f, "MultiProviderLineup: {{")?;
                for (i, group) in lineup.providers.iter().enumerate() {
                    write!(f, "  Group {}: {}", i + 1, group)?;
                }
                write!(f, " }}")?;
                Ok(())
            }
        }
    }
}

impl ProviderLineup {
    /// Which priority group holds `provider_name`, and how many groups there
    /// are. `None` when the lineup does not contain it.
    ///
    /// A `Single` lineup has exactly one group, so it can never report a
    /// fallback.
    fn priority_group_of(&self, provider_name: &Arc<str>) -> Option<(usize, usize)> {
        match self {
            Self::Single(single) => (&single.provider.name == provider_name).then_some((0, 1)),
            Self::Multi(multi) => {
                let count = multi.providers.len();
                multi
                    .providers
                    .iter()
                    .position(|group| match group {
                        ProviderPriorityGroup::SingleProviderGroup(cfg) => &cfg.name == provider_name,
                        ProviderPriorityGroup::MultiProviderGroup(_, cfgs) => {
                            cfgs.iter().any(|cfg| &cfg.name == provider_name)
                        }
                    })
                    .map(|index| (index, count))
            }
        }
    }

    fn provider_names(&self) -> Vec<Arc<str>> {
        match self {
            ProviderLineup::Single(lineup) => vec![lineup.provider.name.clone()],
            ProviderLineup::Multi(lineup) => lineup.provider_names(),
        }
    }

    fn get_next(&self, grace_period_timeout_secs: u64) -> Option<Arc<ProviderConfig>> {
        match self {
            ProviderLineup::Single(lineup) => lineup.get_next(grace_period_timeout_secs),
            ProviderLineup::Multi(lineup) => lineup.get_next(grace_period_timeout_secs),
        }
    }

    fn acquire_excluding(
        &self,
        with_grace: bool,
        grace_period_timeout_secs: u64,
        excluded_providers: &std::collections::HashSet<Arc<str>>,
    ) -> ProviderAllocation {
        match self {
            ProviderLineup::Single(lineup) => {
                if excluded_providers.contains(&lineup.provider.name) {
                    ProviderAllocation::Exhausted
                } else {
                    lineup.acquire(with_grace, grace_period_timeout_secs)
                }
            }
            ProviderLineup::Multi(lineup) => {
                lineup.acquire_excluding(with_grace, grace_period_timeout_secs, excluded_providers)
            }
        }
    }

    fn probe_excluding(
        &self,
        with_grace: bool,
        grace_period_timeout_secs: u64,
        excluded_providers: &std::collections::HashSet<Arc<str>>,
    ) -> ProviderAllocation {
        match self {
            ProviderLineup::Single(lineup) => {
                if excluded_providers.contains(&lineup.provider.name) {
                    ProviderAllocation::Exhausted
                } else {
                    lineup.probe(with_grace, grace_period_timeout_secs)
                }
            }
            ProviderLineup::Multi(lineup) => {
                lineup.probe_excluding(with_grace, grace_period_timeout_secs, excluded_providers)
            }
        }
    }
}

/// Handles a single provider and ensures safe allocation/release of connections.
#[derive(Debug)]
struct SingleProviderLineup {
    provider: ProviderConfigWrapper,
}

impl SingleProviderLineup {
    #[cfg(test)]
    fn new(
        cfg: &ConfigInput,
        connection: Arc<std::sync::RwLock<ProviderConfigConnection>>,
        connection_change: &ProviderConnectionChangeCallback,
    ) -> Self {
        Self::new_with_account_info(cfg, connection, connection_change, None)
    }

    fn new_with_account_info(
        cfg: &ConfigInput,
        connection: Arc<std::sync::RwLock<ProviderConfigConnection>>,
        connection_change: &ProviderConnectionChangeCallback,
        account_info: Option<&ProviderAccountInfoSnapshot>,
    ) -> Self {
        let provider_max = account_info
            .and_then(|snap| provider_max_connections_for_account(snap, &cfg.name, &cfg.name, cfg.account_identity()));
        Self {
            provider: ProviderConfigWrapper::new(ProviderConfig::new_with_provider_max(
                cfg,
                connection,
                Arc::clone(connection_change),
                provider_max,
            )),
        }
    }

    /// Tries the allocation passes in order: (no grace, honor cooldown), (no grace, ignore it),
    /// (grace, honor it), (grace, ignore it). Grace passes run only when `with_grace` is set.
    fn scan<T>(with_grace: bool, mut select: impl FnMut(bool, bool) -> Option<T>) -> Option<T> {
        for (grace, honor_cooldown) in [(false, true), (false, false), (true, true), (true, false)] {
            if grace && !with_grace {
                continue;
            }
            if let Some(item) = select(grace, honor_cooldown) {
                return Some(item);
            }
        }
        None
    }

    fn get_next(&self, grace_period_timeout_secs: u64) -> Option<Arc<ProviderConfig>> {
        Self::scan(false, |grace, honor_cooldown| {
            self.provider.get_next(grace, grace_period_timeout_secs, honor_cooldown)
        })
    }

    fn acquire(&self, with_grace: bool, grace_period_timeout_secs: u64) -> ProviderAllocation {
        Self::scan(with_grace, |grace, honor_cooldown| {
            let allocation = self.provider.try_allocate(grace, grace_period_timeout_secs, honor_cooldown);
            (!matches!(allocation, ProviderAllocation::Exhausted)).then_some(allocation)
        })
        .unwrap_or(ProviderAllocation::Exhausted)
    }

    fn probe(&self, with_grace: bool, grace_period_timeout_secs: u64) -> ProviderAllocation {
        Self::scan(with_grace, |grace, honor_cooldown| {
            let allocation = self.provider.probe_capacity(grace, grace_period_timeout_secs, honor_cooldown);
            (!matches!(allocation, ProviderAllocation::Exhausted)).then_some(allocation)
        })
        .unwrap_or(ProviderAllocation::Exhausted)
    }

    #[cfg(test)]
    fn release(&self, provider_name: &Arc<str>) {
        if &self.provider.name == provider_name {
            self.provider.release();
        }
    }
}

/// Manages provider groups based on priority:
///
/// `SingleProviderGroup(ProviderConfig)`: A single provider.
/// `MultiProviderGroup(AtomicUsize, Vec<ProviderConfig>)`: A list of providers with a priority index.
#[derive(Debug)]
enum ProviderPriorityGroup {
    SingleProviderGroup(ProviderConfigWrapper),
    MultiProviderGroup(AtomicUsize, Vec<ProviderConfigWrapper>),
}

impl fmt::Display for ProviderPriorityGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderPriorityGroup::SingleProviderGroup(p) => {
                write!(f, "Single({p})")
            }
            ProviderPriorityGroup::MultiProviderGroup(_, providers) => {
                write!(f, "Multi({})", display_vec(providers))
            }
        }
    }
}

/// Manages multiple providers, ensuring that connections are allocated in a round-robin manner based on priority.
#[derive(Debug)]
struct MultiProviderLineup {
    name: Arc<str>,
    providers: Vec<ProviderPriorityGroup>,
    pool_strategy: ProviderPoolStrategy,
}

impl MultiProviderLineup {
    #[cfg(test)]
    pub fn new(
        cfg_input: &ConfigInput,
        provider_connections: &DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>>,
        connection_change: &ProviderConnectionChangeCallback,
    ) -> Self {
        Self::new_with_account_info(cfg_input, provider_connections, connection_change, None)
    }

    pub fn new_with_account_info(
        cfg_input: &ConfigInput,
        provider_connections: &DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>>,
        connection_change: &ProviderConnectionChangeCallback,
        account_info: Option<&ProviderAccountInfoSnapshot>,
    ) -> Self {
        let input_connection = get_or_create_provider_connection(provider_connections, &cfg_input.name);
        let root_provider_max = account_info.and_then(|snap| {
            provider_max_connections_for_account(snap, &cfg_input.name, &cfg_input.name, cfg_input.account_identity())
        });
        let mut inputs = vec![ProviderConfigWrapper::new(ProviderConfig::new_with_provider_max(
            cfg_input,
            input_connection,
            Arc::clone(connection_change),
            root_provider_max,
        ))];
        if let Some(aliases) = cfg_input.get_enabled_aliases() {
            for alias in aliases {
                let alias_connection = get_or_create_provider_connection(provider_connections, &alias.name);
                let alias_provider_max = account_info.and_then(|snap| {
                    provider_max_connections_for_account(snap, &cfg_input.name, &alias.name, alias.account_identity())
                });
                inputs.push(ProviderConfigWrapper::new(ProviderConfig::new_alias_with_provider_max(
                    cfg_input,
                    alias,
                    alias_connection,
                    Arc::clone(connection_change),
                    alias_provider_max,
                )));
            }
        }
        let mut providers = HashMap::new();
        for provider in inputs {
            let priority = provider.get_priority();
            providers.entry(priority).or_insert_with(Vec::new).push(provider);
        }
        let mut values: Vec<(i16, Vec<ProviderConfigWrapper>)> = providers.into_iter().collect();
        values.sort_by_key(|(p1, _)| *p1);
        let providers: Vec<ProviderPriorityGroup> = values
            .into_iter()
            .map(|(_, mut group)| {
                if group.len() > 1 {
                    ProviderPriorityGroup::MultiProviderGroup(AtomicUsize::new(0), group)
                } else {
                    ProviderPriorityGroup::SingleProviderGroup(group.remove(0))
                }
            })
            .collect();

        let pool_strategy = cfg_input.options.as_ref().map_or_else(ProviderPoolStrategy::default, |o| o.pool_strategy);
        Self { name: cfg_input.name.clone(), providers, pool_strategy }
    }

    fn provider_names(&self) -> Vec<Arc<str>> {
        let mut names = Vec::new();
        for group in &self.providers {
            match group {
                ProviderPriorityGroup::SingleProviderGroup(provider) => names.push(provider.name.clone()),
                ProviderPriorityGroup::MultiProviderGroup(_, providers) => {
                    names.extend(providers.iter().map(|provider| provider.name.clone()));
                }
            }
        }
        names
    }

    /// Attempts to acquire the next available provider from a priority group. Round-robin rotates through the
    /// group; the other strategies order the group's accounts before trying them in turn.
    fn acquire_next_provider_from_group(
        priority_group: &ProviderPriorityGroup,
        grace: bool,
        grace_period_timeout_secs: u64,
        strategy: ProviderPoolStrategy,
        honor_cooldown: bool,
        excluded_providers: &std::collections::HashSet<Arc<str>>,
    ) -> ProviderAllocation {
        match priority_group {
            ProviderPriorityGroup::SingleProviderGroup(p) => {
                if excluded_providers.contains(&p.name) {
                    return ProviderAllocation::Exhausted;
                }
                let result = p.try_allocate(grace, grace_period_timeout_secs, honor_cooldown);
                if !matches!(result, ProviderAllocation::Exhausted) {
                    return result;
                }
            }
            ProviderPriorityGroup::MultiProviderGroup(index, pg) => {
                let provider_count = pg.len();
                if grace && strategy == ProviderPoolStrategy::RoundRobin {
                    for p in pg {
                        if excluded_providers.contains(&p.name) {
                            continue;
                        }
                        let result = p.try_allocate(true, grace_period_timeout_secs, honor_cooldown);
                        if !matches!(result, ProviderAllocation::Exhausted) {
                            return result;
                        }
                    }
                    return ProviderAllocation::Exhausted;
                }

                if strategy != ProviderPoolStrategy::RoundRobin {
                    for p in ordered_providers(pg, strategy) {
                        if excluded_providers.contains(&p.name) {
                            continue;
                        }
                        let result = p.try_allocate(grace, grace_period_timeout_secs, honor_cooldown);
                        if !matches!(result, ProviderAllocation::Exhausted) {
                            return result;
                        }
                    }
                    return ProviderAllocation::Exhausted;
                }

                let start = index.fetch_add(1, Ordering::AcqRel) % provider_count;
                let mut idx = start;

                loop {
                    let p = &pg[idx];
                    if !excluded_providers.contains(&p.name) {
                        let result = p.try_allocate(grace, grace_period_timeout_secs, honor_cooldown);
                        if !matches!(result, ProviderAllocation::Exhausted) {
                            index.store((idx + 1) % provider_count, Ordering::Release);
                            return result;
                        }
                    }

                    idx = (idx + 1) % provider_count;

                    // loop finished
                    if idx == start {
                        break;
                    }
                }

                index.store(idx, Ordering::Release);
            }
        }
        ProviderAllocation::Exhausted
    }

    fn probe_next_provider_from_group(
        priority_group: &ProviderPriorityGroup,
        grace: bool,
        grace_period_timeout_secs: u64,
        honor_cooldown: bool,
        excluded_providers: &std::collections::HashSet<Arc<str>>,
    ) -> ProviderAllocation {
        match priority_group {
            ProviderPriorityGroup::SingleProviderGroup(p) => {
                if excluded_providers.contains(&p.name) {
                    return ProviderAllocation::Exhausted;
                }
                let result = p.probe_capacity(grace, grace_period_timeout_secs, honor_cooldown);
                if !matches!(result, ProviderAllocation::Exhausted) {
                    return result;
                }
            }
            ProviderPriorityGroup::MultiProviderGroup(index, pg) => {
                let provider_count = pg.len();
                if provider_count == 0 {
                    return ProviderAllocation::Exhausted;
                }
                if grace {
                    for p in pg {
                        if excluded_providers.contains(&p.name) {
                            continue;
                        }
                        let result = p.probe_capacity(true, grace_period_timeout_secs, honor_cooldown);
                        if !matches!(result, ProviderAllocation::Exhausted) {
                            return result;
                        }
                    }
                    return ProviderAllocation::Exhausted;
                }

                let start = index.load(Ordering::Acquire) % provider_count;
                let mut idx = start;

                loop {
                    let p = &pg[idx];
                    if !excluded_providers.contains(&p.name) {
                        let result = p.probe_capacity(grace, grace_period_timeout_secs, honor_cooldown);
                        if !matches!(result, ProviderAllocation::Exhausted) {
                            return result;
                        }
                    }

                    idx = (idx + 1) % provider_count;

                    if idx == start {
                        break;
                    }
                }
            }
        }
        ProviderAllocation::Exhausted
    }

    // Used for redirect to cyclce through provider
    fn get_next_provider_from_group(
        priority_group: &ProviderPriorityGroup,
        grace: bool,
        grace_period_timeout_secs: u64,
        honor_cooldown: bool,
        strategy: ProviderPoolStrategy,
    ) -> Option<Arc<ProviderConfig>> {
        match priority_group {
            ProviderPriorityGroup::SingleProviderGroup(p) => {
                return p.get_next(grace, grace_period_timeout_secs, honor_cooldown);
            }
            ProviderPriorityGroup::MultiProviderGroup(index, pg) => {
                if strategy != ProviderPoolStrategy::RoundRobin {
                    for p in ordered_providers(pg, strategy) {
                        let result = p.get_next(grace, grace_period_timeout_secs, honor_cooldown);
                        if result.is_some() {
                            return result;
                        }
                    }
                    return None;
                }
                let provider_count = pg.len();
                let start = index.fetch_add(1, Ordering::AcqRel) % provider_count;
                let mut idx = start;

                loop {
                    let p = &pg[idx];
                    let result = p.get_next(grace, grace_period_timeout_secs, honor_cooldown);
                    if result.is_some() {
                        index.store((idx + 1) % provider_count, Ordering::Release);
                        return result;
                    }

                    idx = (idx + 1) % provider_count;

                    // loop finished
                    if idx == start {
                        break;
                    }
                }

                index.store(idx, Ordering::Release);
            }
        }
        None
    }

    /// Attempts to acquire a provider from the lineup based on priority and availability.
    #[cfg(test)]
    fn acquire(&self, with_grace: bool, grace_period_timeout_secs: u64) -> ProviderAllocation {
        self.acquire_excluding(with_grace, grace_period_timeout_secs, &std::collections::HashSet::new())
    }

    /// Scans the pool in pass order: (no grace, honor cooldown), (no grace, ignore it),
    /// (grace, honor it), (grace, ignore it), scanning priority groups from highest to lowest
    /// within each pass. A free cooling account therefore wins over a grace slot on a busy
    /// account, and a cooldown never refuses a stream that pool capacity allows.
    fn scan_with_cooldown_fallback<T>(
        &self,
        with_grace: bool,
        mut select: impl FnMut(&ProviderPriorityGroup, bool, bool) -> Option<T>,
    ) -> Option<T> {
        for (grace, honor_cooldown) in [(false, true), (false, false), (true, true), (true, false)] {
            if grace && !with_grace {
                continue;
            }
            for priority_group in &self.providers {
                if let Some(item) = select(priority_group, grace, honor_cooldown) {
                    return Some(item);
                }
            }
        }
        None
    }

    fn acquire_excluding(
        &self,
        with_grace: bool,
        grace_period_timeout_secs: u64,
        excluded_providers: &std::collections::HashSet<Arc<str>>,
    ) -> ProviderAllocation {
        self.scan_with_cooldown_fallback(with_grace, |priority_group, grace, honor_cooldown| {
            let allocation = Self::acquire_next_provider_from_group(
                priority_group,
                grace,
                grace_period_timeout_secs,
                self.pool_strategy,
                honor_cooldown,
                excluded_providers,
            );
            (!matches!(allocation, ProviderAllocation::Exhausted)).then_some(allocation)
        })
        .unwrap_or(ProviderAllocation::Exhausted)
    }

    fn probe_excluding(
        &self,
        with_grace: bool,
        grace_period_timeout_secs: u64,
        excluded_providers: &std::collections::HashSet<Arc<str>>,
    ) -> ProviderAllocation {
        self.scan_with_cooldown_fallback(with_grace, |priority_group, grace, honor_cooldown| {
            let allocation = Self::probe_next_provider_from_group(
                priority_group,
                grace,
                grace_period_timeout_secs,
                honor_cooldown,
                excluded_providers,
            );
            (!matches!(allocation, ProviderAllocation::Exhausted)).then_some(allocation)
        })
        .unwrap_or(ProviderAllocation::Exhausted)
    }

    // It is intended to use with redirects to cycle through providers.
    fn get_next(&self, grace_period_timeout_secs: u64) -> Option<Arc<ProviderConfig>> {
        self.scan_with_cooldown_fallback(true, |priority_group, grace, honor_cooldown| {
            Self::get_next_provider_from_group(
                priority_group,
                grace,
                grace_period_timeout_secs,
                honor_cooldown,
                self.pool_strategy,
            )
        })
    }

    #[cfg(test)]
    fn release(&self, provider_name: &Arc<str>) {
        for g in &self.providers {
            match g {
                ProviderPriorityGroup::SingleProviderGroup(pc) => {
                    if &pc.name == provider_name {
                        pc.release();
                        break;
                    }
                }
                ProviderPriorityGroup::MultiProviderGroup(_, group) => {
                    for pc in group {
                        if &pc.name == provider_name {
                            pc.release();
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Accounts that can take streams: a disabled or expired account cannot take over from one in cooldown.
    fn usable_account_count(&self) -> usize {
        self.providers
            .iter()
            .map(|group| match group {
                ProviderPriorityGroup::SingleProviderGroup(provider) => usize::from(provider.is_usable()),
                ProviderPriorityGroup::MultiProviderGroup(_, providers) => {
                    providers.iter().filter(|provider| provider.is_usable()).count()
                }
            })
            .sum()
    }

    /// Calls `action` for the account of this pool with the given name and identity.
    fn for_each_account_named(
        &self,
        provider_name: &str,
        identity: ProviderAccountIdentity,
        action: &impl Fn(&ProviderConfigWrapper),
    ) {
        for group in &self.providers {
            match group {
                ProviderPriorityGroup::SingleProviderGroup(provider) => {
                    if provider.name.as_ref() == provider_name && provider.account_identity() == identity {
                        action(provider);
                    }
                }
                ProviderPriorityGroup::MultiProviderGroup(_, providers) => {
                    for provider in providers
                        .iter()
                        .filter(|p| p.name.as_ref() == provider_name && p.account_identity() == identity)
                    {
                        action(provider);
                    }
                }
            }
        }
    }
}

pub struct ProviderLineupManager {
    grace_period_millis: AtomicU64,
    grace_period_timeout_secs: AtomicU64,
    snapshot: Arc<ArcSwap<LineupSnapshot>>,
    provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>>,
    event_manager: Arc<EventManager>,
    provider_account_info: std::sync::OnceLock<Arc<ArcSwap<ProviderAccountInfoSnapshot>>>,
    /// Which priority group last served each input, so a fallback is reported
    /// on transition rather than once per allocation.
    served_priority_group: DashMap<Arc<str>, usize>,
    pub account_health_changed: tokio::sync::Notify,
}

#[derive(Debug)]
struct LineupSnapshot {
    inputs: Vec<Arc<ConfigInput>>,
    providers: Vec<ProviderLineup>,
}

impl ProviderLineupManager {
    pub fn new(
        inputs: Vec<Arc<ConfigInput>>,
        grace_period_options: GracePeriodOptions,
        event_manager: &Arc<EventManager>,
    ) -> Self {
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineups =
            inputs.iter().map(|i| Self::create_lineup(i, &provider_connections, event_manager, None)).collect();
        Self {
            grace_period_millis: AtomicU64::new(grace_period_options.period_millis),
            grace_period_timeout_secs: AtomicU64::new(grace_period_options.timeout_secs),
            snapshot: Arc::new(ArcSwap::from_pointee(LineupSnapshot { inputs, providers: lineups })),
            provider_connections,
            event_manager: Arc::clone(event_manager),
            provider_account_info: std::sync::OnceLock::new(),
            served_priority_group: DashMap::new(),
            account_health_changed: tokio::sync::Notify::new(),
        }
    }

    /// Lets tests stall a lineup rebuild on the runtime state of one provider.
    #[cfg(test)]
    pub(crate) fn connection_state(&self, name: &Arc<str>) -> Option<Arc<std::sync::RwLock<ProviderConfigConnection>>> {
        self.provider_connections.get(name).map(|entry| Arc::clone(entry.value()))
    }

    pub fn set_provider_account_info(&self, snapshot: Arc<ArcSwap<ProviderAccountInfoSnapshot>>) {
        let _ = self.provider_account_info.set(snapshot);
    }

    fn create_lineup(
        cfg_input: &ConfigInput,
        provider_connections: &DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>>,
        event_manager: &Arc<EventManager>,
        account_info: Option<&ProviderAccountInfoSnapshot>,
    ) -> ProviderLineup {
        let event_manager = Arc::clone(event_manager);
        let on_connection_change: ProviderConnectionChangeCallback =
            Arc::new(move |name: &Arc<str>, connections: usize| {
                event_manager.send_event(EventMessage::ActiveProvider(Arc::clone(name), connections));
            });

        if cfg_input.has_enabled_aliases() {
            ProviderLineup::Multi(MultiProviderLineup::new_with_account_info(
                cfg_input,
                provider_connections,
                &on_connection_change,
                account_info,
            ))
        } else {
            let connection = get_or_create_provider_connection(provider_connections, &cfg_input.name);
            ProviderLineup::Single(SingleProviderLineup::new_with_account_info(
                cfg_input,
                connection,
                &on_connection_change,
                account_info,
            ))
        }
    }

    /// Records an observation and returns the merged entry queued for persistence,
    /// or `None` when it is unknown or repeats the already persisted state.
    pub fn observe_account(
        &self,
        mut observation: tuliprox_core::model::ProviderAccountObservation,
    ) -> Option<tuliprox_core::model::ProviderAccountObservation> {
        let snapshot = self.snapshot.load();
        let identity_matches = Self::get_provider_config_by_name(&observation.name, &snapshot.providers)
            .is_some_and(|(_, config)| config.account_identity() == observation.identity);
        if !identity_matches {
            return None;
        }
        let connection = self.provider_connections.get(&observation.name).map(|entry| Arc::clone(entry.value()))?;
        let mut state = connection.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = state.health_status.as_ref().filter(|old| old.identity == observation.identity) {
            observation.status = observation.status.or(previous.status);
            observation.exp_date = observation.exp_date.or(previous.exp_date);
        }
        if state.pending_health.is_none()
            && state.health_status.as_ref().is_some_and(|old| old.same_state(&observation))
        {
            return None;
        }
        if observation.is_blocked()
            || observation.status.is_some()
            || state.health_status.as_ref().is_none_or(|previous| previous.identity != observation.identity)
        {
            state.health_status = Some(observation.clone());
        }
        state.pending_health = Some(observation.clone());
        drop(state);
        self.account_health_changed.notify_one();
        Some(observation)
    }

    pub fn pending_account_observations(&self) -> Vec<tuliprox_core::model::ProviderAccountObservation> {
        self.provider_connections
            .iter()
            .filter_map(|entry| {
                entry.value().read().unwrap_or_else(std::sync::PoisonError::into_inner).pending_health.clone()
            })
            .collect()
    }

    /// True while exactly this observation still awaits persistence; renewals and newer
    /// observations replace or clear it.
    pub fn is_observation_pending(&self, observation: &tuliprox_core::model::ProviderAccountObservation) -> bool {
        self.provider_connections.get(&observation.name).map(|entry| Arc::clone(entry.value())).is_some_and(
            |connection| {
                connection
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pending_health
                    .as_ref()
                    .is_some_and(|pending| pending.same_state(observation))
            },
        )
    }

    pub fn acknowledge_account_observation(&self, observation: &tuliprox_core::model::ProviderAccountObservation) {
        if let Some(connection) =
            self.provider_connections.get(&observation.name).map(|entry| Arc::clone(entry.value()))
        {
            let mut state = connection.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.pending_health.as_ref().is_some_and(|current| current.same_state(observation)) {
                state.pending_health = None;
            }
        }
    }

    /// Asks the expiry worker to check the account; it decides whether its throttle allows a request.
    pub fn request_account_probe(&self, name: &Arc<str>) {
        let Some(connection) = self.provider_connections.get(name).map(|entry| Arc::clone(entry.value())) else {
            return;
        };
        let mut state = connection.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !std::mem::replace(&mut state.probe_requested, true) {
            drop(state);
            self.account_health_changed.notify_one();
        }
    }

    pub fn is_account_probe_requested(&self, name: &Arc<str>) -> bool {
        self.provider_connections.get(name).map(|entry| Arc::clone(entry.value())).is_some_and(|connection| {
            connection.read().unwrap_or_else(std::sync::PoisonError::into_inner).probe_requested
        })
    }

    pub fn clear_account_probe(&self, name: &Arc<str>) {
        if let Some(connection) = self.provider_connections.get(name).map(|entry| Arc::clone(entry.value())) {
            connection.write().unwrap_or_else(std::sync::PoisonError::into_inner).probe_requested = false;
        }
    }

    pub fn forget_account_health(&self, name: &Arc<str>) {
        if let Some(connection) = self.provider_connections.get(name).map(|entry| Arc::clone(entry.value())) {
            let mut state = connection.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.health_status = None;
            state.pending_health = None;
            state.probe_requested = false;
            // A changed account starts without the previous account's cooldown.
            state.clear_transient_failures();
        }
    }

    fn has_pending_health(&self, name: &Arc<str>) -> bool {
        self.provider_connections.get(name).map(|entry| Arc::clone(entry.value())).is_some_and(|connection| {
            connection.read().unwrap_or_else(std::sync::PoisonError::into_inner).pending_health.is_some()
        })
    }

    /// Changed credentials always reset health; a manual re-enable only when no observation awaits persistence.
    fn should_forget_health(&self, name: &Arc<str>, reenabled: bool, credentials_changed: bool) -> bool {
        credentials_changed || (reenabled && !self.has_pending_health(name))
    }

    fn pool_strategy_of(input: &ConfigInput) -> ProviderPoolStrategy {
        input.options.as_ref().map_or_else(ProviderPoolStrategy::default, |o| o.pool_strategy)
    }

    fn auto_lower_of(input: &ConfigInput) -> bool {
        input.options.as_ref().is_some_and(|opts| opts.flags.contains(ConfigInputFlags::AutoLowerMaxConnections))
    }

    fn inputs_differ(a: &ConfigInput, b: &ConfigInput) -> bool {
        if a.account_disabled != b.account_disabled
            || a.account_disabled_reason != b.account_disabled_reason
            || a.enabled != b.enabled
            || a.max_connections != b.max_connections
            || a.priority != b.priority
            || a.input_type != b.input_type
            || a.username != b.username
            || a.password != b.password
            || a.url != b.url
            || a.exp_date != b.exp_date
            || a.stalker != b.stalker
            || Self::pool_strategy_of(a) != Self::pool_strategy_of(b)
            || Self::auto_lower_of(a) != Self::auto_lower_of(b)
        {
            return true;
        }

        match (&a.aliases, &b.aliases) {
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => return true,
            (Some(a_aliases), Some(b_aliases)) => {
                if a_aliases.len() != b_aliases.len() {
                    return true;
                }

                for b_alias in b_aliases {
                    let Some(a_alias) = a_aliases.iter().find(|a| a.name == b_alias.name) else {
                        return true;
                    };

                    if a_alias.max_connections != b_alias.max_connections
                        || a_alias.enabled != b_alias.enabled
                        || a_alias.account_disabled_reason != b_alias.account_disabled_reason
                        || a_alias.priority != b_alias.priority
                        || a_alias.username != b_alias.username
                        || a_alias.password != b_alias.password
                        || a_alias.url != b_alias.url
                        || a_alias.exp_date != b_alias.exp_date
                        || a_alias.stalker != b_alias.stalker
                    {
                        return true;
                    }
                }
            }
        }

        false
    }

    fn effective_limits_differ(
        new_input: &ConfigInput,
        providers: &[ProviderLineup],
        account_info: Option<&ProviderAccountInfoSnapshot>,
    ) -> bool {
        let panel_api_enabled = new_input.panel_api.as_ref().is_some_and(|panel| panel.enabled);
        let auto_lower = Self::auto_lower_of(new_input);
        let root_provider_max = account_info.and_then(|snap| {
            provider_max_connections_for_account(snap, &new_input.name, &new_input.name, new_input.account_identity())
        });
        let expected_root = ProviderConfig::effective_max_connections(
            &new_input.name,
            new_input.max_connections,
            root_provider_max,
            auto_lower,
            panel_api_enabled,
        );
        if Self::get_provider_config_by_name(&new_input.name, providers)
            .is_some_and(|(_, current)| current.max_connections() != expected_root)
        {
            return true;
        }
        if let Some(aliases) = new_input.get_enabled_aliases() {
            for alias in aliases {
                let alias_provider_max = account_info.and_then(|snap| {
                    provider_max_connections_for_account(snap, &new_input.name, &alias.name, alias.account_identity())
                });
                let expected_alias = ProviderConfig::effective_max_connections(
                    &alias.name,
                    alias.max_connections,
                    alias_provider_max,
                    auto_lower,
                    panel_api_enabled,
                );
                if Self::get_provider_config_by_name(&alias.name, providers)
                    .is_some_and(|(_, current)| current.max_connections() != expected_alias)
                {
                    return true;
                }
            }
        }
        false
    }

    fn has_changed(&self, new_inputs: &[Arc<ConfigInput>], account_info: Option<&ProviderAccountInfoSnapshot>) -> bool {
        let snapshot = self.snapshot.load();
        if snapshot.inputs.len() != new_inputs.len() {
            return true;
        }
        for new_input in new_inputs {
            let Some(old_input) = snapshot.inputs.iter().find(|i| i.name == new_input.name) else {
                return true;
            };

            if Self::inputs_differ(old_input.as_ref(), new_input.as_ref())
                || Self::effective_limits_differ(new_input.as_ref(), &snapshot.providers, account_info)
            {
                return true;
            }
        }

        false
    }

    pub fn update_config(&self, new_inputs: Vec<Arc<ConfigInput>>, grace_period_options: &GracePeriodOptions) {
        self.grace_period_millis.store(grace_period_options.period_millis, Ordering::Relaxed);
        self.grace_period_timeout_secs.store(grace_period_options.timeout_secs, Ordering::Relaxed);

        let account_info = self.provider_account_info.get().map(|snap| snap.load_full());
        if !self.has_changed(&new_inputs, account_info.as_deref()) {
            return;
        }

        {
            let previous = self.snapshot.load();
            for input in &new_inputs {
                let Some(old) = previous.inputs.iter().find(|old| old.name == input.name) else {
                    continue;
                };
                let root_reenabled = old.account_disabled && !input.account_disabled;
                if self.should_forget_health(
                    &input.name,
                    root_reenabled,
                    old.account_identity() != input.account_identity(),
                ) {
                    self.forget_account_health(&input.name);
                }
                for alias in input.aliases.iter().flatten() {
                    let Some(old_alias) = old.aliases.iter().flatten().find(|old_alias| old_alias.name == alias.name)
                    else {
                        continue;
                    };
                    let reenabled = alias.enabled && !old_alias.enabled;
                    let credentials_changed = old_alias.account_identity() != alias.account_identity();
                    if self.should_forget_health(&alias.name, reenabled, credentials_changed) {
                        self.forget_account_health(&alias.name);
                    }
                }
            }
        }

        let mut new_lineups: Vec<ProviderLineup> = Vec::with_capacity(new_inputs.len());
        for input in &new_inputs {
            new_lineups.push(Self::create_lineup(
                input,
                &self.provider_connections,
                &self.event_manager,
                account_info.as_deref(),
            ));
        }

        debug_if_enabled!("inputs {}", sanitize_sensitive_info(&display_vec(&new_inputs)));
        debug_if_enabled!("lineup {}", sanitize_sensitive_info(&display_vec(&new_lineups)));

        self.snapshot.store(Arc::new(LineupSnapshot { inputs: new_inputs, providers: new_lineups }));
    }

    pub fn reconcile_connections(&self, mut counts: HashMap<Arc<str>, usize>) {
        // Synchronize known providers from actual counts.
        // We take a snapshot of the keys and locks to avoid holding the DashMap's internal
        // shard locks while awaiting the RwLock of each provider. Holding both can lead to deadlocks.
        let snapshot: Vec<_> =
            self.provider_connections.iter().map(|e| (e.key().clone(), Arc::clone(e.value()))).collect();

        for (name, conn_lock) in snapshot {
            let count = counts.remove(&name).unwrap_or(0);
            let mut conn = match conn_lock.write() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            conn.current_connections = count;
            if count == 0 {
                conn.grace_started_at = None;
            }
        }

        // Handle providers that are not in the registry yet, such as newly added or renamed providers.
        // Preserve the lock order above: clone the Arc<RwLock<_>> out of DashMap first,
        // then await on the provider RwLock without holding any DashMap shard lock.
        for (name, count) in counts {
            let conn_lock = self
                .provider_connections
                .entry(name)
                .or_insert_with(|| Arc::new(std::sync::RwLock::new(ProviderConfigConnection::default())))
                .clone();
            let mut conn = match conn_lock.write() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            conn.current_connections = count;
        }

        // 3. Broadcast status updates to the UI/Event system.
        // We drop the snapshot before GC to ensure Arc counts are accurate.
        {
            let snapshot: Vec<_> =
                self.provider_connections.iter().map(|e| (e.key().clone(), Arc::clone(e.value()))).collect();

            for (name, conn_lock) in snapshot {
                let count = match conn_lock.read() {
                    Ok(guard) => guard.current_connections,
                    Err(poisoned) => poisoned.into_inner().current_connections,
                };
                self.event_manager.send_event(EventMessage::ActiveProvider(name, count));
            }
        }

        // 4. Garbage Collection: Remove providers that are neither in the current config
        // nor referenced by any active stream allocations.
        //
        // deterministic check: Is the name still in any current lineup?
        let current_names: std::collections::HashSet<Arc<str>> = {
            let mut names = std::collections::HashSet::new();
            let snapshot = self.snapshot.load();
            for lineup in &snapshot.providers {
                match lineup {
                    ProviderLineup::Single(s) => {
                        names.insert(s.provider.name.clone());
                    }
                    ProviderLineup::Multi(m) => {
                        names.insert(m.name.clone());
                        for g in &m.providers {
                            match g {
                                ProviderPriorityGroup::SingleProviderGroup(p) => {
                                    names.insert(p.name.clone());
                                }
                                ProviderPriorityGroup::MultiProviderGroup(_, group) => {
                                    for p in group {
                                        names.insert(p.name.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            names
        };

        // Arc::strong_count == 1 means it's only held by this DashMap registry.
        self.provider_connections.retain(|name, conn_lock| {
            if current_names.contains(name) {
                return true; // Keep if in active config
            }
            if Arc::strong_count(conn_lock) > 1 {
                return true; // Keep if held by an active stream
            }
            debug!("Purging stale provider connection record: {name}");
            false
        });
    }

    gen_provider_search!(get_provider_config_by_name, name, &Arc<str>);

    fn log_allocation(allocation: &ProviderAllocation) {
        match allocation {
            ProviderAllocation::Exhausted => {}
            ProviderAllocation::Available(ref cfg) | ProviderAllocation::GracePeriod(ref cfg) => {
                debug_if_enabled!(
                    "Using provider {} (pool user: {}, max_connections: {})",
                    sanitize_sensitive_info(&cfg.name),
                    cfg.get_user_info()
                        .map_or_else(|| "?".to_string(), |ui| sanitize_sensitive_info(&ui.username).to_string()),
                    cfg.max_connections()
                );
            }
        }
    }

    /// Acquire exactly the requested provider account while respecting its configured limits.
    pub fn acquire_exact_connection_with_grace_override(
        &self,
        provider_name: &Arc<str>,
        allow_grace: bool,
    ) -> ProviderAllocation {
        let snapshot = self.snapshot.load_full();
        let with_grace = allow_grace && self.grace_period_millis.load(Ordering::Acquire) > 0;
        let allocation = match Self::get_provider_config_by_name(provider_name, &snapshot.providers) {
            None => ProviderAllocation::Exhausted,
            Some((_lineup, config)) => {
                // The caller picked this account; a cooldown only steers pool selection.
                config.try_allocate(with_grace, self.grace_period_timeout_secs.load(Ordering::Acquire), false)
            }
        };
        Self::log_allocation(&allocation);
        allocation
    }

    /// Acquire a provider connection, optionally allowing provider-side grace allocations.
    ///
    /// When `allow_grace` is `false`, the lineup will not allocate providers in `GracePeriod`,
    /// even if a global grace period is configured.
    pub fn acquire_connection_with_grace_override(
        &self,
        input_name: &Arc<str>,
        allow_grace: bool,
    ) -> ProviderAllocation {
        self.acquire_connection_with_grace_override_excluding(
            input_name,
            allow_grace,
            &std::collections::HashSet::new(),
        )
    }

    pub fn acquire_connection_with_grace_override_excluding(
        &self,
        input_name: &Arc<str>,
        allow_grace: bool,
        excluded_providers: &std::collections::HashSet<Arc<str>>,
    ) -> ProviderAllocation {
        let snapshot = self.snapshot.load_full();
        let lineup_opt = Self::get_provider_config_by_name(input_name, &snapshot.providers);
        let with_grace = allow_grace && self.grace_period_millis.load(Ordering::Acquire) > 0;
        let allocation = match lineup_opt {
            None => ProviderAllocation::Exhausted, // No Name matched, we don't have this provider
            Some((lineup, _config)) => lineup.acquire_excluding(
                with_grace,
                self.grace_period_timeout_secs.load(Ordering::Acquire),
                excluded_providers,
            ),
        };
        if matches!(allocation, ProviderAllocation::Exhausted) {
            if let Some((lineup, _cfg)) = lineup_opt {
                self.report_exhausted_pool(input_name, lineup);
            }
        } else if let Some((lineup, _cfg)) = lineup_opt {
            if let Some(provider) = allocation.provider() {
                if let Some((index, count)) = lineup.priority_group_of(&provider.name) {
                    self.report_priority_group(input_name, &provider.name, index, count);
                }
            }
        }
        Self::log_allocation(&allocation);
        allocation
    }

    pub fn probe_exact_connection_with_grace_override(
        &self,
        provider_name: &Arc<str>,
        allow_grace: bool,
    ) -> ProviderAllocation {
        let snapshot = self.snapshot.load_full();
        let with_grace = allow_grace && self.grace_period_millis.load(Ordering::Acquire) > 0;
        match Self::get_provider_config_by_name(provider_name, &snapshot.providers) {
            None => ProviderAllocation::Exhausted,
            Some((_lineup, config)) => {
                config.probe_capacity(with_grace, self.grace_period_timeout_secs.load(Ordering::Acquire), false)
            }
        }
    }

    pub fn probe_connection_with_grace_override_excluding(
        &self,
        input_name: &Arc<str>,
        allow_grace: bool,
        excluded_providers: &std::collections::HashSet<Arc<str>>,
    ) -> ProviderAllocation {
        let snapshot = self.snapshot.load_full();
        let lineup_opt = Self::get_provider_config_by_name(input_name, &snapshot.providers);
        let with_grace = allow_grace && self.grace_period_millis.load(Ordering::Acquire) > 0;
        match lineup_opt {
            None => ProviderAllocation::Exhausted,
            Some((lineup, _config)) => lineup.probe_excluding(
                with_grace,
                self.grace_period_timeout_secs.load(Ordering::Acquire),
                excluded_providers,
            ),
        }
    }

    /// Report that every provider behind an input is at capacity.
    ///
    /// The snapshot used to be built only when debug logging was on and
    /// discarded immediately afterwards, so the one moment that explains a
    /// refused stream left nothing behind. It is built unconditionally now -
    /// this runs only on the exhausted path, which is already the slow one -
    /// and the debug line renders from the same data the event carries.
    fn report_exhausted_pool(&self, input_name: &Arc<str>, lineup: &ProviderLineup) {
        let mut entries: Vec<ProviderPoolEntry> = Vec::new();
        match lineup {
            ProviderLineup::Single(single) => {
                entries.push(Self::provider_snapshot_entry(&single.provider));
            }
            ProviderLineup::Multi(multi) => {
                for group in &multi.providers {
                    match group {
                        ProviderPriorityGroup::SingleProviderGroup(cfg) => {
                            entries.push(Self::provider_snapshot_entry(cfg));
                        }
                        ProviderPriorityGroup::MultiProviderGroup(_, cfgs) => {
                            for cfg in cfgs {
                                entries.push(Self::provider_snapshot_entry(cfg));
                            }
                        }
                    }
                }
            }
        }

        if log_enabled!(log::Level::Debug) {
            let rendered = entries
                .iter()
                .map(|entry| {
                    format!(
                        "{}:{}/{} expired={}",
                        entry.name, entry.current_connections, entry.max_connections, entry.expired
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            debug_if_enabled!(
                "Provider pool exhausted for input {} (pool_snapshot=[{}])",
                sanitize_sensitive_info(input_name),
                sanitize_sensitive_info(&rendered)
            );
        }

        self.event_manager.send_event(EventMessage::ProviderPoolExhausted(ProviderPoolExhausted::new(
            sanitize_sensitive_info(input_name).into_owned().into(),
            entries,
        )));
    }

    fn provider_snapshot_entry(cfg: &ProviderConfigWrapper) -> ProviderPoolEntry {
        ProviderPoolEntry {
            name: sanitize_sensitive_info(&cfg.name).into_owned().into(),
            current_connections: cfg.get_current_connections(),
            max_connections: cfg.max_connections(),
            expired: is_input_expired(cfg.exp_date()),
        }
    }

    /// Report a change in which priority group is serving an input.
    ///
    /// On transition only. The fallthrough in `acquire` happens on every
    /// request while the preferred group is full, so one event per allocation
    /// would bury the thing worth hearing: that the input moved.
    fn report_priority_group(&self, input_name: &Arc<str>, provider: &Arc<str>, index: usize, count: usize) {
        let previous = self.served_priority_group.insert(Arc::clone(input_name), index);
        if previous == Some(index) {
            return;
        }
        self.event_manager.send_event(EventMessage::ProviderPriorityFallback(ProviderPriorityFallback::new(
            sanitize_sensitive_info(input_name).into_owned().into(),
            sanitize_sensitive_info(provider).into_owned().into(),
            index,
            count,
            previous,
        )));
    }

    // This method is used for redirects to cycle through provider
    //
    pub fn get_next_provider(&self, input_name: &Arc<str>) -> Option<Arc<ProviderConfig>> {
        let snapshot = self.snapshot.load_full();
        match Self::get_provider_config_by_name(input_name, &snapshot.providers) {
            None => None,
            Some((lineup, _config)) => {
                let cfg = lineup.get_next(self.grace_period_timeout_secs.load(Ordering::Relaxed));
                if log_enabled!(log::Level::Debug) {
                    if let Some(ref c) = cfg {
                        debug!("Using provider {}", c.name);
                    }
                }
                cfg
            }
        }
    }

    pub fn find_provider_config(&self, provider_name: &Arc<str>) -> Option<Arc<ProviderConfig>> {
        let snapshot = self.snapshot.load_full();
        Self::get_provider_config_by_name(provider_name, &snapshot.providers).map(|(_, config)| config.config())
    }

    pub fn provider_names_for_input(&self, input_name: &Arc<str>) -> Vec<Arc<str>> {
        let snapshot = self.snapshot.load_full();
        Self::get_provider_config_by_name(input_name, &snapshot.providers)
            .map_or_else(Vec::new, |(lineup, _)| lineup.provider_names())
    }

    /// A stream open on the named account was refused for a transient reason (HTTP 401/403/429 at open).
    /// The account takes no new streams for a growing cooldown, so requests fail over to the rest of the pool.
    /// An input with a single usable account (a disabled or expired root beside one alias counts as one) has
    /// nobody to fail over to, so it is never put into cooldown:
    /// that would turn one refused request into a refusal of every request for the whole input.
    pub fn report_provider_transient_failure(&self, provider_name: &str, identity: ProviderAccountIdentity) {
        let snapshot = self.snapshot.load_full();
        for lineup in &snapshot.providers {
            if let ProviderLineup::Multi(provider_lineup) = lineup {
                if provider_lineup.usable_account_count() > 1 {
                    provider_lineup.for_each_account_named(provider_name, identity, &|account| {
                        account.report_transient_failure();
                    });
                }
            }
        }
    }

    /// A stream opened successfully on the named account; any cooldown on it ends.
    pub fn report_provider_stream_success(&self, provider_name: &str, identity: ProviderAccountIdentity) {
        self.for_each_account_named(provider_name, identity, |account| account.clear_transient_failures());
    }

    fn for_each_account_named(
        &self,
        provider_name: &str,
        identity: ProviderAccountIdentity,
        action: impl Fn(&ProviderConfigWrapper),
    ) {
        let snapshot = self.snapshot.load_full();
        for lineup in &snapshot.providers {
            match lineup {
                ProviderLineup::Single(provider_lineup) => {
                    if provider_lineup.provider.name.as_ref() == provider_name
                        && provider_lineup.provider.account_identity() == identity
                    {
                        action(&provider_lineup.provider);
                    }
                }
                ProviderLineup::Multi(provider_lineup) => {
                    provider_lineup.for_each_account_named(provider_name, identity, &action);
                }
            }
        }
    }

    /// Live connections keyed by each account's own name (root or alias), matching the
    /// names that WebSocket `ActiveProvider` events and the readiness check use. An account that was
    /// disabled or removed stays in it until its last connection ends.
    pub fn active_connections(&self) -> Option<HashMap<Arc<str>, usize>> {
        // The locks are cloned out first: no shard of the map is held while waiting for one of them.
        let connections: Vec<_> =
            self.provider_connections.iter().map(|entry| (entry.key().clone(), Arc::clone(entry.value()))).collect();
        let result: HashMap<_, _> = connections
            .into_iter()
            .map(|(name, connection)| {
                let count = connection.read().unwrap_or_else(std::sync::PoisonError::into_inner).current_connections;
                (name, count)
            })
            .filter(|(_, count)| *count > 0)
            .collect();
        (!result.is_empty()).then_some(result)
    }

    pub fn active_connection_count(&self) -> usize {
        self.active_connections().map_or(0, |connections| connections.values().sum())
    }

    pub fn provider_capacity(&self, provider_name: &Arc<str>) -> Option<(usize, usize)> {
        let snapshot = self.snapshot.load_full();
        let (_, cfg) = Self::get_provider_config_by_name(provider_name, &snapshot.providers)?;
        let current = cfg.get_current_connections();
        Some((current, cfg.max_connections()))
    }

    pub fn is_over_limit(&self, provider_name: &Arc<str>) -> bool {
        let snapshot = self.snapshot.load_full();
        if let Some((_, config)) = Self::get_provider_config_by_name(provider_name, &snapshot.providers) {
            config.is_over_limit(self.grace_period_timeout_secs.load(Ordering::Relaxed))
        } else {
            false
        }
    }

    pub fn is_exhausted(&self, provider_name: &Arc<str>) -> bool {
        let snapshot = self.snapshot.load_full();
        if let Some((_, config)) = Self::get_provider_config_by_name(provider_name, &snapshot.providers) {
            config.is_exhausted()
        } else {
            false
        }
    }

    pub fn reservation_blocks_other_sessions(&self, provider_name: &Arc<str>) -> bool {
        let snapshot = self.snapshot.load();
        Self::get_provider_config_by_name(provider_name, &snapshot.providers)
            .is_none_or(|(_, config)| config.max_connections() > 0)
    }

    pub fn is_provider_for_input(&self, provider_name: &str, input_name: &str) -> bool {
        let snapshot = self.snapshot.load();
        if let Some((lineup, _)) = Self::get_provider_config_by_name(&provider_name.into(), &snapshot.providers) {
            match lineup {
                ProviderLineup::Single(_) => return input_name == provider_name,
                ProviderLineup::Multi(m) => return m.name.as_ref() == input_name,
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::{
        concat_string,
        model::{InputFetchMethod, InputType, StagedInputType},
        utils::Internable,
    };
    use std::sync::Arc;
    use tokio::{
        sync::Barrier,
        task::JoinSet,
        time::{sleep, Duration},
    };
    use tuliprox_core::model::ConfigInputAlias;

    macro_rules! should_available {
        ($lineup:expr, $provider_id:expr, $grace_period_timeout_secs: expr) => {
            sleep(Duration::from_millis(200)).await;
            match $lineup.acquire(true, $grace_period_timeout_secs) {
                ProviderAllocation::Exhausted => assert!(false, "Should available and not exhausted"),
                ProviderAllocation::Available(provider) => assert_eq!(provider.id, $provider_id),
                ProviderAllocation::GracePeriod(provider) => {
                    assert!(false, "Should available and not grace period: {}", provider.id)
                }
            }
        };
    }
    macro_rules! should_grace_period {
        ($lineup:expr, $provider_id:expr, $grace_period_timeout_secs: expr) => {
            sleep(Duration::from_millis(200)).await;
            match $lineup.acquire(true, $grace_period_timeout_secs) {
                ProviderAllocation::Exhausted => assert!(false, "Should grace period and not exhausted"),
                ProviderAllocation::Available(provider) => {
                    assert!(false, "Should grace period and not available: {}", provider.id)
                }
                ProviderAllocation::GracePeriod(provider) => assert_eq!(provider.id, $provider_id),
            }
        };
    }

    macro_rules! should_exhausted {
        ($lineup:expr, $grace_period_timeout_secs: expr) => {
            sleep(Duration::from_millis(200)).await;
            match $lineup.acquire(true, $grace_period_timeout_secs) {
                ProviderAllocation::Exhausted => {}
                ProviderAllocation::Available(provider) => {
                    assert!(false, "Should exhausted and not available: {}", provider.id)
                }
                ProviderAllocation::GracePeriod(provider) => {
                    assert!(false, "Should exhausted and not grace period: {}", provider.id)
                }
            }
        };
    }

    // Helper function to create a ConfigInput instance
    fn create_config_input(id: u16, name: &Arc<str>, priority: i16, max_connections: u16) -> ConfigInput {
        ConfigInput {
            id,
            name: Arc::clone(name),
            url: "http://example.com".to_string(),
            epg: Option::default(),
            username: None,
            password: None,
            persist: None,
            enabled: true,
            account_disabled: false,
            sequential_group: None,
            input_type: InputType::Xtream, // You can use a default value here
            max_connections,
            priority,
            media_server: None,
            aliases: None,
            headers: HashMap::default(),
            options: None,
            method: InputFetchMethod::default(),
            staged_type: StagedInputType::default(),
            staged: None,
            exp_date: None,
            t_batch_url: None,
            inline_batch: false,
            batch_promoted_alias: None,
            batch_stalker_parent: None,
            panel_api: None,
            provider_configs: None,
            playback_provider: None,
            cache_duration_seconds: 0,
            stalker: None,
            plugin: None,
            plugin_options: Vec::new(),
            managed_channels: Vec::new(),
            directories: Vec::new(),
            radio: None,
            channels: None,
            clip_detection: None,
            origin: tuliprox_core::model::InputOrigin::Configured,
            account_disabled_reason: None,
            disabled_by_expiry: false,
        }
    }

    // Helper function to create a ConfigInputAlias instance
    fn create_config_input_alias(id: u16, url: &str, priority: i16, max_connections: u16) -> ConfigInputAlias {
        ConfigInputAlias {
            id,
            name: concat_string!("alias_", &id.to_string()).intern(),
            url: url.to_string(),
            username: Some("alias_user".to_string()),
            password: Some("alias_pass".to_string()),
            priority,
            max_connections,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }
    }

    fn dummy_callback(_: &Arc<str>, _: usize) {}

    fn account_is_in_cooldown(lineup: &ProviderLineupManager, name: &Arc<str>) -> bool {
        lineup.provider_connections.get(name).is_some_and(|connection| {
            connection
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_in_cooldown(tokio::time::Instant::now())
        })
    }

    #[test]
    fn blocked_root_keeps_alias_capacity_available() {
        let mut input = create_config_input(1, &"root".intern(), 0, 0);
        input.account_disabled = true;
        input.aliases = Some(vec![create_config_input_alias(2, "http://alias", 0, 1)]);
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input)], GracePeriodOptions::default(), &events);
        let allocation = lineup.acquire_connection_with_grace_override(&"root".intern(), false);
        assert_eq!(allocation.get_provider_id(), Some(2));
        assert!(matches!(
            lineup.acquire_exact_connection_with_grace_override(&"root".intern(), true),
            ProviderAllocation::Exhausted
        ));
        allocation.release();
    }

    #[test]
    fn observed_ban_skips_live_and_redirect_allocations() {
        let input = create_config_input(1, &"root".intern(), 0, 0);
        let identity = input.account_identity();
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input)], GracePeriodOptions::default(), &events);
        lineup.observe_account(tuliprox_core::model::ProviderAccountObservation {
            name: "root".intern(),
            identity,
            status: Some(shared::model::ProxyUserStatus::Banned),
            exp_date: None,
            max_connections: None,
            active_connections: None,
            source: None,
        });
        assert!(matches!(
            lineup.acquire_connection_with_grace_override(&"root".intern(), true),
            ProviderAllocation::Exhausted
        ));
        let config =
            ProviderLineupManager::get_provider_config_by_name(&"root".intern(), &lineup.snapshot.load().providers)
                .map(|(_, config)| config.config());
        assert!(config.is_some_and(|config| config.is_account_blocked()));
        assert!(lineup.get_next_provider(&"root".intern()).is_none());
    }

    #[test]
    fn account_health_preserves_bans_and_rejects_stale_responses() {
        let mut input = create_config_input(1, &"root".intern(), 0, 0);
        let identity = input.account_identity();
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input.clone())], GracePeriodOptions::default(), &events);
        let banned = tuliprox_core::model::ProviderAccountObservation {
            name: "root".intern(),
            identity,
            status: Some(shared::model::ProxyUserStatus::Banned),
            exp_date: None,
            max_connections: None,
            active_connections: None,
            source: None,
        };
        lineup.observe_account(banned.clone());
        lineup.observe_account(tuliprox_core::model::ProviderAccountObservation {
            status: None,
            exp_date: Some(i64::MAX),
            ..banned.clone()
        });
        assert!(lineup.get_next_provider(&input.name).is_none());
        lineup.acknowledge_account_observation(&banned);
        assert_eq!(lineup.pending_account_observations().len(), 1);
        assert!(lineup.pending_account_observations()[0].is_blocked());
        lineup.request_account_probe(&input.name);
        assert!(lineup.is_account_probe_requested(&input.name));
        input.password = Some("renewed".to_string());
        lineup.update_config(vec![Arc::new(input.clone())], &GracePeriodOptions::default());
        lineup.observe_account(banned);
        assert!(lineup.get_next_provider(&input.name).is_some());
        assert!(lineup.pending_account_observations().is_empty());
        assert!(!lineup.is_account_probe_requested(&input.name));
    }

    #[test]
    fn repeated_persisted_observation_is_not_queued_again() {
        let input = create_config_input(1, &"root".intern(), 0, 0);
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input.clone())], GracePeriodOptions::default(), &events);
        let active = tuliprox_core::model::ProviderAccountObservation {
            name: Arc::clone(&input.name),
            identity: input.account_identity(),
            status: Some(shared::model::ProxyUserStatus::Active),
            exp_date: Some(i64::MAX),
            max_connections: None,
            active_connections: None,
            source: None,
        };
        let queued = lineup.observe_account(active.clone());
        assert!(queued.is_some());
        lineup.acknowledge_account_observation(&active);
        assert!(lineup.observe_account(active.clone()).is_none());
        assert!(lineup.pending_account_observations().is_empty());
        let banned = tuliprox_core::model::ProviderAccountObservation {
            status: Some(shared::model::ProxyUserStatus::Banned),
            ..active
        };
        assert!(lineup.observe_account(banned).is_some_and(|queued| queued.is_blocked()));
    }

    #[test]
    fn reload_does_not_forget_an_unpersisted_ban() {
        let mut input = create_config_input(1, &"root".intern(), 0, 0);
        input.account_disabled = true;
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input.clone())], GracePeriodOptions::default(), &events);
        lineup.observe_account(tuliprox_core::model::ProviderAccountObservation {
            name: Arc::clone(&input.name),
            identity: input.account_identity(),
            status: Some(shared::model::ProxyUserStatus::Banned),
            exp_date: None,
            max_connections: None,
            active_connections: None,
            source: None,
        });
        input.account_disabled = false;
        lineup.update_config(vec![Arc::new(input.clone())], &GracePeriodOptions::default());
        assert!(lineup.get_next_provider(&input.name).is_none());
        assert_eq!(lineup.pending_account_observations().len(), 1);
        lineup.forget_account_health(&input.name);
        assert!(lineup.get_next_provider(&input.name).is_some());
    }

    // Test acquiring with an alias
    #[test]
    fn test_provider_with_alias() {
        let mut input = create_config_input(1, &"provider1_1".intern(), 1, 1);
        let alias = create_config_input_alias(2, "http://alias1", 2, 2);

        // Adding alias to the provider
        input.aliases = Some(vec![alias]);

        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        // Create MultiProviderLineup with the provider and alias
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            // Test that the alias provider is available
            should_available!(lineup, 1, 5);
            // Try acquiring again
            should_available!(lineup, 2, 5);
            should_available!(lineup, 2, 5);
            should_grace_period!(lineup, 1, 5);
            should_grace_period!(lineup, 2, 5);
            should_exhausted!(lineup, 5);
            should_exhausted!(lineup, 5);
        });
    }

    // Test acquiring from a MultiProviderLineup where the alias has a different priority
    #[test]
    fn test_provider_with_priority_alias() {
        let mut input = create_config_input(1, &"provider2_1".intern(), 1, 2);
        let alias = create_config_input_alias(2, "http://alias.com", 0, 2);
        // Adding alias with different priority
        input.aliases = Some(vec![alias]);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);
        // The alias has a higher priority, so the alias should be acquired first
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            for _ in 0..2 {
                should_available!(lineup, 2, 5);
            }
            should_available!(lineup, 1, 5);
        });
    }

    // Test provider when there are multiple aliases, all with distinct priorities
    #[test]
    fn transient_failure_moves_new_streams_to_the_next_account_until_success() {
        let mut input = create_config_input(1, &"provider_root".intern(), 0, 5);
        input.aliases = Some(vec![create_config_input_alias(2, "http://alias.example.com", 0, 5)]);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);

        // The root is first in round-robin order; once it is cooling down, the alias takes the stream.
        lineup.for_each_account_named("provider_root", input.account_identity(), &|account| {
            account.report_transient_failure();
        });
        match lineup.acquire(false, 5) {
            ProviderAllocation::Available(provider) => assert_eq!(provider.id, 2),
            _ => panic!("expected the alias while the root is cooling down"),
        }
        lineup.for_each_account_named("provider_root", input.account_identity(), &|account| {
            account.clear_transient_failures();
        });
    }

    #[test]
    fn changing_only_the_pool_strategy_counts_as_a_changed_input() {
        let a = create_config_input(1, &"root".intern(), 0, 5);
        let mut b = a.clone();
        b.options = Some(tuliprox_core::model::ConfigInputOptions {
            pool_strategy: shared::model::ProviderPoolStrategy::LeastConnections,
            ..tuliprox_core::model::ConfigInputOptions::defaults().clone()
        });
        assert!(ProviderLineupManager::inputs_differ(&a, &b));
    }

    #[test]
    fn alias_beside_a_disabled_root_is_never_put_into_cooldown() {
        let mut input = create_config_input(1, &"root".intern(), 0, 5);
        input.account_disabled = true;
        let alias = create_config_input_alias(2, "http://alias", 0, 5);
        let alias_identity = alias.account_identity();
        input.aliases = Some(vec![alias]);
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input)], GracePeriodOptions::default(), &events);
        lineup.report_provider_transient_failure("alias_2", alias_identity);
        assert!(
            !account_is_in_cooldown(&lineup, &"alias_2".intern()),
            "the only usable account must not be cooled down"
        );
        let allocation = lineup.acquire_connection_with_grace_override(&"root".intern(), false);
        assert_eq!(allocation.get_provider_id(), Some(2), "the only usable account must keep serving");
    }

    #[test]
    fn single_account_input_is_never_put_into_cooldown() {
        let input = create_config_input(1, &"solo".intern(), 0, 5);
        let identity = input.account_identity();
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input)], GracePeriodOptions::default(), &events);
        lineup.report_provider_transient_failure("solo", identity);
        assert!(!account_is_in_cooldown(&lineup, &"solo".intern()), "no other account to fail over to, so no cooldown");
        let allocation = lineup.acquire_connection_with_grace_override(&"solo".intern(), false);
        assert_eq!(allocation.get_provider_id(), Some(1));
    }

    #[test]
    fn a_cooldown_on_every_account_still_serves_the_next_stream() {
        let mut input = create_config_input(1, &"provider_root".intern(), 0, 5);
        let alias = create_config_input_alias(2, "http://alias.example.com", 0, 5);
        let alias_identity = alias.account_identity();
        input.aliases = Some(vec![alias]);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);
        lineup.for_each_account_named("provider_root", input.account_identity(), &|account| {
            account.report_transient_failure();
        });
        lineup.for_each_account_named("alias_2", alias_identity, &|account| account.report_transient_failure());

        // The retry ignores the cooldowns, which must never turn a free account into a refusal.
        match lineup.acquire(false, 5) {
            ProviderAllocation::Available(provider) => {
                assert_eq!(provider.id, 1);
                assert_eq!(provider.get_current_connections(), 1);
            }
            _ => panic!("the pool must still serve a stream while every account is cooling down"),
        }
    }

    #[test]
    fn grace_does_not_overtake_a_free_cooling_account() {
        let mut input = create_config_input(1, &"provider_root".intern(), 0, 1);
        input.aliases = Some(vec![create_config_input_alias(2, "http://alias.example.com", 0, 1)]);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);

        // Fill both accounts, then free the root and put it into cooldown: root 0/1 cooling, alias 1/1.
        match lineup.acquire(false, 5) {
            ProviderAllocation::Available(provider) => assert_eq!(provider.id, 1),
            _ => panic!("expected the root to take the first stream"),
        }
        match lineup.acquire(false, 5) {
            ProviderAllocation::Available(provider) => assert_eq!(provider.id, 2),
            _ => panic!("expected the alias to take the second stream"),
        }
        lineup.release(&"provider_root".intern());
        lineup.for_each_account_named("provider_root", input.account_identity(), &|account| {
            account.report_transient_failure();
        });

        // Probe, get_next and acquire must all take the free cooling root before any grace slot.
        match lineup.probe_excluding(true, 5, &std::collections::HashSet::new()) {
            ProviderAllocation::Available(provider) => assert_eq!(provider.id, 1),
            other => panic!("expected the free cooling root, got {other:?}"),
        }
        assert_eq!(lineup.get_next(5).map(|provider| provider.id), Some(1));
        match lineup.acquire(true, 5) {
            ProviderAllocation::Available(provider) => assert_eq!(provider.id, 1),
            other => panic!("expected the free cooling root, got {other:?}"),
        }
        lineup.for_each_account_named("provider_root", input.account_identity(), &|account| {
            assert_eq!(account.get_current_connections(), 1);
        });
        lineup.for_each_account_named(
            "alias_2",
            input.aliases.as_ref().expect("alias").first().expect("alias").account_identity(),
            &|account| {
                assert_eq!(account.get_current_connections(), 1, "the alias must not take a grace slot");
            },
        );
    }

    #[test]
    fn a_cooling_alias_serves_after_the_root_was_disabled() {
        let mut input = create_config_input(1, &"root".intern(), 0, 5);
        let alias = create_config_input_alias(2, "http://alias", 0, 5);
        let alias_identity = alias.account_identity();
        input.aliases = Some(vec![alias]);
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input.clone())], GracePeriodOptions::default(), &events);
        lineup.report_provider_transient_failure("alias_2", alias_identity);
        assert!(account_is_in_cooldown(&lineup, &"alias_2".intern()));

        input.account_disabled = true;
        lineup.update_config(vec![Arc::new(input)], &GracePeriodOptions::default());

        let allocation = lineup.acquire_connection_with_grace_override(&"root".intern(), false);
        assert_eq!(allocation.get_provider_id(), Some(2), "the alias must serve while the root is disabled");
    }

    #[test]
    fn a_report_with_a_stale_identity_does_not_change_the_cooldown() {
        let mut input = create_config_input(1, &"root".intern(), 0, 5);
        input.aliases = Some(vec![create_config_input_alias(2, "http://alias", 0, 5)]);
        let identity = input.account_identity();
        let stale = ProviderAccountIdentity::new("http://example.com", Some("stale-user"), None);
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input)], GracePeriodOptions::default(), &events);
        let root = "root".intern();

        lineup.report_provider_transient_failure("root", stale);
        assert!(!account_is_in_cooldown(&lineup, &root), "a stale failure must not cool the account down");

        lineup.report_provider_transient_failure("root", identity);
        assert!(account_is_in_cooldown(&lineup, &root));

        lineup.report_provider_stream_success("root", stale);
        assert!(account_is_in_cooldown(&lineup, &root), "a stale success must not clear the cooldown");

        lineup.report_provider_stream_success("root", identity);
        assert!(!account_is_in_cooldown(&lineup, &root));
    }

    #[test]
    fn least_connections_compares_shares_of_the_limit() {
        use std::cmp::Ordering::{Equal, Less};
        // 1/4 is less loaded than 1/2, and an idle unlimited account beats a loaded one.
        assert_eq!(compare_connection_share((1, 4), (1, 2)), Less);
        assert_eq!(compare_connection_share((2, 4), (1, 2)), Equal);
        assert_eq!(compare_connection_share((0, 1), (1, 5)), Less);
    }

    #[test]
    fn earliest_expiry_strategy_allocates_the_soonest_expiring_account_first() {
        let mut input = create_config_input(1, &"provider_root".intern(), 0, 5);
        let mut alias = create_config_input_alias(2, "http://alias.example.com", 0, 5);
        // Both accounts are usable; the alias expires first, the root never does.
        alias.exp_date = Some(4_102_444_800);
        input.aliases = Some(vec![alias]);
        input.options = Some(tuliprox_core::model::ConfigInputOptions {
            pool_strategy: shared::model::ProviderPoolStrategy::EarliestExpiryFirst,
            ..tuliprox_core::model::ConfigInputOptions::defaults().clone()
        });
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);
        assert_eq!(lineup.pool_strategy, shared::model::ProviderPoolStrategy::EarliestExpiryFirst);
        assert_eq!(lineup.providers.len(), 1, "root and alias share one priority group");

        // Round-robin would start with the root (id 1); the expiring alias must be tried first instead.
        match lineup.acquire(false, 5) {
            ProviderAllocation::Available(provider) => assert_eq!(provider.id, 2),
            _ => panic!("expected the expiring alias to be allocated"),
        }
    }

    #[test]
    fn earliest_expiry_strategy_orders_grace_allocation_by_expiry() {
        let mut input = create_config_input(1, &"provider_grace".intern(), 0, 1);
        let mut alias = create_config_input_alias(2, "http://alias.example.com", 0, 1);
        alias.exp_date = Some(4_102_444_800);
        input.aliases = Some(vec![alias]);
        input.options = Some(tuliprox_core::model::ConfigInputOptions {
            pool_strategy: shared::model::ProviderPoolStrategy::EarliestExpiryFirst,
            ..tuliprox_core::model::ConfigInputOptions::defaults().clone()
        });
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);

        match lineup.acquire(false, 5) {
            ProviderAllocation::Available(provider) => assert_eq!(provider.id, 2),
            _ => panic!("expected the expiring alias to be allocated first"),
        }
        match lineup.acquire(false, 5) {
            ProviderAllocation::Available(provider) => assert_eq!(provider.id, 1),
            _ => panic!("expected the root to be allocated second"),
        }

        // Both accounts are full: the grace slot follows the expiry order, not the declaration order.
        match lineup.acquire(true, 5) {
            ProviderAllocation::GracePeriod(provider) => assert_eq!(provider.id, 2),
            _ => panic!("expected the expiring alias to get the grace slot"),
        }
    }

    #[test]
    fn earliest_expiry_strategy_orders_redirect_by_expiry() {
        let mut input = create_config_input(1, &"provider_redirect".intern(), 0, 5);
        let mut alias = create_config_input_alias(2, "http://alias.example.com", 0, 5);
        alias.exp_date = Some(4_102_444_800);
        input.aliases = Some(vec![alias]);
        input.options = Some(tuliprox_core::model::ConfigInputOptions {
            pool_strategy: shared::model::ProviderPoolStrategy::EarliestExpiryFirst,
            ..tuliprox_core::model::ConfigInputOptions::defaults().clone()
        });
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);

        match lineup.get_next(5) {
            Some(provider) => assert_eq!(provider.id, 2),
            None => panic!("expected the expiring alias to be picked for the redirect"),
        }
    }

    #[test]
    fn active_connections_keep_an_account_that_was_disabled_until_its_stream_ends() {
        let mut input = create_config_input(1, &"root".intern(), 1, 1);
        input.aliases = Some(vec![create_config_input_alias(2, "http://alias", 0, 1)]);
        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::new(input.clone())], GracePeriodOptions::default(), &events);
        let on_alias = lineup.acquire_connection_with_grace_override(&"root".intern(), false);
        let on_root = lineup.acquire_connection_with_grace_override(&"root".intern(), false);
        let both = HashMap::from([("alias_2".intern(), 1), ("root".intern(), 1)]);
        assert_eq!(lineup.active_connections(), Some(both.clone()), "each account counts under its own name");

        input.aliases.as_mut().unwrap()[0].enabled = false;
        lineup.update_config(vec![Arc::new(input)], &GracePeriodOptions::default());
        assert_eq!(lineup.active_connections(), Some(both));
        assert_eq!(lineup.active_connection_count(), 2);

        on_alias.release();
        assert_eq!(lineup.active_connections(), Some(HashMap::from([("root".intern(), 1)])));
        on_root.release();
        assert_eq!(lineup.active_connections(), None);
        assert_eq!(lineup.active_connection_count(), 0);
    }

    #[test]
    fn test_provider_with_multiple_aliases() {
        let mut input = create_config_input(1, &"provider3_1".intern(), 1, 1);
        let alias1 = create_config_input_alias(2, "http://alias1.com", 1, 2);
        let alias2 = create_config_input_alias(3, "http://alias2.com", 0, 1);

        // Adding multiple aliases
        input.aliases = Some(vec![alias1, alias2]);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            // The alias with priority 0 should be acquired first (higher priority)
            should_available!(lineup, 3, 5);
            // Acquire again, and provider should still be available (with remaining capacity)
            should_available!(lineup, 1, 5);
            // // Check that the second alias with priority 2 is considered next
            should_available!(lineup, 2, 5);
            should_available!(lineup, 2, 5);

            should_grace_period!(lineup, 3, 5);
            should_grace_period!(lineup, 1, 5);
            should_grace_period!(lineup, 2, 5);

            should_exhausted!(lineup, 5);
        });
    }

    // Test acquiring when all aliases are exhausted
    #[test]
    fn test_provider_with_exhausted_aliases() {
        let mut input = create_config_input(1, &"provider4_1".intern(), 1, 1);
        let alias1 = create_config_input_alias(2, "http://alias.com", 2, 1);
        let alias2 = create_config_input_alias(3, "http://alias.com", -2, 1);

        // Adding alias
        input.aliases = Some(vec![alias1, alias2]);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&input, &provider_connections, &change_callback);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            // Acquire connection from alias2
            should_available!(lineup, 3, 5);
            // Acquire connection from provider1
            should_available!(lineup, 1, 5);
            // Acquire connection from alias1
            should_available!(lineup, 2, 5);

            // Acquire connection from alias2
            should_grace_period!(lineup, 3, 5);
            // Acquire connection from provider1
            should_grace_period!(lineup, 1, 5);
            // Acquire connection from alias1
            should_grace_period!(lineup, 2, 5);

            // Now, all are exhausted
            should_exhausted!(lineup, 5);
        });
    }

    // Test acquiring a connection when there is available capacity
    #[test]
    fn test_acquire_when_capacity_available() {
        let cfg = create_config_input(1, &"provider5_1".intern(), 1, 2);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let connection = get_or_create_provider_connection(&provider_connections, &cfg.name);
        let lineup = SingleProviderLineup::new(&cfg, connection, &change_callback);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            // First acquire attempt should succeed
            should_available!(lineup, 1, 5);
            // Second acquire attempt should succeed as well
            should_available!(lineup, 1, 5);
            // Third with grace time
            should_grace_period!(lineup, 1, 5);
            // Fourth acquire attempt should fail as the provider is exhausted
            should_exhausted!(lineup, 5);
        });
    }

    // Test releasing a connection
    #[test]
    fn test_release_connection() {
        let cfg = create_config_input(1, &"provider7_1".intern(), 1, 2);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let connection = get_or_create_provider_connection(&provider_connections, &cfg.name);
        let lineup = SingleProviderLineup::new(&cfg, connection, &change_callback);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            // Acquire two connections
            should_available!(lineup, 1, 5);
            should_available!(lineup, 1, 5);
            should_grace_period!(lineup, 1, 5);
            should_exhausted!(lineup, 5);
            lineup.release(&"provider7_1".intern());
            should_grace_period!(lineup, 1, 5);
            lineup.release(&"provider7_1".intern());
            lineup.release(&"provider7_1".intern());
            should_available!(lineup, 1, 5);
            should_grace_period!(lineup, 1, 5);
            should_exhausted!(lineup, 5);
        });
    }

    // Test acquiring with MultiProviderLineup and round-robin allocation
    #[test]
    fn test_multi_provider_acquire() {
        let mut cfg1 = create_config_input(1, &"provider8_1".intern(), 1, 2);
        let alias = create_config_input_alias(2, "http://alias1", 1, 1);

        // Adding alias to the provider
        cfg1.aliases = Some(vec![alias]);

        // Create MultiProviderLineup with the provider and alias
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let lineup = MultiProviderLineup::new(&cfg1, &provider_connections, &change_callback);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            // Test acquiring the first provider
            should_available!(lineup, 1, 5);

            // Test acquiring the second provider
            should_available!(lineup, 2, 5);

            // Test acquiring the first provider
            should_available!(lineup, 1, 5);

            should_grace_period!(lineup, 1, 5);
            should_grace_period!(lineup, 2, 5);

            lineup.release(&"provider8_1".intern());
            lineup.release(&"alias_2".intern());
            lineup.release(&"provider8_1".intern());

            should_available!(lineup, 1, 5);
            should_grace_period!(lineup, 1, 5);
            should_grace_period!(lineup, 2, 5);

            should_exhausted!(lineup, 5);
        });
    }

    // Test concurrent access to `acquire` using multiple threads
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_acquire() {
        let cfg = create_config_input(1, &"provider9_1".intern(), 1, 2);
        let change_callback: ProviderConnectionChangeCallback = Arc::new(dummy_callback);
        let provider_connections: DashMap<Arc<str>, Arc<std::sync::RwLock<ProviderConfigConnection>>> = DashMap::new();
        let connection = get_or_create_provider_connection(&provider_connections, &cfg.name);
        let lineup = Arc::new(SingleProviderLineup::new(&cfg, connection, &change_callback));
        let barrier = Arc::new(Barrier::new(6));
        let mut tasks = JoinSet::new();

        for _ in 0..5 {
            let lineup = Arc::clone(&lineup);
            let barrier = Arc::clone(&barrier);
            tasks.spawn(async move {
                barrier.wait().await;
                lineup.acquire(true, 5)
            });
        }
        barrier.wait().await;

        let mut available = 0;
        let mut grace_period = 0;
        let mut exhausted = 0;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(ProviderAllocation::Exhausted) => exhausted += 1,
                Ok(ProviderAllocation::Available(_)) => available += 1,
                Ok(ProviderAllocation::GracePeriod(_)) => grace_period += 1,
                Err(error) => unreachable!("allocation task failed: {error}"),
            }
        }

        assert_eq!(available, 2);
        assert_eq!(grace_period, 1);
        assert_eq!(exhausted, 2);
    }

    #[test]
    fn update_config_clamps_effective_limits_from_provider_account_info_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_dir = dir.path().to_string_lossy().to_string();
        let store = Arc::new(tuliprox_repository::ProviderAccountInfoStore::open(&storage_dir).expect("open store"));

        let mut opts = tuliprox_core::model::ConfigInputOptions::defaults().clone();
        opts.flags.set(tuliprox_core::model::ConfigInputFlags::AutoLowerMaxConnections);

        let mut cfg = create_config_input(1, &"root-acct".intern(), 1, 5);
        cfg.url = "http://provider.test".to_string();
        cfg.username = Some("root-u".to_string());
        cfg.password = Some("root-p".to_string());
        cfg.options = Some(opts);

        let mut alias = create_config_input_alias(2, "http://provider.test", 1, 0);
        alias.name = "alias-acct".intern();
        alias.username = Some("alias-u".to_string());
        alias.password = Some("alias-p".to_string());
        cfg.aliases = Some(vec![alias]);

        let cfg_arc = Arc::new(cfg);
        let sources = ArcSwap::from_pointee(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&cfg_arc)],
            ..tuliprox_core::model::SourcesConfig::default()
        });

        let events = Arc::new(EventManager::new());
        let lineup = ProviderLineupManager::new(vec![Arc::clone(&cfg_arc)], GracePeriodOptions::default(), &events);
        lineup.set_provider_account_info(store.snapshot_handle());

        // Before observations: root=5, alias=0 (unlimited).
        assert_eq!(lineup.find_provider_config(&"root-acct".intern()).unwrap().max_connections(), 5);
        assert_eq!(lineup.find_provider_config(&"alias-acct".intern()).unwrap().max_connections(), 0);

        store
            .commit_observation(
                &sources,
                Some("root-acct"),
                "root-acct",
                cfg_arc.account_identity(),
                tuliprox_repository::ProviderAccountObservationCommit {
                    status: Some(shared::model::ProxyUserStatus::Active),
                    exp_date: None,
                    max_connections: Some(2),
                    active_connections: Some(1),
                    source: shared::model::ProviderAccountInfoSource::PlaylistLogin,
                    observed_at: 1_700_000_000,
                },
            )
            .expect("commit root");
        let alias_id = ProviderAccountIdentity::new("http://provider.test", Some("alias-u"), Some("alias-p"));
        store
            .commit_observation(
                &sources,
                Some("root-acct"),
                "alias-acct",
                alias_id,
                tuliprox_repository::ProviderAccountObservationCommit {
                    status: Some(shared::model::ProxyUserStatus::Active),
                    exp_date: None,
                    max_connections: Some(3),
                    active_connections: None,
                    source: shared::model::ProviderAccountInfoSource::Panel,
                    observed_at: 1_700_000_001,
                },
            )
            .expect("commit alias");

        // update_config must detect effective limit changes even though ConfigInput is unchanged.
        lineup.update_config(vec![Arc::clone(&cfg_arc)], &GracePeriodOptions::default());
        assert_eq!(lineup.find_provider_config(&"root-acct".intern()).unwrap().max_connections(), 2);
        assert_eq!(lineup.find_provider_config(&"alias-acct".intern()).unwrap().max_connections(), 3);
    }
}
