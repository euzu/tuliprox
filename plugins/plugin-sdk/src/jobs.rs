//! `host-v1-3`: queue work on the host's background job queue and follow it.
//!
//! Work runs as jobs in named lanes. A plugin queues a job, gets its id back,
//! and can read or cancel only the jobs it queued itself:
//!
//! ```
//! use tuliprox_plugin_sdk::{jobs, mock};
//!
//! mock::reset();
//! let id = jobs::queue_playlist_update(&["Sports"]).unwrap();
//! assert_eq!(jobs::status(jobs::PLAYLIST_UPDATE, &id).unwrap().state, jobs::JobState::Queued);
//! ```
//!
//! A request for the same work as a job that is still waiting is folded into
//! that job, so asking twice queues once. Never queue unconditionally from a
//! hook that runs inside the queued work: every finished job would queue the next.

use crate::sys;

/// Playlist updates. Needs capability `playlist_write`.
pub const PLAYLIST_UPDATE: &str = "playlist_update";
/// Local library scans. Needs capability `system_jobs`.
pub const LIBRARY_SCAN: &str = "library_scan";
/// `GeoIp` database downloads. Needs capability `system_jobs`.
pub const GEOIP_UPDATE: &str = "geoip_update";
/// `IMDb` ratings downloads. Needs capability `system_jobs`.
pub const IMDB_RATINGS_UPDATE: &str = "imdb_ratings_update";
/// Runs of this plugin's own manifest tasks.
pub const PLUGIN_TASK: &str = "plugin_task";

/// Where a job is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Succeeded,
    Partial,
    Failed,
    Cancelled,
    Expired,
    /// A state this SDK does not know yet.
    Unknown,
}

impl JobState {
    /// The state from its wire name, as `job-status` reports it.
    #[must_use]
    pub fn parse(state: &str) -> Self {
        match state {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "partial" => Self::Partial,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "expired" => Self::Expired,
            _ => Self::Unknown,
        }
    }

    /// Whether the job is finished and will not change again.
    #[must_use]
    pub const fn is_terminal(self) -> bool { !matches!(self, Self::Queued | Self::Running) }
}

/// One job as the host reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInfo {
    pub id: String,
    pub lane: String,
    pub state: JobState,
    pub summary: String,
    /// 1-based place in the queue while the job waits.
    pub position: Option<u32>,
    pub error: Option<String>,
    /// What the job produced, as JSON.
    pub result: Option<String>,
}

#[cfg(target_arch = "wasm32")]
impl From<crate::bindings::tuliprox::plugin::host_v1_3::JobInfo> for JobInfo {
    fn from(info: crate::bindings::tuliprox::plugin::host_v1_3::JobInfo) -> Self {
        Self {
            state: JobState::parse(&info.state),
            id: info.id,
            lane: info.lane,
            summary: info.summary,
            position: info.position,
            error: info.error,
            result: info.result_json,
        }
    }
}

/// Queues a job in `lane` with its JSON `args` and returns the job id.
///
/// Errors: `forbidden`, `unknown-lane:<lane>`, `invalid-args:<reason>`,
/// `unknown-target:<name>`, `unknown-task:<id>`, `queue-full`, `source-limit`
/// and `unavailable`.
pub fn enqueue(lane: &str, args: &serde_json::Value) -> Result<String, String> {
    sys::enqueue_job(lane, &args.to_string())
}

/// Queues a playlist update for `targets`; an empty list means every target
/// with a managed-channel binding of this plugin.
pub fn queue_playlist_update<S: AsRef<str>>(targets: &[S]) -> Result<String, String> {
    let targets: Vec<&str> = targets.iter().map(AsRef::as_ref).collect();
    enqueue(PLAYLIST_UPDATE, &serde_json::json!({ "targets": targets }))
}

/// Queues a playlist update for `targets` that builds from the stored playlist of
/// every input the targets read, without asking a provider, whether or not the
/// input has a `cache_duration`. For a plugin whose own data changed after an
/// update, so the next build picks it up without a new download.
pub fn queue_stored_playlist_update<S: AsRef<str>>(targets: &[S]) -> Result<String, String> {
    let targets: Vec<&str> = targets.iter().map(AsRef::as_ref).collect();
    enqueue(PLAYLIST_UPDATE, &serde_json::json!({ "targets": targets, "stored_inputs": true }))
}

/// Queues a local library scan; `force_rescan` re-reads every file.
pub fn queue_library_scan(force_rescan: bool) -> Result<String, String> {
    enqueue(LIBRARY_SCAN, &serde_json::json!({ "force_rescan": force_rescan }))
}

/// Queues a `GeoIp` database download.
pub fn queue_geoip_update() -> Result<String, String> { enqueue(GEOIP_UPDATE, &serde_json::json!({})) }

/// Queues an `IMDb` ratings download.
pub fn queue_imdb_ratings_update() -> Result<String, String> { enqueue(IMDB_RATINGS_UPDATE, &serde_json::json!({})) }

/// Queues a run of one of this plugin's own manifest tasks.
pub fn queue_task(task_id: &str) -> Result<String, String> {
    enqueue(PLUGIN_TASK, &serde_json::json!({ "task": task_id }))
}

/// The job as it is now; `None` for an unknown id or a job this plugin did not queue.
#[must_use]
pub fn status(lane: &str, id: &str) -> Option<JobInfo> { sys::job_status(lane, id) }

/// Cancels a waiting job, or asks a running one to stop.
///
/// Errors: `not-found`, `not-cancellable`, `finished` and `unavailable`.
pub fn cancel(lane: &str, id: &str) -> Result<(), String> { sys::cancel_job(lane, id) }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock;

    #[test]
    fn helpers_send_the_lane_and_its_arguments() {
        mock::reset();
        assert_eq!(queue_playlist_update(&["TV"]), Ok("mock-job-1".to_string()));
        assert_eq!(queue_library_scan(true), Ok("mock-job-2".to_string()));
        assert_eq!(queue_task("refresh"), Ok("mock-job-3".to_string()));
        let requests = mock::job_requests();
        assert_eq!(requests[0].lane, PLAYLIST_UPDATE);
        assert_eq!(requests[0].args, r#"{"targets":["TV"]}"#);
        assert_eq!(requests[1].args, r#"{"force_rescan":true}"#);
        assert_eq!(
            requests[2],
            mock::JobRequest { lane: PLUGIN_TASK.to_string(), args: r#"{"task":"refresh"}"#.to_string() }
        );
    }

    #[test]
    fn a_stored_playlist_update_asks_for_the_stored_inputs() {
        mock::reset();
        assert_eq!(queue_stored_playlist_update::<&str>(&[]), Ok("mock-job-1".to_string()));
        let requests = mock::job_requests();
        assert_eq!(requests[0].lane, PLAYLIST_UPDATE);
        let args: serde_json::Value = serde_json::from_str(&requests[0].args).unwrap();
        assert_eq!(args, serde_json::json!({ "stored_inputs": true, "targets": [] }));
    }

    #[test]
    fn a_queued_job_reads_back_and_can_be_cancelled_once() {
        mock::reset();
        let id = queue_geoip_update().unwrap();
        assert_eq!(status(GEOIP_UPDATE, &id).map(|job| job.state), Some(JobState::Queued));
        assert_eq!(cancel(GEOIP_UPDATE, &id), Ok(()));
        assert_eq!(cancel(GEOIP_UPDATE, &id), Err("finished".to_string()));
        assert_eq!(cancel(GEOIP_UPDATE, "nope"), Err("not-found".to_string()));
        assert_eq!(status(LIBRARY_SCAN, &id), None);
    }

    #[test]
    fn a_configured_error_is_returned_and_unknown_states_parse_as_unknown() {
        mock::reset();
        mock::set_enqueue_result(IMDB_RATINGS_UPDATE, Err("forbidden"));
        assert_eq!(queue_imdb_ratings_update(), Err("forbidden".to_string()));
        assert_eq!(JobState::parse("later"), JobState::Unknown);
        assert!(JobState::parse("expired").is_terminal());
    }
}
