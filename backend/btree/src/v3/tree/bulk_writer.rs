use super::{
    invalid_input, recover_pending_under_existing_lock, sync_parent_directory, with_exclusive_sidecar, BPlusTree,
    BPlusTreeMetadata, LeafIndexCollector, NoLeafIndex, SortedLeafIndexCollector, StoredDatabase, VerifiedIdentity,
};
use crate::{
    codec::{binary_deserialize, binary_serialize_into},
    common::read_exact_at_offset,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
};

struct SpooledValue<K> {
    key: K,
    offset: u64,
    length: u32,
}

/// Builds a database from entries that arrive in any order.
///
/// Values go to an unnamed spool file right away; only the keys stay in memory. `finish` writes the
/// tree once in key order and syncs once, so no write-ahead log and no compaction are needed.
pub struct BPlusTreeBulkWriter<K, V> {
    filepath: PathBuf,
    spool: BufWriter<File>,
    offset: u64,
    entries: Vec<SpooledValue<K>>,
    scratch: Vec<u8>,
    _value: PhantomData<fn(V)>,
}

impl<K, V> BPlusTreeBulkWriter<K, V>
where
    K: Ord + Serialize + for<'de> Deserialize<'de> + Clone,
    V: Serialize + for<'de> Deserialize<'de>,
{
    pub fn try_new(filepath: &Path) -> io::Result<Self> {
        let directory = filepath
            .parent()
            .map(|parent| if parent.as_os_str().is_empty() { Path::new(".") } else { parent })
            .ok_or_else(|| invalid_input("database path has no parent directory"))?;
        Ok(Self {
            filepath: filepath.to_path_buf(),
            spool: BufWriter::with_capacity(256 * 1024, tempfile::tempfile_in(directory)?),
            offset: 0,
            entries: Vec::new(),
            scratch: Vec::new(),
            _value: PhantomData,
        })
    }

    /// Adds an entry. The last value pushed for a key wins.
    pub fn push(&mut self, key: K, value: &V) -> io::Result<()> {
        self.scratch.clear();
        binary_serialize_into(&mut self.scratch, value)?;
        let length = u32::try_from(self.scratch.len()).map_err(|_| invalid_input("serialized value exceeds u32"))?;
        self.entries.try_reserve(1).map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
        self.spool.write_all(&self.scratch)?;
        self.entries.push(SpooledValue { key, offset: self.offset, length });
        self.offset =
            self.offset.checked_add(u64::from(length)).ok_or_else(|| invalid_input("spool file exceeds u64"))?;
        Ok(())
    }

    /// Publishes the database and returns the number of distinct keys.
    pub fn finish(self, metadata: BPlusTreeMetadata) -> io::Result<u64> {
        let (_, result) = self.finish_stream(metadata, &mut NoLeafIndex);
        result.map(|(stored, _)| stored.verification.live_entries)
    }

    /// Publishes the database and reports the root page id next to
    /// whether the database was renamed into place before any error.
    pub fn finish_published(self, metadata: BPlusTreeMetadata) -> (bool, io::Result<u64>) {
        let (published, result) = self.finish_stream(metadata, &mut NoLeafIndex);
        (published, result.map(|(stored, _)| stored.root_page_id))
    }

    /// Publishes the database and its sorted index, in the same order
    /// as `BPlusTree::store_sorted_with_index_published`: the database
    /// rename lands first, then the index publish. The boolean reports
    /// whether the database was renamed into place before any error.
    pub fn finish_with_index<SortKey, F>(
        self,
        metadata: BPlusTreeMetadata,
        sort_key_extractor: F,
    ) -> (bool, io::Result<u64>)
    where
        SortKey: Ord + Serialize,
        F: Fn(&V) -> SortKey,
    {
        let filepath = self.filepath.clone();
        let capacity_hint = self.entries.len();
        let mut collector = SortedLeafIndexCollector::new(sort_key_extractor, capacity_hint);
        let (published, result) = self.finish_stream(metadata, &mut collector);
        let (stored, identity) = match result {
            Ok(stored) => stored,
            Err(error) => return (published, Err(error)),
        };
        let mut entries = collector.into_entries();
        match BPlusTree::<K, V>::publish_sorted_index_entries(
            &filepath,
            identity.database_id,
            identity.generation,
            stored.verification.live_entries,
            &mut entries,
        ) {
            Ok(()) => (published, Ok(stored.root_page_id)),
            Err(error) => (published, Err(error)),
        }
    }

    fn finish_stream<C>(
        self,
        metadata: BPlusTreeMetadata,
        collector: &mut C,
    ) -> (bool, io::Result<(StoredDatabase, VerifiedIdentity)>)
    where
        C: LeafIndexCollector<K, V>,
    {
        let Self { filepath, spool, mut entries, mut scratch, .. } = self;
        let spool = match spool.into_inner() {
            Ok(spool) => spool,
            Err(error) => return (false, Err(error.into_error())),
        };
        // The sort is stable, so equal keys keep their insertion order.
        entries.sort_by(|left, right| left.key.cmp(&right.key));
        entries.dedup_by(|next, kept| {
            let same = next.key == kept.key;
            if same {
                std::mem::swap(next, kept);
            }
            same
        });
        match with_exclusive_sidecar(&filepath, || {
            recover_pending_under_existing_lock(&filepath)?;
            let values = entries.into_iter().map(|entry| {
                scratch.resize(usize::try_from(entry.length).map_err(io::Error::other)?, 0);
                read_exact_at_offset(&spool, &mut scratch, entry.offset)?;
                Ok((entry.key, binary_deserialize::<V>(&scratch)?))
            });
            let mut published = false;
            let stored = BPlusTree::<K, V>::store_stream_exclusive_with_directory_sync(
                &filepath,
                metadata,
                values,
                collector,
                sync_parent_directory,
                &mut published,
            );
            match stored {
                Ok(stored) => Ok((published, Ok(stored))),
                Err(error) => Ok((published, Err(error))),
            }
        }) {
            Ok(outcome) => outcome,
            Err(error) => (false, Err(error)),
        }
    }
}
