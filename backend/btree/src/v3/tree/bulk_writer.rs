use super::{
    invalid_input, recover_pending_under_existing_lock, sync_parent_directory, with_exclusive_sidecar, BPlusTree,
    BPlusTreeMetadata, NoLeafIndex,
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
        let Self { filepath, spool, mut entries, mut scratch, .. } = self;
        let spool = spool.into_inner().map_err(io::IntoInnerError::into_error)?;
        // The sort is stable, so equal keys keep their insertion order.
        entries.sort_by(|left, right| left.key.cmp(&right.key));
        entries.dedup_by(|next, kept| {
            let same = next.key == kept.key;
            if same {
                std::mem::swap(next, kept);
            }
            same
        });
        with_exclusive_sidecar(&filepath, || {
            recover_pending_under_existing_lock(&filepath)?;
            let values = entries.into_iter().map(|entry| {
                scratch.resize(usize::try_from(entry.length).map_err(io::Error::other)?, 0);
                read_exact_at_offset(&spool, &mut scratch, entry.offset)?;
                Ok((entry.key, binary_deserialize::<V>(&scratch)?))
            });
            let (stored, _) = BPlusTree::<K, V>::store_stream_exclusive_with_directory_sync(
                &filepath,
                metadata,
                values,
                &mut NoLeafIndex,
                sync_parent_directory,
                &mut false,
            )?;
            Ok(stored.verification.live_entries)
        })
    }
}
