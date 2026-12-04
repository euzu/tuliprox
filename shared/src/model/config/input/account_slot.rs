use super::{ConfigInputAliasDto, ConfigInputDto};
use std::sync::Arc;

/// One account of an input: the root account (`is_root`) or one of its aliases.
///
/// `enabled` is the effective state: it already includes the input's own `enabled`,
/// the root's `account_disabled`, and an alias' own `enabled` flag.
#[derive(Debug, Clone, Copy)]
pub struct InputAccountSlotDto<'a> {
    pub id: u16,
    pub name: &'a Arc<str>,
    pub url: &'a str,
    pub username: Option<&'a str>,
    pub password: Option<&'a str>,
    pub priority: i16,
    pub max_connections: u16,
    pub exp_date: Option<i64>,
    pub enabled: bool,
    pub is_root: bool,
}

impl InputAccountSlotDto<'_> {
    #[must_use]
    pub fn is_expired_at(&self, now_secs: i64) -> bool { self.exp_date.is_some_and(|exp| exp <= now_secs) }

    #[must_use]
    pub fn is_usable_at(&self, now_secs: i64) -> bool { self.enabled && !self.is_expired_at(now_secs) }
}

impl ConfigInputDto {
    /// The root account first, then every alias in declaration order.
    pub fn account_slots(&self) -> impl Iterator<Item = InputAccountSlotDto<'_>> {
        let root = InputAccountSlotDto {
            id: self.id,
            name: &self.name,
            url: &self.url,
            username: self.username.as_deref(),
            password: self.password.as_deref(),
            priority: self.priority,
            max_connections: self.max_connections,
            exp_date: self.exp_date,
            enabled: self.enabled && !self.account_disabled,
            is_root: true,
        };
        let input_enabled = self.enabled;
        let aliases = self.aliases.iter().flatten().map(move |alias: &ConfigInputAliasDto| InputAccountSlotDto {
            id: alias.id,
            name: &alias.name,
            url: &alias.url,
            username: alias.username.as_deref(),
            password: alias.password.as_deref(),
            priority: alias.priority,
            max_connections: alias.max_connections,
            exp_date: alias.exp_date,
            enabled: input_enabled && alias.enabled,
            is_root: false,
        });
        std::iter::once(root).chain(aliases)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_slots_list_root_first_with_effective_enabled_state() {
        let input = ConfigInputDto {
            name: Arc::from("input"),
            enabled: true,
            account_disabled: true,
            aliases: Some(vec![
                ConfigInputAliasDto {
                    name: Arc::from("a1"),
                    url: "http://a".into(),
                    enabled: true,
                    ..Default::default()
                },
                ConfigInputAliasDto {
                    name: Arc::from("a2"),
                    url: "http://b".into(),
                    enabled: false,
                    exp_date: Some(10),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let slots: Vec<_> = input.account_slots().collect();
        assert_eq!(slots.len(), 3);
        assert!(slots[0].is_root);
        assert!(!slots[0].enabled, "root with account_disabled must not be enabled");
        assert!(!slots[1].is_root);
        assert!(slots[1].enabled);
        assert!(!slots[2].enabled);
        assert!(slots[2].is_expired_at(10));
    }

    #[test]
    fn disabled_input_disables_every_slot() {
        let input = ConfigInputDto {
            name: Arc::from("input"),
            enabled: false,
            aliases: Some(vec![ConfigInputAliasDto {
                name: Arc::from("a1"),
                url: "http://a".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert!(input.account_slots().all(|slot| !slot.enabled));
    }
}
