//! What one playlist update run touches, as resource keys.
//!
//! The run's own locks (`sequential_group`, the input lock, the target commit
//! lock) are what make concurrent runs safe. These keys name the same things so
//! a scheduler can avoid starting a run that would only wait on one of them:
//!
//! * `target:<name>` for every target the run updates,
//! * `input:<name>` for every input those targets' sources read, plus the
//!   provider input a staged overlay writes into,
//! * `sequential_group:<id>` for every group one of those inputs belongs to.
//!
//! Two runs that share a key would contend for the same lock, so they should
//! not be started together.

use std::collections::BTreeSet;
use tuliprox_core::model::{ConfigInput, ProcessTargets, SourcesConfig};

/// Which targets a run updates.
#[derive(Debug, Clone, Copy)]
pub enum UpdateSelection<'a> {
    /// Resolved target and input ids, as a queued manual update carries them.
    Targets(&'a ProcessTargets),
    /// Target names resolved when the run starts (a schedule); `None` is every target.
    Named(Option<&'a [String]>),
}

impl UpdateSelection<'_> {
    fn has_target(&self, id: u16, name: &str) -> bool {
        match self {
            Self::Targets(targets) => targets.has_target(id),
            Self::Named(Some(names)) => names.iter().any(|wanted| wanted.eq_ignore_ascii_case(name)),
            Self::Named(None) => true,
        }
    }

    fn has_input(&self, input: &ConfigInput) -> bool {
        match self {
            Self::Targets(targets) => targets.has_input(input.id),
            Self::Named(_) => true,
        }
    }
}

/// The resource keys of one playlist update run; see the module docs.
pub fn playlist_update_resources(sources: &SourcesConfig, selection: UpdateSelection<'_>) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for source in &sources.sources {
        let mut selected = false;
        for target in &source.targets {
            if selection.has_target(target.id, &target.name) {
                selected = true;
                keys.insert(format!("target:{}", target.name));
            }
        }
        if !selected {
            continue;
        }
        for name in &source.inputs {
            let Some(input) = sources.inputs.iter().find(|input| &input.name == name) else {
                // Unknown to the config: still name it, the run would look it up by this name.
                keys.insert(format!("input:{name}"));
                continue;
            };
            if !selection.has_input(input) {
                continue;
            }
            insert_input(&mut keys, sources, input);
        }
    }
    keys
}

fn insert_input(keys: &mut BTreeSet<String>, sources: &SourcesConfig, input: &ConfigInput) {
    keys.insert(format!("input:{}", input.name));
    if let Some(group) = input.sequential_group {
        keys.insert(format!("sequential_group:{group}"));
    }
    // A staged overlay stores its merged result in the provider input and runs
    // inside the provider's refresh, so it holds what the provider holds.
    if let Some(provider) = input.staged.as_ref().and_then(|staged| staged.for_input.as_ref()) {
        keys.insert(format!("input:{provider}"));
        if let Some(group) = sources
            .inputs
            .iter()
            .find(|candidate| &candidate.name == provider)
            .and_then(|provider| provider.sequential_group)
        {
            keys.insert(format!("sequential_group:{group}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::utils::Internable;
    use std::sync::Arc;
    use tuliprox_core::model::{ConfigInputStaged, ConfigSource, ConfigTarget};

    fn input(id: u16, name: &str, group: Option<u32>) -> Arc<ConfigInput> {
        Arc::new(ConfigInput {
            id,
            name: name.intern(),
            enabled: true,
            sequential_group: group,
            ..ConfigInput::default()
        })
    }

    fn target(id: u16, name: &str) -> Arc<ConfigTarget> {
        let dto = shared::model::ConfigTargetDto { id, name: name.to_string(), ..Default::default() };
        Arc::new(ConfigTarget::from(&dto))
    }

    fn sources() -> SourcesConfig {
        let mut staged = (*input(4, "overlay", None)).clone();
        staged.staged = Some(ConfigInputStaged {
            for_input: Some("provider-b".intern()),
            clusters: shared::model::ClusterFlags::all(),
        });
        SourcesConfig {
            inputs: vec![
                input(1, "provider-a", Some(7)),
                input(2, "provider-b", Some(7)),
                input(3, "solo", None),
                Arc::new(staged),
            ],
            sources: vec![
                ConfigSource { inputs: vec!["provider-a".intern()], targets: vec![target(10, "news")] },
                ConfigSource { inputs: vec!["overlay".intern()], targets: vec![target(11, "sports")] },
                ConfigSource { inputs: vec!["solo".intern()], targets: vec![target(12, "kids")] },
                ConfigSource { inputs: vec!["provider-b".intern()], targets: vec![target(13, "movies")] },
            ],
            ..SourcesConfig::default()
        }
    }

    fn keys(selection: UpdateSelection<'_>) -> Vec<String> {
        playlist_update_resources(&sources(), selection).into_iter().collect()
    }

    #[test]
    fn a_target_holds_its_inputs_and_their_sequential_group() {
        assert_eq!(
            keys(UpdateSelection::Named(Some(&["NEWS".to_string()]))),
            ["input:provider-a", "sequential_group:7", "target:news"]
        );
    }

    #[test]
    fn a_staged_overlay_holds_its_provider_and_the_provider_group() {
        // `sports` reads only the overlay, yet shares group 7 with `news` through the provider.
        assert_eq!(
            keys(UpdateSelection::Named(Some(&["sports".to_string()]))),
            ["input:overlay", "input:provider-b", "sequential_group:7", "target:sports"]
        );
    }

    #[test]
    fn every_target_holds_everything_and_resolved_ids_narrow_the_inputs() {
        // Three targets, four inputs (the overlay's provider among them), one group.
        assert_eq!(keys(UpdateSelection::Named(None)).len(), 9);
        let targets = ProcessTargets { enabled: true, inputs: vec![3], targets: vec![12], target_names: Vec::new() };
        assert_eq!(keys(UpdateSelection::Targets(&targets)), ["input:solo", "target:kids"]);
    }

    /// Two runs may start together when their keys are disjoint. The lane applies that rule;
    /// `app_state::playlist_update_control` tests start real jobs through the lane.
    fn run_together(a: &[&str], b: &[&str]) -> bool {
        let keys = |names: &[&str]| {
            keys(UpdateSelection::Named(Some(&names.iter().map(|n| (*n).to_string()).collect::<Vec<_>>())))
        };
        let (a, b) = (keys(a), keys(b));
        a.iter().all(|key| !b.contains(key))
    }

    #[test]
    fn updates_of_disjoint_inputs_may_run_in_parallel() {
        // `news` reads provider-a (group 7); `kids` reads `solo`, which is in no group.
        assert!(run_together(&["news"], &["kids"]));
    }

    #[test]
    fn updates_of_inputs_in_one_sequential_group_never_run_together() {
        // `sports` reads only the overlay, but its provider-b shares group 7 with news's provider-a.
        assert!(!run_together(&["news"], &["sports"]));
    }

    #[test]
    fn updates_sharing_a_target_never_run_together() {
        assert!(!run_together(&["news"], &["news"]));
    }

    #[test]
    fn an_update_of_a_staged_overlay_conflicts_with_one_reading_its_provider() {
        // `sports` reads only the overlay, which writes into provider-b; `movies` reads provider-b itself.
        let overlay = playlist_update_resources(&sources(), UpdateSelection::Named(Some(&["sports".to_string()])));
        let reader = playlist_update_resources(&sources(), UpdateSelection::Named(Some(&["movies".to_string()])));
        let shared: Vec<_> = overlay.intersection(&reader).map(String::as_str).collect();
        assert!(shared.contains(&"input:provider-b"), "the staged provider itself is the conflict: {shared:?}");
        assert!(!run_together(&["sports"], &["movies"]));
    }
}
