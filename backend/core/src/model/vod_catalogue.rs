use crate::model::{ConfigInput, ConfigInputFlags};
use std::{collections::HashMap, sync::Arc};

/// Inputs still supplying a target's published VOD, independent of any viewer or replay window.
/// A retained movie names the member that supplied it (root or alias); playback needs its owning input.
pub struct VodCatalogueSources {
    by_member: HashMap<Arc<str>, Arc<ConfigInput>>,
    excluded_any: bool,
}

impl VodCatalogueSources {
    pub(super) fn from_target_inputs(inputs: &[Arc<ConfigInput>]) -> Self {
        let mut by_member = HashMap::new();
        let mut excluded_any = false;
        for input in inputs {
            if !input.enabled || input.has_flag(ConfigInputFlags::SkipVod) {
                excluded_any = true;
                continue;
            }
            by_member.insert(Arc::clone(&input.name), Arc::clone(input));
            for alias in input.aliases.iter().flatten() {
                if alias.enabled {
                    by_member.insert(Arc::clone(&alias.name), Arc::clone(input));
                } else {
                    excluded_any = true;
                }
            }
        }
        Self { by_member, excluded_any }
    }

    pub fn is_empty(&self) -> bool { self.by_member.is_empty() }

    /// Whether a configured VOD supplier or alias is excluded, or none exists. An input removed from the
    /// config is not seen here: its categories stay listed until the next refresh, `owner_of` blocks its films.
    pub fn hides_any(&self) -> bool { self.excluded_any || self.by_member.is_empty() }

    /// Names of the inputs and aliases whose films are listed, in no particular order.
    pub fn members(&self) -> impl Iterator<Item = &str> { self.by_member.keys().map(AsRef::as_ref) }

    pub fn owner_of(&self, member: &str) -> Option<&Arc<ConfigInput>> { self.by_member.get(member) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConfigInputAlias, ConfigInputOptions};
    use shared::model::ConfigInputAliasDto;

    #[test]
    fn vod_catalogue_members_follow_their_target_input() {
        let alias = |name: &str, enabled| {
            ConfigInputAlias::from(&ConfigInputAliasDto { name: name.into(), enabled, ..Default::default() })
        };
        let mut input = Arc::new(ConfigInput {
            name: "films".into(),
            enabled: true,
            aliases: Some(vec![alias("backup", true), alias("retired", false)]),
            ..Default::default()
        });
        let sources = VodCatalogueSources::from_target_inputs(std::slice::from_ref(&input));
        for name in ["films", "backup"] {
            assert!(Arc::ptr_eq(sources.owner_of(name).unwrap(), &input));
        }
        assert!(sources.owner_of("retired").is_none());
        assert!(sources.owner_of("other-target").is_none());

        Arc::make_mut(&mut input).enabled = false;
        assert!(VodCatalogueSources::from_target_inputs(std::slice::from_ref(&input)).is_empty());
        let config = Arc::make_mut(&mut input);
        config.enabled = true;
        config.options = Some(ConfigInputOptions {
            flags: ConfigInputFlags::SkipVod.into(),
            ..ConfigInputOptions::defaults().clone()
        });
        assert!(VodCatalogueSources::from_target_inputs(&[input]).is_empty());
    }

    #[test]
    fn hides_any_reports_excluded_vod_suppliers_and_empty_targets() {
        let alias = |name: &str, enabled| {
            ConfigInputAlias::from(&ConfigInputAliasDto { name: name.into(), enabled, ..Default::default() })
        };
        let active = ConfigInput {
            name: "films".into(),
            enabled: true,
            aliases: Some(vec![alias("backup", true)]),
            ..Default::default()
        };

        // All enabled (including aliases) -> false.
        let all_enabled = VodCatalogueSources::from_target_inputs(&[Arc::new(active.clone())]);
        assert!(!all_enabled.hides_any());

        // Disabled input -> true.
        let disabled_input = ConfigInput { enabled: false, ..active.clone() };
        assert!(VodCatalogueSources::from_target_inputs(&[Arc::new(disabled_input)]).hides_any());

        // SkipVod input -> true.
        let skip_vod_input = ConfigInput {
            options: Some(ConfigInputOptions {
                flags: ConfigInputFlags::SkipVod.into(),
                ..ConfigInputOptions::defaults().clone()
            }),
            ..active.clone()
        };
        assert!(VodCatalogueSources::from_target_inputs(&[Arc::new(skip_vod_input)]).hides_any());

        // Disabled alias on an enabled input -> true.
        let disabled_alias = ConfigInput { aliases: Some(vec![alias("backup", false)]), ..active };
        assert!(VodCatalogueSources::from_target_inputs(&[Arc::new(disabled_alias)]).hides_any());

        // No inputs -> true.
        assert!(VodCatalogueSources::from_target_inputs(&[]).hides_any());
    }
}
