//! The rarely needed tags of the index tracks.
//!
//! A build collects them in memory. [`TrackTagStore::page_out`] then moves
//! them into a B+Tree file, so a published index reads them from disk per
//! track. The file belongs to one index snapshot, is derived data only, and
//! goes away with the last user of that snapshot.

use super::MusicTrackTags;
use log::error;
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};
use tuliprox_btree::{sidecar_lock_path, BPlusTree, BPlusTreeMetadata, BPlusTreeQuery};

const FILE_PREFIX: &str = "track_tags-";

/// Keyed by the position of the track in the index.
#[derive(Debug)]
pub(super) enum TrackTagStore {
    Memory(BTreeMap<u32, MusicTrackTags>),
    File(Box<TrackTagFile>),
}

impl Default for TrackTagStore {
    fn default() -> Self { Self::Memory(BTreeMap::new()) }
}

impl PartialEq for TrackTagStore {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Memory(left), Self::Memory(right)) => left == right,
            (Self::File(left), Self::File(right)) => left.path == right.path,
            _ => false,
        }
    }
}

pub(super) struct TrackTagFile {
    path: PathBuf,
    query: Option<Mutex<BPlusTreeQuery<u32, MusicTrackTags>>>,
}

impl std::fmt::Debug for TrackTagFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackTagFile").field("path", &self.path).finish_non_exhaustive()
    }
}

impl Drop for TrackTagFile {
    fn drop(&mut self) {
        // Windows removes no open file.
        self.query = None;
        for path in [&self.path, &sidecar_lock_path(&self.path)] {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl TrackTagStore {
    /// The tags of the track at `position`. A track without a record has none; a read error is logged and reads
    /// the same way, because the tags only decorate an answer.
    pub(super) fn get(&self, position: u32) -> MusicTrackTags {
        match self {
            Self::Memory(tags) => tags.get(&position).cloned().unwrap_or_default(),
            Self::File(file) => {
                let Some(query) = &file.query else { return MusicTrackTags::default() };
                match query.lock().unwrap_or_else(PoisonError::into_inner).query(&position) {
                    Ok(tags) => tags.unwrap_or_default(),
                    Err(err) => {
                        error!("Failed to read music track tags from {}: {err}", file.path.display());
                        MusicTrackTags::default()
                    }
                }
            }
        }
    }

    /// Writes the tags to a new file in `dir` and returns the store that reads from it. Files that a crash left
    /// behind are removed first. None when there is nothing to move.
    pub(super) fn page_out(&self, dir: &Path) -> io::Result<Option<Self>> {
        let Self::Memory(tags) = self else { return Ok(None) };
        std::fs::create_dir_all(dir)?;
        sweep(dir)?;
        if tags.is_empty() {
            return Ok(None);
        }
        let path = dir.join(format!("{FILE_PREFIX}{}.db", uuid::Uuid::new_v4()));
        // Owns the path from here on, so a failed write leaves no file.
        let mut file = TrackTagFile { path, query: None };
        BPlusTree::store_sorted(
            &file.path,
            BPlusTreeMetadata::Empty,
            tags.iter().map(|(position, tags)| (*position, tags.clone())),
        )?;
        file.query = Some(Mutex::new(BPlusTreeQuery::try_new(&file.path)?));
        Ok(Some(Self::File(Box::new(file))))
    }
}

/// Removes every tag file in `dir`. An open file of an older snapshot stays readable for its users on Unix and
/// refuses the removal on Windows.
fn sweep(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().contains(FILE_PREFIX) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        super::{MusicReplayGain, MusicTrackTags},
        TrackTagStore,
    };
    use std::{collections::BTreeMap, sync::Arc};

    fn store() -> TrackTagStore {
        let tags = MusicTrackTags {
            title_sort: Some(Arc::from("Song, The")),
            isrc: vec![Arc::from("USRC1234567")],
            bpm: Some(128),
            mb_track_id: Some(Arc::from("track-id")),
            mb_recording_id: Some(Arc::from("recording-id")),
            replay_gain: Some(MusicReplayGain { track_gain: Some(-6.5), ..MusicReplayGain::default() }),
            comment: Some(Arc::from("live")),
            lyrics_entry: Some(Arc::from("entry-id")),
            lyrics_path: Some(Arc::from("/music/song.lrc")),
        };
        TrackTagStore::Memory(BTreeMap::from([(7, tags)]))
    }

    fn file_count(dir: &std::path::Path) -> usize { std::fs::read_dir(dir).unwrap().count() }

    #[test]
    fn paged_out_tags_read_the_same_and_go_away_with_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let memory = store();
        let paged = memory.page_out(dir.path()).unwrap().expect("tags to move");
        assert!(matches!(paged, TrackTagStore::File(_)));
        assert_eq!(paged.get(7), memory.get(7));
        assert_eq!(paged.get(7).bpm, Some(128));
        assert_eq!(paged.get(8), MusicTrackTags::default());
        drop(paged);
        assert_eq!(file_count(dir.path()), 0);
    }

    #[cfg(unix)]
    #[test]
    fn older_snapshot_reads_on_after_a_newer_one_replaced_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let older = store().page_out(dir.path()).unwrap().expect("tags to move");
        let newer = store().page_out(dir.path()).unwrap().expect("tags to move");
        assert_eq!(older.get(7).bpm, Some(128));
        drop(older);
        assert_eq!(newer.get(7).bpm, Some(128));
    }

    #[test]
    fn page_out_removes_leftovers_and_writes_nothing_without_tags() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("track_tags-old.db"), b"x").unwrap();
        assert!(TrackTagStore::default().page_out(dir.path()).unwrap().is_none());
        assert_eq!(file_count(dir.path()), 0);
    }
}
