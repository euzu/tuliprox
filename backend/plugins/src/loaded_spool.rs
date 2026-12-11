//! The items of one input load, written to a temporary file for the
//! background `playlist.loaded` plugins.
//!
//! The update streams the input's items into one spool file and goes on; the
//! plugins read it later in batches. Nothing of the load stays in memory, and
//! the stored input playlist is not held open, so the next update of the input
//! never waits for a slow plugin. Each record carries a bit per plugin whose
//! scope matched the item, so one file serves every background plugin of the
//! input. The file is removed when the last reader drops it.

use crate::convert::ItemFields;
use shared::model::{PlaylistItem, PluginScope};
use std::{
    borrow::Cow,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

/// Background plugins one spool can serve: one bit each in the record mask.
pub(crate) const MAX_SPOOL_PLUGINS: usize = 64;

static NEXT_SPOOL: AtomicU64 = AtomicU64::new(1);
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
const STALE_SPOOL_AGE: std::time::Duration = std::time::Duration::from_hours(24);

/// One written load. Removes its file on drop.
#[derive(Debug)]
pub(crate) struct LoadedSpool {
    path: PathBuf,
    /// Matched items per plugin slot.
    counts: Vec<usize>,
}

/// One spooled item, owned: the fields its plugin receives.
pub(crate) type SpoolItem = ItemFields<String>;

/// What one record holds: the slots that matched the item, then the item.
#[derive(serde::Serialize)]
struct RecordRef<'a> {
    mask: u64,
    item: ItemFields<&'a str>,
}

#[derive(serde::Deserialize)]
struct Record {
    mask: u64,
    item: SpoolItem,
}

impl LoadedSpool {
    /// Writes every item of `items` that at least one of `scopes` matches to a
    /// new file in `dir`. Slot `n` of the spool is `scopes[n]`; scopes past
    /// [`MAX_SPOOL_PLUGINS`] are ignored.
    pub(crate) fn write(
        dir: &Path,
        scopes: &[Arc<PluginScope>],
        items: &mut dyn Iterator<Item = Cow<'_, PlaylistItem>>,
    ) -> io::Result<Self> {
        let scopes = &scopes[..scopes.len().min(MAX_SPOOL_PLUGINS)];
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}.spool", NEXT_SPOOL.fetch_add(1, Ordering::Relaxed)));
        // Owned before the first write, so a failed write still removes the file.
        let mut spool = Self { path, counts: vec![0; scopes.len()] };
        let mut writer = BufWriter::with_capacity(256 * 1024, File::create(&spool.path)?);
        for item in items {
            let mut mask = 0_u64;
            for (slot, scope) in scopes.iter().enumerate() {
                if scope.matches(&item) {
                    mask |= 1 << slot;
                    spool.counts[slot] += 1;
                }
            }
            if mask != 0 {
                rmp_serde::encode::write(&mut writer, &RecordRef { mask, item: ItemFields::from(&*item) })
                    .map_err(io::Error::other)?;
            }
        }
        writer.flush()?;
        Ok(spool)
    }

    /// Items the plugin in `slot` matched.
    pub(crate) fn count(&self, slot: usize) -> usize { self.counts.get(slot).copied().unwrap_or(0) }
}

impl Drop for LoadedSpool {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.path) {
            if err.kind() != io::ErrorKind::NotFound {
                log::warn!("could not remove plugin spool {}: {err}", self.path.display());
            }
        }
    }
}

/// One plugin's share of a spool: the items its slot matched.
#[derive(Debug, Clone)]
pub(crate) struct SpoolView {
    spool: Arc<LoadedSpool>,
    slot: usize,
}

impl SpoolView {
    pub(crate) const fn new(spool: Arc<LoadedSpool>, slot: usize) -> Self { Self { spool, slot } }

    /// Items this view yields.
    pub(crate) fn count(&self) -> usize { self.spool.count(self.slot) }

    /// A reader over this view's items, in load order.
    pub(crate) fn open(&self) -> io::Result<SpoolReader> {
        let file = File::open(&self.spool.path)?;
        Ok(SpoolReader {
            reader: BufReader::with_capacity(256 * 1024, file),
            bit: 1 << self.slot,
            remaining: self.count(),
            _spool: Arc::clone(&self.spool),
        })
    }
}

/// Reads one view of a spool batch by batch. Keeps the spool alive.
pub(crate) struct SpoolReader {
    reader: BufReader<File>,
    bit: u64,
    remaining: usize,
    _spool: Arc<LoadedSpool>,
}

impl SpoolReader {
    /// Up to `size` more items of the view; an empty batch at the end.
    pub(crate) fn next_batch(&mut self, size: usize) -> io::Result<Vec<SpoolItem>> {
        let mut batch = Vec::with_capacity(size.min(self.remaining));
        while batch.len() < size && self.remaining > 0 {
            let record: Record = rmp_serde::from_read(&mut self.reader).map_err(io::Error::other)?;
            if record.mask & self.bit != 0 {
                batch.push(record.item);
                self.remaining -= 1;
            }
        }
        Ok(batch)
    }
}

/// Builds a private spool directory for one [`crate::PluginSystem`] instance.
pub(crate) fn instance_spool_dir(root: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let seq = NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed);
    root.join(format!("pid-{}-{stamp}-{seq}", std::process::id()))
}

fn parse_spool_pid(name: &str) -> Option<u32> { name.strip_prefix("pid-")?.split('-').next()?.parse::<u32>().ok() }

#[cfg(unix)]
fn process_is_gone(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // `kill(pid, 0)` returns ESRCH only when no process with `pid` exists.
    unsafe { libc::kill(pid, 0) == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
}

#[cfg(not(unix))]
fn process_is_gone(_pid: u32) -> bool { false }

fn is_older_than(path: &Path, age: std::time::Duration) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .and_then(|modified| modified.elapsed().map_err(io::Error::other))
        .is_ok_and(|elapsed| elapsed >= age)
}

fn is_stale_spool_dir(dir: &Path) -> bool {
    if let Some(pid) = dir.file_name().and_then(|name| name.to_str()).and_then(parse_spool_pid) {
        if pid != std::process::id() && process_is_gone(pid) {
            return true;
        }
    }
    if !is_older_than(dir, STALE_SPOOL_AGE) {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if !is_older_than(&entry.path(), STALE_SPOOL_AGE) {
            return false;
        }
    }
    true
}

/// Creates this instance's private spool directory and prunes clearly stale siblings.
pub(crate) fn prepare_spool_dir(root: &Path, instance_dir: &Path) {
    if let Err(err) = fs::create_dir_all(instance_dir) {
        log::warn!("could not create plugin spool directory {}: {err}", instance_dir.display());
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let own_name = instance_dir.file_name();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name() == own_name {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && is_stale_spool_dir(&path) {
            if let Err(err) = fs::remove_dir_all(&path) {
                if err.kind() != io::ErrorKind::NotFound {
                    log::warn!("could not remove stale plugin spool directory {}: {err}", path.display());
                }
            }
        } else if file_type.is_file()
            && path.extension().is_some_and(|ext| ext == "spool")
            && is_older_than(&path, STALE_SPOOL_AGE)
        {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Removes an instance's private spool directory if it is empty.
pub(crate) fn cleanup_instance_spool_dir(dir: &Path) {
    if let Err(err) = fs::remove_dir(dir) {
        if !matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty) {
            log::warn!("could not remove plugin spool directory {}: {err}", dir.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{PlaylistItemHeader, PlaylistItemType, XtreamCluster};

    fn item(name: &str, group: &str) -> PlaylistItem {
        PlaylistItem {
            header: PlaylistItemHeader { name: name.into(), group: group.into(), ..PlaylistItemHeader::default() },
        }
    }

    fn full_item() -> PlaylistItem {
        PlaylistItem {
            header: PlaylistItemHeader {
                id: "provider-7".into(),
                name: "Name".into(),
                title: "Title".into(),
                group: "Group".into(),
                url: "http://host/1".into(),
                logo: "http://host/logo.png".into(),
                logo_small: "http://host/small.png".into(),
                parent_code: "0000".into(),
                time_shift: "3".into(),
                rec: "1".into(),
                audio_track: "de".into(),
                epg_channel_id: Some("epg.one".into()),
                chno: 7,
                item_type: PlaylistItemType::LocalSeriesInfo,
                xtream_cluster: XtreamCluster::Series,
                input_name: "input".into(),
                input_stream_id: "stream-1".into(),
                ..PlaylistItemHeader::default()
            },
        }
    }

    fn scope(groups: &[&str]) -> Arc<PluginScope> {
        let groups: Vec<String> = groups.iter().map(|group| format!("^{group}$")).collect();
        Arc::new(PluginScope::new(&groups, &[]).expect("valid scope"))
    }

    #[test]
    fn each_view_reads_only_its_matches_in_order_and_the_file_goes_with_the_last_reader() {
        let dir = tempfile::tempdir().expect("tempdir");
        let items = [item("a", "News"), item("b", "Sport"), item("c", "Sport"), item("d", "Kids")];
        let mut iter = items.iter().map(Cow::Borrowed);
        let spool = Arc::new(
            LoadedSpool::write(dir.path(), &[scope(&["Sport"]), Arc::new(PluginScope::default())], &mut iter)
                .expect("write"),
        );
        assert_eq!((spool.count(0), spool.count(1)), (2, 4));
        let path = spool.path.clone();

        let sport = SpoolView::new(Arc::clone(&spool), 0);
        let all = SpoolView::new(Arc::clone(&spool), 1);
        drop(spool);
        let names = |batch: Vec<SpoolItem>| batch.into_iter().map(|item| item.name).collect::<Vec<_>>();
        let mut sport_reader = sport.open().expect("open");
        assert_eq!(names(sport_reader.next_batch(10).expect("read")), ["b", "c"]);
        assert!(sport_reader.next_batch(10).expect("read the end").is_empty());
        drop(sport_reader);

        let mut reader = all.open().expect("open");
        assert_eq!(names(reader.next_batch(3).expect("read")), ["a", "b", "c"]);
        assert_eq!(names(reader.next_batch(3).expect("read")), ["d"]);

        drop((sport, all));
        assert!(path.exists(), "an open reader keeps the spool");
        drop(reader);
        assert!(!path.exists(), "the last reader removes the file");
    }

    #[test]
    fn a_load_nothing_matches_writes_no_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        let items = [item("a", "News")];
        let mut iter = items.iter().map(Cow::Borrowed);
        let spool = LoadedSpool::write(dir.path(), &[scope(&["Sport"])], &mut iter).expect("write");
        assert_eq!(spool.count(0), 0);
        assert_eq!(fs::metadata(&spool.path).expect("file").len(), 0);
    }

    #[test]
    fn a_spooled_item_keeps_every_projected_field() {
        let dir = tempfile::tempdir().expect("tempdir");
        let items = [full_item(), item("plain", "News")];
        let mut iter = items.iter().map(Cow::Borrowed);
        let spool =
            Arc::new(LoadedSpool::write(dir.path(), &[Arc::new(PluginScope::default())], &mut iter).expect("write"));
        let view = SpoolView::new(Arc::clone(&spool), 0);
        let mut reader = view.open().expect("open");
        let batch = reader.next_batch(10).expect("read");
        assert_eq!(batch.len(), items.len());

        let full = &items[0].header;
        let read = &batch[0];
        assert_eq!(read.id.as_str(), full.id.as_ref());
        assert_eq!(read.name.as_str(), full.name.as_ref());
        assert_eq!(read.title.as_str(), full.title.as_ref());
        assert_eq!(read.group.as_str(), full.group.as_ref());
        assert_eq!(read.url.as_str(), full.url.as_ref());
        assert_eq!(read.logo.as_str(), full.logo.as_ref());
        assert_eq!(read.logo_small.as_str(), full.logo_small.as_ref());
        assert_eq!(read.parent_code.as_str(), full.parent_code.as_ref());
        assert_eq!(read.time_shift.as_str(), full.time_shift.as_ref());
        assert_eq!(read.rec.as_str(), full.rec.as_ref());
        assert_eq!(read.audio_track.as_str(), full.audio_track.as_ref());
        assert_eq!(read.epg_channel_id.as_deref(), Some("epg.one"));
        assert_eq!(read.chno, 7);
        assert_eq!(read.item_type, PlaylistItemType::LocalSeriesInfo);
        assert_eq!(read.xtream_cluster, XtreamCluster::Series);
        assert_eq!(read.input_name.as_str(), full.input_name.as_ref());
        assert_eq!(read.input_stream_id.as_str(), full.input_stream_id.as_ref());

        let plain = &items[1].header;
        let read_plain = &batch[1];
        assert_eq!(read_plain.id.as_str(), plain.id.as_ref());
        assert_eq!(read_plain.name.as_str(), plain.name.as_ref());
        assert_eq!(read_plain.epg_channel_id, None);
        assert_eq!(read_plain.chno, 0);

        let got = batch[0].clone().into_channel(4);
        let want = crate::convert::item_to_channel(4, &items[0]);
        assert_eq!(
            (got.handle, got.name, got.title, got.group, got.url, got.epg_id),
            (want.handle, want.name, want.title, want.group, want.url, want.epg_id)
        );
        assert_eq!(
            (got.logo, got.chno, got.item_type, got.cluster, got.input_name, got.input_stream_id),
            (want.logo, want.chno, want.item_type, want.cluster, want.input_name, want.input_stream_id)
        );
        assert_eq!(got.extra, want.extra, "the plugin receives the same channel");
    }

    /// The record layout before the lean projection: the full item with names.
    #[derive(serde::Serialize)]
    struct FullRecordRef<'a> {
        mask: u64,
        item: &'a PlaylistItem,
    }

    #[test]
    fn a_spool_record_is_smaller_than_the_named_full_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let items = [full_item(), item("plain", "News")];
        let mut iter = items.iter().map(Cow::Borrowed);
        let spool = LoadedSpool::write(dir.path(), &[Arc::new(PluginScope::default())], &mut iter).expect("write");

        let old_path = dir.path().join("full.spool");
        let mut old = BufWriter::new(File::create(&old_path).expect("create"));
        for item in &items {
            rmp_serde::encode::write_named(&mut old, &FullRecordRef { mask: 1, item }).expect("encode");
        }
        old.flush().expect("flush");
        drop(old);

        let new_len = fs::metadata(&spool.path).expect("new spool").len();
        let old_len = fs::metadata(&old_path).expect("old spool").len();
        assert!(new_len < old_len, "new {new_len} bytes, old {old_len} bytes");
    }

    #[test]
    fn prepare_spool_dir_keeps_live_sibling_spools_and_prunes_dead_pid_dirs() {
        let root = tempfile::tempdir().expect("tempdir");
        let live_sibling = instance_spool_dir(root.path());
        prepare_spool_dir(root.path(), &live_sibling);
        let live_file = live_sibling.join("1.spool");
        fs::write(&live_file, b"active").expect("write live spool");

        let dead_sibling = root.path().join(format!("pid-{}-0-1", i32::MAX));
        fs::create_dir_all(&dead_sibling).expect("create dead dir");
        fs::write(dead_sibling.join("1.spool"), b"stale").expect("write stale spool");

        let second_instance = instance_spool_dir(root.path());
        assert_ne!(live_sibling, second_instance);
        prepare_spool_dir(root.path(), &second_instance);

        assert!(live_file.exists(), "sibling instance spool belonging to live process must stay intact");
        #[cfg(unix)]
        assert!(!dead_sibling.exists(), "sibling spool of a gone process should be pruned");
        assert!(second_instance.exists());
    }
}
