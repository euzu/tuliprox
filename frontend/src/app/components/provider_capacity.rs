use crate::app::context::ConfigContext;
use shared::model::AppConfigDto;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Ok,
    Warn,
    Bad,
}

impl Signal {
    pub fn modifier(self) -> &'static str {
        match self {
            Signal::Ok => "tp__health-banner__signal--ok",
            Signal::Warn => "tp__health-banner__signal--warn",
            Signal::Bad => "tp__health-banner__signal--bad",
        }
    }
}

// A provider is considered "near capacity" (amber) at or above this usage ratio.
pub const CAPACITY_WARN_RATIO: f64 = 0.8;

/// The load level of one finite capacity: full at 100%, a warning from `CAPACITY_WARN_RATIO`.
/// An unlimited or unknown limit (`Some(0)` / `None`) is never near capacity.
pub fn capacity_signal(current: usize, max: Option<u32>) -> Signal {
    match max {
        Some(limit) if limit > 0 => {
            let ratio = current as f64 / f64::from(limit);
            if ratio >= 1.0 {
                Signal::Bad
            } else if ratio >= CAPACITY_WARN_RATIO {
                Signal::Warn
            } else {
                Signal::Ok
            }
        }
        _ => Signal::Ok,
    }
}

pub struct ProviderRow {
    pub name: Arc<str>,
    pub current: usize,
    /// `None` when the account is not in the capacity lookup (its limit is unknown), `Some(0)` when unlimited.
    pub max: Option<u16>,
    pub signal: Signal,
}

/// One input's pool: its accounts are judged together, so one saturated alias with free capacity
/// elsewhere in the pool does not raise a warning.
pub struct ProviderGroupRow {
    pub name: Arc<str>,
    pub current: usize,
    /// Pool limit: `None` when a member limit is unknown, `Some(0)` when unlimited.
    pub max: Option<u32>,
    pub signal: Signal,
    /// The active accounts of a pool; empty when the pool row already shows the only member.
    pub members: Vec<ProviderRow>,
}

/// Groups the active account rows by pool. The capacity of a pool sums every enabled member, including
/// idle ones, so the pool's share reflects what it can carry.
pub fn group_provider_rows(
    provider_rows: &[ProviderRow],
    capacity_lookup: &HashMap<Arc<str>, u16>,
    group_lookup: &HashMap<Arc<str>, Arc<str>>,
) -> Vec<ProviderGroupRow> {
    let group_of = |name: &Arc<str>| group_lookup.get(name).cloned().unwrap_or_else(|| name.clone());
    let mut keys: Vec<Arc<str>> = Vec::new();
    for row in provider_rows {
        let key = group_of(&row.name);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }

    keys.into_iter()
        .map(|key| {
            let members: Vec<&ProviderRow> = provider_rows.iter().filter(|row| group_of(&row.name) == key).collect();
            let lookup_limits: Vec<u16> =
                capacity_lookup.iter().filter(|(name, _)| group_of(name) == key).map(|(_, max)| *max).collect();
            let uses_lookup = !lookup_limits.is_empty();
            let capacity_names: Vec<Arc<str>> = if uses_lookup {
                capacity_lookup.keys().filter(|name| group_of(name) == key).cloned().collect()
            } else {
                Vec::new()
            };
            // No lookup entry (e.g. its input was reloaded): judge the pool by its active members.
            // An unknown member limit stays unknown for the pool sum and never counts as unlimited.
            let unknown_limit = !uses_lookup && members.iter().any(|row| row.max.is_none());
            let (max, unlimited): (Option<u32>, bool) = if unknown_limit {
                (None, false)
            } else if uses_lookup {
                (Some(lookup_limits.iter().map(|limit| u32::from(*limit)).sum()), lookup_limits.contains(&0))
            } else {
                let limits: Vec<u16> = members.iter().map(|row| row.max.unwrap_or(0)).collect();
                (Some(limits.iter().map(|limit| u32::from(*limit)).sum()), limits.contains(&0))
            };
            let max_value = max.unwrap_or(0);
            let capacity_len = if uses_lookup { capacity_names.len() } else { members.len() };
            // Connections still draining on an account that no longer offers capacity (a root disabled while
            // streaming) are not part of the pool's utilization; they stay visible as member rows.
            let current: usize = members
                .iter()
                .filter(|row| !uses_lookup || capacity_lookup.contains_key(&row.name))
                .map(|row| row.current)
                .sum();
            // Grace connections over one member limit do not take the whole pool with them: the pool is
            // only bad when every usable member is at its own limit.
            let capped: usize = if uses_lookup {
                capacity_names
                    .iter()
                    .map(|name| {
                        let member_current = members.iter().find(|row| &row.name == name).map_or(0, |row| row.current);
                        let member_max = capacity_lookup.get(name).copied().unwrap_or(0);
                        member_current.min(usize::from(member_max))
                    })
                    .sum()
            } else {
                members.iter().map(|row| row.current.min(usize::from(row.max.unwrap_or(0)))).sum()
            };
            let signal = if unknown_limit {
                Signal::Warn
            } else if unlimited {
                Signal::Ok
            } else if max_value > 0 && capped >= max_value as usize {
                Signal::Bad
            } else if max_value > 0 && current.saturating_mul(10) >= (max_value as usize).saturating_mul(8) {
                Signal::Warn
            } else {
                Signal::Ok
            };
            let single_capacity = if uses_lookup && capacity_names.len() == 1 { capacity_names.first() } else { None };
            let show_members = unknown_limit
                || capacity_len > 1
                || members.iter().any(|row| single_capacity.is_some_and(|name| &row.name != name));
            let members = if show_members {
                members
                    .into_iter()
                    .map(|row| ProviderRow {
                        name: row.name.clone(),
                        current: row.current,
                        max: row.max,
                        signal: row.signal,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            ProviderGroupRow { name: key, current, max, signal, members }
        })
        .collect()
}

/// Formats one provider value. `None` is an unknown limit (the account is not in the capacity
/// lookup), `Some(0)` is unlimited, and `Some(limit)` is a finite limit.
pub fn format_provider_value(current: usize, max: Option<u32>) -> String {
    match max {
        None => format!("{current} / -"),
        Some(0) => format!("{current} / \u{221e}"),
        Some(limit) => format!("{current} / {limit}"),
    }
}

/// The limits of all accounts that can take a stream now, by account name.
pub fn build_provider_capacity_lookup(config_ctx: &Option<ConfigContext>) -> HashMap<Arc<str>, u16> {
    let now_secs = i64::try_from(shared::utils::current_time_secs()).unwrap_or(i64::MAX);
    build_provider_capacity_lookup_at(config_ctx, now_secs)
}

pub fn build_provider_capacity_lookup_at(config_ctx: &Option<ConfigContext>, now_secs: i64) -> HashMap<Arc<str>, u16> {
    config_ctx
        .as_ref()
        .and_then(|ctx| ctx.config.as_ref())
        .map(|cfg| {
            let mut map = HashMap::new();
            for input in &cfg.sources.inputs {
                if !input.enabled {
                    continue;
                }
                // Only usable slots add capacity: a disabled or expired account takes no new streams.
                for slot in input.account_slots().filter(|slot| slot.is_usable_at(now_secs)) {
                    map.insert(slot.name.clone(), slot.max_connections);
                }
            }
            map
        })
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionRowKind {
    Input,
    Account,
    UnknownAccount,
}

/// One display row of the Connections tab: an input with the sum over its accounts, one of its
/// accounts below it, or a live account that no configured input knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionRow {
    pub name: Arc<str>,
    pub kind: ConnectionRowKind,
    pub current: usize,
    /// `None` without usable capacity or with an unknown limit, `Some(0)` is unlimited.
    pub max: Option<u32>,
    pub signal: Signal,
    pub disabled_input: bool,
    pub account_disabled: bool,
    pub expired: bool,
}

fn live_count(live: Option<&BTreeMap<Arc<str>, usize>>, name: &Arc<str>) -> usize {
    live.and_then(|map| map.get(name)).copied().unwrap_or(0)
}

/// The limit of a set of usable accounts: unlimited when one member is unlimited, otherwise the
/// sum, or `None` when no member offers capacity.
fn usable_limit(limits: impl Iterator<Item = u16>) -> Option<u32> {
    let mut total: Option<u32> = None;
    for limit in limits {
        if limit == 0 {
            return Some(0);
        }
        total = Some(total.unwrap_or(0).saturating_add(u32::from(limit)));
    }
    total
}

/// The load of an input: full only when every usable account is at its own limit. Connections that
/// drain on a disabled account and grace connections of one account take no slot of the others.
fn input_signal(max: Option<u32>, usable: impl Iterator<Item = (usize, u16)>) -> Signal {
    let Some(limit) = max.filter(|limit| *limit > 0) else { return Signal::Ok };
    let (mut current, mut taken) = (0usize, 0usize);
    for (count, account_limit) in usable {
        current = current.saturating_add(count);
        taken = taken.saturating_add(count.min(usize::from(account_limit)));
    }
    match capacity_signal(taken, Some(limit)) {
        Signal::Ok if capacity_signal(current, Some(limit)) != Signal::Ok => Signal::Warn,
        signal => signal,
    }
}

/// Builds the Connections rows from the configuration, the live connection map and the current
/// time. Running connections count as used even on a disabled or expired account; only usable
/// accounts add to the available number. Local libraries have no provider and are left out. Without a configuration every live account is listed
/// with its used number and no limit.
pub fn build_connection_rows(
    config: Option<&AppConfigDto>,
    live: Option<&BTreeMap<Arc<str>, usize>>,
    now_secs: i64,
) -> Vec<ConnectionRow> {
    let mut rows = Vec::new();
    let mut configured: Vec<Arc<str>> = Vec::new();
    if let Some(cfg) = config {
        for input in &cfg.sources.inputs {
            let slots: Vec<_> = input.account_slots().collect();
            let mut current = 0usize;
            for slot in &slots {
                current = current.saturating_add(live_count(live, slot.name));
                configured.push(slot.name.clone());
            }
            if input.input_type.is_library() {
                continue;
            }
            let max =
                usable_limit(slots.iter().filter(|slot| slot.is_usable_at(now_secs)).map(|slot| slot.max_connections));
            // A single-account input shows the account state on its own row; with several
            // accounts the marker stands on the account rows below it.
            let single = slots.len() == 1;
            rows.push(ConnectionRow {
                name: input.name.clone(),
                kind: ConnectionRowKind::Input,
                current,
                max,
                signal: input_signal(
                    max,
                    slots
                        .iter()
                        .filter(|slot| slot.is_usable_at(now_secs))
                        .map(|slot| (live_count(live, slot.name), slot.max_connections)),
                ),
                disabled_input: !input.enabled,
                account_disabled: single && slots.first().is_some_and(|slot| !slot.account_enabled),
                expired: single && slots.first().is_some_and(|slot| slot.is_expired_at(now_secs)),
            });
            if slots.len() > 1 {
                for slot in &slots {
                    let current = live_count(live, slot.name);
                    let max = slot.is_usable_at(now_secs).then_some(u32::from(slot.max_connections));
                    rows.push(ConnectionRow {
                        name: slot.name.clone(),
                        kind: ConnectionRowKind::Account,
                        current,
                        max,
                        signal: capacity_signal(current, max),
                        disabled_input: !slot.input_enabled,
                        account_disabled: !slot.account_enabled,
                        expired: slot.is_expired_at(now_secs),
                    });
                }
            }
        }
    }
    if let Some(map) = live {
        for (name, current) in map {
            // The live map keeps an account that was removed; it only matters while connections run on it.
            if config.is_some() && (*current == 0 || configured.contains(name)) {
                continue;
            }
            rows.push(ConnectionRow {
                name: name.clone(),
                kind: ConnectionRowKind::UnknownAccount,
                current: *current,
                max: None,
                signal: Signal::Ok,
                disabled_input: false,
                account_disabled: false,
                expired: false,
            });
        }
    }
    rows
}

/// The numbers of the "Active provider connections" card: the used count as reported by the
/// status stream, over the capacity of every usable account. `max` is `None` without a
/// configuration or without any usable account, `Some(0)` when an account is unlimited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderConnectionTotal {
    pub used: usize,
    pub max: Option<u32>,
    pub has_config: bool,
}

pub fn build_provider_connection_total(
    used: usize,
    config: Option<&AppConfigDto>,
    now_secs: i64,
) -> ProviderConnectionTotal {
    let max = config.and_then(|cfg| {
        usable_limit(cfg.sources.inputs.iter().filter(|input| !input.input_type.is_library()).flat_map(|input| {
            input.account_slots().filter(move |slot| slot.is_usable_at(now_secs)).map(|slot| slot.max_connections)
        }))
    });
    ProviderConnectionTotal { used, max, has_config: config.is_some() }
}

#[cfg(test)]
mod tests {
    use super::{
        build_connection_rows, build_provider_connection_total, capacity_signal, format_provider_value,
        ConnectionRowKind, Signal,
    };
    use shared::model::{AppConfigDto, ConfigInputAliasDto, ConfigInputDto, InputType};
    use std::{collections::BTreeMap, sync::Arc};

    fn alias(name: &str, max_connections: u16, enabled: bool, exp_date: Option<i64>) -> ConfigInputAliasDto {
        ConfigInputAliasDto { name: Arc::from(name), enabled, max_connections, exp_date, ..Default::default() }
    }

    fn input(
        name: &str,
        max_connections: u16,
        enabled: bool,
        account_disabled: bool,
        aliases: Vec<ConfigInputAliasDto>,
    ) -> ConfigInputDto {
        ConfigInputDto {
            name: Arc::from(name),
            enabled,
            account_disabled,
            max_connections,
            aliases: Some(aliases),
            ..Default::default()
        }
    }

    fn config(inputs: Vec<ConfigInputDto>) -> AppConfigDto {
        let mut cfg = AppConfigDto::default();
        cfg.sources.inputs = inputs;
        cfg
    }

    fn live(pairs: &[(&str, usize)]) -> BTreeMap<Arc<str>, usize> {
        pairs.iter().map(|(name, current)| (Arc::from(*name), *current)).collect()
    }

    #[test]
    fn connection_rows_sum_the_accounts_of_one_input() {
        let cfg = config(vec![input(
            "pool",
            2,
            true,
            false,
            vec![alias("pool_alias_a", 3, true, None), alias("pool_alias_b", 5, true, None)],
        )]);
        let map = live(&[("pool", 1), ("pool_alias_a", 2)]);

        let rows = build_connection_rows(Some(&cfg), Some(&map), 1_000);

        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].name.as_ref(), "pool");
        assert_eq!(rows[0].kind, ConnectionRowKind::Input);
        assert_eq!(rows[0].current, 3);
        assert_eq!(rows[0].max, Some(10));
        assert_eq!(rows[0].signal, Signal::Ok);
        assert_eq!(rows[1].name.as_ref(), "pool");
        assert_eq!(rows[1].kind, ConnectionRowKind::Account);
        assert_eq!(rows[1].current, 1);
        assert_eq!(rows[1].max, Some(2));
        assert_eq!(rows[2].name.as_ref(), "pool_alias_a");
        assert_eq!(rows[2].current, 2);
        assert_eq!(rows[2].max, Some(3));
        assert_eq!(rows[3].name.as_ref(), "pool_alias_b");
        assert_eq!(rows[3].current, 0, "an account missing in the live map counts as 0");
        assert_eq!(rows[3].max, Some(5));
        assert!(rows.iter().all(|row| !row.disabled_input && !row.account_disabled && !row.expired));
    }

    #[test]
    fn local_libraries_are_no_provider() {
        let library = ConfigInputDto { input_type: InputType::Library, ..input("movies", 0, true, false, vec![]) };
        let cfg = config(vec![library, input("solo", 2, true, false, vec![])]);

        let rows = build_connection_rows(Some(&cfg), Some(&live(&[("movies", 1), ("solo", 1)])), 1_000);
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_ref()).collect();

        assert_eq!(names, ["solo"]);
        assert_eq!(build_provider_connection_total(1, Some(&cfg), 1_000).max, Some(2));
    }

    #[test]
    fn an_input_is_full_only_when_every_usable_account_is_full() {
        let cfg = config(vec![input("pool", 1, true, false, vec![alias("pool_alias", 1, true, None)])]);
        let signal = |pairs: &[(&str, usize)]| build_connection_rows(Some(&cfg), Some(&live(pairs)), 1_000)[0].signal;

        assert_eq!(signal(&[("pool", 1)]), Signal::Ok);
        assert_eq!(signal(&[("pool", 2)]), Signal::Warn, "a grace connection leaves the alias free");
        assert_eq!(signal(&[("pool", 1), ("pool_alias", 1)]), Signal::Bad);
    }

    #[test]
    fn unlimited_account_makes_the_input_unlimited() {
        let cfg = config(vec![input("pool", 3, true, false, vec![alias("pool_alias", 0, true, None)])]);
        let map = live(&[("pool", 3), ("pool_alias", 4)]);

        let rows = build_connection_rows(Some(&cfg), Some(&map), 1_000);

        assert_eq!(rows[0].current, 7);
        assert_eq!(rows[0].max, Some(0));
        assert_eq!(rows[0].signal, Signal::Ok);
        assert_eq!(format_provider_value(rows[0].current, rows[0].max), "7 / \u{221e}");
        assert_eq!(rows[2].max, Some(0), "the unlimited alias keeps its own limit");
    }

    #[test]
    fn disabled_and_expired_accounts_count_as_used_without_capacity() {
        let cfg = config(vec![input(
            "pool",
            5,
            true,
            true,
            vec![alias("pool_expired", 5, true, Some(500)), alias("pool_alias", 2, true, None)],
        )]);
        let map = live(&[("pool", 2), ("pool_expired", 1), ("pool_alias", 1)]);

        let rows = build_connection_rows(Some(&cfg), Some(&map), 1_000);

        assert_eq!(rows[0].current, 4, "running connections on disabled accounts still count as used");
        assert_eq!(rows[0].max, Some(2), "only the usable alias adds capacity");
        assert_eq!(rows[0].signal, Signal::Ok, "the usable alias still has a free place");
        assert_eq!(rows[1].current, 2);
        assert_eq!(rows[1].max, None);
        assert!(rows[1].account_disabled);
        assert!(!rows[1].expired);
        assert_eq!(rows[2].current, 1);
        assert_eq!(rows[2].max, None);
        assert!(rows[2].expired);
        assert!(!rows[2].account_disabled);
        assert_eq!(rows[3].max, Some(2));
        assert!(!rows[3].account_disabled && !rows[3].expired);
    }

    #[test]
    fn disabled_input_keeps_its_rows_and_running_connections() {
        let cfg = config(vec![input("off", 5, false, false, vec![alias("off_alias", 5, true, None)])]);
        let map = live(&[("off", 2), ("off_alias", 1)]);

        let rows = build_connection_rows(Some(&cfg), Some(&map), 1_000);

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].current, 3);
        assert_eq!(rows[0].max, None, "a disabled input offers no capacity");
        assert!(rows[0].disabled_input);
        assert!(!rows[0].account_disabled);
        assert_eq!(rows[1].current, 2);
        assert_eq!(rows[1].max, None);
        assert!(rows[1].disabled_input);
        assert!(!rows[1].account_disabled, "the account itself is not disabled");
        assert_eq!(rows[2].current, 1);
        assert!(rows[2].disabled_input);
    }

    #[test]
    fn single_disabled_account_marks_the_input_row() {
        let cfg = config(vec![input("solo", 5, true, true, vec![])]);
        let map = live(&[("solo", 1)]);

        let rows = build_connection_rows(Some(&cfg), Some(&map), 1_000);

        assert_eq!(rows.len(), 1, "a single account has no row below the input row");
        assert_eq!(rows[0].kind, ConnectionRowKind::Input);
        assert_eq!(rows[0].current, 1);
        assert_eq!(rows[0].max, None);
        assert!(rows[0].account_disabled);
        assert!(!rows[0].disabled_input);
        assert!(!rows[0].expired);
    }

    #[test]
    fn unknown_live_account_is_listed_at_the_end_without_a_limit() {
        let cfg = config(vec![input("solo", 2, true, false, vec![])]);
        let map = live(&[("drained", 0), ("ghost", 3), ("solo", 1)]);

        let rows = build_connection_rows(Some(&cfg), Some(&map), 1_000);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name.as_ref(), "solo");
        assert_eq!(rows[1].name.as_ref(), "ghost");
        assert_eq!(rows[1].kind, ConnectionRowKind::UnknownAccount);
        assert_eq!(rows[1].current, 3);
        assert_eq!(rows[1].max, None);
        assert_eq!(format_provider_value(rows[1].current, rows[1].max), "3 / -");
    }

    #[test]
    fn without_configuration_only_the_live_accounts_are_listed() {
        let map = live(&[("beta", 2), ("alpha", 1)]);

        let rows = build_connection_rows(None, Some(&map), 1_000);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name.as_ref(), "alpha");
        assert_eq!(rows[0].kind, ConnectionRowKind::UnknownAccount);
        assert_eq!(rows[0].current, 1);
        assert_eq!(rows[0].max, None);
        assert_eq!(rows[1].name.as_ref(), "beta");
        assert_eq!(rows[1].current, 2);
        assert_eq!(rows[1].max, None);
        assert_eq!(build_connection_rows(None, None, 1_000).len(), 0);
    }

    #[test]
    fn capacity_signal_levels_at_the_boundaries() {
        assert_eq!(capacity_signal(0, Some(100)), Signal::Ok);
        assert_eq!(capacity_signal(79, Some(100)), Signal::Ok);
        assert_eq!(capacity_signal(80, Some(100)), Signal::Warn);
        assert_eq!(capacity_signal(100, Some(100)), Signal::Bad);
        assert_eq!(capacity_signal(4, Some(5)), Signal::Warn);
        assert_eq!(capacity_signal(5, Some(5)), Signal::Bad);
        assert_eq!(capacity_signal(11, Some(10)), Signal::Bad);
        assert_eq!(capacity_signal(9, Some(0)), Signal::Ok, "unlimited is never near capacity");
        assert_eq!(capacity_signal(9, None), Signal::Ok, "an unknown limit is never near capacity");
    }

    #[test]
    fn provider_connection_total_sums_the_usable_capacity() {
        let cfg = config(vec![
            input("pool", 2, true, false, vec![alias("pool_alias", 3, true, None)]),
            input("off", 10, false, false, vec![]),
            input("broken", 7, true, true, vec![]),
        ]);

        let total = build_provider_connection_total(7, Some(&cfg), 1_000);

        assert_eq!(total.used, 7);
        assert_eq!(total.max, Some(5), "disabled inputs and accounts add no capacity");
        assert!(total.has_config);
    }

    #[test]
    fn provider_connection_total_is_unlimited_with_an_unlimited_account() {
        let cfg = config(vec![input("pool", 2, true, false, vec![alias("pool_alias", 0, true, None)])]);

        let total = build_provider_connection_total(7, Some(&cfg), 1_000);

        assert_eq!(total.max, Some(0));
        assert_eq!(format_provider_value(total.used, total.max), "7 / \u{221e}");
    }

    #[test]
    fn provider_connection_total_without_configuration_has_no_limit() {
        let total = build_provider_connection_total(7, None, 1_000);

        assert_eq!(total.used, 7);
        assert_eq!(total.max, None);
        assert!(!total.has_config);

        let cfg = config(vec![input("off", 10, false, false, vec![])]);
        let total = build_provider_connection_total(2, Some(&cfg), 1_000);
        assert_eq!(total.max, None, "no usable account means no known capacity");
        assert!(total.has_config);
    }
}
