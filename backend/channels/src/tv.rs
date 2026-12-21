//! TV channel schedule playout and guide data.
//!
//! Schedule semantics follow `ErsatzTV` `PlayoutBuilder` and its mode
//! schedulers (one, multiple, duration, flood) with strict fixed
//! starts: altered from `ErsatzTV`, `zlib` licence. The port walks the
//! tuliprox enumerators, pads gaps only with filler items that fit
//! (the rest is one error slate segment), and peeks through a cloned
//! enumerator before committing an item, so a rejected item leaves
//! the enumerator untouched. Flood stops at the next schedule item
//! when that item has a fixed start and the peeked item would end
//! after it, again as in `ErsatzTV`.
//!
//! Licence of the ported scheduling logic (altered source):
//!
//! ```text
//! zlib License
//!
//! Copyright (c) 2026 Jason Dove
//!
//! This software is provided 'as-is', without any express or implied
//! warranty. In no event will the authors be held liable for any damages
//! arising from the use of this software.
//!
//! Permission is granted to anyone to use this software for any purpose,
//! including commercial applications, and to alter it and redistribute it
//! freely, subject to the following restrictions:
//!
//! 1. The origin of this software must not be misrepresented; you must not
//!    claim that you wrote the original software. If you use this software
//!    in a product, an acknowledgment in the product documentation would be
//!    appreciated but is not required.
//! 2. Altered source versions must be plainly marked as such, and must not be
//!    misrepresented as being the original software.
//! 3. This notice may not be removed or altered from any source distribution.
//! ```

pub mod hls;
pub mod ts;

use crate::{
    collection::PlayoutCandidate,
    enumerator::{collection_fingerprint, AnyEnumerator, EnumeratorState},
    fs_util::write_atomic,
};
use chrono::{DateTime, LocalResult, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::{borrow::Borrow, collections::HashMap, fmt::Write as _, path::Path, sync::Arc};

/// Candidate id of every slate item.
pub const SLATE_CANDIDATE_ID: &str = "slate:error_slate";
/// Guide title of every slate item.
pub const SLATE_TITLE: &str = "Off air";
/// Length of one slate segment when no collection yields an item.
pub const SLATE_SEGMENT_MS: u64 = 60 * 60 * 1000;
/// A playout rebuilds this far ahead of its horizon end.
pub const HORIZON_REBUILD_THRESHOLD_MS: u64 = 60 * 60 * 1000;

const MINUTE_MS: u64 = 60 * 1000;

/// How many items one schedule block plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvMode {
    One,
    Multiple(u32),
    /// Block length in minutes.
    Duration(u64),
    Flood,
}

/// When one schedule block starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvStart {
    Dynamic,
    Fixed { hour: u32, minute: u32 },
}

/// One ordered schedule item: a mode and a start rule. The matching
/// collection and enumerator travel beside the spec slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TvScheduleSpec {
    pub mode: TvMode,
    pub start: TvStart,
}

impl TvScheduleSpec {
    pub fn new(mode: TvMode, start: TvStart) -> Self { Self { mode, start } }

    pub fn dynamic(mode: TvMode) -> Self { Self { mode, start: TvStart::Dynamic } }

    pub fn fixed(mode: TvMode, hour: u32, minute: u32) -> Self { Self { mode, start: TvStart::Fixed { hour, minute } } }
}

/// Guide data of one candidate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TvEpgInfo {
    pub title: String,
    pub desc: Option<String>,
    pub icon: Option<String>,
}

/// One playable video entry with its guide data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvCandidate {
    pub candidate: PlayoutCandidate,
    pub epg: TvEpgInfo,
}

impl TvCandidate {
    pub fn new(id: impl Into<String>, duration_ms: u64, epg: TvEpgInfo) -> Self {
        Self { candidate: PlayoutCandidate::new(id, duration_ms, epg.title.clone()), epg }
    }

    pub fn from_candidate(candidate: PlayoutCandidate, epg: TvEpgInfo) -> Self { Self { candidate, epg } }

    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.candidate = self.candidate.with_group(group);
        self
    }

    pub fn with_order_key(mut self, order_key: crate::collection::OrderKey) -> Self {
        self.candidate = self.candidate.with_order_key(order_key);
        self
    }

    pub fn duration_ms(&self) -> u64 { self.candidate.duration_ms }
}

/// Slice of [`TvCandidate`] values or shared `Arc<TvCandidate>` pointers.
pub trait TvCandidateSlice {
    type Item: Borrow<TvCandidate>;
    fn candidates(&self) -> &[Self::Item];
}

impl<T: Borrow<TvCandidate>> TvCandidateSlice for [T] {
    type Item = T;
    fn candidates(&self) -> &[Self::Item] { self }
}

impl<T: Borrow<TvCandidate>> TvCandidateSlice for Vec<T> {
    type Item = T;
    fn candidates(&self) -> &[Self::Item] { self.as_slice() }
}

impl<T: Borrow<TvCandidate>> TvCandidateSlice for Arc<[T]> {
    type Item = T;
    fn candidates(&self) -> &[Self::Item] { self.as_ref() }
}

impl<T: Borrow<TvCandidate>> TvCandidateSlice for &[T] {
    type Item = T;
    fn candidates(&self) -> &[Self::Item] { self }
}

/// Role of one playout item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TvItemKind {
    Scheduled,
    Filler,
    Slate,
}

/// One scheduled entry. Times are UTC epoch milliseconds.
/// `schedule_index` names the block the item belongs to; padding
/// items carry the index of the block they pad toward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvPlayoutItem {
    pub candidate_id: String,
    pub kind: TvItemKind,
    pub schedule_index: Option<usize>,
    pub start_utc_ms: u64,
    pub duration_ms: u64,
}

impl TvPlayoutItem {
    pub fn end_utc_ms(&self) -> u64 { self.start_utc_ms.saturating_add(self.duration_ms) }
}

/// Block state a horizon cut left unfinished: the items still
/// owed by a `Multiple` block, or the fixed end of a `Duration`
/// block whose items or trailing padding ran past the horizon.
/// `extend_to` finishes the block before moving on, so a horizon
/// boundary never truncates a block silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TvContinuation {
    Multiple { index: usize, remaining: u32 },
    Duration { index: usize, block_end_utc_ms: u64 },
}

/// The persisted form: items, per-item enumerator states, and anchors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvPlayoutData {
    pub anchor_utc_ms: u64,
    pub horizon_ms: u64,
    pub items: Vec<TvPlayoutItem>,
    pub enumerator_states: Vec<EnumeratorState>,
    pub filler_state: EnumeratorState,
    /// Unfinished block at the horizon end, if any. Empty for data
    /// written before continuations existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<TvContinuation>,
    /// Fingerprint of the specs, collections, filler collection and
    /// time zone the items were built from (see
    /// [`tv_playout_fingerprint`]). Empty for data written before
    /// fingerprints existed; an empty or mismatching value never
    /// resumes, it rebuilds.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
}

/// Stable fingerprint of one build's inputs: the schedule specs, the
/// time zone, and the resolved collection and filler candidate ids
/// with their durations. A schedule, filter-result, catalog or time
/// zone change changes the fingerprint, so a saved playout resumes
/// only while every input that shaped its items stays the same.
pub fn tv_playout_fingerprint<C: TvCandidateSlice>(
    specs: &[TvScheduleSpec],
    collections: &[C],
    filler_collection: &[C::Item],
    tz: Tz,
) -> String {
    let mut canonical = String::new();
    let _ = writeln!(canonical, "tz:{}", tz.name());
    for spec in specs {
        let _ = writeln!(canonical, "spec:{:?}|{:?}", spec.mode, spec.start);
    }
    let write_entry = |canonical: &mut String, entry: &TvCandidate| {
        let candidate = &entry.candidate;
        let _ = write!(canonical, "{}:{}={};", candidate.id.len(), candidate.id, candidate.duration_ms);
        match &candidate.group {
            Some(group) => {
                let _ = write!(canonical, "g{}:{};", group.len(), group);
            }
            None => {
                let _ = write!(canonical, "g-;");
            }
        }
        let key = &candidate.order_key;
        match key.season {
            Some(value) => {
                let _ = write!(canonical, "s{value};");
            }
            None => {
                let _ = write!(canonical, "s-;");
            }
        }
        match key.episode {
            Some(value) => {
                let _ = write!(canonical, "e{value};");
            }
            None => {
                let _ = write!(canonical, "e-;");
            }
        }
        match key.track {
            Some(value) => {
                let _ = write!(canonical, "t{value};");
            }
            None => {
                let _ = write!(canonical, "t-;");
            }
        }
        let _ = write!(canonical, "{}:{};", key.title.len(), key.title);
    };
    for (index, collection) in collections.iter().enumerate() {
        let _ = write!(canonical, "col{index}:");
        for entry in collection.candidates() {
            write_entry(&mut canonical, entry.borrow());
        }
        canonical.push('\n');
    }
    let _ = write!(canonical, "filler:");
    for entry in filler_collection {
        write_entry(&mut canonical, entry.borrow());
    }
    canonical.push('\n');
    // FNV-1a: stable across processes, unlike the std hasher.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in canonical.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[derive(Debug, thiserror::Error)]
pub enum TvPlayoutError {
    #[error("tv playout storage error: {0}")]
    Io(#[from] std::io::Error),
    #[error("tv playout data error: {0}")]
    Json(#[from] serde_json::Error),
}

/// A built TV playout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvPlayout {
    data: TvPlayoutData,
    mutation_generation: u64,
    saved_generation: u64,
}

impl TvPlayout {
    /// Builds a playout from `anchor_utc_ms` to the horizon over the
    /// ordered schedule. Collections and enumerators stay aligned
    /// with `specs`; a short slice reads as empty collections.
    #[allow(clippy::too_many_arguments)]
    pub fn build<C: TvCandidateSlice>(
        specs: &[TvScheduleSpec],
        collections: &[C],
        filler_collection: &[C::Item],
        enumerators: &mut [AnyEnumerator],
        filler_enumerator: &mut AnyEnumerator,
        tz: Tz,
        anchor_utc_ms: u64,
        horizon_ms: u64,
    ) -> Self {
        let mut items = Vec::new();
        let horizon_end = anchor_utc_ms.saturating_add(horizon_ms);
        let continuation = build_range(
            specs,
            collections,
            filler_collection,
            enumerators,
            filler_enumerator,
            tz,
            anchor_utc_ms,
            horizon_end,
            0,
            false,
            None,
            &mut items,
        );
        Self {
            data: TvPlayoutData {
                anchor_utc_ms,
                horizon_ms,
                items,
                enumerator_states: enumerators.iter().map(AnyEnumerator::snapshot).collect(),
                filler_state: filler_enumerator.snapshot(),
                continuation,
                fingerprint: tv_playout_fingerprint(specs, collections, filler_collection, tz),
            },
            mutation_generation: 1,
            saved_generation: 0,
        }
    }

    /// Wraps already-persisted playout data with clean save tracking.
    pub fn from_data(data: TvPlayoutData) -> Self { Self { data, mutation_generation: 0, saved_generation: 0 } }

    /// Rebuilds from `now_ms` after a schedule or catalog change. The
    /// item covering `now_ms` survives unchanged and building resumes
    /// at its end; without a covering item the rebuild starts fresh
    /// at `now_ms` from the first schedule item.
    #[allow(clippy::too_many_arguments)]
    pub fn rebuild_keep_current<C: TvCandidateSlice>(
        previous: Option<&TvPlayoutData>,
        specs: &[TvScheduleSpec],
        collections: &[C],
        filler_collection: &[C::Item],
        enumerators: &mut [AnyEnumerator],
        filler_enumerator: &mut AnyEnumerator,
        tz: Tz,
        now_ms: u64,
        horizon_ms: u64,
    ) -> Self {
        let horizon_end = now_ms.saturating_add(horizon_ms);
        let mut items = Vec::new();
        let mut cursor = now_ms;
        let mut start_index = 0usize;
        let mut resume_flood = false;
        let mut anchor = now_ms;
        if let Some(previous) = previous {
            if let Some((current, _)) = item_at_in(&previous.items, now_ms) {
                anchor = current.start_utc_ms;
                cursor = current.end_utc_ms();
                items.push(current.clone());
                // The old schedule index means nothing under edited
                // specs: only a fingerprint-identical build may
                // resume by it. Otherwise start from the first block.
                let specs_unchanged = !previous.fingerprint.is_empty()
                    && previous.fingerprint == tv_playout_fingerprint(specs, collections, filler_collection, tz);
                if specs_unchanged {
                    (start_index, resume_flood) = resume_after(Some(current), specs);
                }
            }
        }
        let continuation = build_range(
            specs,
            collections,
            filler_collection,
            enumerators,
            filler_enumerator,
            tz,
            cursor,
            horizon_end,
            start_index,
            resume_flood,
            None,
            &mut items,
        );
        Self {
            data: TvPlayoutData {
                anchor_utc_ms: anchor,
                horizon_ms,
                items,
                enumerator_states: enumerators.iter().map(AnyEnumerator::snapshot).collect(),
                filler_state: filler_enumerator.snapshot(),
                continuation,
                fingerprint: tv_playout_fingerprint(specs, collections, filler_collection, tz),
            },
            mutation_generation: 1,
            saved_generation: 0,
        }
    }

    pub fn is_dirty(&self) -> bool { self.mutation_generation != self.saved_generation }

    pub fn mutation_generation(&self) -> u64 { self.mutation_generation }

    pub fn mark_saved(&mut self, generation: u64) {
        self.saved_generation = self.saved_generation.max(generation).min(self.mutation_generation);
    }

    /// Marks the snapshot unsaved without changing its data, so
    /// the next save persists it to the current destination.
    pub fn mark_dirty(&mut self) { self.mutation_generation = self.mutation_generation.saturating_add(1); }

    pub fn data(&self) -> &TvPlayoutData { &self.data }

    pub fn items(&self) -> &[TvPlayoutItem] { &self.data.items }

    pub fn anchor_utc_ms(&self) -> u64 { self.data.anchor_utc_ms }

    pub fn horizon_end_ms(&self) -> Option<u64> { self.data.items.last().map(TvPlayoutItem::end_utc_ms) }

    pub fn needs_extension(&self, cursor_ms: u64, threshold_ms: u64) -> bool {
        match self.horizon_end_ms() {
            None => true,
            Some(end) => end <= cursor_ms.saturating_add(threshold_ms),
        }
    }

    /// Prunes items finished before `prune_before_ms` and appends items
    /// forward when the remaining horizon drops below `threshold_ms`.
    /// Returns true when the playout changed.
    #[allow(clippy::too_many_arguments)]
    pub fn extend_to<C: TvCandidateSlice>(
        &mut self,
        specs: &[TvScheduleSpec],
        collections: &[C],
        filler_collection: &[C::Item],
        tz: Tz,
        prune_before_ms: u64,
        cursor_ms: u64,
        horizon_ms: u64,
        threshold_ms: u64,
    ) -> bool {
        let before_len = self.data.items.len();
        // Capture the resume block before pruning: the cutoff can
        // remove the tail item the resume is derived from.
        let resume = resume_after(self.data.items.last(), specs);
        self.data.items.retain(|item| item.end_utc_ms() > prune_before_ms);
        let mut changed = self.data.items.len() != before_len;

        if self.needs_extension(cursor_ms, threshold_ms) || self.horizon_end_ms().is_none_or(|end| end <= cursor_ms) {
            let mut enumerators: Vec<AnyEnumerator> = (0..specs.len())
                .map(|index| match (self.data.enumerator_states.get(index), collections.get(index)) {
                    (Some(state), Some(collection)) => {
                        let pool: Vec<PlayoutCandidate> =
                            collection.candidates().iter().map(|entry| entry.borrow().candidate.clone()).collect();
                        AnyEnumerator::restore(state, &pool)
                    }
                    _ => AnyEnumerator::chronological(),
                })
                .collect();
            let filler_pool: Vec<PlayoutCandidate> =
                filler_collection.iter().map(|entry| entry.borrow().candidate.clone()).collect();
            let mut filler_enumerator = AnyEnumerator::restore(&self.data.filler_state, &filler_pool);

            let start_ms = self.horizon_end_ms().unwrap_or(cursor_ms).max(cursor_ms);
            let target_end = start_ms.saturating_add(horizon_ms.max(1));
            let (start_index, resume_flood) = resume;
            let continuation = self.data.continuation.take();
            let len_before = self.data.items.len();
            self.data.continuation = build_range(
                specs,
                collections,
                filler_collection,
                &mut enumerators,
                &mut filler_enumerator,
                tz,
                start_ms,
                target_end,
                start_index,
                resume_flood,
                continuation,
                &mut self.data.items,
            );
            if self.data.items.len() != len_before {
                self.data.enumerator_states = enumerators.iter().map(AnyEnumerator::snapshot).collect();
                self.data.filler_state = filler_enumerator.snapshot();
                changed = true;
            }
        }
        if let Some(first) = self.data.items.first() {
            if self.data.anchor_utc_ms != first.start_utc_ms {
                self.data.anchor_utc_ms = first.start_utc_ms;
                changed = true;
            }
        }
        if changed {
            self.mutation_generation = self.mutation_generation.saturating_add(1);
        }
        changed
    }

    /// The item covering `now_ms` and the offset inside it. An item
    /// covers `[start, end)`, so `end - 1` still belongs to it.
    pub fn item_at(&self, now_ms: u64) -> Option<(&TvPlayoutItem, u64)> { item_at_in(&self.data.items, now_ms) }

    pub async fn save_data(directory: &Path, file_name: &str, data: &TvPlayoutData) -> Result<(), TvPlayoutError> {
        tokio::fs::create_dir_all(directory).await?;
        let content = serde_json::to_vec(data)?;
        write_atomic(&directory.join(file_name), &content).await?;
        Ok(())
    }

    pub async fn save(&self, directory: &Path, file_name: &str) -> Result<(), TvPlayoutError> {
        Self::save_data(directory, file_name, &self.data).await
    }

    pub async fn load(directory: &Path, file_name: &str) -> Result<Option<TvPlayoutData>, TvPlayoutError> {
        let path = directory.join(file_name);
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(TvPlayoutError::Io(error)),
        }
    }
}

/// Block to resume after `last`, plus whether that block is a fixed
/// flood already under way. Padding items resume at the block they
/// pad toward; a scheduled flood item resumes its own block without
/// fixed-start padding; any other scheduled item resumes at the
/// next block.
fn resume_after(last: Option<&TvPlayoutItem>, specs: &[TvScheduleSpec]) -> (usize, bool) {
    if specs.is_empty() {
        return (0, false);
    }
    let Some(item) = last else { return (0, false) };
    let Some(idx) = item.schedule_index else { return (0, false) };
    let idx = idx % specs.len();
    match item.kind {
        TvItemKind::Filler | TvItemKind::Slate => (idx, false),
        TvItemKind::Scheduled if specs[idx].mode == TvMode::Flood => (idx, true),
        TvItemKind::Scheduled => ((idx + 1) % specs.len(), false),
    }
}

fn item_at_in(items: &[TvPlayoutItem], now_ms: u64) -> Option<(&TvPlayoutItem, u64)> {
    let index = items.partition_point(|item| item.end_utc_ms() <= now_ms);
    let item = items.get(index)?;
    if now_ms < item.start_utc_ms {
        return None;
    }
    Some((item, now_ms - item.start_utc_ms))
}

/// Generous bound on consecutive zero-duration draws to skip. A
/// playable item exists (checked up front), so a zero streak ends
/// well within this bound; it only stops an all-zero spin.
fn zero_skip_cap(pool_len: usize) -> usize { pool_len.saturating_mul(64).saturating_add(1024) }

/// Peeks the next playable candidate through a cloned enumerator.
/// Zero-duration entries are passed over on the clone only.
fn peek_next(enumerator: &AnyEnumerator, pool: &[PlayoutCandidate]) -> Option<usize> {
    if !pool.iter().any(|candidate| candidate.duration_ms > 0) {
        return None;
    }
    let mut probe = enumerator.clone();
    let fingerprint = collection_fingerprint(pool);
    for _ in 0..zero_skip_cap(pool.len()) {
        let index = probe.next_index_with_fingerprint(pool, fingerprint)?;
        if pool[index].duration_ms > 0 {
            return Some(index);
        }
    }
    None
}

/// Draws the next playable candidate from the live enumerator,
/// skipping zero-duration entries. The search runs on a clone and
/// commits only when a playable item is found, so a failed draw
/// leaves the live enumerator untouched.
fn draw_next(enumerator: &mut AnyEnumerator, pool: &[PlayoutCandidate]) -> Option<usize> {
    if !pool.iter().any(|candidate| candidate.duration_ms > 0) {
        return None;
    }
    let mut probe = enumerator.clone();
    let fingerprint = collection_fingerprint(pool);
    for _ in 0..zero_skip_cap(pool.len()) {
        let index = probe.next_index_with_fingerprint(pool, fingerprint)?;
        if pool[index].duration_ms > 0 {
            *enumerator = probe;
            return Some(index);
        }
    }
    None
}

fn push_item(
    items: &mut Vec<TvPlayoutItem>,
    candidate_id: &str,
    kind: TvItemKind,
    schedule_index: Option<usize>,
    cursor: &mut u64,
    duration_ms: u64,
) {
    items.push(TvPlayoutItem {
        candidate_id: candidate_id.to_string(),
        kind,
        schedule_index,
        start_utc_ms: *cursor,
        duration_ms,
    });
    *cursor = cursor.saturating_add(duration_ms);
}

/// Pads `[cursor, target)` with filler items that fit the real
/// gap whole, then one slate segment for whatever remains. Fit
/// is judged against the real gap end, not the horizon: a filler
/// that starts before the horizon and ends before the gap end
/// may cross the horizon, so a later extension does not lose
/// the slot to slate. No new item starts at or past the horizon;
/// slate fills only up to it.
#[allow(clippy::too_many_arguments)]
fn pad_gap<T: Borrow<TvCandidate>>(
    cursor: &mut u64,
    target_ms: u64,
    horizon_end_ms: u64,
    schedule_index: usize,
    filler_collection: &[T],
    filler_pool: &[PlayoutCandidate],
    filler_enumerator: &mut AnyEnumerator,
    items: &mut Vec<TvPlayoutItem>,
) {
    while *cursor < target_ms && *cursor < horizon_end_ms {
        let remaining = target_ms - *cursor;
        let slate_ms = remaining.min(horizon_end_ms - *cursor);
        let fits = peek_next(filler_enumerator, filler_pool)
            .is_some_and(|index| filler_collection[index].borrow().duration_ms() <= remaining);
        if fits {
            let Some(index) = draw_next(filler_enumerator, filler_pool) else {
                push_item(items, SLATE_CANDIDATE_ID, TvItemKind::Slate, Some(schedule_index), cursor, slate_ms);
                break;
            };
            let entry = filler_collection[index].borrow();
            let duration_ms = entry.duration_ms();
            if duration_ms > remaining {
                push_item(items, SLATE_CANDIDATE_ID, TvItemKind::Slate, Some(schedule_index), cursor, slate_ms);
                break;
            }
            push_item(items, &entry.candidate.id, TvItemKind::Filler, Some(schedule_index), cursor, duration_ms);
        } else {
            push_item(items, SLATE_CANDIDATE_ID, TvItemKind::Slate, Some(schedule_index), cursor, slate_ms);
            break;
        }
    }
}

fn push_scheduled<T: Borrow<TvCandidate>>(
    enumerator: &mut AnyEnumerator,
    collection: &[T],
    pool: &[PlayoutCandidate],
    schedule_index: usize,
    cursor: &mut u64,
    items: &mut Vec<TvPlayoutItem>,
) -> bool {
    let Some(index) = draw_next(enumerator, pool) else { return false };
    let entry = collection[index].borrow();
    let duration_ms = entry.duration_ms();
    push_item(items, &entry.candidate.id, TvItemKind::Scheduled, Some(schedule_index), cursor, duration_ms);
    true
}

fn fill_hourly_slate(cursor: &mut u64, horizon_end_ms: u64, items: &mut Vec<TvPlayoutItem>) {
    while *cursor < horizon_end_ms {
        let duration_ms = SLATE_SEGMENT_MS.min(horizon_end_ms - *cursor);
        push_item(items, SLATE_CANDIDATE_ID, TvItemKind::Slate, None, cursor, duration_ms);
    }
}

/// Resolves one wall-clock time in `tz`. A time inside a spring gap
/// shifts forward to the first valid minute; a time inside a fall
/// fold resolves to its first occurrence.
fn resolve_local(tz: Tz, naive: NaiveDateTime) -> Option<DateTime<Tz>> {
    for shift_minutes in 0..=180i64 {
        let shifted = naive + chrono::Duration::minutes(shift_minutes);
        match tz.from_local_datetime(&shifted) {
            LocalResult::Single(moment) => return Some(moment),
            LocalResult::Ambiguous(first, _) => return Some(first),
            LocalResult::None => {}
        }
    }
    None
}

/// Next occurrence of `hour:minute` in `tz` at or after `from_utc_ms`.
fn next_fixed_occurrence(tz: Tz, from_utc_ms: u64, hour: u32, minute: u32) -> u64 {
    let Some(from) = DateTime::<Utc>::from_timestamp_millis(i64::try_from(from_utc_ms).unwrap_or(i64::MAX)) else {
        return from_utc_ms.saturating_add(24 * 60 * MINUTE_MS);
    };
    let local = from.with_timezone(&tz);
    for day_offset in 0..=1i64 {
        let Some(date) = local.date_naive().checked_add_signed(chrono::Duration::days(day_offset)) else { continue };
        let Some(naive) = date.and_hms_opt(hour, minute, 0) else { continue };
        let Some(moment) = resolve_local(tz, naive) else { continue };
        let candidate_ms = u64::try_from(moment.timestamp_millis()).unwrap_or(0);
        if candidate_ms >= from_utc_ms {
            return candidate_ms;
        }
    }
    from_utc_ms.saturating_add(24 * 60 * MINUTE_MS)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn build_range<C: TvCandidateSlice>(
    specs: &[TvScheduleSpec],
    collections: &[C],
    filler_collection: &[C::Item],
    enumerators: &mut [AnyEnumerator],
    filler_enumerator: &mut AnyEnumerator,
    tz: Tz,
    start_ms: u64,
    horizon_end_ms: u64,
    start_index: usize,
    resume_flood: bool,
    continuation: Option<TvContinuation>,
    items: &mut Vec<TvPlayoutItem>,
) -> Option<TvContinuation> {
    let mut cursor = start_ms;
    if specs.is_empty() || enumerators.len() != specs.len() {
        fill_hourly_slate(&mut cursor, horizon_end_ms, items);
        return None;
    }
    let pools: Vec<Vec<PlayoutCandidate>> = collections
        .iter()
        .map(|c| c.candidates().iter().map(|entry| entry.borrow().candidate.clone()).collect())
        .collect();
    let filler_pool: Vec<PlayoutCandidate> =
        filler_collection.iter().map(|entry| entry.borrow().candidate.clone()).collect();
    let empty_collection: &[C::Item] = &[];
    let empty_pool: &[PlayoutCandidate] = &[];
    let mut index = start_index % specs.len();
    let mut first_block = true;
    let mut pending: Option<TvContinuation> = None;
    if let Some(cont) = continuation {
        let valid = match cont {
            TvContinuation::Multiple { index: ci, .. } => {
                ci < specs.len() && matches!(specs[ci].mode, TvMode::Multiple(_))
            }
            TvContinuation::Duration { index: ci, .. } => {
                ci < specs.len() && matches!(specs[ci].mode, TvMode::Duration(_))
            }
        };
        if valid {
            let ci = match cont {
                TvContinuation::Multiple { index: ci, .. } | TvContinuation::Duration { index: ci, .. } => ci,
            };
            let collection: &[C::Item] = collections.get(ci).map_or(empty_collection, TvCandidateSlice::candidates);
            let pool: &[PlayoutCandidate] = pools.get(ci).map_or(empty_pool, Vec::as_slice);
            match cont {
                TvContinuation::Multiple { remaining, .. } => {
                    let mut left = remaining;
                    if !collection.is_empty() {
                        while left > 0 {
                            if cursor >= horizon_end_ms {
                                return Some(TvContinuation::Multiple { index: ci, remaining: left });
                            }
                            if !push_scheduled(&mut enumerators[ci], collection, pool, ci, &mut cursor, items) {
                                break;
                            }
                            left -= 1;
                        }
                    }
                }
                TvContinuation::Duration { block_end_utc_ms, .. } => {
                    // An empty collection reserves the rest of the
                    // block with padding instead of skipping it.
                    loop {
                        if cursor >= block_end_utc_ms || cursor >= horizon_end_ms {
                            break;
                        }
                        let Some(peeked) = peek_next(&enumerators[ci], pool) else { break };
                        if cursor.saturating_add(collection[peeked].borrow().duration_ms()) > block_end_utc_ms {
                            break;
                        }
                        if !push_scheduled(&mut enumerators[ci], collection, pool, ci, &mut cursor, items) {
                            break;
                        }
                    }
                    if cursor < block_end_utc_ms {
                        // Pad only when the block items are done
                        // (cursor still inside the horizon); a
                        // horizon cut mid-block resumes the items
                        // themselves on the next extension.
                        if cursor < horizon_end_ms {
                            pad_gap(
                                &mut cursor,
                                block_end_utc_ms,
                                horizon_end_ms,
                                (ci + 1) % specs.len(),
                                filler_collection,
                                &filler_pool,
                                filler_enumerator,
                                items,
                            );
                        }
                        if cursor < block_end_utc_ms {
                            return Some(TvContinuation::Duration { index: ci, block_end_utc_ms });
                        }
                    }
                }
            }
            index = (ci + 1) % specs.len();
            first_block = false;
        }
    }
    loop {
        if cursor >= horizon_end_ms {
            return pending;
        }
        let cycle_cursor = cursor;
        let cycle_items = items.len();
        for _ in 0..specs.len() {
            if cursor >= horizon_end_ms {
                return pending;
            }
            let spec = specs[index];
            let collection: &[C::Item] = collections.get(index).map_or(empty_collection, TvCandidateSlice::candidates);
            let pool: &[PlayoutCandidate] = pools.get(index).map_or(empty_pool, Vec::as_slice);
            let next_index = (index + 1) % specs.len();
            if let TvStart::Fixed { hour, minute } = spec.start {
                if !(first_block && resume_flood) {
                    let target = next_fixed_occurrence(tz, cursor, hour, minute);
                    if target > cursor {
                        pad_gap(
                            &mut cursor,
                            target,
                            horizon_end_ms,
                            index,
                            filler_collection,
                            &filler_pool,
                            filler_enumerator,
                            items,
                        );
                    }
                }
            }
            // A Duration block reserves its span with padding
            // even when its collection is empty.
            if cursor < horizon_end_ms && (!collection.is_empty() || matches!(spec.mode, TvMode::Duration(_))) {
                let enumerator = &mut enumerators[index];
                match spec.mode {
                    TvMode::One => {
                        push_scheduled(enumerator, collection, pool, index, &mut cursor, items);
                    }
                    TvMode::Multiple(count) => {
                        let mut played = 0u32;
                        for _ in 0..count {
                            if cursor >= horizon_end_ms {
                                break;
                            }
                            if !push_scheduled(enumerator, collection, pool, index, &mut cursor, items) {
                                break;
                            }
                            played += 1;
                        }
                        if played < count && cursor >= horizon_end_ms {
                            pending = Some(TvContinuation::Multiple { index, remaining: count - played });
                        }
                    }
                    TvMode::Duration(minutes) => {
                        let block_end = cursor.saturating_add(minutes.saturating_mul(MINUTE_MS));
                        loop {
                            if cursor >= block_end || cursor >= horizon_end_ms {
                                break;
                            }
                            let Some(peeked) = peek_next(enumerator, pool) else { break };
                            if cursor.saturating_add(collection[peeked].borrow().duration_ms()) > block_end {
                                break;
                            }
                            if !push_scheduled(enumerator, collection, pool, index, &mut cursor, items) {
                                break;
                            }
                        }
                        if cursor < block_end && cursor < horizon_end_ms {
                            // Trailing padding belongs after this
                            // block: stamp it with the next block so
                            // a resume inside the padding continues
                            // there instead of re-entering this one.
                            // A horizon cut mid-block skips the pad;
                            // the continuation resumes the items.
                            pad_gap(
                                &mut cursor,
                                block_end,
                                horizon_end_ms,
                                next_index,
                                filler_collection,
                                &filler_pool,
                                filler_enumerator,
                                items,
                            );
                        }
                        if cursor < block_end {
                            pending = Some(TvContinuation::Duration { index, block_end_utc_ms: block_end });
                        }
                    }
                    TvMode::Flood => {
                        // A single fixed block floods until its own next
                        // start, not the start it just took.
                        let bound_from = if next_index == index { cursor.saturating_add(1) } else { cursor };
                        let fixed_bound = match specs[next_index].start {
                            TvStart::Fixed { hour, minute } => {
                                Some(next_fixed_occurrence(tz, bound_from, hour, minute))
                            }
                            TvStart::Dynamic => None,
                        };
                        loop {
                            if cursor >= horizon_end_ms {
                                break;
                            }
                            if let Some(bound) = fixed_bound {
                                if cursor >= bound {
                                    break;
                                }
                            }
                            let Some(peeked) = peek_next(enumerator, pool) else { break };
                            if let Some(bound) = fixed_bound {
                                if cursor.saturating_add(collection[peeked].borrow().duration_ms()) > bound {
                                    break;
                                }
                            }
                            if !push_scheduled(enumerator, collection, pool, index, &mut cursor, items) {
                                break;
                            }
                        }
                    }
                }
            }
            first_block = false;
            index = next_index;
        }
        if cursor == cycle_cursor && items.len() == cycle_items {
            fill_hourly_slate(&mut cursor, horizon_end_ms, items);
            return None;
        }
    }
}

/// One guide programme. Times are UTC epoch milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvProgramme {
    pub start_utc_ms: u64,
    pub stop_utc_ms: u64,
    pub title: String,
    pub desc: Option<String>,
    pub icon: Option<String>,
}

/// Maps playout items to guide programmes. Slate items read
/// `Off air`; scheduled and filler items take the title, plot and
/// poster of their candidate. An item whose candidate left the
/// catalog keeps its id as the title.
pub fn tv_programmes<C: TvCandidateSlice>(
    items: &[TvPlayoutItem],
    collections: &[C],
    filler_collection: &[C::Item],
) -> Vec<TvProgramme> {
    let mut info_by_id: HashMap<&str, &TvEpgInfo> = HashMap::new();
    for entry in
        collections.iter().flat_map(|collection| collection.candidates().iter()).chain(filler_collection.iter())
    {
        let entry = entry.borrow();
        info_by_id.entry(entry.candidate.id.as_str()).or_insert(&entry.epg);
    }
    items
        .iter()
        .map(|item| {
            let (title, desc, icon) = match item.kind {
                TvItemKind::Slate => (SLATE_TITLE.to_string(), None, None),
                TvItemKind::Scheduled | TvItemKind::Filler => match info_by_id.get(item.candidate_id.as_str()) {
                    Some(info) => {
                        let desc = info.desc.clone().filter(|value| !value.is_empty());
                        let icon = info.icon.clone().filter(|value| !value.is_empty());
                        (info.title.clone(), desc, icon)
                    }
                    None => (item.candidate_id.clone(), None, None),
                },
            };
            TvProgramme { start_utc_ms: item.start_utc_ms, stop_utc_ms: item.end_utc_ms(), title, desc, icon }
        })
        .collect()
}

/// XML 1.0 forbids C0 controls except tab, LF and CR, plus the
/// noncharacters U+FFFE and U+FFFF.
fn is_illegal_xml_1_0_char(ch: char) -> bool {
    matches!(ch, '\u{0}'..='\u{8}' | '\u{B}'..='\u{C}' | '\u{E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}')
}

fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars().filter(|ch| !is_illegal_xml_1_0_char(*ch)) {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xmltv_time(ms: u64) -> String {
    match DateTime::<Utc>::from_timestamp_millis(i64::try_from(ms).unwrap_or(i64::MAX)) {
        Some(moment) => moment.format("%Y%m%d%H%M%S +0000").to_string(),
        None => "19700101000000 +0000".to_string(),
    }
}

/// One channel of a rendered guide document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvChannelGuide {
    pub channel_id: String,
    pub channel_title: String,
    pub channel_logo: Option<String>,
    pub programmes: Vec<TvProgramme>,
}

/// Renders one channel guide as an XMLTV document. Times are UTC.
pub fn render_xmltv(
    channel_id: &str,
    channel_title: &str,
    channel_logo: Option<&str>,
    programmes: &[TvProgramme],
) -> String {
    render_xmltv_channels(&[TvChannelGuide {
        channel_id: channel_id.to_string(),
        channel_title: channel_title.to_string(),
        channel_logo: channel_logo.map(str::to_string),
        programmes: programmes.to_vec(),
    }])
}

/// Renders several channel guides as one XMLTV document. Times are UTC.
pub fn render_xmltv_channels(channels: &[TvChannelGuide]) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv>\n");
    for channel in channels {
        let _ = write!(out, "<channel id=\"{}\">", escape_xml(&channel.channel_id));
        let _ = write!(out, "<display-name>{}</display-name>", escape_xml(&channel.channel_title));
        if let Some(logo) = channel.channel_logo.as_deref().filter(|value| !value.is_empty()) {
            let _ = write!(out, "<icon src=\"{}\"/>", escape_xml(logo));
        }
        out.push_str("</channel>\n");
    }
    for channel in channels {
        for programme in &channel.programmes {
            let _ = write!(
                out,
                "<programme start=\"{}\" stop=\"{}\" channel=\"{}\">",
                xmltv_time(programme.start_utc_ms),
                xmltv_time(programme.stop_utc_ms),
                escape_xml(&channel.channel_id)
            );
            let _ = write!(out, "<title>{}</title>", escape_xml(&programme.title));
            if let Some(desc) = programme.desc.as_deref().filter(|value| !value.is_empty()) {
                let _ = write!(out, "<desc>{}</desc>", escape_xml(desc));
            }
            if let Some(icon) = programme.icon.as_deref().filter(|value| !value.is_empty()) {
                let _ = write!(out, "<icon src=\"{}\"/>", escape_xml(icon));
            }
            out.push_str("</programme>\n");
        }
    }
    out.push_str("</tv>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{collection::OrderKey, enumerator::EnumeratorState};

    fn ms(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> u64 {
        chrono::NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
            .try_into()
            .unwrap()
    }

    fn mins(value: u64) -> u64 { value * MINUTE_MS }

    fn cand(id: &str, minutes: u64) -> TvCandidate {
        TvCandidate::new(id, mins(minutes), TvEpgInfo { title: id.to_string(), desc: None, icon: None })
    }

    fn ids(playout: &TvPlayout) -> Vec<String> {
        playout.items().iter().map(|item| item.candidate_id.clone()).collect()
    }

    fn starts(playout: &TvPlayout) -> Vec<u64> { playout.items().iter().map(|item| item.start_utc_ms).collect() }

    fn kinds(playout: &TvPlayout) -> Vec<TvItemKind> { playout.items().iter().map(|item| item.kind).collect() }

    #[allow(clippy::too_many_arguments)]
    fn build(
        specs: &[TvScheduleSpec],
        collections: &[Vec<TvCandidate>],
        filler: &[TvCandidate],
        enumerators: &mut [AnyEnumerator],
        filler_enumerator: &mut AnyEnumerator,
        tz: Tz,
        anchor: u64,
        horizon_minutes: u64,
    ) -> TvPlayout {
        TvPlayout::build(specs, collections, filler, enumerators, filler_enumerator, tz, anchor, mins(horizon_minutes))
    }

    #[test]
    fn one_mode_walks_chronologically_and_loops() {
        let collections = vec![vec![cand("a", 30), cand("b", 30), cand("c", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        assert_eq!(ids(&playout), vec!["a", "b", "c", "a"]);
        assert_eq!(
            starts(&playout),
            vec![ms(2025, 1, 15, 10, 0), ms(2025, 1, 15, 10, 30), ms(2025, 1, 15, 11, 0), ms(2025, 1, 15, 11, 30)]
        );
        assert!(playout
            .items()
            .iter()
            .all(|item| item.kind == TvItemKind::Scheduled && item.schedule_index == Some(0)));
        assert_eq!(playout.horizon_end_ms(), Some(ms(2025, 1, 15, 12, 0)));
        let (item, offset) = playout.item_at(ms(2025, 1, 15, 10, 29)).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("a", mins(29)));
        let (item, offset) = playout.item_at(ms(2025, 1, 15, 10, 30)).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("b", 0));
        assert_eq!(playout.item_at(ms(2025, 1, 15, 9, 59)), None);
    }

    #[test]
    fn multiple_mode_plays_exact_blocks() {
        let collections = vec![vec![cand("a", 30), cand("b", 30), cand("c", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::Multiple(2))];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        assert_eq!(ids(&playout), vec!["a", "b", "c", "a"]);
    }

    #[test]
    fn duration_block_ends_early_and_pads_with_fitting_filler() {
        let collections = vec![vec![cand("x", 50), cand("y", 50)]];
        let filler = vec![cand("f", 10), cand("g", 10)];
        let specs = [TvScheduleSpec::dynamic(TvMode::Duration(60))];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &filler,
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        // The peeked item that does not fit stays next: y opens block two.
        assert_eq!(ids(&playout), vec!["x", "f", "y", "g"]);
        assert_eq!(
            kinds(&playout),
            vec![TvItemKind::Scheduled, TvItemKind::Filler, TvItemKind::Scheduled, TvItemKind::Filler]
        );
        assert_eq!(
            starts(&playout),
            vec![ms(2025, 1, 15, 10, 0), ms(2025, 1, 15, 10, 50), ms(2025, 1, 15, 11, 0), ms(2025, 1, 15, 11, 50)]
        );
        assert_eq!(playout.items()[1].end_utc_ms(), ms(2025, 1, 15, 11, 0));
    }

    #[test]
    fn duration_block_pads_with_slate_when_no_filler_fits() {
        let collections = vec![vec![cand("x", 50), cand("y", 50)]];
        let filler = vec![cand("big", 90)];
        let specs = [TvScheduleSpec::dynamic(TvMode::Duration(60))];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &filler,
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        assert_eq!(ids(&playout), vec!["x", SLATE_CANDIDATE_ID, "y", SLATE_CANDIDATE_ID]);
        assert_eq!(
            kinds(&playout),
            vec![TvItemKind::Scheduled, TvItemKind::Slate, TvItemKind::Scheduled, TvItemKind::Slate]
        );
        assert_eq!(playout.items()[1].duration_ms, mins(10));
        assert_eq!(playout.items()[3].duration_ms, mins(10));
    }

    #[test]
    fn fixed_start_pads_with_filler_exactly_then_slate() {
        let berlin: Tz = "Europe/Berlin".parse().unwrap();
        let collections = vec![vec![cand("m", 60)]];
        let filler = vec![cand("f1", 30), cand("f2", 45)];
        let specs = [TvScheduleSpec::fixed(TvMode::One, 20, 15)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        // 17:00 UTC is 18:00 in Berlin. The horizon ends at 21:15 Berlin.
        let playout = build(
            &specs,
            &collections,
            &filler,
            &mut enumerators,
            &mut filler_enumerator,
            berlin,
            ms(2025, 1, 15, 17, 0),
            195,
        );
        assert_eq!(ids(&playout), vec!["f1", "f2", "f1", SLATE_CANDIDATE_ID, "m"]);
        assert_eq!(
            kinds(&playout),
            vec![TvItemKind::Filler, TvItemKind::Filler, TvItemKind::Filler, TvItemKind::Slate, TvItemKind::Scheduled]
        );
        let local_starts: Vec<String> = playout
            .items()
            .iter()
            .map(|item| {
                berlin
                    .timestamp_millis_opt(i64::try_from(item.start_utc_ms).unwrap())
                    .single()
                    .unwrap()
                    .format("%H:%M")
                    .to_string()
            })
            .collect();
        assert_eq!(local_starts, vec!["18:00", "18:30", "19:15", "19:45", "20:15"]);
        assert_eq!(playout.items()[4].start_utc_ms, ms(2025, 1, 15, 19, 15));
    }

    #[test]
    fn fixed_gap_filler_that_fits_the_real_gap_crosses_the_horizon() {
        // The gap runs 10:00 to the 12:00 fixed start. A 90-minute
        // filler fits that gap, so a build whose horizon ends at
        // 11:00 still airs it instead of slate.
        let collections = vec![vec![cand("m", 60)]];
        let filler = vec![cand("f", 90)];
        let specs = [TvScheduleSpec::fixed(TvMode::One, 12, 0)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &filler,
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            60,
        );
        assert_eq!(ids(&playout), vec!["f"]);
        assert_eq!(kinds(&playout), vec![TvItemKind::Filler]);
        assert_eq!(playout.items()[0].end_utc_ms(), ms(2025, 1, 15, 11, 30));
        assert_eq!(playout.horizon_end_ms(), Some(ms(2025, 1, 15, 11, 30)));
    }

    #[test]
    fn fixed_gap_filler_crossing_the_real_gap_end_stays_slate_to_the_horizon() {
        let collections = vec![vec![cand("m", 60)]];
        let filler = vec![cand("f", 150)];
        let specs = [TvScheduleSpec::fixed(TvMode::One, 12, 0)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &filler,
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            60,
        );
        assert_eq!(ids(&playout), vec![SLATE_CANDIDATE_ID]);
        assert_eq!(kinds(&playout), vec![TvItemKind::Slate]);
        assert_eq!(playout.items()[0].end_utc_ms(), ms(2025, 1, 15, 11, 0));
    }

    #[test]
    fn duration_trailing_filler_that_fits_the_block_crosses_the_horizon() {
        // Block 10:00 to 12:00: a plays, b does not fit, so the
        // trailing gap is 10:10 to 12:00. The 90-minute filler
        // fits it and crosses the 11:00 horizon.
        let collections = vec![vec![cand("a", 10), cand("b", 115)]];
        let filler = vec![cand("f", 90)];
        let specs = [TvScheduleSpec::dynamic(TvMode::Duration(120))];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &filler,
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            60,
        );
        assert_eq!(ids(&playout), vec!["a", "f"]);
        assert_eq!(kinds(&playout), vec![TvItemKind::Scheduled, TvItemKind::Filler]);
        assert_eq!(playout.items()[1].end_utc_ms(), ms(2025, 1, 15, 11, 40));
        assert!(matches!(playout.data().continuation, Some(TvContinuation::Duration { .. })));
    }

    #[test]
    fn dst_spring_forward_keeps_the_fixed_wall_clock_time() {
        let berlin: Tz = "Europe/Berlin".parse().unwrap();
        let collections = vec![vec![cand("m", 60)]];
        let specs = [TvScheduleSpec::fixed(TvMode::One, 20, 15)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            berlin,
            ms(2025, 3, 29, 0, 0),
            48 * 60,
        );
        let movies: Vec<&TvPlayoutItem> = playout.items().iter().filter(|item| item.candidate_id == "m").collect();
        assert_eq!(movies.len(), 2);
        let local: Vec<String> = movies
            .iter()
            .map(|item| {
                berlin
                    .timestamp_millis_opt(i64::try_from(item.start_utc_ms).unwrap())
                    .single()
                    .unwrap()
                    .format("%Y-%m-%d %H:%M %z")
                    .to_string()
            })
            .collect();
        assert_eq!(local, vec!["2025-03-29 20:15 +0100", "2025-03-30 20:15 +0200"]);
        assert_eq!(movies[0].start_utc_ms, ms(2025, 3, 29, 19, 15));
        assert_eq!(movies[1].start_utc_ms, ms(2025, 3, 30, 18, 15));
    }

    #[test]
    fn dst_fall_back_keeps_the_fixed_wall_clock_time() {
        let berlin: Tz = "Europe/Berlin".parse().unwrap();
        let collections = vec![vec![cand("m", 60)]];
        let specs = [TvScheduleSpec::fixed(TvMode::One, 20, 15)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            berlin,
            ms(2025, 10, 25, 0, 0),
            48 * 60,
        );
        let movies: Vec<&TvPlayoutItem> = playout.items().iter().filter(|item| item.candidate_id == "m").collect();
        assert_eq!(movies.len(), 2);
        let local: Vec<String> = movies
            .iter()
            .map(|item| {
                berlin
                    .timestamp_millis_opt(i64::try_from(item.start_utc_ms).unwrap())
                    .single()
                    .unwrap()
                    .format("%Y-%m-%d %H:%M %z")
                    .to_string()
            })
            .collect();
        assert_eq!(local, vec!["2025-10-25 20:15 +0200", "2025-10-26 20:15 +0100"]);
        assert_eq!(movies[0].start_utc_ms, ms(2025, 10, 25, 18, 15));
        assert_eq!(movies[1].start_utc_ms, ms(2025, 10, 26, 19, 15));
    }

    #[test]
    fn flood_fills_until_the_next_fixed_start() {
        let collections = vec![vec![cand("a", 30), cand("b", 30)], vec![cand("c", 60)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::Flood), TvScheduleSpec::fixed(TvMode::One, 12, 0)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            240,
        );
        assert_eq!(ids(&playout), vec!["a", "b", "a", "b", "c", "a", "b"]);
        assert_eq!(
            starts(&playout),
            vec![
                ms(2025, 1, 15, 10, 0),
                ms(2025, 1, 15, 10, 30),
                ms(2025, 1, 15, 11, 0),
                ms(2025, 1, 15, 11, 30),
                ms(2025, 1, 15, 12, 0),
                ms(2025, 1, 15, 13, 0),
                ms(2025, 1, 15, 13, 30),
            ]
        );
        assert_eq!(playout.items()[4].schedule_index, Some(1));
    }

    #[test]
    fn flood_rejects_the_item_that_would_cross_the_fixed_start() {
        let collections = vec![vec![cand("a", 45), cand("b", 45)], vec![cand("c", 60)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::Flood), TvScheduleSpec::fixed(TvMode::One, 12, 0)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            180,
        );
        assert_eq!(ids(&playout), vec!["a", "b", SLATE_CANDIDATE_ID, "c"]);
        assert_eq!(
            starts(&playout),
            vec![ms(2025, 1, 15, 10, 0), ms(2025, 1, 15, 10, 45), ms(2025, 1, 15, 11, 30), ms(2025, 1, 15, 12, 0)]
        );
        assert_eq!(playout.items()[2].duration_ms, mins(30));
    }

    #[test]
    fn schedule_loops_after_the_last_item() {
        let collections = vec![vec![cand("a", 30)], vec![cand("b", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        assert_eq!(ids(&playout), vec!["a", "b", "a", "b"]);
        assert_eq!(playout.items()[2].schedule_index, Some(0));
        assert_eq!(playout.items()[3].schedule_index, Some(1));
    }

    #[test]
    fn rebuild_keeps_the_current_item_and_continues_from_its_end() {
        let collections = vec![vec![cand("a", 60), cand("b", 60), cand("c", 60)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let previous = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            240,
        );
        let mut fresh = [AnyEnumerator::chronological()];
        let mut fresh_filler = AnyEnumerator::chronological();
        let rebuilt = TvPlayout::rebuild_keep_current(
            Some(previous.data()),
            &specs,
            &collections,
            &[],
            &mut fresh,
            &mut fresh_filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 11, 30),
            mins(240),
        );
        assert_eq!(rebuilt.items()[0], previous.items()[1]);
        assert_eq!(ids(&rebuilt), vec!["b", "a", "b", "c", "a"]);
        assert_eq!(
            starts(&rebuilt),
            vec![
                ms(2025, 1, 15, 11, 0),
                ms(2025, 1, 15, 12, 0),
                ms(2025, 1, 15, 13, 0),
                ms(2025, 1, 15, 14, 0),
                ms(2025, 1, 15, 15, 0),
            ]
        );
        let (item, offset) = rebuilt.item_at(ms(2025, 1, 15, 11, 30)).unwrap();
        assert_eq!((item.candidate_id.as_str(), offset), ("b", mins(30)));
    }

    #[test]
    fn empty_collections_yield_one_slate_item_per_hour() {
        let collections: Vec<Vec<TvCandidate>> = vec![vec![], vec![]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One), TvScheduleSpec::dynamic(TvMode::Multiple(2))];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            180,
        );
        assert_eq!(ids(&playout), vec![SLATE_CANDIDATE_ID, SLATE_CANDIDATE_ID, SLATE_CANDIDATE_ID]);
        assert_eq!(starts(&playout), vec![ms(2025, 1, 15, 10, 0), ms(2025, 1, 15, 11, 0), ms(2025, 1, 15, 12, 0)]);
        assert!(playout
            .items()
            .iter()
            .all(|item| item.kind == TvItemKind::Slate && item.duration_ms == SLATE_SEGMENT_MS));
    }

    #[test]
    fn empty_schedule_item_is_skipped() {
        let collections = vec![vec![], vec![cand("x", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            60,
        );
        assert_eq!(ids(&playout), vec!["x", "x"]);
        assert!(playout.items().iter().all(|item| item.schedule_index == Some(1)));
    }

    #[test]
    fn shuffled_mode_matches_the_seeded_sequence() {
        let collections = vec![(0..5).map(|index| cand(&format!("id-{index}"), 10)).collect::<Vec<_>>()];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::shuffled(42)];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            60,
        );
        assert_eq!(ids(&playout), vec!["id-1", "id-2", "id-0", "id-4", "id-3", "id-4"]);
    }

    #[test]
    fn season_episode_mode_orders_by_group_then_episode() {
        let episode = |id: &str, show: &str, season: u32, number: u32, title: &str| {
            TvCandidate::from_candidate(
                PlayoutCandidate::season_episode(id, mins(30), show, season, number, title),
                TvEpgInfo { title: title.to_string(), desc: None, icon: None },
            )
        };
        let collections = vec![vec![
            episode("s2e1", "show-b", 2, 1, "b opener"),
            episode("s1e2", "show-a", 1, 2, "a second"),
            episode("s1e1", "show-a", 1, 1, "a first"),
            episode("s3e1", "show-a", 3, 1, "a third season"),
        ]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::season_episode()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            150,
        );
        assert_eq!(ids(&playout), vec!["s1e1", "s1e2", "s3e1", "s2e1", "s1e1"]);
    }

    #[test]
    fn chronological_mode_orders_by_the_order_key() {
        let tracked = |id: &str, track: u32, title: &str| {
            TvCandidate::from_candidate(
                PlayoutCandidate::new(id, mins(30), title).with_order_key(OrderKey::track(track, title)),
                TvEpgInfo { title: title.to_string(), desc: None, icon: None },
            )
        };
        let collections = vec![vec![tracked("c", 3, "third"), tracked("a", 1, "first"), tracked("b", 2, "second")]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        assert_eq!(ids(&playout), vec!["a", "b", "c", "a"]);
    }

    #[tokio::test]
    async fn persistence_round_trip_restores_items_and_states() {
        let dir = tempfile::tempdir().unwrap();
        let collections = vec![(0..5).map(|index| cand(&format!("id-{index}"), 10)).collect::<Vec<_>>()];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::shuffled(42)];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            30,
        );
        playout.save(dir.path(), "playout.json").await.unwrap();
        let loaded = TvPlayout::load(dir.path(), "playout.json").await.unwrap().unwrap();
        assert_eq!(loaded.items, playout.items().to_vec());
        assert_eq!(
            loaded.enumerator_states,
            vec![EnumeratorState::Shuffled { seed: 42, position: 3, prev_last: None }]
        );

        let pool: Vec<PlayoutCandidate> = collections[0].iter().map(|entry| entry.candidate.clone()).collect();
        let mut restored = [AnyEnumerator::restore(&loaded.enumerator_states[0], &pool)];
        let mut restored_filler = AnyEnumerator::restore(&loaded.filler_state, &pool);
        let rebuilt = TvPlayout::rebuild_keep_current(
            Some(&loaded),
            &specs,
            &collections,
            &[],
            &mut restored,
            &mut restored_filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 15),
            mins(60),
        );
        assert_eq!(ids(&rebuilt), vec!["id-2", "id-4", "id-3", "id-4", "id-3", "id-0", "id-2"]);
        assert_eq!(rebuilt.items()[0].start_utc_ms, ms(2025, 1, 15, 10, 10));

        assert!(TvPlayout::load(dir.path(), "absent.json").await.unwrap().is_none());
    }

    #[test]
    fn programmes_and_xmltv_render_exactly_with_escaping() {
        let movie = TvCandidate::new(
            "movie-1",
            mins(90),
            TvEpgInfo {
                title: "Tom & Jerry <Film> \"1980\"".to_string(),
                desc: Some("A & B <plot> 'quoted'".to_string()),
                icon: Some("https://img.example/x?a=1&b=2".to_string()),
            },
        );
        let items = vec![
            TvPlayoutItem {
                candidate_id: "movie-1".to_string(),
                kind: TvItemKind::Scheduled,
                schedule_index: Some(0),
                start_utc_ms: ms(2025, 1, 15, 20, 0),
                duration_ms: mins(90),
            },
            TvPlayoutItem {
                candidate_id: SLATE_CANDIDATE_ID.to_string(),
                kind: TvItemKind::Slate,
                schedule_index: None,
                start_utc_ms: ms(2025, 1, 15, 21, 30),
                duration_ms: mins(30),
            },
        ];
        let collections = vec![vec![movie]];
        let programmes = tv_programmes(&items, &collections, &[]);
        assert_eq!(programmes.len(), 2);
        assert_eq!(programmes[0].title, "Tom & Jerry <Film> \"1980\"");
        assert_eq!(programmes[0].desc.as_deref(), Some("A & B <plot> 'quoted'"));
        assert_eq!(programmes[0].icon.as_deref(), Some("https://img.example/x?a=1&b=2"));
        assert_eq!(programmes[1].title, "Off air");
        assert_eq!(programmes[1].desc, None);
        assert_eq!(programmes[1].icon, None);

        let xml = render_xmltv("input%20x::Movies", "My Channel", Some("https://logo.example/c.png"), &programmes);
        assert_eq!(
            xml,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv>\n<channel id=\"input%20x::Movies\"><display-name>My Channel</display-name><icon src=\"https://logo.example/c.png\"/></channel>\n<programme start=\"20250115200000 +0000\" stop=\"20250115213000 +0000\" channel=\"input%20x::Movies\"><title>Tom &amp; Jerry &lt;Film&gt; &quot;1980&quot;</title><desc>A &amp; B &lt;plot&gt; &apos;quoted&apos;</desc><icon src=\"https://img.example/x?a=1&amp;b=2\"/></programme>\n<programme start=\"20250115213000 +0000\" stop=\"20250115220000 +0000\" channel=\"input%20x::Movies\"><title>Off air</title></programme>\n</tv>\n"
        );
    }

    #[test]
    fn playout_fingerprint_tracks_specs_collections_filler_and_time_zone() {
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let collections = vec![vec![cand("a", 30), cand("b", 30)]];
        let filler = vec![cand("f", 10)];
        let base = tv_playout_fingerprint(&specs, &collections, &filler, chrono_tz::UTC);
        assert_eq!(base.len(), 16);
        assert_eq!(base, tv_playout_fingerprint(&specs, &collections, &filler, chrono_tz::UTC));
        let other_collection = vec![vec![cand("a", 30), cand("c", 30)]];
        assert_ne!(base, tv_playout_fingerprint(&specs, &other_collection, &filler, chrono_tz::UTC));
        let other_duration = vec![vec![cand("a", 31), cand("b", 30)]];
        assert_ne!(base, tv_playout_fingerprint(&specs, &other_duration, &filler, chrono_tz::UTC));
        assert_ne!(base, tv_playout_fingerprint(&specs, &collections, &[], chrono_tz::UTC));
        let other_spec = [TvScheduleSpec::fixed(TvMode::One, 20, 15)];
        assert_ne!(base, tv_playout_fingerprint(&other_spec, &collections, &filler, chrono_tz::UTC));
        assert_ne!(
            base,
            tv_playout_fingerprint(&specs, &collections, &filler, "Europe/Berlin".parse::<chrono_tz::Tz>().unwrap())
        );

        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &filler,
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            30,
        );
        assert_eq!(playout.data().fingerprint, base);
    }

    #[test]
    fn extend_to_appends_items_past_initial_horizon_and_prunes_finished_items() {
        let collections = vec![vec![cand("a", 30), cand("b", 30), cand("c", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let anchor = ms(2025, 1, 15, 10, 0);
        let mut playout = build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, anchor, 60);
        assert_eq!(ids(&playout), vec!["a", "b"]);
        assert_eq!(playout.horizon_end_ms(), Some(ms(2025, 1, 15, 11, 0)));

        let changed = playout.extend_to(
            &specs,
            &collections,
            &[],
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 30),
            ms(2025, 1, 15, 10, 30),
            mins(60),
            mins(30),
        );
        assert!(changed);
        assert!(playout.is_dirty());
        assert_eq!(ids(&playout), vec!["b", "c", "a"]);
        assert_eq!(playout.anchor_utc_ms(), ms(2025, 1, 15, 10, 30));
        assert_eq!(playout.horizon_end_ms(), Some(ms(2025, 1, 15, 12, 0)));

        let gen = playout.mutation_generation();
        playout.mark_saved(gen);
        assert!(!playout.is_dirty());
    }

    #[test]
    fn extend_resumes_after_a_tail_pruned_exactly_at_its_end() {
        let collections = vec![vec![cand("a", 60)], vec![cand("b", 60)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let anchor = ms(2025, 1, 15, 10, 0);
        let mut playout = build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, anchor, 60);
        assert_eq!(ids(&playout), vec!["a"]);
        let changed = playout.extend_to(
            &specs,
            &collections,
            &[],
            chrono_tz::UTC,
            ms(2025, 1, 15, 11, 0),
            ms(2025, 1, 15, 11, 0),
            mins(60),
            mins(30),
        );
        assert!(changed);
        assert_eq!(ids(&playout), vec!["b"]);
        assert_eq!(starts(&playout), vec![ms(2025, 1, 15, 11, 0)]);
    }

    #[test]
    fn empty_duration_block_reserves_its_span_with_slate() {
        let collections: Vec<Vec<TvCandidate>> = vec![Vec::new(), vec![cand("c", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::Duration(60)), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let playout =
            build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, ms(2025, 1, 15, 10, 0), 90);
        assert_eq!(ids(&playout), vec![SLATE_CANDIDATE_ID, "c"]);
        assert_eq!(kinds(&playout), vec![TvItemKind::Slate, TvItemKind::Scheduled]);
        assert_eq!(starts(&playout), vec![ms(2025, 1, 15, 10, 0), ms(2025, 1, 15, 11, 0)]);
        assert_eq!(playout.items()[0].duration_ms, mins(60));
        assert_eq!(playout.items()[0].schedule_index, Some(1));
    }

    #[test]
    fn empty_duration_continuation_pads_to_the_block_end() {
        let collections = vec![vec![cand("x", 50), cand("y", 50)], vec![cand("n", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::Duration(120)), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let anchor = ms(2025, 1, 15, 10, 0);
        let mut playout = build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, anchor, 110);
        assert_eq!(ids(&playout), vec!["x", "y", SLATE_CANDIDATE_ID]);
        assert!(matches!(playout.data().continuation, Some(TvContinuation::Duration { .. })));
        let empty: Vec<Vec<TvCandidate>> = vec![Vec::new(), vec![cand("n", 30)]];
        let changed =
            playout.extend_to(&specs, &empty, &[], chrono_tz::UTC, anchor, ms(2025, 1, 15, 11, 0), mins(120), mins(60));
        assert!(changed);
        let tail: Vec<(&str, u64)> =
            playout.items().iter().skip(3).map(|item| (item.candidate_id.as_str(), item.start_utc_ms)).collect();
        assert_eq!(
            tail,
            vec![
                (SLATE_CANDIDATE_ID, ms(2025, 1, 15, 11, 50)),
                ("n", ms(2025, 1, 15, 12, 0)),
                (SLATE_CANDIDATE_ID, ms(2025, 1, 15, 12, 30)),
            ]
        );
    }

    #[test]
    fn single_fixed_start_flood_plays_items_past_initial_fixed_start() {
        let collections = vec![vec![cand("a", 60), cand("b", 60)]];
        let specs = [TvScheduleSpec::fixed(TvMode::Flood, 20, 0)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 19, 0),
            360,
        );
        assert_eq!(ids(&playout), vec![SLATE_CANDIDATE_ID, "a", "b", "a", "b", "a"]);
        assert_eq!(
            starts(&playout),
            vec![
                ms(2025, 1, 15, 19, 0),
                ms(2025, 1, 15, 20, 0),
                ms(2025, 1, 15, 21, 0),
                ms(2025, 1, 15, 22, 0),
                ms(2025, 1, 15, 23, 0),
                ms(2025, 1, 16, 0, 0),
            ]
        );
    }

    #[test]
    fn extend_resumes_fixed_flood_without_padding_to_next_day() {
        let collections = vec![vec![cand("f1", 60), cand("f2", 60)], vec![cand("m1", 90)]];
        let specs = [TvScheduleSpec::fixed(TvMode::Flood, 8, 0), TvScheduleSpec::fixed(TvMode::One, 20, 0)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let anchor = ms(2025, 1, 15, 7, 0);
        let mut playout = build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, anchor, 420);
        assert_eq!(ids(&playout), vec![SLATE_CANDIDATE_ID, "f1", "f2", "f1", "f2", "f1", "f2"]);
        let changed = playout.extend_to(
            &specs,
            &collections,
            &[],
            chrono_tz::UTC,
            anchor,
            ms(2025, 1, 15, 13, 0),
            mins(720),
            mins(60),
        );
        assert!(changed);
        let tail: Vec<(&str, u64)> = playout
            .items()
            .iter()
            .filter(|item| item.start_utc_ms >= ms(2025, 1, 15, 14, 0))
            .map(|item| (item.candidate_id.as_str(), item.start_utc_ms))
            .collect();
        assert_eq!(
            tail,
            vec![
                ("f1", ms(2025, 1, 15, 14, 0)),
                ("f2", ms(2025, 1, 15, 15, 0)),
                ("f1", ms(2025, 1, 15, 16, 0)),
                ("f2", ms(2025, 1, 15, 17, 0)),
                ("f1", ms(2025, 1, 15, 18, 0)),
                ("f2", ms(2025, 1, 15, 19, 0)),
                ("m1", ms(2025, 1, 15, 20, 0)),
                (SLATE_CANDIDATE_ID, ms(2025, 1, 15, 21, 30)),
            ]
        );
    }

    #[test]
    fn extend_resumes_padding_toward_the_fixed_block_it_pads_to() {
        let collections = vec![vec![cand("a1", 60)], vec![cand("m1", 120)]];
        let specs = [TvScheduleSpec::fixed(TvMode::One, 8, 0), TvScheduleSpec::fixed(TvMode::One, 20, 0)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let anchor = ms(2025, 1, 15, 8, 0);
        let mut playout = build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, anchor, 690);
        assert_eq!(ids(&playout), vec!["a1", SLATE_CANDIDATE_ID]);
        assert_eq!(playout.items()[1].schedule_index, Some(1));
        assert_eq!(playout.horizon_end_ms(), Some(ms(2025, 1, 15, 19, 30)));
        let changed = playout.extend_to(
            &specs,
            &collections,
            &[],
            chrono_tz::UTC,
            anchor,
            ms(2025, 1, 15, 19, 0),
            mins(180),
            mins(60),
        );
        assert!(changed);
        let tail: Vec<(&str, u64, u64)> = playout
            .items()
            .iter()
            .skip(2)
            .map(|item| (item.candidate_id.as_str(), item.start_utc_ms, item.duration_ms))
            .collect();
        assert_eq!(
            tail,
            vec![
                (SLATE_CANDIDATE_ID, ms(2025, 1, 15, 19, 30), mins(30)),
                ("m1", ms(2025, 1, 15, 20, 0), mins(120)),
                (SLATE_CANDIDATE_ID, ms(2025, 1, 15, 22, 0), mins(30)),
            ]
        );
    }

    #[test]
    fn rebuild_keep_current_resumes_after_a_finished_fixed_item() {
        let collections = vec![vec![cand("m1", 90)], vec![cand("f1", 60), cand("f2", 60)]];
        let specs = [TvScheduleSpec::fixed(TvMode::One, 20, 0), TvScheduleSpec::dynamic(TvMode::Flood)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let previous = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 19, 0),
            300,
        );
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let rebuilt = TvPlayout::rebuild_keep_current(
            Some(previous.data()),
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 20, 30),
            mins(180),
        );
        assert_eq!(ids(&rebuilt), vec!["m1", "f1", "f2"]);
        assert_eq!(starts(&rebuilt), vec![ms(2025, 1, 15, 20, 0), ms(2025, 1, 15, 21, 30), ms(2025, 1, 15, 22, 30)]);
    }

    #[test]
    fn multiple_and_duration_blocks_stop_at_the_horizon() {
        let collections = vec![vec![cand("a", 30)]];
        let mut filler = AnyEnumerator::chronological();
        let specs = [TvScheduleSpec::dynamic(TvMode::Multiple(100_000))];
        let mut enumerators = [AnyEnumerator::chronological()];
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        assert_eq!(ids(&playout), vec!["a", "a", "a", "a"]);

        let specs = [TvScheduleSpec::dynamic(TvMode::Duration(200))];
        let mut enumerators = [AnyEnumerator::chronological()];
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        assert_eq!(ids(&playout), vec!["a", "a", "a", "a"]);
    }

    #[test]
    fn extend_with_short_collections_resumes_the_schedule() {
        let collections = vec![vec![cand("a", 30), cand("b", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let anchor = ms(2025, 1, 15, 10, 0);
        let mut playout = build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, anchor, 60);
        assert_eq!(ids(&playout), vec!["a", "b"]);
        let changed = playout.extend_to(
            &specs,
            &collections,
            &[],
            chrono_tz::UTC,
            anchor,
            ms(2025, 1, 15, 10, 30),
            mins(60),
            mins(30),
        );
        assert!(changed);
        assert_eq!(ids(&playout), vec!["a", "b", "a", "b"]);
    }

    #[test]
    fn duration_trailing_padding_resumes_at_the_next_block() {
        let collections = vec![vec![cand("m", 45)], vec![cand("n", 30)]];
        let specs = [TvScheduleSpec::fixed(TvMode::Duration(60), 8, 0), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let previous =
            build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, ms(2025, 1, 15, 7, 0), 180);
        assert_eq!(ids(&previous), vec![SLATE_CANDIDATE_ID, "m", SLATE_CANDIDATE_ID, "n", SLATE_CANDIDATE_ID]);
        assert_eq!(
            starts(&previous),
            vec![
                ms(2025, 1, 15, 7, 0),
                ms(2025, 1, 15, 8, 0),
                ms(2025, 1, 15, 8, 45),
                ms(2025, 1, 15, 9, 0),
                ms(2025, 1, 15, 9, 30),
            ]
        );
        // The 08:45-09:00 slate pads after the finished Duration block,
        // toward block 1: a rebuild inside it resumes at block 1.
        assert_eq!(previous.items()[2].schedule_index, Some(1));
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let rebuilt = TvPlayout::rebuild_keep_current(
            Some(previous.data()),
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 8, 50),
            mins(120),
        );
        assert_eq!(ids(&rebuilt), vec![SLATE_CANDIDATE_ID, "n", SLATE_CANDIDATE_ID]);
        assert_eq!(starts(&rebuilt), vec![ms(2025, 1, 15, 8, 45), ms(2025, 1, 15, 9, 0), ms(2025, 1, 15, 9, 30)]);
    }

    #[test]
    fn shuffled_zero_streak_still_finds_the_playable_item() {
        let collections = vec![vec![cand("z1", 0), cand("z2", 0), cand("z3", 0), cand("a", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::shuffled(0)];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        assert_eq!(ids(&playout), vec!["a", "a", "a", "a"]);
        assert!(playout.items().iter().all(|item| item.kind == TvItemKind::Scheduled));
    }

    #[test]
    fn peek_and_draw_compute_the_pool_fingerprint_once() {
        let mut pool: Vec<PlayoutCandidate> = (0..50).map(|i| cand(&format!("z{i}"), 0).candidate.clone()).collect();
        pool.push(cand("zzzz-playable", 30).candidate.clone());
        let mut enumerator = AnyEnumerator::chronological();
        crate::enumerator::reset_fingerprint_calls();
        assert_eq!(peek_next(&enumerator, &pool), Some(50));
        assert_eq!(crate::enumerator::fingerprint_calls(), 1, "peek fingerprints the pool once");
        crate::enumerator::reset_fingerprint_calls();
        assert_eq!(draw_next(&mut enumerator, &pool), Some(50));
        assert_eq!(crate::enumerator::fingerprint_calls(), 1, "draw fingerprints the pool once");
    }

    #[test]
    fn fixed_start_after_an_overrunning_block_waits_for_its_next_occurrence() {
        // Strict fixed starts: a One block commits its whole
        // programme even when it overruns the next fixed start,
        // and the fixed block then takes its next wall-clock
        // occurrence instead of starting late on the same day.
        let collections = vec![vec![cand("long", 180)], vec![cand("noon", 60)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One), TvScheduleSpec::fixed(TvMode::One, 12, 0)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        let playout = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            1800,
        );
        assert_eq!(ids(&playout), vec!["long", SLATE_CANDIDATE_ID, "noon", "long"]);
        assert_eq!(playout.items()[0].duration_ms, mins(180), "the overrunning programme plays whole");
        assert_eq!(playout.items()[2].start_utc_ms, ms(2025, 1, 16, 12, 0), "fixed block waits for the next noon");
    }

    #[test]
    fn draw_next_on_an_all_zero_pool_leaves_the_enumerator_untouched() {
        let pool: Vec<PlayoutCandidate> =
            [cand("z1", 0), cand("z2", 0)].iter().map(|entry| entry.candidate.clone()).collect();
        let mut enumerator = AnyEnumerator::chronological();
        assert_eq!(draw_next(&mut enumerator, &pool), None);
        assert_eq!(enumerator.snapshot(), AnyEnumerator::chronological().snapshot());
    }

    #[test]
    fn extend_multiple_block_continues_past_the_horizon_it_was_cut_at() {
        let block = vec![cand("i1", 30), cand("i2", 30), cand("i3", 30), cand("i4", 30)];
        let collections = vec![block, vec![cand("x", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::Multiple(4)), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let anchor = ms(2025, 1, 15, 10, 0);
        let mut playout = build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, anchor, 60);
        assert_eq!(ids(&playout), vec!["i1", "i2"]);
        assert_eq!(playout.horizon_end_ms(), Some(ms(2025, 1, 15, 11, 0)));
        let changed = playout.extend_to(
            &specs,
            &collections,
            &[],
            chrono_tz::UTC,
            anchor,
            ms(2025, 1, 15, 10, 30),
            mins(240),
            mins(30),
        );
        assert!(changed);
        assert_eq!(ids(&playout), vec!["i1", "i2", "i3", "i4", "x", "i1", "i2", "i3", "i4", "x"]);
        assert_eq!(playout.items()[2].start_utc_ms, ms(2025, 1, 15, 11, 0));
        assert_eq!(playout.items()[4].start_utc_ms, ms(2025, 1, 15, 12, 0));
    }

    #[test]
    fn extend_duration_block_continues_past_a_horizon_inside_its_padding() {
        let collections = vec![vec![cand("x", 50), cand("y", 50)], vec![cand("n", 30)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::Duration(120)), TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological(), AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let anchor = ms(2025, 1, 15, 10, 0);
        let mut playout = build(&specs, &collections, &[], &mut enumerators, &mut filler, chrono_tz::UTC, anchor, 110);
        assert_eq!(ids(&playout), vec!["x", "y", SLATE_CANDIDATE_ID]);
        assert_eq!(playout.horizon_end_ms(), Some(ms(2025, 1, 15, 11, 50)));
        let changed = playout.extend_to(
            &specs,
            &collections,
            &[],
            chrono_tz::UTC,
            anchor,
            ms(2025, 1, 15, 11, 0),
            mins(120),
            mins(60),
        );
        assert!(changed);
        let tail: Vec<(&str, u64)> =
            playout.items().iter().skip(3).map(|item| (item.candidate_id.as_str(), item.start_utc_ms)).collect();
        assert_eq!(
            tail,
            vec![
                (SLATE_CANDIDATE_ID, ms(2025, 1, 15, 11, 50)),
                ("n", ms(2025, 1, 15, 12, 0)),
                ("x", ms(2025, 1, 15, 12, 30)),
                ("y", ms(2025, 1, 15, 13, 20)),
            ]
        );
    }

    #[test]
    fn playout_fingerprint_includes_group_and_order_key() {
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let base = vec![vec![cand("a", 30)]];
        let grouped = vec![vec![cand("a", 30).with_group("show-b")]];
        let base_fp = tv_playout_fingerprint(&specs, &base, &[], chrono_tz::UTC);
        assert_ne!(base_fp, tv_playout_fingerprint(&specs, &grouped, &[], chrono_tz::UTC));
        let episode = |number: u32| {
            vec![vec![TvCandidate::from_candidate(
                PlayoutCandidate::season_episode("a", mins(30), "show", 1, number, "ep"),
                TvEpgInfo { title: "ep".to_string(), desc: None, icon: None },
            )]]
        };
        assert_ne!(
            tv_playout_fingerprint(&specs, &episode(1), &[], chrono_tz::UTC),
            tv_playout_fingerprint(&specs, &episode(2), &[], chrono_tz::UTC)
        );
        let retitled = vec![vec![TvCandidate::from_candidate(
            PlayoutCandidate::new("a", mins(30), "other title"),
            TvEpgInfo { title: "other title".to_string(), desc: None, icon: None },
        )]];
        assert_ne!(base_fp, tv_playout_fingerprint(&specs, &retitled, &[], chrono_tz::UTC));
    }

    #[test]
    fn rebuild_with_edited_specs_does_not_resume_the_old_block_as_flood() {
        let collections = vec![vec![cand("a", 60)]];
        let specs = [TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let previous = build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 0),
            120,
        );
        let flood_specs = [TvScheduleSpec::fixed(TvMode::Flood, 20, 0)];
        let flood_collections = vec![vec![cand("f", 60)]];
        let mut fresh = [AnyEnumerator::chronological()];
        let mut fresh_filler = AnyEnumerator::chronological();
        let rebuilt = TvPlayout::rebuild_keep_current(
            Some(previous.data()),
            &flood_specs,
            &flood_collections,
            &[],
            &mut fresh,
            &mut fresh_filler,
            chrono_tz::UTC,
            ms(2025, 1, 15, 10, 15),
            mins(660),
        );
        assert_eq!(ids(&rebuilt), vec!["a", SLATE_CANDIDATE_ID, "f", "f"]);
        assert_eq!(
            starts(&rebuilt),
            vec![ms(2025, 1, 15, 10, 0), ms(2025, 1, 15, 11, 0), ms(2025, 1, 15, 20, 0), ms(2025, 1, 15, 21, 0)]
        );
    }

    #[test]
    fn escape_xml_strips_characters_xml_1_0_forbids() {
        assert_eq!(escape_xml("a\u{1}&\u{B}\u{FFFE}b\tc\nd\u{FFFF}"), "a&amp;b\tc\nd");
        assert_eq!(escape_xml("x\u{0}y\u{1F}z"), "xyz");
    }
}
