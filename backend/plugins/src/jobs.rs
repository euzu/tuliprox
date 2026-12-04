//! `host-v1-3`: plugins queue and follow jobs on the app's background job queue.
//!
//! The plugin crate does not know the lanes' payloads or the sources they are
//! resolved against, so the app supplies a [`PluginJobs`] bridge. The host
//! functions check what the plugin may queue (capabilities and hooks) before
//! they call it; the bridge resolves the work and owns the queue.

use crate::manifest::Capabilities;
use shared::model::{JobDto, PluginHook};
use std::sync::Arc;

pub const LANE_PLAYLIST_UPDATE: &str = shared::model::JOB_LANE_PLAYLIST_UPDATE;
pub const LANE_LIBRARY_SCAN: &str = shared::model::JOB_LANE_LIBRARY_SCAN;
pub const LANE_GEOIP_UPDATE: &str = shared::model::JOB_LANE_GEOIP_UPDATE;
pub const LANE_IMDB_RATINGS_UPDATE: &str = shared::model::JOB_LANE_IMDB_RATINGS_UPDATE;
pub const LANE_PLUGIN_TASK: &str = shared::model::JOB_LANE_PLUGIN_TASK;

/// How many waiting jobs one plugin may hold in one lane. A lane's own
/// `per_source_limit`, when lower, applies as well.
pub const MAX_WAITING_JOBS_PER_PLUGIN: usize = 4;

/// One `enqueue-job` call that passed the host's checks.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginJobRequest {
    pub plugin_id: Arc<str>,
    pub lane: String,
    /// The `args` JSON object.
    pub args: serde_json::Map<String, serde_json::Value>,
}

/// Why a job call failed. Mapped onto the `err` strings of `host-v1-3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginJobError {
    Forbidden,
    UnknownLane(String),
    InvalidArgs(String),
    UnknownTarget(String),
    UnknownTask(String),
    QueueFull,
    SourceLimit,
    NotFound,
    NotCancellable,
    Finished,
    /// No queue: CLI mode, or the lane is shutting down.
    Unavailable,
}

impl PluginJobError {
    /// The `err` string the guest sees.
    #[must_use]
    pub fn wire(&self) -> String {
        match self {
            Self::Forbidden => "forbidden".to_string(),
            Self::UnknownLane(lane) => format!("unknown-lane:{lane}"),
            Self::InvalidArgs(reason) => format!("invalid-args:{reason}"),
            Self::UnknownTarget(name) => format!("unknown-target:{name}"),
            Self::UnknownTask(task) => format!("unknown-task:{task}"),
            Self::QueueFull => "queue-full".to_string(),
            Self::SourceLimit => "source-limit".to_string(),
            Self::NotFound => "not-found".to_string(),
            Self::NotCancellable => "not-cancellable".to_string(),
            Self::Finished => "finished".to_string(),
            Self::Unavailable => "unavailable".to_string(),
        }
    }
}

/// The app's job queue as plugins see it.
///
/// Every call names the plugin. `status` and `cancel` must only answer for
/// jobs that plugin queued.
pub trait PluginJobs: Send + Sync {
    fn enqueue(&self, request: PluginJobRequest) -> Result<String, PluginJobError>;
    fn status(&self, plugin_id: &str, lane: &str, id: &str) -> Option<JobDto>;
    fn cancel(&self, plugin_id: &str, lane: &str, id: &str) -> Result<(), PluginJobError>;
}

/// The `targets` of a `playlist_update` request, with the same limits as
/// `request-playlist-update`: case-insensitively deduplicated, at most 64 names
/// of 256 bytes each.
pub fn playlist_targets(args: &serde_json::Map<String, serde_json::Value>) -> Result<Vec<String>, PluginJobError> {
    let targets = match args.get("targets") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .map(|value| value.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| PluginJobError::InvalidArgs("targets must be a list of names".to_string()))?,
        Some(_) => return Err(PluginJobError::InvalidArgs("targets must be a list of names".to_string())),
    };
    crate::host_fns::normalize_update_targets(targets).map_err(|error| {
        PluginJobError::UnknownTarget(error.strip_prefix("unknown-target:").unwrap_or(&error).to_string())
    })
}

/// Checks that a plugin with these capabilities and hooks may queue into `lane`
/// with `args`, and returns the parsed arguments.
///
/// An environment with no hooks is a candidate init or a settings migration;
/// neither may queue work.
pub(crate) fn admit(
    capabilities: Capabilities,
    hooks: &[PluginHook],
    lane: &str,
    args: &str,
) -> Result<serde_json::Map<String, serde_json::Value>, PluginJobError> {
    if hooks.is_empty() {
        return Err(PluginJobError::Forbidden);
    }
    let args = match serde_json::from_str::<serde_json::Value>(if args.trim().is_empty() { "{}" } else { args }) {
        Ok(serde_json::Value::Object(map)) => map,
        Ok(_) => return Err(PluginJobError::InvalidArgs("args must be a JSON object".to_string())),
        Err(err) => return Err(PluginJobError::InvalidArgs(err.to_string())),
    };
    let allowed = match lane {
        LANE_PLAYLIST_UPDATE => {
            let targets_given =
                args.get("targets").and_then(serde_json::Value::as_array).is_some_and(|targets| !targets.is_empty());
            // An empty target list resolves against this plugin's managed-channel bindings.
            capabilities.playlist_write && (targets_given || hooks.contains(&PluginHook::ManagedChannels))
        }
        LANE_LIBRARY_SCAN | LANE_GEOIP_UPDATE | LANE_IMDB_RATINGS_UPDATE => capabilities.system_jobs,
        // A plugin may always run its own tasks; the bridge checks the task exists.
        LANE_PLUGIN_TASK => true,
        other => return Err(PluginJobError::UnknownLane(other.to_string())),
    };
    if allowed {
        Ok(args)
    } else {
        Err(PluginJobError::Forbidden)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(change: fn(&mut Capabilities)) -> Capabilities {
        let mut capabilities = Capabilities::default();
        change(&mut capabilities);
        capabilities
    }

    #[test]
    fn each_lane_needs_its_capability() {
        let hooks = [PluginHook::ManagedChannels];
        let none = Capabilities::default();
        assert_eq!(admit(none, &hooks, LANE_LIBRARY_SCAN, "{}"), Err(PluginJobError::Forbidden));
        assert!(admit(caps(|c| c.system_jobs = true), &hooks, LANE_GEOIP_UPDATE, "{}").is_ok());
        assert_eq!(admit(none, &hooks, LANE_PLAYLIST_UPDATE, r#"{"targets":["a"]}"#), Err(PluginJobError::Forbidden));
        assert!(admit(caps(|c| c.playlist_write = true), &hooks, LANE_PLAYLIST_UPDATE, r#"{"targets":["a"]}"#).is_ok());
        assert!(admit(none, &hooks, LANE_PLUGIN_TASK, r#"{"task":"x"}"#).is_ok());
        assert_eq!(admit(none, &hooks, "nope", "{}"), Err(PluginJobError::UnknownLane("nope".to_string())));
    }

    #[test]
    fn an_empty_target_list_needs_the_managed_channels_hook() {
        let writer = caps(|c| c.playlist_write = true);
        let other_hook = [PluginHook::PlaylistLoaded];
        assert_eq!(
            admit(writer, &other_hook, LANE_PLAYLIST_UPDATE, r#"{"targets":[]}"#),
            Err(PluginJobError::Forbidden)
        );
        assert!(admit(writer, &[PluginHook::ManagedChannels], LANE_PLAYLIST_UPDATE, "{}").is_ok());
    }

    #[test]
    fn candidates_and_migrations_cannot_queue_and_args_must_be_an_object() {
        let all = caps(|c| {
            c.system_jobs = true;
            c.playlist_write = true;
        });
        assert_eq!(admit(all, &[], LANE_GEOIP_UPDATE, "{}"), Err(PluginJobError::Forbidden));
        assert!(matches!(
            admit(all, &[PluginHook::ManagedChannels], LANE_GEOIP_UPDATE, "[1]"),
            Err(PluginJobError::InvalidArgs(_))
        ));
        assert!(admit(all, &[PluginHook::ManagedChannels], LANE_GEOIP_UPDATE, "").is_ok());
        assert_eq!(PluginJobError::UnknownTarget("x".to_string()).wire(), "unknown-target:x");
    }
}
