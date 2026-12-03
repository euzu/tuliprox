//! The batch progress of one input's `playlist.loaded` pass.
//!
//! The host splits one input load into calls of `plugins.batch_size` channels
//! and commits KV writes at the end of every call. This record names the pass,
//! the number of calls it has, and which call indexes were already processed, so
//! each call can merge its batch into the stored inventory and report and the
//! call that completes the pass knows it may prune what the pass no longer sees.
//!
//! `seen` is a sorted list of distinct indexes, bounded by `count`. A call that
//! reports another pass id starts a new pass and replaces this record.
//!
//! The host calls the batches of one input pass sequentially. Two passes of one
//! input that overlap would each see the other's pass id, reset the progress and
//! advance the generation, so neither completes: pruning stays deferred and the
//! stored rows accumulate until one pass runs alone. A lost progress record in
//! the read-modify-write of the inventory, the report and this record is healed
//! by the next complete pass, and no reader depends on an intermediate state.

use super::{chunk, key_part};
use serde::{Deserialize, Serialize};

/// The KV key of an input's pass progress.
#[must_use]
pub fn key(input: &str) -> String { format!("match:pass:{}", key_part(input)) }

/// The progress of one `playlist.loaded` pass of one input.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassState {
    /// Host-minted id of the pass.
    pub pass: u64,
    /// Number of calls in the pass.
    pub count: u32,
    /// The call indexes processed in this pass, sorted and distinct.
    pub seen: Vec<u32>,
    /// The input's match generation when the pass started.
    pub generation: u64,
}

impl PassState {
    /// A pass that starts with its first processed call.
    #[must_use]
    pub fn started(pass: u64, count: u32, generation: u64) -> Self {
        Self { pass, count, seen: Vec::new(), generation }
    }

    /// Records one processed call and returns whether the pass is complete.
    ///
    /// An index outside `0..count` is ignored: it cannot complete a pass the
    /// host described.
    pub fn record(&mut self, index: u32) -> bool {
        if index < self.count {
            match self.seen.binary_search(&index) {
                Ok(_) => {}
                Err(position) => self.seen.insert(position, index),
            }
        }
        self.is_complete()
    }

    /// Whether every call index `0..count` was processed.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.count > 0
            && usize::try_from(self.count).is_ok_and(|count| self.seen.len() == count)
            && self.seen.last().copied() == self.count.checked_sub(1)
    }
}

/// The stored progress of `input`.
pub fn load(input: &str) -> Result<Option<PassState>, String> { chunk::load(&key(input)) }

/// Stores the progress of `input`, replacing an earlier pass.
pub fn store(input: &str, state: &PassState) -> Result<(), String> {
    chunk::store(&key(input), state)?;
    super::registry::touch(&key(input), input)
}

/// Removes the stored progress of `input`.
pub fn delete(input: &str) -> Result<(), String> {
    chunk::delete(&key(input))?;
    super::registry::forget(&key(input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    #[test]
    fn a_pass_is_complete_only_when_every_index_is_seen() {
        let mut state = PassState::started(7, 3, 1);
        assert!(!state.record(0));
        assert!(!state.record(2), "index 1 is still missing");
        assert_eq!(state.seen, [0, 2]);
        assert!(state.record(1), "the last index completes the pass");
        assert!(state.record(1), "a repeated call changes nothing");
        assert_eq!(state.seen, [0, 1, 2]);
    }

    #[test]
    fn a_single_call_pass_is_complete_at_its_first_index() {
        let mut state = PassState::started(1, 1, 1);
        assert!(!state.is_complete());
        assert!(state.record(0));
        assert!(state.is_complete());
    }

    #[test]
    fn an_index_outside_the_count_never_completes_the_pass() {
        let mut state = PassState::started(1, 0, 1);
        assert!(!state.record(0), "an empty pass has no index");
        let mut state = PassState::started(1, 2, 1);
        assert!(!state.record(2), "index 2 lies outside 0..2");
        assert!(!state.record(0));
        assert_eq!(state.seen, [0]);
    }

    #[test]
    fn a_pass_round_trips_per_input() {
        mock::reset();
        mock::set_now(1_000);
        let state = PassState::started(11, 2, 3);
        store("Provider A", &state).expect("the mock store accepts it");
        assert_eq!(load("Provider A").expect("the pass reads"), Some(state));
        assert_eq!(load("Provider B").expect("another input is separate"), None);
        assert_eq!(key("Provider A"), "match:pass:Provider A");
        delete("Provider A").expect("the mock store deletes");
        assert_eq!(load("Provider A").expect("the deleted input reads"), None);
    }
}
