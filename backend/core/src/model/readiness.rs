use crate::model::config::ConfigInput;
use shared::model::provider_saturation::{CapacityGroup, ProviderSlot};
use std::{collections::HashMap, sync::Arc};

/// `live_limit` is the limit the running lineup enforces for an account, which can be lower than the
/// configured one. Accounts it does not know keep the configured limit.
#[allow(clippy::implicit_hasher)]
pub fn build_provider_slots(
    inputs: &[Arc<ConfigInput>],
    connections: &HashMap<Arc<str>, usize>,
    live_limit: impl Fn(&Arc<str>) -> Option<usize>,
) -> Vec<ProviderSlot<Arc<str>>> {
    let slot = |name: &Arc<str>, configured: u16| ProviderSlot {
        name: Arc::clone(name),
        max_connections: live_limit(name).map_or(configured, |limit| u16::try_from(limit).unwrap_or(u16::MAX)),
        current: connections.get(name).copied().unwrap_or(0),
    };
    let mut slots = Vec::with_capacity(inputs.len());
    for input in inputs {
        // Disabled members have no lineup and cannot carry connections.
        if !input.enabled {
            continue;
        }
        slots.push(slot(&input.name, input.max_connections));
        let aliases = input.aliases.iter().flatten().filter(|alias| alias.enabled);
        slots.extend(aliases.map(|alias| slot(&alias.name, alias.max_connections)));
    }
    slots
}

impl CapacityGroup for ConfigInput {
    fn name(&self) -> &Arc<str> { &self.name }
    fn enabled(&self) -> bool { self.enabled }
    fn alias_names(&self) -> impl Iterator<Item = &Arc<str>> {
        // Queried only for enabled inputs (`build_group_lookup`), so this lists exactly the enabled aliases.
        self.account_slots().filter(|slot| !slot.is_root && slot.enabled).map(|slot| slot.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::config::ConfigInputAlias;
    use shared::model::provider_saturation::{build_group_lookup, is_exhausted};

    fn input(name: &str, max: u16) -> Arc<ConfigInput> {
        Arc::new(ConfigInput { name: Arc::from(name), max_connections: max, enabled: true, ..ConfigInput::default() })
    }

    #[test]
    fn exhausted_when_all_groups_full() {
        let inputs = vec![input("a", 1), input("b", 2)];
        let mut conns = HashMap::new();
        conns.insert(Arc::from("a"), 1usize);
        conns.insert(Arc::from("b"), 2usize);
        let slots = build_provider_slots(&inputs, &conns, |_| None);
        let groups = build_group_lookup(&inputs);
        assert!(is_exhausted(slots, &groups));
    }

    #[test]
    fn ready_when_any_group_has_capacity() {
        let inputs = vec![input("a", 1), input("b", 5)];
        let mut conns = HashMap::new();
        conns.insert(Arc::from("a"), 1usize);
        conns.insert(Arc::from("b"), 0usize);
        let slots = build_provider_slots(&inputs, &conns, |_| None);
        let groups = build_group_lookup(&inputs);
        assert!(!is_exhausted(slots, &groups));
    }

    #[test]
    fn disabled_members_offer_no_capacity() {
        let mut full_input =
            ConfigInput { name: Arc::from("a"), max_connections: 1, enabled: true, ..ConfigInput::default() };
        full_input.aliases = Some(vec![ConfigInputAlias {
            id: 2,
            name: Arc::from("a-off"),
            url: "http://alias".to_string(),
            username: None,
            password: None,
            priority: 0,
            max_connections: 5,
            exp_date: None,
            enabled: false,
            stalker: None,
            account_disabled_reason: None,
        }]);
        // The disabled alias and the disabled input must not add spare capacity.
        let disabled_input =
            Arc::new(ConfigInput { name: Arc::from("off"), max_connections: 9, ..ConfigInput::default() });
        let inputs = vec![Arc::new(full_input), disabled_input];
        let mut conns = HashMap::new();
        conns.insert(Arc::from("a"), 1usize);
        let slots = build_provider_slots(&inputs, &conns, |_| None);
        let groups = build_group_lookup(&inputs);
        assert!(is_exhausted(slots, &groups));
    }
}
