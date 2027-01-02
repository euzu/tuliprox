use super::{UserStateError, QUEUE_ORDER_STEP};
use serde::{Deserialize, Serialize};

/// One saved playlist. Entries hold track ids in playlist order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistData {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default)]
    pub public: bool,
    pub created_ms: i64,
    pub changed_ms: i64,
    #[serde(default)]
    pub entries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Stable list order, assigned at creation from the per-user
    /// counter and never changed afterwards. A removal leaves a
    /// gap instead of rewriting the playlists behind it.
    #[serde(default)]
    pub order: u64,
    /// Edit revision of this playlist. Every successful edit grows
    /// it, so a client binding its edit to the revision it read
    /// never applies positions to a playlist another write changed.
    #[serde(default)]
    pub revision: u64,
}

impl PlaylistData {
    /// Grows the edit revision past zero on every change.
    pub fn bump_revision(&mut self) {
        let next = self.revision.wrapping_add(1);
        self.revision = if next == 0 { 1 } else { next };
    }
}

/// One queue entry in memory: its order key, its stable entry
/// id and its track id. Entries stay sorted by order key, so the
/// vector order is the queue order and an edit touches only the
/// entries it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntryData {
    pub order: u64,
    pub entry_id: u64,
    pub track_id: String,
}

/// The saved play queue of one user. Entry ids come from the
/// per-user monotonic counter and never change for the life of an
/// entry; `revision` grows on every content change (queue edits
/// and Subsonic saves) and anchors the position writes, which
/// never bump it. Both counters sit at the end of the stored
/// meta record.
#[derive(Debug, Clone, Default, Eq, Serialize, Deserialize)]
pub struct QueueData {
    #[serde(default)]
    pub entries: Vec<QueueEntryData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_entry_id: Option<u64>,
    #[serde(default)]
    pub position_ms: i64,
    #[serde(default)]
    pub changed_ms: i64,
    #[serde(default)]
    pub changed_by: String,
    /// Next entry id to hand out. Appended last with `revision`,
    /// so older records decode with both at zero.
    #[serde(default)]
    pub next_entry_id: u64,
    #[serde(default)]
    pub revision: u64,
    /// Position write version, appended last. Every accepted
    /// position write grows it, so a delayed older save within one
    /// revision never overwrites a newer position.
    #[serde(default)]
    pub position_version: u64,
    /// Order keys the mutating methods changed or created since
    /// the last `replace_queue` consumed them. Memory only, and
    /// equality ignores both tracking sets.
    #[serde(skip)]
    pub(crate) dirty_orders: std::collections::BTreeSet<u64>,
    /// Order keys the mutating methods removed since the last
    /// `replace_queue` consumed them. Memory only.
    #[serde(skip)]
    pub(crate) removed_orders: std::collections::BTreeSet<u64>,
}

impl PartialEq for QueueData {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
            && self.current_entry_id == other.current_entry_id
            && self.position_ms == other.position_ms
            && self.changed_ms == other.changed_ms
            && self.changed_by == other.changed_by
            && self.next_entry_id == other.next_entry_id
            && self.revision == other.revision
            && self.position_version == other.position_version
    }
}

/// The orders for `count` entries inserted at `at`, spaced
/// between the neighbours there. `None` when no gap is left and
/// the caller renumbers the whole queue instead.
fn orders_for_insert(entries: &[QueueEntryData], at: usize, count: usize) -> Option<Vec<u64>> {
    if count == 0 {
        return Some(Vec::new());
    }
    let step = |index: usize| QUEUE_ORDER_STEP.saturating_mul(u64::try_from(index + 1).unwrap_or(u64::MAX));
    let prev = if at == 0 { None } else { entries.get(at - 1).map(|entry| entry.order) };
    let next = entries.get(at).map(|entry| entry.order);
    let orders: Vec<u64> = match (prev, next) {
        (None, None) => (0..count).map(step).collect(),
        (Some(prev), None) => {
            let mut result = Vec::with_capacity(count);
            for index in 0..count {
                result.push(prev.checked_add(step(index))?);
            }
            result
        }
        (None, Some(next)) => {
            let mut result = Vec::with_capacity(count);
            for index in 0..count {
                let order = u128::from(next) * u128::try_from(index + 1).ok()? / u128::try_from(count + 1).ok()?;
                if order >= u128::from(next) {
                    return None;
                }
                result.push(u64::try_from(order).ok()?);
            }
            result
        }
        (Some(prev), Some(next)) => {
            if next <= prev {
                return None;
            }
            let gap = u128::from(next - prev);
            let mut result = Vec::with_capacity(count);
            for index in 0..count {
                let order =
                    u128::from(prev) + gap * u128::try_from(index + 1).ok()? / u128::try_from(count + 1).ok()?;
                if order <= u128::from(prev) || order >= u128::from(next) {
                    return None;
                }
                result.push(u64::try_from(order).ok()?);
            }
            result
        }
    };
    if orders.windows(2).any(|pair| pair[0] >= pair[1]) {
        return None;
    }
    Some(orders)
}

/// Fisher-Yates shuffle driven by one linear generator. The
/// seed keeps shuffles of the same segment reproducible.
pub(crate) fn seeded_shuffle<T>(items: &mut [T], seed: u64) {
    let mut state = if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed };
    for index in (1..items.len()).rev() {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let other = usize::try_from(state >> 33).unwrap_or(usize::MAX) % (index + 1);
        items.swap(index, other);
    }
}

impl QueueData {
    /// The position of one entry id in queue order.
    pub fn entry_index(&self, entry_id: u64) -> Option<usize> {
        self.entries.iter().position(|entry| entry.entry_id == entry_id)
    }

    /// The next per-user entry id. Zero stays unused, even across
    /// a wrap, because reads treat it as "nothing handed out yet".
    fn take_entry_id(&mut self) -> u64 {
        let id = self.next_entry_id.max(1);
        self.next_entry_id = id.saturating_add(1);
        if self.next_entry_id == 0 {
            self.next_entry_id = 1;
        }
        id
    }

    /// Tracks one order key whose entry record appeared or
    /// changed, for the next `replace_queue`.
    fn record_dirty_order(&mut self, order: u64) {
        self.removed_orders.remove(&order);
        self.dirty_orders.insert(order);
    }

    /// Tracks one order key whose entry record vanished, for
    /// the next `replace_queue`.
    fn record_removed_order(&mut self, order: u64) {
        self.dirty_orders.remove(&order);
        self.removed_orders.insert(order);
    }

    /// Tracks an entry moving from one order key to another.
    fn record_order_change(&mut self, old: u64, new: u64) {
        if old != new {
            self.record_removed_order(old);
        }
        self.record_dirty_order(new);
    }

    /// Respacing every order key in queue order. Only an insert
    /// that finds no gap left calls this, so the batch writes
    /// every entry once and later inserts have room again.
    fn renumber(&mut self) {
        let mut changes: Vec<(u64, u64)> = Vec::with_capacity(self.entries.len());
        for (index, entry) in self.entries.iter_mut().enumerate() {
            let order = QUEUE_ORDER_STEP.saturating_mul(u64::try_from(index + 1).unwrap_or(u64::MAX));
            changes.push((entry.order, order));
            entry.order = order;
        }
        for (old, new) in changes {
            self.record_order_change(old, new);
        }
    }

    /// Inserts tracks at `at` with fresh entry ids and returns
    /// the ids in insertion order.
    pub fn insert_at(&mut self, at: usize, track_ids: &[String]) -> Vec<u64> {
        let at = at.min(self.entries.len());
        let mut created = Vec::with_capacity(track_ids.len());
        let mut fresh: Vec<QueueEntryData> = Vec::with_capacity(track_ids.len());
        for track_id in track_ids {
            let entry_id = self.take_entry_id();
            created.push(entry_id);
            fresh.push(QueueEntryData { order: 0, entry_id, track_id: track_id.clone() });
        }
        let renumber = match orders_for_insert(&self.entries, at, fresh.len()) {
            Some(orders) => {
                for (entry, order) in fresh.iter_mut().zip(orders) {
                    entry.order = order;
                    self.record_dirty_order(order);
                }
                false
            }
            None => true,
        };
        // One splice moves the tail once, where inserting each
        // fresh entry in turn would shift it per entry.
        self.entries.splice(at..at, fresh).for_each(drop);
        if renumber {
            self.renumber();
        }
        created
    }

    /// Appends one track at the end and returns its entry id.
    pub fn push_entry(&mut self, track_id: &str) -> u64 {
        self.insert_at(self.entries.len(), &[track_id.to_string()]).into_iter().next().unwrap_or(0)
    }

    /// Moves one entry right after `after`, or to the front when
    /// `after` is unset. The entry keeps its id; only its order
    /// key (or the whole queue on a renumber) changes.
    pub fn move_entry(&mut self, entry_id: u64, after: Option<u64>) -> Result<(), UserStateError> {
        let from = self.entry_index(entry_id).ok_or(UserStateError::Superseded)?;
        if after == Some(entry_id) {
            return Ok(());
        }
        if let Some(after_id) = after {
            if self.entry_index(after_id).is_none() {
                return Err(UserStateError::Superseded);
            }
        }
        let entry = self.entries.remove(from);
        let at = match after {
            None => 0,
            Some(after_id) => self.entry_index(after_id).map_or(0, |index| index + 1),
        };
        if let Some(mut orders) = orders_for_insert(&self.entries, at, 1) {
            let mut entry = entry;
            let new_order = orders.remove(0);
            self.record_order_change(entry.order, new_order);
            entry.order = new_order;
            self.entries.insert(at, entry);
        } else {
            self.entries.insert(at, entry);
            self.renumber();
        }
        Ok(())
    }

    /// Removes the named entries. Removing the current entry
    /// hands the current slot to the next surviving entry (the
    /// previous one at the end) at position zero.
    pub fn remove_entries(&mut self, entry_ids: &[u64]) -> Result<(), UserStateError> {
        let wanted: std::collections::HashSet<u64> = entry_ids.iter().copied().collect();
        let present = self.entries.iter().filter(|entry| wanted.contains(&entry.entry_id)).count();
        if present != wanted.len() {
            return Err(UserStateError::Superseded);
        }
        let removed_current = self.current_entry_id.is_some_and(|current| wanted.contains(&current));
        let mut fallback: Option<u64> = None;
        if removed_current {
            let current = self.current_entry_id.unwrap_or(0);
            let current_index = self.entry_index(current).unwrap_or(0);
            for entry in self.entries.iter().skip(current_index + 1) {
                if !wanted.contains(&entry.entry_id) {
                    fallback = Some(entry.entry_id);
                    break;
                }
            }
            if fallback.is_none() {
                for entry in self.entries[..current_index].iter().rev() {
                    if !wanted.contains(&entry.entry_id) {
                        fallback = Some(entry.entry_id);
                        break;
                    }
                }
            }
        }
        let removed_orders: Vec<u64> =
            self.entries.iter().filter(|entry| wanted.contains(&entry.entry_id)).map(|entry| entry.order).collect();
        for order in removed_orders {
            self.record_removed_order(order);
        }
        self.entries.retain(|entry| !wanted.contains(&entry.entry_id));
        if removed_current {
            self.current_entry_id = fallback;
            self.position_ms = 0;
        }
        Ok(())
    }

    /// Drops every entry after the named one and returns how
    /// many went. When the dropped tail held the current entry,
    /// the named entry becomes current at position zero.
    pub fn remove_after(&mut self, entry_id: u64) -> Result<usize, UserStateError> {
        let at = self.entry_index(entry_id).ok_or(UserStateError::Superseded)?;
        let removed_current =
            self.current_entry_id.is_some_and(|current| self.entry_index(current).is_some_and(|index| index > at));
        let removed = self.entries.len() - at - 1;
        let removed_orders: Vec<u64> = self.entries[at + 1..].iter().map(|entry| entry.order).collect();
        for order in removed_orders {
            self.record_removed_order(order);
        }
        self.entries.truncate(at + 1);
        if removed_current {
            self.current_entry_id = Some(entry_id);
            self.position_ms = 0;
        }
        Ok(removed)
    }

    /// Shuffles the entries after the named one, or every entry
    /// when no entry is named. Entries keep their ids; only
    /// their order keys change, rewritten for the shuffled
    /// segment in one batch.
    pub fn shuffle_after(&mut self, entry_id: Option<u64>, seed: u64) -> Result<(), UserStateError> {
        let start = match entry_id {
            None => 0,
            Some(id) => self.entry_index(id).ok_or(UserStateError::Superseded)? + 1,
        };
        if start >= self.entries.len() {
            return Ok(());
        }
        seeded_shuffle(&mut self.entries[start..], seed);
        self.rewrite_segment_orders(start);
        Ok(())
    }

    /// Respacing the order keys of the segment from `start` on,
    /// behind the entry before it. Falls back to a whole-queue
    /// renumber when the segment no longer fits behind the anchor.
    fn rewrite_segment_orders(&mut self, start: usize) {
        let base = if start == 0 { 0 } else { self.entries[start - 1].order };
        let mut previous = base;
        let mut fits = true;
        let mut changes: Vec<(u64, u64)> = Vec::new();
        for (index, entry) in self.entries.iter_mut().skip(start).enumerate() {
            let offset = QUEUE_ORDER_STEP
                .checked_mul(u64::try_from(index + 1).unwrap_or(u64::MAX))
                .and_then(|step| base.checked_add(step));
            match offset {
                Some(order) if order > previous => {
                    changes.push((entry.order, order));
                    entry.order = order;
                    previous = order;
                }
                _ => {
                    fits = false;
                    break;
                }
            }
        }
        for (old, new) in changes {
            self.record_order_change(old, new);
        }
        if !fits {
            self.renumber();
        }
    }

    /// Drops every entry and the current slot.
    pub fn clear_entries(&mut self) {
        let removed_orders: Vec<u64> = self.entries.iter().map(|entry| entry.order).collect();
        for order in removed_orders {
            self.record_removed_order(order);
        }
        self.entries.clear();
        self.current_entry_id = None;
        self.position_ms = 0;
    }

    /// Sets the current entry and position in one step.
    pub fn set_current_entry(&mut self, entry_id: u64, position_ms: i64) -> Result<(), UserStateError> {
        if self.entry_index(entry_id).is_none() {
            return Err(UserStateError::Superseded);
        }
        self.current_entry_id = Some(entry_id);
        self.position_ms = position_ms.max(0);
        Ok(())
    }

    /// Grows the revision past zero on every content change.
    pub fn bump_revision(&mut self) {
        let next = self.revision.wrapping_add(1);
        self.revision = if next == 0 { 1 } else { next };
    }

    /// Grows the position version past zero on every accepted
    /// position write. Content edits leave it alone and return
    /// the current value to the writer.
    pub fn bump_position_version(&mut self) {
        let next = self.position_version.wrapping_add(1);
        self.position_version = if next == 0 { 1 } else { next };
    }
}
