//! Deterministic collection enumerators.
//!
//! Every enumerator walks the same collection slice and returns positions
//! into it. The full state is `(seed, position)`, so a saved state replays
//! to the identical sequence after a restart - shuffles rebuild their cycle
//! permutation from the seed, random streams replay their draws.
//!
//! The seeded streams use splitmix64. It is small, dependency-free, and
//! stable across platforms, which is what makes persisted positions exact.

use crate::collection::PlayoutCandidate;
use serde::{Deserialize, Serialize};

const SPLITMIX_STEP: u64 = 0x9E37_79B9_7F4A_7C15;

/// Serializable enumerator state. Hosts persist it inside the playout file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EnumeratorState {
    Chronological {
        position: u64,
    },
    SeasonEpisode {
        position: u64,
    },
    Shuffled {
        seed: u64,
        position: u64,
        /// Last index of the cycle before the cycle at `position`; lets a
        /// restore build only that cycle instead of replaying every cycle.
        #[serde(default)]
        prev_last: Option<usize>,
    },
    Random {
        seed: u64,
        position: u64,
        /// Most recently drawn index; lets a restore jump straight to the
        /// saved stream position instead of replaying every draw.
        #[serde(default)]
        last: Option<usize>,
    },
}

impl EnumeratorState {
    pub fn position(&self) -> u64 {
        match self {
            Self::Chronological { position }
            | Self::SeasonEpisode { position }
            | Self::Shuffled { position, .. }
            | Self::Random { position, .. } => *position,
        }
    }
}

/// Minimal splitmix64 stream. The state advances by the golden-gamma step
/// before each mix, so replaying `position` draws needs no stored stream.
#[derive(Debug, Clone)]
struct SplitMix64 {
    state: u64,
}

/// Replay bound for restores without a persisted shortcut. Positions past
/// this jump the stream state in O(1) instead of replaying every draw.
const MAX_REPLAY: u64 = 10_000_000;

impl SplitMix64 {
    fn new(seed: u64) -> Self { Self { state: seed } }

    /// Stream state after `draws` outputs of the seeded stream.
    fn jumped(seed: u64, draws: u64) -> Self { Self { state: seed.wrapping_add(draws.wrapping_mul(SPLITMIX_STEP)) } }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(SPLITMIX_STEP);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn to_usize(value: u64) -> usize { usize::try_from(value).unwrap_or(usize::MAX) }

pub(crate) fn collection_fingerprint(collection: &[PlayoutCandidate]) -> u64 { fingerprint(collection) }

fn fingerprint(collection: &[PlayoutCandidate]) -> u64 {
    fn mix_bytes(hash: &mut u64, bytes: &[u8]) {
        for &byte in bytes {
            *hash = hash.wrapping_mul(1_099_511_628_211) ^ u64::from(byte);
        }
        *hash = hash.wrapping_mul(1_099_511_628_211) ^ 0xFF;
    }
    fn mix_optional(hash: &mut u64, value: Option<u64>) {
        match value {
            Some(value) => {
                *hash = hash.wrapping_mul(1_099_511_628_211) ^ 0x51;
                *hash = hash.wrapping_mul(1_099_511_628_211) ^ value;
            }
            None => *hash = hash.wrapping_mul(1_099_511_628_211) ^ 0xA0,
        }
    }
    #[cfg(test)]
    tests::bump_fingerprint_calls();
    let mut rng = SplitMix64::new(0xC0FF_EE12_3456_789A);
    let mut hash = rng.next_u64() ^ (collection.len() as u64).wrapping_mul(SPLITMIX_STEP);
    for candidate in collection {
        mix_bytes(&mut hash, candidate.id.as_bytes());
        hash = hash.wrapping_mul(1_099_511_628_211) ^ candidate.duration_ms;
        match &candidate.group {
            Some(group) => {
                hash = hash.wrapping_mul(1_099_511_628_211) ^ 0x47;
                mix_bytes(&mut hash, group.as_bytes());
            }
            None => hash = hash.wrapping_mul(1_099_511_628_211) ^ 0xA1,
        }
        let key = &candidate.order_key;
        mix_optional(&mut hash, key.season.map(u64::from));
        mix_optional(&mut hash, key.episode.map(u64::from));
        mix_optional(&mut hash, key.track.map(u64::from));
        mix_bytes(&mut hash, key.title.as_bytes());
    }
    hash
}

fn chronological_order(collection: &[PlayoutCandidate]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..collection.len()).collect();
    order.sort_by(|&a, &b| {
        collection[a].order_key.cmp(&collection[b].order_key).then_with(|| collection[a].id.cmp(&collection[b].id))
    });
    order
}

fn season_episode_order(collection: &[PlayoutCandidate]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..collection.len()).collect();
    order.sort_by(|&a, &b| {
        collection[a]
            .group
            .cmp(&collection[b].group)
            .then_with(|| collection[a].order_key.cmp(&collection[b].order_key))
            .then_with(|| collection[a].id.cmp(&collection[b].id))
    });
    order
}

/// One shuffle cycle written into `order`. `prev_last` is the final index of
/// the previous cycle; when the new cycle would open with it, the head swaps
/// with the tail so a cycle edge never repeats an item twice in a row.
fn shuffled_cycle_into(order: &mut Vec<usize>, count: usize, seed: u64, cycle: u64, prev_last: Option<usize>) {
    #[cfg(test)]
    tests::bump_shuffled_cycle_calls();
    order.clear();
    order.extend(0..count);
    if count < 2 {
        return;
    }
    let mut rng = SplitMix64::new(seed ^ cycle.wrapping_mul(SPLITMIX_STEP));
    for i in (1..count).rev() {
        let j = to_usize(rng.next_u64() % (i as u64 + 1));
        order.swap(i, j);
    }
    if let Some(prev) = prev_last {
        if order[0] == prev {
            order.swap(0, count - 1);
        }
    }
}

fn shuffled_cycle(count: usize, seed: u64, cycle: u64, prev_last: Option<usize>) -> Vec<usize> {
    let mut order = Vec::with_capacity(count);
    shuffled_cycle_into(&mut order, count, seed, cycle, prev_last);
    order
}

/// Rebuilds the permutation of `cycle` by replaying the chain from cycle 0,
/// returning `(order, prev_last_of_previous_cycle)` in a single pass.
fn shuffled_cycle_at(count: usize, seed: u64, cycle: u64) -> (Vec<usize>, Option<usize>) {
    let mut prev_last = None;
    let mut tail = None;
    let mut order = Vec::with_capacity(count);
    for current in 0..=cycle {
        tail = prev_last;
        shuffled_cycle_into(&mut order, count, seed, current, prev_last);
        prev_last = order.last().copied();
    }
    (order, tail)
}

/// Shared walk over a precomputed order. Position counts every returned
/// item and wraps at the collection size.
#[derive(Debug, Clone)]
struct OrderedWalk {
    position: u64,
    order: Vec<usize>,
    seen_fingerprint: u64,
}

impl OrderedWalk {
    fn new(position: u64) -> Self { Self { position, order: Vec::new(), seen_fingerprint: u64::MAX } }

    fn next_with_fingerprint(
        &mut self,
        collection: &[PlayoutCandidate],
        current: u64,
        build: fn(&[PlayoutCandidate]) -> Vec<usize>,
    ) -> Option<usize> {
        if collection.is_empty() {
            return None;
        }
        if current != self.seen_fingerprint || self.order.len() != collection.len() {
            self.order = build(collection);
            self.seen_fingerprint = current;
        }
        let index = self.order[to_usize(self.position % collection.len() as u64)];
        self.position += 1;
        Some(index)
    }

    fn next_with(
        &mut self,
        collection: &[PlayoutCandidate],
        build: fn(&[PlayoutCandidate]) -> Vec<usize>,
    ) -> Option<usize> {
        if collection.is_empty() {
            return None;
        }
        let current = fingerprint(collection);
        self.next_with_fingerprint(collection, current, build)
    }
}

/// Chronological order by the candidate order key.
#[derive(Debug, Clone)]
pub struct Chronological {
    walk: OrderedWalk,
}

impl Chronological {
    pub fn new() -> Self { Self { walk: OrderedWalk::new(0) } }

    pub fn from_position(position: u64) -> Self { Self { walk: OrderedWalk::new(position) } }

    pub fn next_index(&mut self, collection: &[PlayoutCandidate]) -> Option<usize> {
        self.walk.next_with(collection, chronological_order)
    }

    pub(crate) fn next_index_with_fingerprint(
        &mut self,
        collection: &[PlayoutCandidate],
        current: u64,
    ) -> Option<usize> {
        self.walk.next_with_fingerprint(collection, current, chronological_order)
    }

    pub fn position(&self) -> u64 { self.walk.position }
}

impl Default for Chronological {
    fn default() -> Self { Self::new() }
}

/// Group first, then season, episode, track, and title.
#[derive(Debug, Clone)]
pub struct SeasonEpisode {
    walk: OrderedWalk,
}

impl SeasonEpisode {
    pub fn new() -> Self { Self { walk: OrderedWalk::new(0) } }

    pub fn from_position(position: u64) -> Self { Self { walk: OrderedWalk::new(position) } }

    pub fn next_index(&mut self, collection: &[PlayoutCandidate]) -> Option<usize> {
        self.walk.next_with(collection, season_episode_order)
    }

    pub(crate) fn next_index_with_fingerprint(
        &mut self,
        collection: &[PlayoutCandidate],
        current: u64,
    ) -> Option<usize> {
        self.walk.next_with_fingerprint(collection, current, season_episode_order)
    }

    pub fn position(&self) -> u64 { self.walk.position }
}

impl Default for SeasonEpisode {
    fn default() -> Self { Self::new() }
}

/// Shuffle without repeats until the collection is exhausted, then a fresh
/// cycle whose head differs from the previous cycle tail.
#[derive(Debug, Clone)]
pub struct Shuffled {
    seed: u64,
    position: u64,
    order: Vec<usize>,
    seen_fingerprint: u64,
    /// Last index of the cycle before the cycle currently holding
    /// `position` (or the cycle starting at `position` on a boundary).
    prev_last: Option<usize>,
    /// Cycle the built `order` belongs to, when one is built.
    order_cycle: Option<u64>,
}

impl Shuffled {
    pub fn new(seed: u64) -> Self {
        Self { seed, position: 0, order: Vec::new(), seen_fingerprint: u64::MAX, prev_last: None, order_cycle: None }
    }

    pub fn from_state(seed: u64, position: u64) -> Self {
        Self { seed, position, order: Vec::new(), seen_fingerprint: u64::MAX, prev_last: None, order_cycle: None }
    }

    pub fn from_state_with_prev_last(seed: u64, position: u64, prev_last: Option<usize>) -> Self {
        Self { prev_last, ..Self::from_state(seed, position) }
    }

    pub fn seed(&self) -> u64 { self.seed }

    pub fn position(&self) -> u64 { self.position }

    /// The persisted previous-cycle tail for the cycle at `position`.
    /// Right after the last draw of a cycle, `order` still holds that
    /// finished cycle, so its tail is the next cycle's previous tail.
    fn snapshot_prev_last(&self) -> Option<usize> {
        let count = self.order.len() as u64;
        if count > 0
            && self.position > 0
            && self.position.is_multiple_of(count)
            && self.order_cycle == Some(self.position / count - 1)
        {
            return self.order.last().copied();
        }
        self.prev_last
    }

    fn ensure_order(&mut self, collection: &[PlayoutCandidate], current: u64) {
        if current != self.seen_fingerprint || self.order.len() != collection.len() {
            let count = collection.len();
            let cycle = if count == 0 { 0 } else { self.position / count as u64 };
            let persisted_prev = self.snapshot_prev_last().filter(|prev| *prev < count);
            let (order, prev_used) = if cycle == 0 {
                (shuffled_cycle(count, self.seed, 0, None), None)
            } else if let Some(prev_last) = persisted_prev {
                (shuffled_cycle(count, self.seed, cycle, Some(prev_last)), Some(prev_last))
            } else if cycle.saturating_mul(count as u64) <= MAX_REPLAY {
                shuffled_cycle_at(count, self.seed, cycle)
            } else {
                // No persisted tail and a chain replay would be unbounded:
                // build this cycle directly. Only the cycle-edge swap can
                // differ from a full replay in this corrupted-state case.
                (shuffled_cycle(count, self.seed, cycle, None), None)
            };
            self.order = order;
            self.prev_last = prev_used;
            self.order_cycle = Some(cycle);
            self.seen_fingerprint = current;
        }
    }

    pub fn next_index(&mut self, collection: &[PlayoutCandidate]) -> Option<usize> {
        if collection.is_empty() {
            return None;
        }
        let current = fingerprint(collection);
        self.next_index_with_fingerprint(collection, current)
    }

    pub(crate) fn next_index_with_fingerprint(
        &mut self,
        collection: &[PlayoutCandidate],
        current: u64,
    ) -> Option<usize> {
        if collection.is_empty() {
            return None;
        }
        self.ensure_order(collection, current);
        let count = collection.len() as u64;
        let offset = to_usize(self.position % count);
        if offset == 0 && self.position > 0 && self.order_cycle != Some(self.position / count) {
            let prev_last = self.order.last().copied();
            let cycle = self.position / count;
            shuffled_cycle_into(&mut self.order, to_usize(count), self.seed, cycle, prev_last);
            self.prev_last = prev_last;
            self.order_cycle = Some(cycle);
        }
        let index = self.order[offset];
        self.position += 1;
        Some(index)
    }
}

/// Random pick with replacement. A draw never repeats the previous index
/// while the collection holds more than one entry.
#[derive(Debug, Clone)]
pub struct Random {
    seed: u64,
    position: u64,
    rng: SplitMix64,
    last: Option<usize>,
    seen_fingerprint: u64,
}

impl Random {
    pub fn new(seed: u64) -> Self {
        Self { seed, position: 0, rng: SplitMix64::new(seed), last: None, seen_fingerprint: u64::MAX }
    }

    /// Restores a saved position. Small positions replay their draws,
    /// which also rebuilds the last index; huge positions jump the
    /// stream state in O(1) and leave the last index unknown instead of
    /// replaying an unbounded number of draws.
    pub fn from_state(seed: u64, position: u64, collection: &[PlayoutCandidate]) -> Self {
        Self::from_state_with_last(seed, position, None, collection)
    }

    /// Restores a saved position with its persisted last index. With a
    /// valid last index the stream jumps in O(1) at any position, so the
    /// no-repeat rule survives a restart without a replay.
    pub fn from_state_with_last(
        seed: u64,
        position: u64,
        last: Option<usize>,
        collection: &[PlayoutCandidate],
    ) -> Self {
        let mut random = Self::new(seed);
        random.seen_fingerprint = fingerprint(collection);
        if collection.is_empty() {
            random.position = position;
            return random;
        }
        if collection.len() == 1 {
            random.position = position;
            random.last = Some(0);
            return random;
        }
        if position > MAX_REPLAY || last.is_some_and(|index| index < collection.len()) {
            random.rng = SplitMix64::jumped(seed, position);
            random.position = position;
            random.last = last.filter(|index| *index < collection.len());
            return random;
        }
        for _ in 0..position {
            let _ = random.draw(collection.len());
        }
        random
    }

    pub fn seed(&self) -> u64 { self.seed }

    pub fn position(&self) -> u64 { self.position }

    fn draw(&mut self, count: usize) -> usize {
        if count == 1 {
            self.last = Some(0);
            self.position += 1;
            return 0;
        }
        let mut index = to_usize(self.rng.next_u64() % count as u64);
        if self.last == Some(index) {
            index = (index + 1) % count;
        }
        self.last = Some(index);
        self.position += 1;
        index
    }

    pub fn next_index(&mut self, collection: &[PlayoutCandidate]) -> Option<usize> {
        if collection.is_empty() {
            return None;
        }
        let current = fingerprint(collection);
        self.next_index_with_fingerprint(collection, current)
    }

    pub(crate) fn next_index_with_fingerprint(
        &mut self,
        collection: &[PlayoutCandidate],
        current: u64,
    ) -> Option<usize> {
        if collection.is_empty() {
            return None;
        }
        if current != self.seen_fingerprint {
            // Jump in O(1) and keep `last` when valid so the no-repeat
            // invariant survives collection updates without replaying.
            self.rng = SplitMix64::jumped(self.seed, self.position);
            self.last =
                if collection.len() == 1 { Some(0) } else { self.last.filter(|&index| index < collection.len()) };
            self.seen_fingerprint = current;
        }
        Some(self.draw(collection.len()))
    }
}

/// Type-erased enumerator for playouts that persist their state to disk.
#[derive(Debug, Clone)]
pub enum AnyEnumerator {
    Chronological(Chronological),
    SeasonEpisode(SeasonEpisode),
    Shuffled(Shuffled),
    Random(Random),
}

impl AnyEnumerator {
    pub fn chronological() -> Self { Self::Chronological(Chronological::new()) }

    pub fn season_episode() -> Self { Self::SeasonEpisode(SeasonEpisode::new()) }

    pub fn shuffled(seed: u64) -> Self { Self::Shuffled(Shuffled::new(seed)) }

    pub fn random(seed: u64) -> Self { Self::Random(Random::new(seed)) }

    /// Rebuilds an enumerator from saved state. Random replay needs the
    /// collection, so hosts pass it here; other kinds rebuild lazily.
    pub fn restore(state: &EnumeratorState, collection: &[PlayoutCandidate]) -> Self {
        match state {
            EnumeratorState::Chronological { position } => Self::Chronological(Chronological::from_position(*position)),
            EnumeratorState::SeasonEpisode { position } => Self::SeasonEpisode(SeasonEpisode::from_position(*position)),
            EnumeratorState::Shuffled { seed, position, prev_last } => {
                Self::Shuffled(Shuffled::from_state_with_prev_last(*seed, *position, *prev_last))
            }
            EnumeratorState::Random { seed, position, last } => {
                Self::Random(Random::from_state_with_last(*seed, *position, *last, collection))
            }
        }
    }

    pub fn next_index(&mut self, collection: &[PlayoutCandidate]) -> Option<usize> {
        match self {
            Self::Chronological(inner) => inner.next_index(collection),
            Self::SeasonEpisode(inner) => inner.next_index(collection),
            Self::Shuffled(inner) => inner.next_index(collection),
            Self::Random(inner) => inner.next_index(collection),
        }
    }

    pub(crate) fn next_index_with_fingerprint(
        &mut self,
        collection: &[PlayoutCandidate],
        current: u64,
    ) -> Option<usize> {
        match self {
            Self::Chronological(inner) => inner.next_index_with_fingerprint(collection, current),
            Self::SeasonEpisode(inner) => inner.next_index_with_fingerprint(collection, current),
            Self::Shuffled(inner) => inner.next_index_with_fingerprint(collection, current),
            Self::Random(inner) => inner.next_index_with_fingerprint(collection, current),
        }
    }

    pub fn snapshot(&self) -> EnumeratorState {
        match self {
            Self::Chronological(inner) => EnumeratorState::Chronological { position: inner.position() },
            Self::SeasonEpisode(inner) => EnumeratorState::SeasonEpisode { position: inner.position() },
            Self::Shuffled(inner) => EnumeratorState::Shuffled {
                seed: inner.seed(),
                position: inner.position(),
                prev_last: inner.snapshot_prev_last(),
            },
            Self::Random(inner) => {
                EnumeratorState::Random { seed: inner.seed(), position: inner.position(), last: inner.last }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_fingerprint_calls() { tests::reset_fingerprint_calls(); }

#[cfg(test)]
pub(crate) fn fingerprint_calls() -> u64 { tests::fingerprint_calls() }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{OrderKey, PlayoutCandidate};
    use std::cell::Cell;

    thread_local! {
        static FINGERPRINT_CALLS: Cell<u64> = const { Cell::new(0) };
        static SHUFFLED_CYCLE_CALLS: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn bump_fingerprint_calls() { FINGERPRINT_CALLS.with(|c| c.set(c.get() + 1)); }

    pub(crate) fn reset_fingerprint_calls() { FINGERPRINT_CALLS.with(|c| c.set(0)); }

    pub(crate) fn fingerprint_calls() -> u64 { FINGERPRINT_CALLS.with(Cell::get) }

    pub(crate) fn bump_shuffled_cycle_calls() { SHUFFLED_CYCLE_CALLS.with(|c| c.set(c.get() + 1)); }

    fn reset_shuffled_cycle_calls() { SHUFFLED_CYCLE_CALLS.with(|c| c.set(0)); }

    fn shuffled_cycle_calls() -> u64 { SHUFFLED_CYCLE_CALLS.with(Cell::get) }

    fn numbered(count: usize) -> Vec<PlayoutCandidate> {
        (0..count).map(|i| PlayoutCandidate::new(format!("id-{i}"), 1_000, format!("title-{i}"))).collect()
    }

    fn take(enumerator: &mut AnyEnumerator, collection: &[PlayoutCandidate], count: usize) -> Vec<usize> {
        (0..count).map(|_| enumerator.next_index(collection).unwrap()).collect()
    }

    #[test]
    fn chronological_follows_order_key_then_cycles() {
        let collection = vec![
            PlayoutCandidate::new("c", 100, "third").with_order_key(OrderKey::track(3, "third")),
            PlayoutCandidate::new("a", 100, "first").with_order_key(OrderKey::track(1, "first")),
            PlayoutCandidate::new("b", 100, "second").with_order_key(OrderKey::track(2, "second")),
        ];
        let mut enumerator = AnyEnumerator::chronological();
        assert_eq!(take(&mut enumerator, &collection, 7), vec![1, 2, 0, 1, 2, 0, 1]);
    }

    #[test]
    fn season_episode_groups_before_episode_numbers() {
        let collection = vec![
            PlayoutCandidate::season_episode("s2e1", 100, "show-b", 2, 1, "b opener"),
            PlayoutCandidate::season_episode("s1e2", 100, "show-a", 1, 2, "a second"),
            PlayoutCandidate::season_episode("s1e1", 100, "show-a", 1, 1, "a first"),
            PlayoutCandidate::season_episode("s3e1", 100, "show-a", 3, 1, "a third season"),
        ];
        let mut enumerator = AnyEnumerator::season_episode();
        assert_eq!(take(&mut enumerator, &collection, 5), vec![2, 1, 3, 0, 2]);
    }

    #[test]
    fn shuffled_matches_exact_seeded_sequence() {
        let collection = numbered(5);
        let mut enumerator = AnyEnumerator::shuffled(42);
        assert_eq!(take(&mut enumerator, &collection, 12), vec![1, 2, 0, 4, 3, 4, 3, 0, 2, 1, 4, 3]);
    }

    #[test]
    fn shuffled_never_repeats_at_cycle_edges() {
        let collection = numbered(3);
        let mut enumerator = AnyEnumerator::shuffled(7);
        let sequence = take(&mut enumerator, &collection, 30);
        assert_eq!(&sequence[..9], &[1, 2, 0, 2, 1, 0, 2, 1, 0]);
        for window in sequence.windows(2) {
            assert_ne!(window[0], window[1]);
        }
        for cycle in sequence.chunks(3) {
            let mut sorted = cycle.to_vec();
            sorted.sort_unstable();
            assert_eq!(sorted, vec![0, 1, 2]);
        }
    }

    #[test]
    fn random_matches_exact_seeded_sequence() {
        let collection = numbered(4);
        let mut enumerator = AnyEnumerator::random(99);
        assert_eq!(take(&mut enumerator, &collection, 12), vec![3, 0, 3, 0, 1, 3, 0, 3, 2, 0, 3, 2]);
    }

    #[test]
    fn random_never_repeats_immediately() {
        let collection = numbered(2);
        let mut enumerator = AnyEnumerator::random(1234);
        let sequence = take(&mut enumerator, &collection, 50);
        for window in sequence.windows(2) {
            assert_ne!(window[0], window[1]);
        }
    }

    #[test]
    fn restored_shuffled_continues_identically() {
        let collection = numbered(5);
        let mut live = AnyEnumerator::shuffled(42);
        let first = take(&mut live, &collection, 7);
        let state = live.snapshot();
        assert_eq!(state, EnumeratorState::Shuffled { seed: 42, position: 7, prev_last: Some(3) });
        let continued = take(&mut live, &collection, 5);
        let mut restored = AnyEnumerator::restore(&state, &collection);
        assert_eq!(take(&mut restored, &collection, 5), continued);
        assert_eq!(first, vec![1, 2, 0, 4, 3, 4, 3]);
        assert_eq!(continued, vec![0, 2, 1, 4, 3]);
    }

    #[test]
    fn restored_random_continues_identically() {
        let collection = numbered(5);
        let mut live = AnyEnumerator::random(42);
        assert_eq!(take(&mut live, &collection, 3), vec![3, 1, 3]);
        let state = live.snapshot();
        assert_eq!(state, EnumeratorState::Random { seed: 42, position: 3, last: Some(3) });
        let continued = take(&mut live, &collection, 5);
        let mut restored = AnyEnumerator::restore(&state, &collection);
        assert_eq!(take(&mut restored, &collection, 5), continued);
        assert_eq!(continued, vec![4, 0, 2, 0, 3]);
    }

    #[test]
    fn restored_chronological_continues_identically() {
        let collection = numbered(3);
        let mut live = AnyEnumerator::chronological();
        assert_eq!(take(&mut live, &collection, 4), vec![0, 1, 2, 0]);
        let state = live.snapshot();
        let mut restored = AnyEnumerator::restore(&state, &collection);
        assert_eq!(take(&mut restored, &collection, 3), vec![1, 2, 0]);
    }

    #[test]
    fn single_item_collection_always_returns_it() {
        let collection = numbered(1);
        for mut enumerator in [
            AnyEnumerator::chronological(),
            AnyEnumerator::season_episode(),
            AnyEnumerator::shuffled(5),
            AnyEnumerator::random(5),
        ] {
            assert_eq!(take(&mut enumerator, &collection, 4), vec![0, 0, 0, 0]);
        }
    }

    #[test]
    fn chronological_resorts_when_order_key_changes() {
        let first = vec![
            PlayoutCandidate::new("a", 100, "A").with_order_key(OrderKey::track(1, "A")),
            PlayoutCandidate::new("b", 100, "B").with_order_key(OrderKey::track(2, "B")),
            PlayoutCandidate::new("c", 100, "C").with_order_key(OrderKey::track(3, "C")),
        ];
        let mut enumerator = AnyEnumerator::chronological();
        assert_eq!(take(&mut enumerator, &first, 2), vec![0, 1]);
        let reversed = vec![
            PlayoutCandidate::new("a", 100, "A").with_order_key(OrderKey::track(3, "A")),
            PlayoutCandidate::new("b", 100, "B").with_order_key(OrderKey::track(2, "B")),
            PlayoutCandidate::new("c", 100, "C").with_order_key(OrderKey::track(1, "C")),
        ];
        // New order is [c, b, a]; position 2 -> a (index 0).
        assert_eq!(enumerator.next_index(&reversed), Some(0));
    }

    #[test]
    fn season_episode_resorts_when_group_changes() {
        let first = vec![
            PlayoutCandidate::season_episode("a", 100, "alpha", 1, 1, "A"),
            PlayoutCandidate::season_episode("b", 100, "alpha", 1, 2, "B"),
            PlayoutCandidate::season_episode("c", 100, "beta", 1, 1, "C"),
        ];
        let mut enumerator = AnyEnumerator::season_episode();
        assert_eq!(take(&mut enumerator, &first, 2), vec![0, 1]);
        let regrouped = vec![
            PlayoutCandidate::season_episode("a", 100, "zeta", 1, 1, "A"),
            PlayoutCandidate::season_episode("b", 100, "alpha", 1, 2, "B"),
            PlayoutCandidate::season_episode("c", 100, "beta", 1, 1, "C"),
        ];
        // New order is [b, c, a]; position 2 -> a (index 0).
        assert_eq!(enumerator.next_index(&regrouped), Some(0));
    }

    #[test]
    fn restored_shuffled_at_a_cycle_boundary_continues_identically() {
        let collection = numbered(5);
        let mut live = AnyEnumerator::shuffled(42);
        assert_eq!(take(&mut live, &collection, 5), vec![1, 2, 0, 4, 3]);
        let state = live.snapshot();
        assert_eq!(state, EnumeratorState::Shuffled { seed: 42, position: 5, prev_last: Some(3) });
        let continued = take(&mut live, &collection, 5);
        let mut restored = AnyEnumerator::restore(&state, &collection);
        assert_eq!(take(&mut restored, &collection, 5), continued);
        assert_eq!(continued, vec![4, 3, 0, 2, 1]);
    }

    #[test]
    fn shuffled_restore_with_persisted_tail_builds_only_its_cycle() {
        let collection = numbered(5);
        // Cycle 1_000_000_000 built with previous tail 3 swaps head/tail.
        let state = EnumeratorState::Shuffled { seed: 42, position: 5_000_000_000, prev_last: Some(3) };
        let mut restored = AnyEnumerator::restore(&state, &collection);
        assert_eq!(restored.next_index(&collection), Some(4));
        assert_eq!(restored.next_index(&collection), Some(0));
    }

    #[test]
    fn random_restore_with_persisted_last_jumps_below_the_replay_bound() {
        let collection = numbered(5);
        let mut probe = SplitMix64::jumped(42, 5_000_000);
        let raw_next = to_usize(probe.next_u64() % 5);
        // The persisted last index equals the raw next draw, so the
        // no-repeat rule must bump it. A replay restore ignores the
        // persisted value and returns the raw index instead.
        let mut restored = Random::from_state_with_last(42, 5_000_000, Some(raw_next), &collection);
        assert_eq!(restored.next_index(&collection), Some((raw_next + 1) % 5));
        assert_eq!(restored.position(), 5_000_001);
    }

    #[test]
    fn random_restore_with_huge_position_completes() {
        let collection = numbered(5);
        let mut random = Random::from_state(42, 5_000_000_000, &collection);
        assert_eq!(random.next_index(&collection), Some(0));
        assert_eq!(random.position(), 5_000_000_001);
    }

    #[test]
    fn shuffled_restore_with_huge_position_completes() {
        let collection = numbered(5);
        let mut shuffled = Shuffled::from_state(42, 5_000_000_000);
        assert_eq!(shuffled.next_index(&collection), Some(3));
        assert_eq!(shuffled.position(), 5_000_000_001);
    }

    #[test]
    fn empty_collection_returns_nothing() {
        let collection: Vec<PlayoutCandidate> = Vec::new();
        for mut enumerator in [
            AnyEnumerator::chronological(),
            AnyEnumerator::season_episode(),
            AnyEnumerator::shuffled(5),
            AnyEnumerator::random(5),
        ] {
            assert_eq!(enumerator.next_index(&collection), None);
        }
    }

    #[test]
    fn random_preserves_last_and_jumps_on_collection_change() {
        let col3 = numbered(3);
        let col4 = numbered(4);
        // Find a (seed, position) where the raw jumped draw hits index 2
        // while a full replay on col4 ends at a different `last`.
        let position = 5_000u64;
        let seed = (1u64..1000)
            .find(|&s| {
                let mut probe = SplitMix64::jumped(s, position);
                let raw = to_usize(probe.next_u64() % 4);
                let replayed = Random::from_state(s, position, &col4);
                raw == 2 && replayed.last != Some(2)
            })
            .expect("seed must exist");
        let mut random = Random::from_state_with_last(seed, position, Some(2), &col3);
        let next = random.next_index(&col4).unwrap();
        assert_eq!(next, 3, "preserved last=2 must bump raw draw 2 to 3 without replaying");
        assert_eq!(random.position(), position + 1);
    }

    #[test]
    fn shuffled_ensure_order_replays_chain_in_a_single_pass() {
        let collection = numbered(5);
        let mut live = AnyEnumerator::shuffled(42);
        let _ = take(&mut live, &collection, 25);
        let expected = live.next_index(&collection).unwrap();

        let mut restored = Shuffled::from_state(42, 25);
        reset_shuffled_cycle_calls();
        let actual = restored.next_index(&collection).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(shuffled_cycle_calls(), 6, "cycles 0..=5 must build in a single pass");
    }
}
