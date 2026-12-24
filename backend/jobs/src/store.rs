use serde::{Deserialize, Serialize};
use shared::model::{JobDto, JobPriority, JobSourceDto};
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

/// One waiting job as kept across a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedJob {
    pub id: String,
    pub source: JobSourceDto,
    pub priority: JobPriority,
    pub summary: String,
    #[serde(default)]
    pub exclusive: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupe_key: Option<String>,
    /// Unix milliseconds.
    pub queued_at: i64,
    #[serde(default)]
    pub merged_requests: u32,
    /// Which run this job is on; above 1 for a job the lane retried.
    #[serde(default = "default_attempt")]
    pub attempt: u32,
    /// Unix milliseconds when a retry backoff ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
    #[serde(default = "default_true")]
    pub cancellable_while_running: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_by: Vec<JobSourceDto>,
    /// The executor's own encoding of the payload.
    pub payload: serde_json::Value,
}

const fn default_true() -> bool { true }
const fn default_attempt() -> u32 { 1 }

/// Where a lane keeps its waiting jobs.
///
/// Calls are blocking; the lane makes them from a blocking thread and only ever
/// hands over the newest snapshot, so a slow store delays persistence but never
/// the queue.
pub trait JobStore: Send + Sync + 'static {
    /// Replaces the lane's stored jobs. An empty list removes them.
    fn save(&self, lane: &str, jobs: &[PersistedJob]) -> io::Result<()>;
    fn load(&self, lane: &str) -> io::Result<Vec<PersistedJob>>;

    /// Remembers whether an operator paused the lane.
    fn save_paused(&self, lane: &str, paused: bool) -> io::Result<()> {
        let _ = (lane, paused);
        Ok(())
    }

    fn load_paused(&self, lane: &str) -> io::Result<bool> {
        let _ = lane;
        Ok(false)
    }

    /// Replaces the lane's stored history, newest first. An empty list removes it.
    fn save_history(&self, lane: &str, jobs: &[JobDto]) -> io::Result<()> {
        let _ = (lane, jobs);
        Ok(())
    }

    fn load_history(&self, lane: &str) -> io::Result<Vec<JobDto>> {
        let _ = lane;
        Ok(Vec::new())
    }
}

/// Keeps nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoJobStore;

impl JobStore for NoJobStore {
    fn save(&self, _lane: &str, _jobs: &[PersistedJob]) -> io::Result<()> { Ok(()) }

    fn load(&self, _lane: &str) -> io::Result<Vec<PersistedJob>> { Ok(Vec::new()) }
}

/// One JSON file per lane, `<dir>/<lane>.json`, replaced atomically.
#[derive(Debug, Clone)]
pub struct FileJobStore {
    dir: PathBuf,
    /// Paths whose last read failed; moved aside before any subsequent write or delete.
    needs_preserve: Arc<Mutex<HashSet<PathBuf>>>,
}

impl FileJobStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Self { dir: dir.into(), needs_preserve: Arc::default() } }

    fn path(&self, lane: &str) -> PathBuf { self.dir.join(format!("{lane}.json")) }

    fn history_path(&self, lane: &str) -> PathBuf { self.dir.join(format!("{lane}.history.json")) }

    /// An empty file that is there while the lane is paused.
    fn paused_path(&self, lane: &str) -> PathBuf { self.dir.join(format!("{lane}.paused")) }

    fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, path)
    }

    fn load_tracked<T: serde::de::DeserializeOwned>(&self, path: &Path) -> io::Result<Vec<T>> {
        match read_json(path) {
            Ok(items) => {
                self.needs_preserve.lock().unwrap_or_else(PoisonError::into_inner).remove(path);
                Ok(items)
            }
            Err(err) => {
                self.needs_preserve.lock().unwrap_or_else(PoisonError::into_inner).insert(path.to_path_buf());
                Err(err)
            }
        }
    }

    fn preserve_if_needed(&self, path: &Path) -> io::Result<()> {
        let mut tracked = self.needs_preserve.lock().unwrap_or_else(PoisonError::into_inner);
        if !tracked.contains(path) {
            return Ok(());
        }
        let backup = next_backup_path(path);
        match std::fs::rename(path, &backup) {
            Ok(()) => {
                log::warn!("Preserved unreadable job store file {} at {}", path.display(), backup.display());
                tracked.remove(path);
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                tracked.remove(path);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}

fn next_backup_path(path: &Path) -> PathBuf {
    let base = PathBuf::from(format!("{}.corrupt", path.display()));
    if !base.exists() {
        return base;
    }
    for index in 1_u32.. {
        let candidate = PathBuf::from(format!("{}.corrupt.{index}", path.display()));
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

impl JobStore for FileJobStore {
    fn save(&self, lane: &str, jobs: &[PersistedJob]) -> io::Result<()> {
        let path = self.path(lane);
        self.preserve_if_needed(&path)?;
        if jobs.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            };
        }
        std::fs::create_dir_all(&self.dir)?;
        let bytes = serde_json::to_vec_pretty(jobs).map_err(io::Error::other)?;
        Self::write_atomic(&path, &bytes)
    }

    fn load(&self, lane: &str) -> io::Result<Vec<PersistedJob>> { self.load_tracked(&self.path(lane)) }

    fn save_paused(&self, lane: &str, paused: bool) -> io::Result<()> {
        let path = self.paused_path(lane);
        if paused {
            std::fs::create_dir_all(&self.dir)?;
            return std::fs::File::create(path).map(drop);
        }
        match std::fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    }

    fn load_paused(&self, lane: &str) -> io::Result<bool> { self.paused_path(lane).try_exists() }

    fn save_history(&self, lane: &str, jobs: &[JobDto]) -> io::Result<()> {
        let path = self.history_path(lane);
        self.preserve_if_needed(&path)?;
        if jobs.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            };
        }
        std::fs::create_dir_all(&self.dir)?;
        let bytes = serde_json::to_vec(jobs).map_err(io::Error::other)?;
        Self::write_atomic(&path, &bytes)
    }

    fn load_history(&self, lane: &str) -> io::Result<Vec<JobDto>> { self.load_tracked(&self.history_path(lane)) }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Vec<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}
