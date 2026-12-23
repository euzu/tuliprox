//! When the items of a published list last changed, so that a client can ask for the changes since its last download.
//!
//! One small file per list. It is compared with the playlist when somebody asks, not updated by the writers: an
//! update, the metadata resolver and the info handlers all write items, and a comparison cannot miss one of them.

use std::{
    cmp::Ordering,
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

const MAGIC: [u8; 4] = *b"TPLS";
const VERSION: u32 = 1;
const HEADER_LEN: usize = 196;
const ROW_LEN: usize = 29;
/// Removed items are remembered this long. A client that was away longer loads the full list.
const REMOVAL_MEMORY_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const REVISION_LEN: usize = 24;
/// Number of revisions that are remembered as given out.
const MAX_REVISIONS: usize = 4096;

pub(crate) type Digest = [u8; 16];
/// Database id and generation. Every commit to the playlist database changes it.
pub(crate) type DatabaseIdentity = ([u8; 16], u64);

pub(crate) fn digest(hasher: &blake3::Hasher) -> Digest {
    let mut digest = Digest::default();
    hasher.finalize_xof().fill(&mut digest);
    digest
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    id: u32,
    digest: Digest,
    updated_at: u64,
    is_removed: bool,
}

/// One state that was given out to clients.
///
/// The time alone is not enough: after a backup came back, the same time can be reached again with another content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Revision {
    /// Time of the change in milliseconds. It always rises, also when the clock is set back.
    pub time: u64,
    pub id: [u8; 16],
}

impl Revision {
    fn new(time: u64) -> Self { Self { time, id: *uuid::Uuid::new_v4().as_bytes() } }

    fn write(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.time.to_le_bytes());
        bytes.extend_from_slice(&self.id);
    }

    fn read(bytes: &mut &[u8]) -> io::Result<Self> {
        Ok(Self { time: u64::from_le_bytes(take(bytes)?), id: take(bytes)? })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Header {
    /// Key of the tags. A new state gets a new one, which makes all tags given out before unknown.
    pub key: [u8; 32],
    /// The last change.
    pub revision: Revision,
    /// Changes before this time are incomplete, because older removals were dropped.
    usable_from: u64,
    order_updated_at: u64,
    order: Digest,
    pub database: DatabaseIdentity,
    rows: u64,
    revisions: u64,
    body_checksum: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListState {
    pub header: Header,
    rows: Vec<Row>,
    /// Every revision this state had, oldest first. After a backup came back, clients hold some it never had.
    revisions: Vec<Revision>,
}

/// What happened to a list since the time in a tag.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Changes {
    pub changed: Vec<u32>,
    pub removed: Vec<u32>,
    /// An item moved, got another number, was added or removed.
    pub has_new_order: bool,
}

/// The list as it is published now.
#[derive(Debug, Default)]
pub(crate) struct Published {
    pub items: Vec<(u32, Digest)>,
    pub order: Digest,
    pub database: DatabaseIdentity,
}

fn new_key() -> [u8; 32] {
    let mut key = [0; 32];
    key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key
}

fn invalid(message: &str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, message) }

fn take<const N: usize>(bytes: &mut &[u8]) -> io::Result<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk::<N>().ok_or_else(|| invalid("list state ends early"))?;
    *bytes = rest;
    Ok(*head)
}

impl Header {
    fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(HEADER_LEN);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&self.key);
        self.revision.write(&mut bytes);
        bytes.extend_from_slice(&self.usable_from.to_le_bytes());
        bytes.extend_from_slice(&self.order_updated_at.to_le_bytes());
        bytes.extend_from_slice(&self.order);
        bytes.extend_from_slice(&self.database.0);
        bytes.extend_from_slice(&self.database.1.to_le_bytes());
        bytes.extend_from_slice(&self.rows.to_le_bytes());
        bytes.extend_from_slice(&self.revisions.to_le_bytes());
        bytes.extend_from_slice(&self.body_checksum);
        let checksum = blake3::hash(&bytes);
        bytes.extend_from_slice(&checksum.as_bytes()[..28]);
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let mut rest = bytes;
        if take::<4>(&mut rest)? != MAGIC || u32::from_le_bytes(take(&mut rest)?) != VERSION {
            return Err(invalid("not a list state of this version"));
        }
        let header = Self {
            key: take(&mut rest)?,
            revision: Revision::read(&mut rest)?,
            usable_from: u64::from_le_bytes(take(&mut rest)?),
            order_updated_at: u64::from_le_bytes(take(&mut rest)?),
            order: take(&mut rest)?,
            database: (take(&mut rest)?, u64::from_le_bytes(take(&mut rest)?)),
            rows: u64::from_le_bytes(take(&mut rest)?),
            revisions: u64::from_le_bytes(take(&mut rest)?),
            body_checksum: take(&mut rest)?,
        };
        let covered = bytes.len() - rest.len();
        if take::<28>(&mut rest)? != blake3::hash(&bytes[..covered]).as_bytes()[..28] {
            return Err(invalid("list state header is damaged"));
        }
        Ok(header)
    }

    /// Reads only the header, enough to see that nothing changed.
    pub fn load(path: &Path) -> io::Result<Self> {
        let mut bytes = [0; HEADER_LEN];
        File::open(path)?.read_exact(&mut bytes)?;
        Self::from_bytes(&bytes)
    }
}

impl ListState {
    pub fn load(path: &Path) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let (header, body) = bytes.split_at_checked(HEADER_LEN).ok_or_else(|| invalid("list state ends early"))?;
        let header = Header::from_bytes(header)?;
        let rows_len = header.rows.saturating_mul(ROW_LEN as u64);
        if body.len() as u64 != rows_len.saturating_add(header.revisions.saturating_mul(REVISION_LEN as u64))
            || *blake3::hash(body).as_bytes() != header.body_checksum
        {
            return Err(invalid("list state rows are damaged"));
        }
        let rows_len = usize::try_from(rows_len).map_err(|_| invalid("list state is too big"))?;
        let (rows, revisions) = body.split_at(rows_len);
        let revisions = revisions
            .as_chunks::<REVISION_LEN>()
            .0
            .iter()
            .map(|revision| Revision::read(&mut revision.as_slice()))
            .collect::<io::Result<_>>()?;
        let rows = rows
            .as_chunks::<ROW_LEN>()
            .0
            .iter()
            .map(|row| {
                let mut row = row.as_slice();
                Ok(Row {
                    id: u32::from_le_bytes(take(&mut row)?),
                    digest: take(&mut row)?,
                    updated_at: u64::from_le_bytes(take(&mut row)?),
                    is_removed: take::<1>(&mut row)? != [0],
                })
            })
            .collect::<io::Result<_>>()?;
        Ok(Self { header, rows, revisions })
    }

    /// Replaces the file as a whole. The key in it protects the password in the tags, so only the owner reads it.
    pub fn store(&mut self, path: &Path) -> io::Result<()> {
        let mut body = Vec::with_capacity(self.rows.len() * ROW_LEN + self.revisions.len() * REVISION_LEN);
        for row in &self.rows {
            body.extend_from_slice(&row.id.to_le_bytes());
            body.extend_from_slice(&row.digest);
            body.extend_from_slice(&row.updated_at.to_le_bytes());
            body.push(u8::from(row.is_removed));
        }
        for revision in &self.revisions {
            revision.write(&mut body);
        }
        self.header.rows = self.rows.len() as u64;
        self.header.revisions = self.revisions.len() as u64;
        self.header.body_checksum = *blake3::hash(&body).as_bytes();
        let directory = path.parent().ok_or_else(|| invalid("list state has no directory"))?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&self.header.to_bytes())?;
        file.write_all(&body)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        crate::bplustree::sync_parent_directory(path)
    }

    /// The state after a comparison with the published list. Every difference gets the time of this run.
    pub fn advance(previous: Option<Self>, published: Published, now_ms: u64) -> Self {
        let Published { mut items, order, database } = published;
        items.sort_unstable_by_key(|(id, _)| *id);
        let Some(previous) = previous else {
            let revision = Revision::new(now_ms);
            let rows = items
                .into_iter()
                .map(|(id, digest)| Row { id, digest, updated_at: now_ms, is_removed: false })
                .collect();
            let header = Header {
                key: new_key(),
                revision,
                usable_from: now_ms,
                order_updated_at: now_ms,
                order,
                database,
                rows: 0,
                revisions: 0,
                body_checksum: [0; 32],
            };
            return Self { header, rows, revisions: vec![revision] };
        };

        let Self { mut header, rows: old, mut revisions } = previous;
        let time = now_ms.max(header.revision.time.saturating_add(1));
        let mut has_changed = false;
        let mut rows = Vec::with_capacity(items.len().max(old.len()));
        let mut old = old.into_iter().peekable();
        let mut items = items.into_iter().peekable();
        loop {
            let side = match (old.peek(), items.peek()) {
                (Some(row), Some((id, _))) => row.id.cmp(id),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => break,
            };
            let row = if side == Ordering::Greater { None } else { old.next() };
            let item = if side == Ordering::Less { None } else { items.next() };
            let next = match (row, item) {
                (Some(row), Some((_, digest))) if !row.is_removed && row.digest == digest => row,
                (_, Some((id, digest))) => Row { id, digest, updated_at: time, is_removed: false },
                (Some(row), None) if row.is_removed => row,
                (Some(row), None) => Row { updated_at: time, is_removed: true, ..row },
                (None, None) => break,
            };
            has_changed |= next.updated_at == time;
            rows.push(next);
        }
        if header.order != order {
            header.order = order;
            header.order_updated_at = time;
            has_changed = true;
        }
        if has_changed {
            header.revision = Revision::new(time);
            revisions.push(header.revision);
            revisions.drain(..revisions.len().saturating_sub(MAX_REVISIONS));
        }
        header.database = database;
        let mut state = Self { header, rows, revisions };
        state.forget_old_removals(now_ms);
        state
    }

    /// Drops removals that are too old, and the oldest ones when they outnumber the items.
    fn forget_old_removals(&mut self, now_ms: u64) {
        let mut removals: Vec<u64> = self.rows.iter().filter(|row| row.is_removed).map(|row| row.updated_at).collect();
        removals.sort_unstable();
        let items = self.rows.len() - removals.len();
        let oldest = now_ms.saturating_sub(REMOVAL_MEMORY_MS);
        let expired = removals.partition_point(|time| *time < oldest).max(removals.len().saturating_sub(items));
        let Some(last) = expired.checked_sub(1).and_then(|index| removals.get(index)).copied() else { return };
        // All removals of one run go together, a client either sees the whole run or none of it.
        self.rows.retain(|row| !row.is_removed || row.updated_at > last);
        self.header.usable_from = self.header.usable_from.max(last);
    }

    pub fn len(&self) -> usize { self.rows.iter().filter(|row| !row.is_removed).count() }

    /// The revision of this time, when the state had one.
    pub fn revision_at(&self, time: u64) -> Option<Revision> {
        let position = self.revisions.binary_search_by_key(&time, |revision| revision.time).ok()?;
        self.revisions.get(position).copied()
    }

    /// Everything after `time`, or `None` when the state does not reach back that far or never had this time.
    pub fn changes_since(&self, time: u64) -> Option<Changes> {
        if time < self.header.usable_from || self.revision_at(time).is_none() {
            return None;
        }
        let ids = |is_removed: bool| {
            self.rows
                .iter()
                .filter(|row| row.updated_at > time && row.is_removed == is_removed)
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };
        Some(Changes { changed: ids(false), removed: ids(true), has_new_order: self.header.order_updated_at > time })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn published(items: &[(u32, u8)]) -> Published {
        let mut order = blake3::Hasher::new();
        for (id, _) in items {
            order.update(&id.to_le_bytes());
        }
        Published {
            items: items.iter().map(|(id, value)| (*id, [*value; 16])).collect(),
            order: digest(&order),
            database: ([7; 16], items.len() as u64),
        }
    }

    fn first(items: &[(u32, u8)]) -> ListState { ListState::advance(None, published(items), 1_000) }

    #[test]
    fn added_changed_removed_and_moved_items_are_told_apart() {
        let state = first(&[(1, 1), (2, 1), (3, 1)]);
        let state = ListState::advance(Some(state), published(&[(3, 1), (2, 9), (4, 1)]), 2_000);
        assert_eq!(
            state.changes_since(1_000),
            Some(Changes { changed: vec![2, 4], removed: vec![1], has_new_order: true })
        );
        assert_eq!(
            state.changes_since(2_000),
            Some(Changes { changed: vec![], removed: vec![], has_new_order: false })
        );

        let moved = ListState::advance(Some(state), published(&[(4, 1), (3, 1), (2, 9)]), 3_000);
        assert_eq!(moved.changes_since(2_000), Some(Changes { changed: vec![], removed: vec![], has_new_order: true }));
    }

    #[test]
    fn an_unchanged_list_keeps_its_time() {
        let state = first(&[(1, 1)]);
        let mut same = published(&[(1, 1)]);
        same.database.1 = 99;
        let next = ListState::advance(Some(state.clone()), same, 5_000);
        assert_eq!((next.header.revision.time, next.header.key), (1_000, state.header.key));
        assert_eq!(next.header.database.1, 99);
    }

    #[test]
    fn a_returned_item_is_changed_and_no_longer_removed() {
        let state = first(&[(1, 1), (2, 1)]);
        let state = ListState::advance(Some(state), published(&[(1, 1)]), 2_000);
        let state = ListState::advance(Some(state), published(&[(1, 1), (2, 1)]), 3_000);
        let changes = state.changes_since(1_000).expect("known time");
        assert_eq!((changes.changed, changes.removed), (vec![2], vec![]));
    }

    #[test]
    fn a_clock_set_back_does_not_hide_a_change() {
        let state = first(&[(1, 1)]);
        let state = ListState::advance(Some(state), published(&[(1, 2)]), 10);
        assert_eq!(state.header.revision.time, 1_001);
        assert_eq!(state.changes_since(1_000).expect("known time").changed, vec![1]);
    }

    #[test]
    fn a_restored_backup_never_repeats_a_revision() {
        let backup = first(&[(1, 1), (2, 1)]);
        let lost = ListState::advance(Some(backup.clone()), published(&[(1, 2), (2, 1)]), 1_000);
        let restored = ListState::advance(Some(backup.clone()), published(&[(1, 1), (2, 2)]), 1_000);
        assert_eq!((lost.header.revision.time, restored.header.revision.time), (1_001, 1_001));
        assert_ne!(lost.header.revision.id, restored.header.revision.id);
        assert_eq!(restored.revision_at(1_000), Some(backup.header.revision));
    }

    #[test]
    fn old_removals_are_forgotten_and_older_times_refused() {
        let state = first(&[(1, 1), (2, 1), (3, 1)]);
        let state = ListState::advance(Some(state), published(&[(1, 1), (2, 1)]), 2_000);
        let state = ListState::advance(Some(state), published(&[(1, 1), (2, 1)]), 2_000 + REMOVAL_MEMORY_MS);
        assert_eq!(state.changes_since(1_000).expect("still remembered").removed, vec![3]);
        let state = ListState::advance(Some(state), published(&[(1, 1), (2, 1)]), 2_001 + REMOVAL_MEMORY_MS);
        assert_eq!(state.changes_since(1_999), None);
        assert_eq!(state.changes_since(2_000).expect("saw the removal").removed, Vec::<u32>::new());
    }

    #[test]
    fn removals_never_outnumber_the_items() {
        let items: Vec<(u32, u8)> = (1..=10).map(|id| (id, 1)).collect();
        let state = ListState::advance(Some(first(&items)), published(&items[..8]), 2_000);
        let state = ListState::advance(Some(state), published(&items[..4]), 3_000);
        assert_eq!(state.rows.iter().filter(|row| row.is_removed).count(), 4);
        assert_eq!(state.changes_since(1_999), None);
        assert_eq!(state.changes_since(2_000).expect("known time").removed, vec![5, 6, 7, 8]);
    }

    #[test]
    fn times_the_state_never_had_are_unknown() {
        let backup = first(&[(1, 1)]);
        let lost = ListState::advance(Some(backup.clone()), published(&[(1, 1), (2, 1)]), 2_000);
        assert!(lost.changes_since(2_000).is_some());
        assert_eq!(backup.changes_since(2_000), None, "the future of a restored backup");
        let restored = ListState::advance(Some(backup), published(&[(1, 2)]), 3_000);
        assert_eq!(restored.changes_since(2_000), None, "a time between two known ones");
        assert_eq!(restored.changes_since(1_000).expect("known time").changed, vec![1]);
    }

    #[test]
    fn only_the_newest_times_are_remembered() {
        let mut state = first(&[(1, 0)]);
        for run in 1..=MAX_REVISIONS as u64 {
            state = ListState::advance(Some(state), published(&[(1, u8::from(run % 2 == 1))]), 1_000 + run);
        }
        assert_eq!(state.revisions.len(), MAX_REVISIONS);
        assert_eq!(state.changes_since(1_000), None);
        assert!(state.changes_since(1_001).is_some());
    }

    #[test]
    fn the_file_keeps_everything_and_refuses_damage() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("video.state");
        let mut state = ListState::advance(Some(first(&[(1, 1), (2, 1)])), published(&[(2, 1), (3, 4)]), 2_000);
        state.store(&path)?;
        assert_eq!(ListState::load(&path)?, state);
        assert_eq!(Header::load(&path)?, state.header);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        }

        let intact = std::fs::read(&path)?;
        assert_eq!(intact.len(), HEADER_LEN + 3 * ROW_LEN + 2 * REVISION_LEN);
        for position in 0..intact.len() {
            let mut damaged = intact.clone();
            damaged[position] ^= 1;
            std::fs::write(&path, &damaged)?;
            assert!(ListState::load(&path).is_err(), "byte {position}");
        }
        std::fs::write(&path, &intact[..intact.len() - 1])?;
        assert!(ListState::load(&path).is_err());
        Ok(())
    }

    /// A client that applies every delta ends with the published list, whatever happened in between.
    #[test]
    fn deltas_lead_to_the_same_list() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |limit: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % limit
        };
        for _ in 0..200 {
            let mut list: BTreeMap<u32, u8> = (1..=20).map(|id| (id, 0)).collect();
            let entries = |list: &BTreeMap<u32, u8>| list.iter().map(|(id, value)| (*id, *value)).collect::<Vec<_>>();
            let mut state = first(&entries(&list));
            let (mut client, mut time) = (list.clone(), state.header.revision.time);
            for run in 0..12 {
                for _ in 0..random(6) {
                    let id = u32::try_from(random(30)).expect("small") + 1;
                    if random(3) == 0 {
                        list.remove(&id);
                    } else {
                        list.insert(id, u8::try_from(random(4)).expect("small"));
                    }
                }
                state = ListState::advance(Some(state), published(&entries(&list)), 1_000 + random(5) * run);
                if random(3) == 0 {
                    continue;
                }
                if let Some(changes) = state.changes_since(time) {
                    for id in changes.changed {
                        client.insert(id, list[&id]);
                    }
                    for id in changes.removed {
                        client.remove(&id);
                    }
                } else {
                    client.clone_from(&list);
                }
                time = state.header.revision.time;
                assert_eq!(client, list);
            }
        }
    }
}
