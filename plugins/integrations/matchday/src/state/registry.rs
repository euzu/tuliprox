//! Last-seen markers for the keys the hooks write.
//!
//! The host has no KV listing, so a key that is no longer written can only be
//! found through a record of what was written. Every `inv:`, `match:`, `plan:`
//! and `numbering:` key is registered here with the run generation that last
//! touched it. The refresh task's sweep deletes the keys of inputs that are no
//! longer configured and the binding keys no run has touched for a few
//! generations.
//!
//! The registry is a hint, never the data, and every reader tolerates a missing
//! row: a plan is read from its own `plan:` key, a report from its `match:` key,
//! an inventory from its `inv:` key and a matcher cache from its `matchcache:`
//! key, so no lookup depends on this map. A lost marker only means a stale key
//! survives one more sweep, and the next [`touch`] of that key heals the row.
//!
//! The map is still a load-mutate-store: two guest calls that write different
//! keys at the same moment (the host runs up to four instances) can lose one
//! row, because KV writes are buffered per call and there is no
//! compare-and-swap. Nothing is corrupted when that happens — the key itself is
//! already stored, only the hint is missing until the key is written again.
//!
//! | key | value |
//! | --- | --- |
//! | `state:seen` | base key -> `{generation, owner}` |
//! | `state:generation` | the registry's run counter, advanced once per `playlist.loaded` pass |
//! | `match:generation:<input>` | the input's pass counter, the matcher cache ages by it |
//!
//! The single `match:generation` counter of earlier releases is dropped by
//! [`sweep`]. The matcher cache ages per input now: a cache entry's generation
//! changes once per pass of its input, not once per batch.

use super::{chunk, inventory, matches, plans};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tuliprox_plugin_sdk::prelude::*;

const SEEN_KEY: &str = "state:seen";
/// The registry's run counter. [`touch`] stamps a row with it and [`sweep`]
/// compares the age of a key against it.
const GENERATION_KEY: &str = "state:generation";
/// The prefix of one input's pass counter. The matcher cache ages by it.
const INPUT_GENERATION_PREFIX: &str = "match:generation:";
/// The single counter earlier releases kept for the matcher cache. It is
/// dropped by [`sweep`] and nobody reads it.
const LEGACY_GENERATION_KEY: &str = "match:generation";

/// One registered key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenEntry {
    /// The run generation that last wrote the key.
    pub generation: u64,
    /// The input name, or `kind:name` for a plan binding.
    pub owner: String,
}

/// The stored registry run counter.
pub fn generation() -> Result<u64, String> { Ok(kv::get_json::<u64>(GENERATION_KEY)?.unwrap_or(0)) }

/// The KV key of an input's pass counter.
#[must_use]
pub fn input_generation_key(input: &str) -> String { format!("{INPUT_GENERATION_PREFIX}{}", super::key_part(input)) }

/// The stored pass counter of `input`; the matcher cache ages by it.
pub fn input_generation(input: &str) -> Result<u64, String> {
    Ok(kv::get_json::<u64>(&input_generation_key(input))?.unwrap_or(0))
}

/// Advances the registry run counter and the pass counter of `input`, and
/// returns the input's new generation. One complete or partial `playlist.loaded`
/// pass advances both once, however many batches it has; the matcher cache and
/// the sweep age by passes, not by calls.
pub fn next_generation(input: &str) -> Result<u64, String> {
    let clock = generation()?.saturating_add(1);
    kv::set_json(GENERATION_KEY, &clock)?;
    let key = input_generation_key(input);
    let next = input_generation(input)?.saturating_add(1);
    kv::set_json(&key, &next)?;
    touch(&key, input)?;
    Ok(next)
}

fn entries() -> BTreeMap<String, SeenEntry> {
    chunk::load::<BTreeMap<String, SeenEntry>>(SEEN_KEY).ok().flatten().unwrap_or_default()
}

fn write(map: &BTreeMap<String, SeenEntry>) -> Result<(), String> { chunk::store(SEEN_KEY, map) }

/// Records that `key` was written by `owner` in the current generation.
pub fn touch(key: &str, owner: &str) -> Result<(), String> {
    let mut map = entries();
    let generation = generation()?;
    let entry = SeenEntry { generation, owner: owner.to_string() };
    if map.get(key) == Some(&entry) {
        return Ok(());
    }
    map.insert(key.to_string(), entry);
    write(&map)
}

/// The registry rows, by base key.
#[must_use]
pub fn seen_entries() -> BTreeMap<String, SeenEntry> { entries() }

/// Resolves `input` case-insensitively against the inputs the hooks registered
/// in `seen`: the spelling the hooks wrote its keys under, else `input` trimmed.
#[must_use]
pub fn resolve_input_name(seen: &BTreeMap<String, SeenEntry>, input: &str) -> String {
    let wanted = input.trim();
    if seen.keys().any(|key| key == &matches::key(wanted) || key == &inventory::key(wanted)) {
        return wanted.to_string();
    }
    seen.iter()
        .filter(|(key, entry)| {
            (key.starts_with("inv:") || key.starts_with("match:") || key.starts_with("matchcache:"))
                && entry.owner.trim().eq_ignore_ascii_case(wanted)
        })
        .max_by_key(|(key, entry)| (key.starts_with("match:"), entry.generation))
        .map_or_else(|| wanted.to_string(), |(_, entry)| entry.owner.trim().to_string())
}

/// The registered keys that start with `prefix`.
#[must_use]
pub fn keys_with_prefix(prefix: &str) -> Vec<String> {
    entries().into_keys().filter(|key| key.starts_with(prefix)).collect()
}

/// Forgets the marker of a key that was deleted.
pub fn forget(key: &str) -> Result<(), String> {
    let mut map = entries();
    if map.remove(key).is_some() {
        write(&map)?;
    }
    Ok(())
}

/// Whether the `plan:` key of `owner` (`kind:name`) is registered and not itself
/// stale, so a `numbering:` signature it needs must stay.
fn plan_alive(map: &BTreeMap<String, SeenEntry>, owner: &str, current: u64, max_age: u64) -> bool {
    let Some((kind, name)) = owner.split_once(':') else { return false };
    map.get(&plans::key(kind, name)).is_some_and(|plan| current.saturating_sub(plan.generation) <= max_age)
}

/// Drops the single matcher-cache counter of earlier releases. The counter is
/// per input now, so a leftover global value could be mistaken for an input's
/// generation by an operator reading the store.
fn drop_legacy_generation() {
    if let Err(err) = kv::delete(LEGACY_GENERATION_KEY) {
        warn!("could not drop the legacy match generation counter: {err}");
    }
}

/// Deletes the `inv:`/`match:` (inventory, report, cursor, pass and generation)
/// and `matchcache:` keys of inputs that are no longer configured, and the
/// `plan:` and `numbering:` keys no run has touched for more than `max_age`
/// generations. A `numbering:` signature whose `plan:` key is alive stays: it
/// records the settings the stored numbers were laid out under, and only a
/// settings change rewrites it. `Ok` is the number of keys removed.
pub fn sweep(configured_inputs: &[String], max_age: u64) -> Result<usize, String> {
    drop_legacy_generation();
    let current = generation()?;
    let map = entries();
    let mut kept: BTreeMap<String, SeenEntry> = BTreeMap::new();
    let mut removed = 0usize;
    for (key, entry) in map.iter() {
        let key = key.clone();
        let entry = entry.clone();
        let stale = current.saturating_sub(entry.generation) > max_age;
        let unconfigured_input =
            (key.starts_with("inv:") || key.starts_with("match:") || key.starts_with("matchcache:"))
                && !configured_inputs.iter().any(|input| input.trim().eq_ignore_ascii_case(entry.owner.trim()));
        let stale_plan = stale && key.starts_with("plan:");
        let stale_numbering =
            stale && key.starts_with("numbering:") && !plan_alive(&map, &entry.owner, current, max_age);
        if !unconfigured_input && !stale_plan && !stale_numbering {
            kept.insert(key, entry);
            continue;
        }
        match chunk::delete(&key) {
            Ok(()) => removed += 1,
            Err(err) => {
                warn!("could not sweep {key}: {err}");
                kept.insert(key, entry);
                continue;
            }
        }
        if stale_plan {
            if let Some((kind, name)) = entry.owner.split_once(':') {
                if let Err(err) = plans::unregister(kind, name) {
                    warn!("could not unregister the stale binding `{}`: {err}", entry.owner);
                }
            }
        }
    }
    if kept.len() != entries().len() {
        write(&kept)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    #[test]
    fn the_input_generation_starts_at_zero_and_moves_forward_per_input() {
        mock::reset();
        assert_eq!(input_generation("Provider A").expect("the counter reads"), 0);
        assert_eq!(next_generation("Provider A").expect("the counter increments"), 1);
        assert_eq!(next_generation("Provider A").expect("the counter increments"), 2);
        assert_eq!(input_generation("Provider A").expect("the counter reads"), 2);
        assert_eq!(input_generation("Provider B").expect("another input reads"), 0);
        assert_eq!(generation().expect("the registry counter reads"), 2, "the registry clock moved with both passes");
    }

    #[test]
    fn a_sweep_drops_the_legacy_global_generation_key() {
        mock::reset();
        mock::set_now(1_500);
        kv::set_json(LEGACY_GENERATION_KEY, &4u64).expect("the legacy key stores");
        sweep(&[], 5).expect("the sweep runs");
        assert_eq!(kv::get_json::<u64>(LEGACY_GENERATION_KEY).expect("the legacy key reads"), None);
    }

    #[test]
    fn a_sweep_drops_the_keys_of_an_unconfigured_input() {
        mock::reset();
        mock::set_now(1_000);
        next_generation("Provider A").expect("the counter increments");
        chunk::store("inv:Provider A", &vec![1u8]).expect("the inventory stores");
        touch("inv:Provider A", "Provider A").expect("the marker stores");
        chunk::store("match:Provider B", &vec![1u8]).expect("the report stores");
        touch("match:Provider B", "Provider B").expect("the marker stores");

        let removed = sweep(&["provider a".to_string()], 5).expect("the sweep runs");
        assert_eq!(removed, 1);
        assert_eq!(chunk::load::<Vec<u8>>("inv:Provider A").expect("the inventory reads"), Some(vec![1]));
        assert_eq!(chunk::load::<Vec<u8>>("match:Provider B").expect("the report reads"), None);
    }

    #[test]
    fn a_sweep_drops_a_plan_no_run_has_touched() {
        mock::reset();
        mock::set_now(2_000);
        for _ in 0..4 {
            next_generation("Provider A").expect("the counter increments");
        }
        plans::store(&plans::PlanState {
            kind: "target".to_string(),
            name: "Main TV".to_string(),
            updated_at: 2_000,
            ..plans::PlanState::default()
        })
        .expect("the plan stores");
        for _ in 0..4 {
            next_generation("Provider A").expect("the counter increments");
        }
        assert_eq!(
            sweep(&["Provider A".to_string()], 2).expect("the sweep runs"),
            1,
            "the plan is older than the bound"
        );
        assert_eq!(plans::load("target", "Main TV").expect("the plan reads"), None);
        assert!(plans::bindings().expect("the binding list reads").is_empty());
    }

    #[test]
    fn a_sweep_drops_a_numbering_signature_no_run_has_touched() {
        mock::reset();
        mock::set_now(3_000);
        next_generation("Provider A").expect("the counter increments");
        let key = "numbering:target:Main TV";
        chunk::store(key, &"layout".to_string()).expect("the signature stores");
        touch(key, "target:Main TV").expect("the marker stores");
        for _ in 0..4 {
            next_generation("Provider A").expect("the counter increments");
        }
        assert_eq!(
            sweep(&["Provider A".to_string()], 2).expect("the sweep runs"),
            1,
            "the signature is older than the bound"
        );
        assert_eq!(chunk::load::<String>(key).expect("the signature reads"), None);
    }

    #[test]
    fn a_sweep_keeps_a_numbering_signature_while_its_plan_is_alive() {
        mock::reset();
        mock::set_now(3_600);
        next_generation("Provider A").expect("the counter increments");
        chunk::store("numbering:target:Main TV", &"layout".to_string()).expect("the signature stores");
        touch("numbering:target:Main TV", "target:Main TV").expect("the marker stores");
        for _ in 0..4 {
            next_generation("Provider A").expect("the counter increments");
        }
        // The plan is refreshed every run; the numbering signature is written only
        // when the settings change, so it can look stale while its plan is alive.
        plans::store(&plans::PlanState {
            kind: "target".to_string(),
            name: "Main TV".to_string(),
            updated_at: 3_600,
            ..plans::PlanState::default()
        })
        .expect("the plan stores");
        assert_eq!(
            sweep(&["Provider A".to_string()], 2).expect("the sweep runs"),
            0,
            "the plan is alive, so its signature stays"
        );
        assert_eq!(
            chunk::load::<String>("numbering:target:Main TV").expect("the signature reads"),
            Some("layout".to_string())
        );
    }

    #[test]
    fn a_sweep_keeps_a_numbering_signature_touched_recently() {
        mock::reset();
        mock::set_now(3_500);
        next_generation("Provider A").expect("the counter increments");
        let key = "numbering:input:Provider A";
        chunk::store(key, &"layout".to_string()).expect("the signature stores");
        touch(key, "input:Provider A").expect("the marker stores");
        next_generation("Provider A").expect("the counter increments");
        assert_eq!(sweep(&["Provider A".to_string()], 2).expect("the sweep runs"), 0);
        assert_eq!(chunk::load::<String>(key).expect("the signature reads"), Some("layout".to_string()));
    }
}
