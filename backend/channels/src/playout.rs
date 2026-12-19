//! Persisted playout timeline.
//!
//! A playout is a contiguous list of items built forward from an anchor to a
//! horizon (48 h by default). Hosts ask for the item and offset at `now`,
//! extend the tail once the remaining horizon drops under half of it, and
//! persist the plan as JSON so a restart resumes the same schedule.
//!
//! Extension re-resolves the collection: candidates that disappeared are
//! skipped while filling, and a planned future item whose candidate is gone
//! is replaced from its start onward. The currently playing item always
//! runs to its end.

use crate::{
    collection::CollectionResolver,
    enumerator::{collection_fingerprint, AnyEnumerator, EnumeratorState},
    fs_util::write_atomic,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const DEFAULT_HORIZON_MS: u64 = 48 * 60 * 60 * 1000;
pub const EXTEND_THRESHOLD_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, thiserror::Error)]
pub enum PlayoutError {
    #[error("playout storage error: {0}")]
    Io(#[from] std::io::Error),
    #[error("playout data error: {0}")]
    Json(#[from] serde_json::Error),
}

/// One scheduled entry. Times are UTC epoch milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayoutItem {
    pub candidate_id: String,
    pub start_utc_ms: u64,
    pub duration_ms: u64,
}

impl PlayoutItem {
    pub fn end_utc_ms(&self) -> u64 { self.start_utc_ms.saturating_add(self.duration_ms) }
}

/// The persisted form: items, enumerator state, and the build anchor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayoutData {
    pub anchor_utc_ms: u64,
    pub horizon_ms: u64,
    pub items: Vec<PlayoutItem>,
    pub enumerator: EnumeratorState,
}

/// A built playout plus the live enumerator that produced it.
#[derive(Debug, Clone)]
pub struct Playout {
    data: PlayoutData,
    enumerator: AnyEnumerator,
    mutation_generation: u64,
    saved_generation: u64,
}

impl Playout {
    pub fn build(resolver: &dyn CollectionResolver, enumerator: AnyEnumerator, anchor_utc_ms: u64) -> Self {
        Self::build_with_horizon(resolver, enumerator, anchor_utc_ms, DEFAULT_HORIZON_MS)
    }

    pub fn build_with_horizon(
        resolver: &dyn CollectionResolver,
        mut enumerator: AnyEnumerator,
        anchor_utc_ms: u64,
        horizon_ms: u64,
    ) -> Self {
        let collection = resolver.resolve();
        let mut items = Vec::new();
        fill(&mut enumerator, &collection, anchor_utc_ms, anchor_utc_ms.saturating_add(horizon_ms), &mut items, None);
        let snapshot = enumerator.snapshot();
        Self {
            data: PlayoutData { anchor_utc_ms, horizon_ms, items, enumerator: snapshot },
            enumerator,
            mutation_generation: 1,
            saved_generation: 0,
        }
    }

    pub fn from_data(data: PlayoutData, collection: &[crate::collection::PlayoutCandidate]) -> Self {
        let enumerator = AnyEnumerator::restore(&data.enumerator, collection);
        Self { data, enumerator, mutation_generation: 0, saved_generation: 0 }
    }

    pub fn is_dirty(&self) -> bool { self.mutation_generation != self.saved_generation }

    pub fn mutation_generation(&self) -> u64 { self.mutation_generation }

    pub fn mark_saved(&mut self, generation: u64) {
        self.saved_generation = self.saved_generation.max(generation).min(self.mutation_generation);
    }

    pub fn data(&self) -> PlayoutData {
        let mut data = self.data.clone();
        data.enumerator = self.enumerator.snapshot();
        data
    }

    pub fn items(&self) -> &[PlayoutItem] { &self.data.items }

    pub fn anchor_utc_ms(&self) -> u64 { self.data.anchor_utc_ms }

    pub fn horizon_end_ms(&self) -> Option<u64> { self.data.items.last().map(PlayoutItem::end_utc_ms) }

    /// The item covering `now_ms` and the offset inside it. An item covers
    /// `[start, end)`, so `end - 1` still belongs to it and `end` opens the
    /// next one.
    pub fn item_at(&self, now_ms: u64) -> Option<(&PlayoutItem, u64)> {
        let items = &self.data.items;
        let index = items.partition_point(|item| item.end_utc_ms() <= now_ms);
        let item = items.get(index)?;
        if now_ms < item.start_utc_ms {
            return None;
        }
        Some((item, now_ms - item.start_utc_ms))
    }

    pub fn needs_extension(&self, now_ms: u64) -> bool {
        match self.horizon_end_ms() {
            None => true,
            Some(end) => end.saturating_sub(now_ms) < self.data.horizon_ms / 2,
        }
    }

    /// Prunes finished items, replaces planned items whose candidate left
    /// the collection, and extends the tail when the remaining horizon
    /// drops below half of the configured horizon. Returns true when any
    /// scheduled item changed.
    pub fn ensure_horizon(&mut self, resolver: &dyn CollectionResolver, now_ms: u64) -> bool {
        let collection = resolver.resolve();
        self.ensure_horizon_with(&collection, now_ms, Some(now_ms), now_ms)
    }

    /// Like [`Self::ensure_horizon`], but pruning keeps items ending
    /// after `prune_before_ms`. A resume after a pause passes the
    /// paused occurrence start here, so the schedule segment that
    /// followed it survives until the feeder continues there.
    pub fn ensure_horizon_pruned_before(
        &mut self,
        resolver: &dyn CollectionResolver,
        now_ms: u64,
        prune_before_ms: u64,
    ) -> bool {
        let collection = resolver.resolve();
        self.ensure_horizon_with(&collection, prune_before_ms.min(now_ms), Some(now_ms), now_ms)
    }

    /// Extends and prunes the playout for an active feeder cursor.
    /// `prune_before_ms` keeps the currently playing item alive for wall-clock
    /// `now_playing` queries while `cursor_ms` drives horizon extension and
    /// replaces removed future items from `cursor_ms` onward.
    pub fn ensure_horizon_from(
        &mut self,
        collection: &[crate::collection::PlayoutCandidate],
        prune_before_ms: u64,
        cursor_ms: u64,
    ) -> bool {
        self.ensure_horizon_with(collection, prune_before_ms, None, cursor_ms)
    }

    fn ensure_horizon_with(
        &mut self,
        collection: &[crate::collection::PlayoutCandidate],
        prune_before_ms: u64,
        protect_start_through_ms: Option<u64>,
        cursor_ms: u64,
    ) -> bool {
        let before_len = self.data.items.len();
        let tail_end_ms = self.horizon_end_ms();
        self.data.items.retain(|item| item.end_utc_ms() > prune_before_ms);
        let mut changed = self.data.items.len() != before_len;

        let known_ids: std::collections::HashSet<&str> = collection.iter().map(|c| c.id.as_str()).collect();
        if let Some(index) = self.data.items.iter().position(|item| {
            let is_future = match protect_start_through_ms {
                Some(limit) => item.start_utc_ms > limit,
                None => item.start_utc_ms >= cursor_ms,
            };
            is_future && !known_ids.contains(item.candidate_id.as_str())
        }) {
            let restart = self.data.items[index].start_utc_ms;
            self.data.items.truncate(index);
            let target = cursor_ms.saturating_add(self.data.horizon_ms);
            fill(&mut self.enumerator, collection, restart, target, &mut self.data.items, None);
            changed = true;
        }

        if self.needs_extension(cursor_ms) || self.horizon_end_ms().is_none_or(|end| end <= cursor_ms) {
            let start = self.horizon_end_ms().or(tail_end_ms).unwrap_or(cursor_ms);
            // A paused resume passes the wall clock as the cursor and
            // the paused occurrence as the prune cutoff: bounding the
            // refill by the cutoff (the playback cursor) keeps the
            // retained continuation contiguous without materializing
            // every slot that elapsed while the station sat idle. The
            // feeder extends again from its own cursor as it plays.
            let playback_cursor = if prune_before_ms < cursor_ms { prune_before_ms } else { cursor_ms };
            let base = start.max(playback_cursor);
            let target = base.saturating_add(self.data.horizon_ms);
            let len_before = self.data.items.len();
            // When the whole horizon expired before this call (an
            // idle on-demand station nobody polled), the fill walks
            // the elapsed slots without retaining them, keeping the
            // slot covering the cursor with its true start.
            // Keep refill slots after the prune cutoff, not the live
            // cursor: a retained paused schedule stays contiguous
            // with the refill. The on-demand path prunes at the live
            // cursor, so it still skips elapsed slots.
            let retain_after = (start < cursor_ms).then_some(prune_before_ms.min(cursor_ms));
            let advanced = fill(&mut self.enumerator, collection, start, target, &mut self.data.items, retain_after);
            if advanced || self.data.items.len() != len_before {
                changed = true;
            }
        }
        if changed {
            self.data.enumerator = self.enumerator.snapshot();
            self.mutation_generation = self.mutation_generation.saturating_add(1);
        }
        changed
    }

    /// Persists the given snapshot as JSON inside `directory`, using an
    /// atomic write. Callers can clone `data()` under a short lock and
    /// persist without holding the lock across disk I/O.
    pub async fn save_data(directory: &Path, file_name: &str, data: &PlayoutData) -> Result<(), PlayoutError> {
        tokio::fs::create_dir_all(directory).await?;
        let content = serde_json::to_vec(data)?;
        write_atomic(&directory.join(file_name), &content).await?;
        Ok(())
    }

    /// Persists the current plan (with a fresh enumerator snapshot) as JSON
    /// inside `directory`, using an atomic write.
    pub async fn save(&self, directory: &Path, file_name: &str) -> Result<(), PlayoutError> {
        Self::save_data(directory, file_name, &self.data()).await
    }

    /// Loads a persisted plan. A missing file yields `None`.
    pub async fn load(directory: &Path, file_name: &str) -> Result<Option<PlayoutData>, PlayoutError> {
        let path = directory.join(file_name);
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(PlayoutError::Io(error)),
        }
    }

    /// Loads a persisted plan and rebuilds the live enumerator over the
    /// current collection. A missing file yields `None`.
    pub async fn load_playout(
        directory: &Path,
        file_name: &str,
        collection: &[crate::collection::PlayoutCandidate],
    ) -> Result<Option<Self>, PlayoutError> {
        Ok(Self::load(directory, file_name).await?.map(|data| Self::from_data(data, collection)))
    }
}

/// Appends items from `start_ms` until the cursor reaches `target_ms`.
/// Zero-duration candidates are skipped. Playable candidates exist (checked
/// up front), so a zero streak always ends within a cycle or soon after;
/// the skip cap is only a generous safety stop, never a correctness bound.
/// Slots ending at or before `retain_after_ms` advance the enumerator
/// without being retained, so a long-elapsed span costs a walk, not an
/// allocation per slot. Returns whether any slot was consumed.
fn fill(
    enumerator: &mut AnyEnumerator,
    collection: &[crate::collection::PlayoutCandidate],
    start_ms: u64,
    target_ms: u64,
    items: &mut Vec<PlayoutItem>,
    retain_after_ms: Option<u64>,
) -> bool {
    if !collection.iter().any(|candidate| candidate.duration_ms > 0) {
        return false;
    }
    let max_zero_skips = collection.len().saturating_mul(64).saturating_add(1024);
    let collection_fp = collection_fingerprint(collection);
    let mut cursor = start_ms;
    let mut zero_skips = 0usize;
    let mut advanced = false;
    while cursor < target_ms {
        let Some(index) = enumerator.next_index_with_fingerprint(collection, collection_fp) else { return advanced };
        let candidate = &collection[index];
        if candidate.duration_ms == 0 {
            zero_skips += 1;
            if zero_skips > max_zero_skips {
                return advanced;
            }
            continue;
        }
        zero_skips = 0;
        advanced = true;
        let end_ms = cursor.saturating_add(candidate.duration_ms);
        if retain_after_ms.is_none_or(|after| end_ms > after) {
            items.push(PlayoutItem {
                candidate_id: candidate.id.clone(),
                start_utc_ms: cursor,
                duration_ms: candidate.duration_ms,
            });
        }
        cursor = end_ms;
    }
    advanced
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{PlayoutCandidate, StaticResolver};

    fn tracks() -> StaticResolver {
        StaticResolver::new(vec![
            PlayoutCandidate::new("a", 100, "A"),
            PlayoutCandidate::new("b", 100, "B"),
            PlayoutCandidate::new("c", 100, "C"),
        ])
    }

    fn ids(playout: &Playout) -> Vec<String> { playout.items().iter().map(|item| item.candidate_id.clone()).collect() }

    #[test]
    fn builds_contiguous_items_to_the_horizon() {
        let playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 1_000, 300);
        assert_eq!(ids(&playout), vec!["a", "b", "c"]);
        assert_eq!(playout.items()[0].start_utc_ms, 1_000);
        assert_eq!(playout.items()[2].end_utc_ms(), 1_300);
        assert_eq!(playout.horizon_end_ms(), Some(1_300));
    }

    #[test]
    fn item_at_uses_half_open_boundaries() {
        let playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 0, 300);
        let (item, offset) = playout.item_at(0).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("a", 0));
        let (item, offset) = playout.item_at(99).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("a", 99));
        let (item, offset) = playout.item_at(100).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("b", 0));
        let (item, offset) = playout.item_at(299).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("c", 99));
        assert_eq!(playout.item_at(300), None);
    }

    #[test]
    fn pruned_before_refill_stays_contiguous_with_retained_schedule() {
        let mut playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 0, 300);
        // Paused at the first occurrence (start 0), reconnected at
        // 5000: the retained schedule (0..300) must stay contiguous
        // with the refill, with no jump from 300 to the live cursor.
        // The refill extends one horizon past the retained tail, not
        // up to wall-clock now: idle time must not materialize slots.
        playout.ensure_horizon_pruned_before(&tracks(), 5_000, 0);
        let items = playout.items();
        assert_eq!(items.len(), 6, "one retained horizon plus one refill horizon");
        for pair in items.windows(2) {
            assert_eq!(
                pair[1].start_utc_ms,
                pair[0].end_utc_ms(),
                "schedule must be contiguous at {:?}",
                pair[0].candidate_id
            );
        }
        assert_eq!(items[3].start_utc_ms, 300);
        assert_eq!(playout.horizon_end_ms(), Some(600));
        let (item, offset) = playout.item_at(0).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("a", 0), "the paused occurrence stays resolvable");
    }

    #[test]
    fn item_at_before_anchor_is_none() {
        let playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 500, 300);
        assert_eq!(playout.item_at(499), None);
        assert!(playout.item_at(500).is_some());
    }

    #[test]
    fn zero_duration_candidates_are_skipped() {
        let resolver = StaticResolver::new(vec![
            PlayoutCandidate::new("zero", 0, "Zero"),
            PlayoutCandidate::new("a", 100, "A"),
            PlayoutCandidate::new("b", 100, "B"),
        ]);
        let playout = Playout::build_with_horizon(&resolver, AnyEnumerator::chronological(), 0, 200);
        assert_eq!(ids(&playout), vec!["a", "b"]);
    }

    #[test]
    fn shuffled_fill_survives_a_zero_streak_longer_than_the_collection() {
        let resolver = StaticResolver::new(vec![
            PlayoutCandidate::new("z1", 0, "Z1"),
            PlayoutCandidate::new("z2", 0, "Z2"),
            PlayoutCandidate::new("z3", 0, "Z3"),
            PlayoutCandidate::new("a", 100, "A"),
        ]);
        let playout = Playout::build_with_horizon(&resolver, AnyEnumerator::shuffled(0), 0, 400);
        assert_eq!(ids(&playout), vec!["a", "a", "a", "a"]);
    }

    #[test]
    fn all_zero_collection_builds_nothing() {
        let resolver =
            StaticResolver::new(vec![PlayoutCandidate::new("z1", 0, "Z1"), PlayoutCandidate::new("z2", 0, "Z2")]);
        let playout = Playout::build_with_horizon(&resolver, AnyEnumerator::chronological(), 0, 200);
        assert_eq!(playout.items().len(), 0);
        assert_eq!(playout.item_at(0), None);
    }

    #[test]
    fn empty_collection_builds_nothing() {
        let playout = Playout::build_with_horizon(&StaticResolver::default(), AnyEnumerator::shuffled(3), 0, 200);
        assert_eq!(playout.items().len(), 0);
    }

    #[test]
    fn extension_triggers_below_half_horizon() {
        let mut playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 0, 300);
        assert!(!playout.needs_extension(0));
        assert!(!playout.needs_extension(150));
        assert!(playout.needs_extension(151));
        let before = playout.items().len();
        playout.ensure_horizon(&tracks(), 200);
        assert!(playout.items().len() > before);
        assert_eq!(playout.horizon_end_ms(), Some(600));
        let (item, _) = playout.item_at(200).unwrap();
        assert_eq!(item.candidate_id, "c");
    }

    #[test]
    fn removed_candidate_is_replaced_at_next_extension() {
        let mut playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 0, 300);
        assert_eq!(ids(&playout), vec!["a", "b", "c"]);
        let reduced =
            StaticResolver::new(vec![PlayoutCandidate::new("a", 100, "A"), PlayoutCandidate::new("c", 100, "C")]);
        playout.ensure_horizon(&reduced, 50);
        let (item, offset) = playout.item_at(150).unwrap();
        assert_eq!(item.candidate_id, "c");
        assert_eq!(offset, 50);
        assert!(playout.items().iter().all(|item| item.candidate_id != "b"));
        // The playing item keeps its slot; the tail refills from 100.
        assert_eq!(playout.items()[0].candidate_id, "a");
        assert_eq!(playout.items()[1].start_utc_ms, 100);
        assert_eq!(playout.items()[1].candidate_id, "c");
    }

    #[tokio::test]
    async fn persistence_round_trip_restores_items_and_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::shuffled(42), 10_000, 300);
        playout.save(dir.path(), "playout.json").await.unwrap();
        let loaded_data = Playout::load(dir.path(), "playout.json").await.unwrap().unwrap();
        assert_eq!(loaded_data.anchor_utc_ms, 10_000);
        assert_eq!(loaded_data.items, playout.items().to_vec());
        assert_eq!(loaded_data.enumerator.position(), 3);

        let mut restored = Playout::from_data(loaded_data, &tracks().resolve());
        restored.ensure_horizon(&tracks(), 10_250);
        // Live and restored enumerators continue the same shuffled sequence.
        playout.ensure_horizon(&tracks(), 10_250);
        assert_eq!(ids(&restored), ids(&playout));
    }

    #[tokio::test]
    async fn missing_file_loads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Playout::load(dir.path(), "absent.json").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn save_creates_directory_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("channels");
        let playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 0, 200);
        playout.save(&nested, "p.json").await.unwrap();
        let names: Vec<String> = std::fs::read_dir(&nested)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["p.json"]);
    }

    #[test]
    fn replacing_removed_tail_candidate_keeps_horizon_bounded() {
        let mut playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 0, 300);
        assert_eq!(ids(&playout), vec!["a", "b", "c"]);
        let reduced =
            StaticResolver::new(vec![PlayoutCandidate::new("a", 100, "A"), PlayoutCandidate::new("b", 100, "B")]);
        assert!(playout.ensure_horizon(&reduced, 0));
        assert_eq!(playout.horizon_end_ms(), Some(300));
        assert_eq!(ids(&playout), vec!["a", "b", "b"]);
    }

    #[test]
    fn expired_horizon_advances_elapsed_slots_before_refilling() {
        let mut playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 0, 300);
        assert_eq!(ids(&playout), vec!["a", "b", "c"]);
        // The whole horizon expired: at 550 the continuous schedule
        // stands in the second cycle's c at offset 50, not at a fresh
        // a at offset 0.
        playout.ensure_horizon(&tracks(), 550);
        let (item, offset) = playout.item_at(550).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("c", 50));
        assert_eq!(item.start_utc_ms, 500);
        assert_eq!(playout.horizon_end_ms(), Some(900));
    }

    #[test]
    fn expired_horizon_fill_does_not_materialize_elapsed_slots() {
        let mut playout = Playout::build_with_horizon(&tracks(), AnyEnumerator::chronological(), 0, 300);
        // About a day of 100 ms slots elapsed with nobody polling.
        // The fill walks them to keep the continuous clock, but only
        // the covering slot and the horizon ahead may be retained.
        playout.ensure_horizon(&tracks(), 10_000_050);
        let (item, offset) = playout.item_at(10_000_050).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("b", 50));
        assert_eq!(item.start_utc_ms, 10_000_000);
        assert_eq!(ids(&playout), vec!["b", "c", "a", "b"]);
        assert_eq!(playout.horizon_end_ms(), Some(10_000_400));
        assert!(playout.data.items.capacity() < 1024, "capacity {}", playout.data.items.capacity());
    }

    #[test]
    fn playout_fill_hashes_collection_once() {
        let resolver = tracks();
        crate::enumerator::reset_fingerprint_calls();
        let playout = Playout::build_with_horizon(&resolver, AnyEnumerator::shuffled(7), 0, 10_000);
        assert_eq!(playout.items().len(), 100);
        assert_eq!(crate::enumerator::fingerprint_calls(), 1);
    }
}
