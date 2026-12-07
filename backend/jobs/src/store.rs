use serde::{Deserialize, Serialize};
use shared::model::{JobDto, JobPriority, JobSourceDto};
use std::{
    io,
    path::{Path, PathBuf},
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
}

impl FileJobStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Self { dir: dir.into() } }

    fn path(&self, lane: &str) -> PathBuf { self.dir.join(format!("{lane}.json")) }

    fn history_path(&self, lane: &str) -> PathBuf { self.dir.join(format!("{lane}.history.json")) }

    fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, path)
    }
}

impl JobStore for FileJobStore {
    fn save(&self, lane: &str, jobs: &[PersistedJob]) -> io::Result<()> {
        let path = self.path(lane);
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

    fn load(&self, lane: &str) -> io::Result<Vec<PersistedJob>> { read_json(&self.path(lane)) }

    fn save_history(&self, lane: &str, jobs: &[JobDto]) -> io::Result<()> {
        let path = self.history_path(lane);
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

    fn load_history(&self, lane: &str) -> io::Result<Vec<JobDto>> { read_json(&self.history_path(lane)) }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Vec<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}
