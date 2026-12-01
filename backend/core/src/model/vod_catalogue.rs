use crate::model::{ConfigInput, ConfigInputFlags};
use std::{collections::HashMap, sync::Arc};

/// Inputs still supplying a target's published VOD, independent of any viewer or replay window.
/// A retained movie names the member that supplied it (root or alias); playback needs its owning input.
pub struct VodCatalogueSources {
    by_member: HashMap<Arc<str>, Arc<ConfigInput>>,
}

impl VodCatalogueSources {
    pub(super) fn from_target_inputs(inputs: &[Arc<ConfigInput>]) -> Self {
        let mut by_member = HashMap::new();
        for input in inputs.iter().filter(|input| input.enabled && !input.has_flag(ConfigInputFlags::SkipVod)) {
            by_member.insert(Arc::clone(&input.name), Arc::clone(input));
            for alias in input.aliases.iter().flatten().filter(|alias| alias.enabled) {
                by_member.insert(Arc::clone(&alias.name), Arc::clone(input));
            }
        }
        Self { by_member }
    }

    pub fn is_empty(&self) -> bool { self.by_member.is_empty() }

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
}
