//! The previous plan of one managed-channel destination.
//!
//! Sticky numbering and keep-alive read the plan of the last reconcile: the
//! channel ids, their numbers, the streams each channel held and the lifecycle
//! instants it was created with. A channel that loses its streams while its
//! event is live keeps them from here until the event ends.

use super::{chunk, key_part};
use crate::lifecycle::{identity::FeedSide, PreviousChannel, PreviousMember};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use tuliprox_plugin_sdk::prelude::*;

/// A stream of one input that a stored plan channel holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldMember {
    pub event_id: String,
    pub stream_key: String,
    pub name: String,
    pub url: String,
}

/// Every member of `input` that any stored plan holds.
pub fn held_members(input: &str) -> Result<Vec<HeldMember>, String> {
    let mut held = Vec::new();
    for binding in bindings()? {
        let Some(state) = load(&binding.kind, &binding.name)? else { continue };
        for channel in state.channels {
            for member in channel.members {
                if member.input == input {
                    held.push(HeldMember {
                        event_id: channel.event_id.clone(),
                        stream_key: member.stream_key,
                        name: member.name,
                        url: member.url,
                    });
                }
            }
        }
    }
    Ok(held)
}

/// The stream keys of `input` that any stored plan holds.
pub fn held_streams(input: &str) -> Result<BTreeSet<String>, String> {
    Ok(held_members(input)?.into_iter().map(|member| member.stream_key).collect())
}

/// One stream a channel held.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMember {
    pub stream_key: String,
    pub input: String,
    pub url: String,
    /// The name the stream had when it matched the channel's event.
    pub name: String,
    pub provider_stream_id: String,
}

/// One channel of the last plan.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredChannel {
    pub id: String,
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyword: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_side: Option<FeedSide>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub members: Vec<StoredMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_at_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_at_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_at_unix: Option<i64>,
    /// The rendered channel name, for the `get-channels` report.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// The channel group, for the `get-channels` report.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
}

impl StoredChannel {
    /// The lifecycle view of this channel.
    #[must_use]
    pub fn to_previous(&self) -> PreviousChannel {
        PreviousChannel {
            id: self.id.clone(),
            event_id: self.event_id.clone(),
            segment: self.segment.clone(),
            keyword: self.keyword.clone(),
            feed_side: self.feed_side,
            feed_team_id: self.feed_team_id.clone(),
            number: self.number,
            locked: self.locked,
            members: self
                .members
                .iter()
                .map(|member| PreviousMember { input: member.input.clone(), stream_key: member.stream_key.clone() })
                .collect(),
            create_at_unix: self.create_at_unix,
            end_at_unix: self.end_at_unix,
            delete_at_unix: self.delete_at_unix,
        }
    }
}

/// The stored plan of one binding.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanState {
    /// `input` or `target`.
    pub kind: String,
    /// The destination input or target name.
    pub name: String,
    pub updated_at: i64,
    /// When the daily re-layout last ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reset_unix: Option<i64>,
    /// Whether a one-shot re-layout is armed for the next run.
    #[serde(default)]
    pub relayout_pending: bool,
    pub channels: Vec<StoredChannel>,
}

impl PlanState {
    /// The destination in its `kind:name` form.
    #[must_use]
    pub fn binding(&self) -> String { format!("{}:{}", self.kind, self.name) }

    /// The channels in the shape the lifecycle planner reads.
    #[must_use]
    pub fn previous(&self) -> Vec<PreviousChannel> { self.channels.iter().map(StoredChannel::to_previous).collect() }

    /// The stored channel with `id`.
    #[must_use]
    pub fn channel(&self, id: &str) -> Option<&StoredChannel> { self.channels.iter().find(|channel| channel.id == id) }
}

/// One destination the plugin has reconciled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    /// `input` or `target`.
    pub kind: String,
    /// The destination input or target name.
    pub name: String,
}

const BINDINGS_KEY: &str = "plan-bindings";

/// Every destination the plugin has stored a plan for.
///
/// The index is a hint, not the data: each plan lives under its own
/// `plan:<kind>:<name>` key, so a lost index update can only hide a plan from
/// an unfiltered listing, never corrupt one. `get-channels` with an explicit
/// binding reads the plan key directly, and the next reconcile of a binding
/// re-adds its index row. Writers therefore tolerate each other instead of
/// serializing on one shared value; the load-mutate-store below is not atomic
/// under concurrent calls, and every reader copes with a missing row.
pub fn bindings() -> Result<Vec<Binding>, String> { Ok(chunk::load(BINDINGS_KEY)?.unwrap_or_default()) }

fn register(kind: &str, name: &str) -> Result<(), String> {
    let binding = Binding { kind: kind.to_string(), name: name.to_string() };
    for _ in 0..3 {
        let mut stored = bindings()?;
        if stored.contains(&binding) {
            return Ok(());
        }
        stored.push(binding.clone());
        stored.sort_by(|left, right| {
            (left.kind.as_str(), left.name.as_str()).cmp(&(right.kind.as_str(), right.name.as_str()))
        });
        chunk::store(BINDINGS_KEY, &stored)?;
        // Re-read: a concurrent writer may have overwritten the merged list with
        // one that does not carry this binding yet.
        if bindings()?.contains(&binding) {
            return Ok(());
        }
    }
    warn!("the binding index missed `{kind}:{name}`; its plan is stored under its own key");
    Ok(())
}

/// Removes a binding from the index; the plan key is deleted separately.
pub fn unregister(kind: &str, name: &str) -> Result<(), String> {
    let mut stored = bindings()?;
    let before = stored.len();
    stored.retain(|binding| !(binding.kind == kind && binding.name == name));
    if stored.len() != before {
        chunk::store(BINDINGS_KEY, &stored)?;
    }
    Ok(())
}

/// The KV key of one destination: its kind (`input` or `target`) and name.
#[must_use]
pub fn key(kind: &str, name: &str) -> String { format!("plan:{}:{}", key_part(kind), key_part(name)) }

/// Stores `state`, replacing the previous plan of the binding.
pub fn store(state: &PlanState) -> Result<(), String> {
    let key = key(&state.kind, &state.name);
    chunk::store(&key, state)?;
    register(&state.kind, &state.name)?;
    super::registry::touch(&key, &format!("{}:{}", state.kind, state.name))
}

/// The stored plan of the destination `kind`/`name`.
pub fn load(kind: &str, name: &str) -> Result<Option<PlanState>, String> { chunk::load(&key(kind, name)) }

/// Removes the stored plan of the destination.
pub fn delete(kind: &str, name: &str) -> Result<(), String> {
    chunk::delete(&key(kind, name))?;
    super::registry::forget(&key(kind, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    fn channel(id: &str, number: i64, member: &str) -> StoredChannel {
        StoredChannel {
            id: id.to_string(),
            event_id: "evt-1".to_string(),
            number: Some(number),
            members: vec![StoredMember {
                stream_key: member.to_string(),
                input: "Provider A".to_string(),
                url: format!("https://provider.example/{member}.ts"),
                name: "Chiefs at Lions".to_string(),
                provider_stream_id: member.to_string(),
            }],
            create_at_unix: Some(100),
            end_at_unix: Some(200),
            delete_at_unix: Some(300),
            ..StoredChannel::default()
        }
    }

    #[test]
    fn the_binding_index_is_a_hint_and_heals_on_the_next_store() {
        mock::reset();
        mock::set_now(1_000);
        let plan = |name: &str| PlanState {
            kind: "target".to_string(),
            name: name.to_string(),
            updated_at: 1_000,
            ..PlanState::default()
        };
        store(&plan("A")).expect("the plan stores");
        store(&plan("B")).expect("the plan stores");
        assert_eq!(bindings().expect("the index reads").len(), 2);

        // A concurrent writer that read the list before these stores would have
        // overwritten it with a shorter one. The plans are untouched.
        chunk::store("plan-bindings", &Vec::<Binding>::new()).expect("the lost index is simulated");
        assert!(bindings().expect("the index reads").is_empty());
        assert!(load("target", "A").expect("the plan reads").is_some(), "the plan key is authoritative");

        store(&plan("B")).expect("the plan stores again");
        assert_eq!(
            bindings().expect("the index reads"),
            [Binding { kind: "target".to_string(), name: "B".to_string() }]
        );
        assert!(load("target", "A").expect("the plan still reads").is_some());
    }

    #[test]
    fn a_plan_round_trips_per_binding_and_converts_to_previous_channels() {
        mock::reset();
        mock::set_now(1_000);
        let state = PlanState {
            kind: "target".to_string(),
            name: "Main TV".to_string(),
            updated_at: 1_000,
            last_reset_unix: Some(900),
            relayout_pending: false,
            channels: vec![channel("matchday-event-1", 101, "10")],
        };
        store(&state).expect("the mock store accepts it");
        let loaded = load("target", "Main TV").expect("the plan reads").expect("the plan exists");
        assert_eq!(loaded, state);
        assert_eq!(load("input", "Main TV").expect("another kind is separate"), None);
        assert_eq!(key("target", "Main TV"), "plan:target:Main TV");
        assert_eq!(loaded.binding(), "target:Main TV");
        assert_eq!(
            bindings().expect("the binding list reads"),
            vec![Binding { kind: "target".to_string(), name: "Main TV".to_string() }]
        );
        let previous = loaded.previous();
        assert_eq!(previous.len(), 1);
        assert_eq!(
            previous[0].members,
            [PreviousMember { input: "Provider A".to_string(), stream_key: "10".to_string() }]
        );
        assert_eq!(previous[0].number, Some(101));
        assert_eq!(loaded.channel("matchday-event-1").map(|channel| channel.event_id.as_str()), Some("evt-1"));
    }
}
