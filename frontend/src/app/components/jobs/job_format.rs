//! Words, colours and numbers of the job queue views, kept free of Yew so they can be tested.

use serde::Deserialize;
use shared::model::{
    JobDto, JobLaneDto, JobPriority, JobRejectReason, JobRejectedDto, JobSourceDto, JobSourceKind, JobState,
    PluginTaskRunDto, JOB_LANE_ALIAS_ACCOUNT_CHECK, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
    JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK,
};

/// The i18n key of a lane's name; `None` for a lane this Web UI does not know.
pub fn job_lane_title_key(lane: &str) -> Option<&'static str> {
    match lane {
        JOB_LANE_PLAYLIST_UPDATE => Some("JOBS.LANE.PLAYLIST_UPDATE"),
        JOB_LANE_LIBRARY_SCAN => Some("JOBS.LANE.LIBRARY_SCAN"),
        JOB_LANE_GEOIP_UPDATE => Some("JOBS.LANE.GEOIP_UPDATE"),
        JOB_LANE_IMDB_RATINGS_UPDATE => Some("JOBS.LANE.IMDB_RATINGS_UPDATE"),
        JOB_LANE_PLUGIN_TASK => Some("JOBS.LANE.PLUGIN_TASK"),
        JOB_LANE_ALIAS_ACCOUNT_CHECK => Some("JOBS.LANE.ALIAS_ACCOUNT_CHECK"),
        _ => None,
    }
}

/// A lane's name in the reader's language; an unknown lane keeps its wire name.
pub fn job_lane_title(translate: impl Fn(&str) -> String, lane: &str) -> String {
    job_lane_title_key(lane).map_or_else(|| lane.to_string(), translate)
}

/// The icon of a lane's tab; an unknown lane gets a generic one.
pub fn job_lane_icon(lane: &str) -> &'static str {
    match lane {
        JOB_LANE_PLAYLIST_UPDATE => "Playlist",
        JOB_LANE_LIBRARY_SCAN => "VideoLibrary",
        JOB_LANE_GEOIP_UPDATE => "Globe",
        JOB_LANE_IMDB_RATINGS_UPDATE => "Metadata",
        JOB_LANE_PLUGIN_TASK => "Plugin",
        JOB_LANE_ALIAS_ACCOUNT_CHECK => "UserAdd",
        _ => "TaskDone",
    }
}

/// Whether a lane runs one job at a time whatever `max_parallel` says: each maintenance job
/// works on one database, so a second one beside it would only wait for the first. The alias
/// account check also sends one login at a time.
///
/// The plugin task lane is not serial: different tasks run side by side up to `max_parallel`.
pub fn job_lane_is_serial(lane: &str) -> bool {
    matches!(
        lane,
        JOB_LANE_LIBRARY_SCAN | JOB_LANE_GEOIP_UPDATE | JOB_LANE_IMDB_RATINGS_UPDATE | JOB_LANE_ALIAS_ACCOUNT_CHECK
    )
}

/// Whether the Web UI should offer Cancel for a job: it has not finished, the server says it
/// can still be stopped, and nobody has asked it to stop yet.
pub fn job_offers_cancel(job: &JobDto) -> bool { job.cancellable && !job.cancel_requested && !job.state.is_terminal() }

/// Whether the Web UI should offer Retry: the job did not do its work, and the server still
/// holds what it needs to run it again (not after a restart).
pub fn job_offers_retry(job: &JobDto) -> bool {
    job.retryable && matches!(job.state, JobState::Failed | JobState::Partial | JobState::Expired | JobState::Cancelled)
}

/// Whether a finished job counts as a failure: it failed outright, which includes running past
/// the lane's time limit.
pub fn job_failed(job: &JobDto) -> bool { job.state == JobState::Failed }

/// Whether a lane has anything running or waiting.
pub fn lane_is_active(lane: &JobLaneDto) -> bool { !lane.running.is_empty() || !lane.queued.is_empty() }

/// The window the summary counts failures in.
pub const FAILED_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// What the Jobs page's summary strip shows, over the lanes in view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JobsSummary {
    pub running: usize,
    pub waiting: usize,
    /// Jobs that failed in the last 24 hours, as far as the lanes' history reaches.
    pub failed_24h: usize,
}

pub fn summarize_lanes<'a>(lanes: impl IntoIterator<Item = &'a JobLaneDto>, now: i64) -> JobsSummary {
    lanes.into_iter().fold(JobsSummary::default(), |mut summary, lane| {
        summary.running += lane.running.len();
        summary.waiting += lane.queued.len();
        summary.failed_24h += lane
            .history
            .iter()
            .filter(|job| {
                job_failed(job) && job.finished_at.is_some_and(|at| now.saturating_sub(at) <= FAILED_WINDOW_MS)
            })
            .count();
        summary
    })
}

/// The lanes to show, busiest first: lanes with jobs running or waiting keep their relative
/// order and come before idle ones, which keep theirs. `only` narrows to one lane, and
/// `failed_only` to lanes whose history holds a failure (or that wait for a retry).
pub fn lanes_in_view<'a>(lanes: &'a [JobLaneDto], only: Option<&str>, failed_only: bool) -> Vec<&'a JobLaneDto> {
    let mut view: Vec<&JobLaneDto> = lanes
        .iter()
        .filter(|lane| only.is_none_or(|only| lane.lane == only))
        .filter(|lane| {
            !failed_only || lane.history.iter().any(job_failed) || lane.queued.iter().any(|job| job.attempt > 1)
        })
        .collect();
    view.sort_by_key(|lane| !lane_is_active(lane));
    view
}

/// The i18n key of why a maintenance job failed (`{"error_kind": ...}` in its result).
fn job_error_kind_key(kind: &str) -> &'static str {
    match kind {
        "disabled" => "JOBS.RESULT.ERROR_KIND.DISABLED",
        "download_failed" => "JOBS.RESULT.ERROR_KIND.DOWNLOAD_FAILED",
        "already_running" => "JOBS.RESULT.ERROR_KIND.ALREADY_RUNNING",
        "scan_failed" => "JOBS.RESULT.ERROR_KIND.SCAN_FAILED",
        "skipped" => "JOBS.RESULT.ERROR_KIND.SKIPPED",
        "unknown" => "JOBS.RESULT.ERROR_KIND.UNKNOWN",
        _ => "JOBS.RESULT.ERROR_KIND.FAILED",
    }
}

/// The `reason` of a job that did not start (`{"error_kind": "skipped", "reason": ...}`).
fn job_skipped_reason(job: &JobDto) -> Option<&str> {
    let result = job.result.as_ref()?;
    if result.get("error_kind").and_then(serde_json::Value::as_str) != Some("skipped") {
        return None;
    }
    result.get("reason").and_then(serde_json::Value::as_str).map(str::trim).filter(|reason| !reason.is_empty())
}

/// The line of a finished plugin task run: what the task reported, or why it failed when the
/// job's own error line does not already say so.
fn plugin_task_run_summary(job: &JobDto, result: &serde_json::Value) -> Option<String> {
    let run = PluginTaskRunDto::deserialize(result).ok()?;
    let text = |value: Option<String>| value.filter(|text| !text.trim().is_empty());
    if let Some(summary) = text(run.summary) {
        return Some(summary);
    }
    let error = text(run.error)?;
    let shown_below = job.error.as_deref().is_some_and(|job_error| job_error.trim() == error.trim());
    (!shown_below).then_some(error)
}

/// What a finished job produced, in a line: the counts of a library scan, the rows of an
/// `IMDb` update, what a plugin task reported, or why a job failed or did not start. `None`
/// when the job has no result, or none a person would read.
pub fn job_result_summary(translate: impl Fn(&str) -> String, job: &JobDto) -> Option<String> {
    let result = job.result.as_ref()?;
    if let Some(reason) = job_skipped_reason(job) {
        return Some(translate("JOBS.RESULT.SKIPPED_REASON").replace("{reason}", reason));
    }
    if let Some(kind) = result.get("error_kind").and_then(serde_json::Value::as_str) {
        return Some(translate(job_error_kind_key(kind)));
    }
    let count = |name: &str| result.get(name).and_then(serde_json::Value::as_u64);
    match job.lane.as_str() {
        JOB_LANE_LIBRARY_SCAN => {
            let scanned = count("files_scanned")?;
            let summary = translate("JOBS.RESULT.LIBRARY_SCAN")
                .replace("{scanned}", &scanned.to_string())
                .replace("{added}", &count("files_added").unwrap_or(0).to_string())
                .replace("{updated}", &count("files_updated").unwrap_or(0).to_string())
                .replace("{removed}", &count("files_removed").unwrap_or(0).to_string());
            Some(match count("errors").filter(|errors| *errors > 0) {
                Some(errors) => format!(
                    "{summary} \u{b7} {}",
                    translate("JOBS.RESULT.LIBRARY_SCAN_ERRORS").replace("{errors}", &errors.to_string())
                ),
                None => summary,
            })
        }
        JOB_LANE_IMDB_RATINGS_UPDATE => {
            count("rows").map(|rows| translate("JOBS.RESULT.IMDB_ROWS").replace("{rows}", &rows.to_string()))
        }
        JOB_LANE_PLUGIN_TASK => plugin_task_run_summary(job, result),
        _ => None,
    }
}

/// The error line under a job; `None` when there is none, or when the result line already
/// says why the job did not start.
pub fn job_error_text(job: &JobDto) -> Option<&str> {
    let error = job.error.as_deref().map(str::trim).filter(|error| !error.is_empty())?;
    job_skipped_reason(job).is_none().then_some(error)
}

/// The i18n key of a job state.
pub const fn job_state_key(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "JOBS.STATE.QUEUED",
        JobState::Running => "JOBS.STATE.RUNNING",
        JobState::Succeeded => "JOBS.STATE.SUCCEEDED",
        JobState::Partial => "JOBS.STATE.PARTIAL",
        JobState::Failed => "JOBS.STATE.FAILED",
        JobState::Cancelled => "JOBS.STATE.CANCELLED",
        JobState::Expired => "JOBS.STATE.EXPIRED",
    }
}

/// The `tp__task-status` modifier of a job state, grouped like the recording task pills:
/// waiting, in flight, done, half done, failed and gone.
pub const fn job_state_modifier(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "tp__task-status--pending",
        JobState::Running => "tp__task-status--active",
        JobState::Succeeded => "tp__task-status--done",
        JobState::Partial => "tp__task-status--waiting",
        JobState::Failed => "tp__task-status--failed",
        JobState::Cancelled => "tp__task-status--cancelled",
        JobState::Expired => "tp__task-status--paused",
    }
}

/// The i18n key of who asked for a job.
pub const fn job_source_key(kind: JobSourceKind) -> &'static str {
    match kind {
        JobSourceKind::Api => "JOBS.SOURCE.API",
        JobSourceKind::Mcp => "JOBS.SOURCE.MCP",
        JobSourceKind::MediaServer => "JOBS.SOURCE.MEDIA_SERVER",
        JobSourceKind::Failover => "JOBS.SOURCE.FAILOVER",
        JobSourceKind::Plugin => "JOBS.SOURCE.PLUGIN",
        JobSourceKind::Schedule => "JOBS.SOURCE.SCHEDULE",
        JobSourceKind::Boot => "JOBS.SOURCE.BOOT",
        JobSourceKind::MetadataTrigger => "JOBS.SOURCE.METADATA_TRIGGER",
        JobSourceKind::System => "JOBS.SOURCE.SYSTEM",
    }
}

/// The i18n key of a priority.
pub const fn job_priority_key(priority: JobPriority) -> &'static str {
    match priority {
        JobPriority::Low => "JOBS.PRIORITY.LOW",
        JobPriority::Normal => "JOBS.PRIORITY.NORMAL",
        JobPriority::High => "JOBS.PRIORITY.HIGH",
    }
}

/// Who asked for a job: the translated kind, then the plugin id, user or schedule if there is one.
pub fn job_source_label(translate: impl Fn(&str) -> String, source: &JobSourceDto) -> String {
    let kind = translate(job_source_key(source.kind));
    match source.id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("{kind} \u{b7} {id}"),
        None => kind,
    }
}

/// A duration the way the queue views show it: `850 ms`, `12 s`, `3m 05s`, `1h 02m`.
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{secs} s");
    }
    let minutes = secs / 60;
    if minutes < 60 {
        return format!("{minutes}m {:02}s", secs % 60);
    }
    format!("{}h {:02}m", minutes / 60, minutes % 60)
}

/// Milliseconds from `from` to `to`; zero when the clocks disagree.
pub fn span_ms(from: i64, to: i64) -> u64 { u64::try_from(to.saturating_sub(from)).unwrap_or(0) }

/// A Unix-millisecond timestamp in local time: the time of day for today, the date as well otherwise.
pub fn format_timestamp_ms(at: i64, now: i64) -> String {
    let local = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).map(|utc| utc.with_timezone(&chrono::Local));
    match (local(at), local(now)) {
        (Some(at), Some(now)) if at.date_naive() == now.date_naive() => at.format("%H:%M:%S").to_string(),
        (Some(at), _) => at.format("%Y-%m-%d %H:%M").to_string(),
        (None, _) => at.to_string(),
    }
}

/// A success rate between 0 and 1 as a whole percentage; a dash before the first finished run.
pub fn format_success_rate(rate: Option<f64>) -> String {
    match rate.filter(|rate| rate.is_finite()) {
        Some(rate) => format!("{:.0} %", (rate.clamp(0.0, 1.0) * 100.0).round()),
        None => "\u{2013}".to_string(),
    }
}

/// Why a lane refused a request, and when to try again, in the reader's language.
pub fn job_rejected_message(translate: impl Fn(&str) -> String, rejected: &JobRejectedDto) -> String {
    let reason = match rejected.reason {
        JobRejectReason::QueueFull => translate("JOBS.REJECTED.QUEUE_FULL"),
        JobRejectReason::SourceLimit => translate("JOBS.REJECTED.SOURCE_LIMIT"),
        JobRejectReason::Closed => translate("JOBS.REJECTED.CLOSED"),
        JobRejectReason::Paused => translate("JOBS.REJECTED.PAUSED"),
    }
    .replace("{queued}", &rejected.queued.to_string())
    .replace("{queue_size}", &rejected.queue_size.to_string());
    match rejected.retry_after_secs.filter(|_| rejected.reason != JobRejectReason::Closed) {
        Some(secs) => format!("{reason} {}", translate("JOBS.REJECTED.RETRY_IN").replace("{secs}", &secs.to_string())),
        None => reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_lane_has_its_own_icon_from_the_icon_set() {
        let icons = include_str!("../../../../public/assets/icons.json");
        for lane in shared::model::JOB_LANES {
            let icon = job_lane_icon(lane);
            assert_ne!(icon, job_lane_icon("unknown_lane"), "{lane} falls back to the generic icon");
            assert!(icons.contains(&format!("\"{icon}\"")), "icon {icon} of {lane} is not in icons.json");
        }
        assert!(icons.contains(&format!("\"{}\"", job_lane_icon("unknown_lane"))));
    }

    fn keys(key: &str) -> String {
        match key {
            "JOBS.REJECTED.QUEUE_FULL" => "Queue full ({queued}/{queue_size}).".to_string(),
            "JOBS.REJECTED.SOURCE_LIMIT" => "Source limit ({queued}/{queue_size}).".to_string(),
            "JOBS.REJECTED.CLOSED" => "Closing.".to_string(),
            "JOBS.REJECTED.RETRY_IN" => "Retry in ~{secs} s.".to_string(),
            "JOBS.RESULT.LIBRARY_SCAN" => "{scanned} scanned, +{added} ~{updated} -{removed}".to_string(),
            "JOBS.RESULT.LIBRARY_SCAN_ERRORS" => "{errors} errors".to_string(),
            "JOBS.RESULT.IMDB_ROWS" => "{rows} rows".to_string(),
            "JOBS.RESULT.SKIPPED_REASON" => "Skipped: {reason}".to_string(),
            other => other.to_string(),
        }
    }

    fn job(lane: &str, state: JobState, result: Option<serde_json::Value>) -> JobDto {
        JobDto {
            id: "job-1".to_string(),
            lane: lane.to_string(),
            state,
            source: JobSourceDto::new(JobSourceKind::Api),
            priority: JobPriority::High,
            summary: "work".to_string(),
            resources: Vec::new(),
            exclusive: false,
            position: None,
            queued_at: 0,
            started_at: None,
            finished_at: None,
            expires_at: None,
            wait_ms: None,
            run_ms: None,
            cancel_requested: false,
            cancellable: true,
            merged_requests: 0,
            requested_by: Vec::new(),
            attempt: 1,
            retry_at: None,
            timed_out: false,
            retries_exhausted: false,
            retryable: false,
            progress: None,
            error: None,
            result,
        }
    }

    #[test]
    fn only_a_job_the_server_can_run_again_offers_retry() {
        let mut failed = job("playlist_update", JobState::Failed, None);
        assert!(!job_offers_retry(&failed), "nothing to run it with after a restart");
        failed.retryable = true;
        assert!(job_offers_retry(&failed));
        for state in [JobState::Partial, JobState::Expired, JobState::Cancelled] {
            failed.state = state;
            assert!(job_offers_retry(&failed), "{state:?}");
        }
        for state in [JobState::Succeeded, JobState::Queued, JobState::Running] {
            failed.state = state;
            assert!(!job_offers_retry(&failed), "{state:?}");
        }
    }

    fn lane(name: &str, running: usize, queued: usize, history: Vec<JobDto>) -> JobLaneDto {
        JobLaneDto {
            lane: name.to_string(),
            settings: shared::model::JobLaneConfigDto::default(),
            paused: false,
            queued: (0..queued).map(|_| job(name, JobState::Queued, None)).collect(),
            running: (0..running).map(|_| job(name, JobState::Running, None)).collect(),
            history,
            metrics: shared::model::JobLaneMetricsDto::default(),
        }
    }

    fn finished(name: &str, state: JobState, at: i64) -> JobDto {
        let mut finished = job(name, state, None);
        finished.finished_at = Some(at);
        finished
    }

    #[test]
    fn the_summary_counts_running_waiting_and_the_failures_of_the_last_day() {
        let now = 10 * FAILED_WINDOW_MS;
        let lanes = [
            lane("a", 1, 2, vec![finished("a", JobState::Failed, now - 1000), finished("a", JobState::Succeeded, now)]),
            lane(
                "b",
                0,
                1,
                vec![
                    finished("b", JobState::Failed, now - FAILED_WINDOW_MS - 1),
                    finished("b", JobState::Partial, now),
                ],
            ),
        ];
        let summary = summarize_lanes(&lanes, now);
        assert_eq!(summary, JobsSummary { running: 1, waiting: 3, failed_24h: 1 });
        assert_eq!(summarize_lanes(&lanes[..0], now), JobsSummary::default());
    }

    #[test]
    fn busy_lanes_come_first_and_each_group_keeps_its_order() {
        let lanes = [
            lane("idle-1", 0, 0, vec![]),
            lane("busy-1", 0, 1, vec![]),
            lane("idle-2", 0, 0, vec![]),
            lane("busy-2", 1, 0, vec![]),
        ];
        let names = |view: Vec<&JobLaneDto>| view.into_iter().map(|lane| lane.lane.clone()).collect::<Vec<_>>();
        assert_eq!(names(lanes_in_view(&lanes, None, false)), ["busy-1", "busy-2", "idle-1", "idle-2"]);
        assert_eq!(names(lanes_in_view(&lanes, Some("idle-2"), false)), ["idle-2"]);
        assert_eq!(lanes_in_view(&lanes, Some("nope"), false).len(), 0);
    }

    #[test]
    fn failed_only_keeps_the_lanes_with_a_failure_or_a_retry_waiting() {
        let mut retrying = lane("retrying", 0, 1, vec![]);
        retrying.queued[0].attempt = 2;
        let lanes = [
            lane("quiet", 0, 0, vec![finished("quiet", JobState::Succeeded, 1)]),
            lane("broken", 0, 0, vec![finished("broken", JobState::Failed, 1)]),
            retrying,
        ];
        let names: Vec<_> = lanes_in_view(&lanes, None, true).into_iter().map(|lane| lane.lane.as_str()).collect();
        assert_eq!(names, ["retrying", "broken"]);
    }

    #[test]
    fn every_lane_has_a_title_and_unknown_lanes_keep_their_name() {
        for lane in shared::model::JOB_LANES {
            assert!(job_lane_title_key(lane).is_some_and(|key| key.starts_with("JOBS.LANE.")), "{lane}");
        }
        assert_eq!(job_lane_title(keys, JOB_LANE_LIBRARY_SCAN), "JOBS.LANE.LIBRARY_SCAN");
        assert_eq!(job_lane_title(keys, "epg_refresh"), "epg_refresh");
    }

    #[test]
    fn only_the_maintenance_lanes_run_one_job_at_a_time() {
        assert!(!job_lane_is_serial(JOB_LANE_PLAYLIST_UPDATE));
        assert!(job_lane_is_serial(JOB_LANE_LIBRARY_SCAN));
        assert!(job_lane_is_serial(JOB_LANE_GEOIP_UPDATE));
        assert!(job_lane_is_serial(JOB_LANE_ALIAS_ACCOUNT_CHECK));
        assert!(job_lane_is_serial(JOB_LANE_IMDB_RATINGS_UPDATE));
        assert!(!job_lane_is_serial(JOB_LANE_PLUGIN_TASK), "different plugin tasks run side by side");
        assert!(!job_lane_is_serial("epg_refresh"));
    }

    #[test]
    fn cancel_is_offered_only_for_unfinished_cancellable_jobs_not_already_stopping() {
        assert!(job_offers_cancel(&job(JOB_LANE_LIBRARY_SCAN, JobState::Queued, None)));
        assert!(job_offers_cancel(&job(JOB_LANE_PLAYLIST_UPDATE, JobState::Running, None)));
        assert!(
            job_offers_cancel(&job(JOB_LANE_PLUGIN_TASK, JobState::Running, None)),
            "a running task can be stopped"
        );

        let scan = JobDto { cancellable: false, ..job(JOB_LANE_LIBRARY_SCAN, JobState::Running, None) };
        assert!(!job_offers_cancel(&scan), "a running scan cannot be stopped midway");

        let stopping = JobDto { cancel_requested: true, ..job(JOB_LANE_PLAYLIST_UPDATE, JobState::Running, None) };
        assert!(!job_offers_cancel(&stopping));
        assert!(!job_offers_cancel(&job(JOB_LANE_PLAYLIST_UPDATE, JobState::Succeeded, None)));
    }

    #[test]
    fn a_library_scan_result_reads_as_file_counts() {
        let result = serde_json::json!({
            "files_scanned": 120, "groups_scanned": 4, "files_added": 3,
            "files_updated": 2, "files_removed": 1, "errors": 0
        });
        let scan = job(JOB_LANE_LIBRARY_SCAN, JobState::Succeeded, Some(result));
        assert_eq!(job_result_summary(keys, &scan).as_deref(), Some("120 scanned, +3 ~2 -1"));

        let result = serde_json::json!({ "files_scanned": 9, "files_added": 0, "errors": 2 });
        let scan = job(JOB_LANE_LIBRARY_SCAN, JobState::Partial, Some(result));
        assert_eq!(job_result_summary(keys, &scan).as_deref(), Some("9 scanned, +0 ~0 -0 \u{b7} 2 errors"));
    }

    #[test]
    fn an_imdb_result_reads_as_rows_and_a_failure_as_its_kind() {
        let imdb = job(JOB_LANE_IMDB_RATINGS_UPDATE, JobState::Succeeded, Some(serde_json::json!({ "rows": 1_500 })));
        assert_eq!(job_result_summary(keys, &imdb).as_deref(), Some("1500 rows"));

        for (kind, key) in [
            ("disabled", "JOBS.RESULT.ERROR_KIND.DISABLED"),
            ("download_failed", "JOBS.RESULT.ERROR_KIND.DOWNLOAD_FAILED"),
            ("already_running", "JOBS.RESULT.ERROR_KIND.ALREADY_RUNNING"),
            ("scan_failed", "JOBS.RESULT.ERROR_KIND.SCAN_FAILED"),
            ("skipped", "JOBS.RESULT.ERROR_KIND.SKIPPED"),
            ("unknown", "JOBS.RESULT.ERROR_KIND.UNKNOWN"),
            ("failed", "JOBS.RESULT.ERROR_KIND.FAILED"),
            ("something_new", "JOBS.RESULT.ERROR_KIND.FAILED"),
        ] {
            let failed = job(JOB_LANE_GEOIP_UPDATE, JobState::Failed, Some(serde_json::json!({ "error_kind": kind })));
            assert_eq!(job_result_summary(keys, &failed).as_deref(), Some(key), "{kind}");
        }
    }

    fn plugin_run(summary: Option<&str>, error: Option<&str>) -> serde_json::Value {
        let run = PluginTaskRunDto {
            plugin: "epg-sync".to_string(),
            task: "refresh".to_string(),
            started_at: 1_700_000_000,
            duration_ms: 420,
            manual: false,
            summary: summary.map(str::to_string),
            error: error.map(str::to_string),
        };
        serde_json::to_value(run).unwrap_or_default()
    }

    #[test]
    fn a_plugin_task_result_reads_as_what_the_task_reported() {
        let ran = job(JOB_LANE_PLUGIN_TASK, JobState::Succeeded, Some(plugin_run(Some("12 channels synced"), None)));
        assert_eq!(job_result_summary(keys, &ran).as_deref(), Some("12 channels synced"));

        let quiet = job(JOB_LANE_PLUGIN_TASK, JobState::Succeeded, Some(plugin_run(Some("  "), None)));
        assert_eq!(job_result_summary(keys, &quiet), None, "a blank summary is not worth a line");
    }

    #[test]
    fn a_failed_plugin_task_shows_its_error_once() {
        let mut failed = job(JOB_LANE_PLUGIN_TASK, JobState::Failed, Some(plugin_run(None, Some("deadline exceeded"))));
        assert_eq!(job_result_summary(keys, &failed).as_deref(), Some("deadline exceeded"));
        assert_eq!(job_error_text(&failed), None);

        // The server also puts the run's error on the job; then the error line alone says it.
        failed.error = Some("deadline exceeded".to_string());
        assert_eq!(job_result_summary(keys, &failed), None);
        assert_eq!(job_error_text(&failed), Some("deadline exceeded"));
    }

    #[test]
    fn a_plugin_task_that_did_not_start_says_why() {
        let result = serde_json::json!({ "error_kind": "skipped", "reason": "the previous run is still going" });
        let skipped = JobDto {
            error: Some("Skipped: the previous run is still going".to_string()),
            ..job(JOB_LANE_PLUGIN_TASK, JobState::Cancelled, Some(result))
        };
        assert_eq!(job_result_summary(keys, &skipped).as_deref(), Some("Skipped: the previous run is still going"));
        assert_eq!(job_error_text(&skipped), None, "the result line already gives the reason");

        let no_reason = JobDto {
            error: Some("Skipped".to_string()),
            ..job(JOB_LANE_PLUGIN_TASK, JobState::Cancelled, Some(serde_json::json!({ "error_kind": "skipped" })))
        };
        assert_eq!(job_result_summary(keys, &no_reason).as_deref(), Some("JOBS.RESULT.ERROR_KIND.SKIPPED"));
        assert_eq!(job_error_text(&no_reason), Some("Skipped"));

        let unknown = JobDto {
            error: Some("no plugin `gone`".to_string()),
            ..job(JOB_LANE_PLUGIN_TASK, JobState::Failed, Some(serde_json::json!({ "error_kind": "unknown" })))
        };
        assert_eq!(job_result_summary(keys, &unknown).as_deref(), Some("JOBS.RESULT.ERROR_KIND.UNKNOWN"));
        assert_eq!(job_error_text(&unknown), Some("no plugin `gone`"));
    }

    #[test]
    fn a_job_error_line_skips_blank_errors() {
        let blank = JobDto { error: Some("  ".to_string()), ..job(JOB_LANE_GEOIP_UPDATE, JobState::Failed, None) };
        assert_eq!(job_error_text(&blank), None);
        let failed = JobDto { error: Some("boom".to_string()), ..job(JOB_LANE_GEOIP_UPDATE, JobState::Failed, None) };
        assert_eq!(job_error_text(&failed), Some("boom"));
    }

    #[test]
    fn a_job_without_a_readable_result_has_no_summary() {
        assert_eq!(job_result_summary(keys, &job(JOB_LANE_GEOIP_UPDATE, JobState::Succeeded, None)), None);
        let playlist = job(JOB_LANE_PLAYLIST_UPDATE, JobState::Succeeded, Some(serde_json::json!({ "rows": 3 })));
        assert_eq!(job_result_summary(keys, &playlist), None);
        let odd = job(JOB_LANE_LIBRARY_SCAN, JobState::Succeeded, Some(serde_json::json!({ "files": 3 })));
        assert_eq!(job_result_summary(keys, &odd), None);
        let not_a_run = job(JOB_LANE_PLUGIN_TASK, JobState::Succeeded, Some(serde_json::json!({ "rows": 3 })));
        assert_eq!(job_result_summary(keys, &not_a_run), None);
    }

    fn rejected(reason: JobRejectReason, retry_after_secs: Option<u64>) -> JobRejectedDto {
        JobRejectedDto {
            error: "refused".to_string(),
            reason,
            lane: "playlist_update".to_string(),
            queued: 16,
            queue_size: 16,
            retry_after_secs,
        }
    }

    #[test]
    fn a_rejection_says_why_and_when_to_retry() {
        assert_eq!(
            job_rejected_message(keys, &rejected(JobRejectReason::QueueFull, Some(30))),
            "Queue full (16/16). Retry in ~30 s."
        );
        assert_eq!(job_rejected_message(keys, &rejected(JobRejectReason::SourceLimit, None)), "Source limit (16/16).");
        assert_eq!(job_rejected_message(keys, &rejected(JobRejectReason::Closed, Some(5))), "Closing.");
    }

    #[test]
    fn durations_pick_a_readable_unit() {
        assert_eq!(format_duration_ms(850), "850 ms");
        assert_eq!(format_duration_ms(12_400), "12 s");
        assert_eq!(format_duration_ms(185_000), "3m 05s");
        assert_eq!(format_duration_ms(3_720_000), "1h 02m");
    }

    #[test]
    fn spans_never_go_negative() {
        assert_eq!(span_ms(1_000, 4_500), 3_500);
        assert_eq!(span_ms(4_500, 1_000), 0);
    }

    #[test]
    fn success_rate_is_a_percentage_or_a_dash() {
        assert_eq!(format_success_rate(Some(0.975)), "98 %");
        assert_eq!(format_success_rate(Some(1.0)), "100 %");
        assert_eq!(format_success_rate(None), "\u{2013}");
        assert_eq!(format_success_rate(Some(f64::NAN)), "\u{2013}");
    }

    #[test]
    fn the_source_id_follows_the_kind() {
        let plugin = JobSourceDto::with_id(JobSourceKind::Plugin, "epg-sync");
        assert_eq!(job_source_label(keys, &plugin), "JOBS.SOURCE.PLUGIN \u{b7} epg-sync");
        assert_eq!(job_source_label(keys, &JobSourceDto::new(JobSourceKind::Api)), "JOBS.SOURCE.API");
    }

    #[test]
    fn every_job_word_is_translated_in_every_locale() -> Result<(), serde_json::Error> {
        let locales = [
            ("en", include_str!("../../../../public/assets/i18n/en.json")),
            ("de", include_str!("../../../../public/assets/i18n/de.json")),
            ("fr", include_str!("../../../../public/assets/i18n/fr.json")),
            ("es", include_str!("../../../../public/assets/i18n/es.json")),
            ("tr", include_str!("../../../../public/assets/i18n/tr.json")),
            ("ru", include_str!("../../../../public/assets/i18n/ru.json")),
            ("ar", include_str!("../../../../public/assets/i18n/ar.json")),
        ];
        let mut keys: Vec<&str> = [
            JobState::Queued,
            JobState::Running,
            JobState::Succeeded,
            JobState::Partial,
            JobState::Failed,
            JobState::Cancelled,
            JobState::Expired,
        ]
        .into_iter()
        .map(job_state_key)
        .collect();
        keys.extend(
            [
                JobSourceKind::Api,
                JobSourceKind::Mcp,
                JobSourceKind::MediaServer,
                JobSourceKind::Failover,
                JobSourceKind::Plugin,
                JobSourceKind::Schedule,
                JobSourceKind::Boot,
                JobSourceKind::MetadataTrigger,
                JobSourceKind::System,
            ]
            .into_iter()
            .map(job_source_key),
        );
        keys.extend([JobPriority::Low, JobPriority::Normal, JobPriority::High].into_iter().map(job_priority_key));
        keys.extend([
            "JOBS.REJECTED.QUEUE_FULL",
            "JOBS.REJECTED.SOURCE_LIMIT",
            "JOBS.REJECTED.CLOSED",
            "JOBS.REJECTED.RETRY_IN",
            "LABEL.JOBS_CONFIG",
            "LABEL.JOBS",
            "EXPLANATION.JOB_LANE_CONFIG.MAX_PARALLEL",
            "JOBS.CONFIG.MAX_PARALLEL_INFO",
            "JOBS.CONFIG.SERIAL_LANE_INFO",
            "JOBS.CONFIG.PLUGIN_TASK_LANE_INFO",
            "JOBS.QUEUE.NOT_CANCELLABLE",
            "JOBS.VIEW.NO_LANES",
            "JOBS.RESULT.LIBRARY_SCAN",
            "JOBS.RESULT.LIBRARY_SCAN_ERRORS",
            "JOBS.RESULT.IMDB_ROWS",
            "JOBS.RESULT.SKIPPED_REASON",
        ]);
        keys.extend(shared::model::JOB_LANES.into_iter().filter_map(job_lane_title_key));
        keys.extend(
            ["disabled", "download_failed", "already_running", "scan_failed", "skipped", "unknown", "failed"]
                .into_iter()
                .map(job_error_kind_key),
        );

        for (locale, source) in locales {
            let translations: serde_json::Value = serde_json::from_str(source)?;
            for key in &keys {
                let pointer = format!("/{}", key.replace('.', "/"));
                assert!(
                    translations
                        .pointer(&pointer)
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty()),
                    "missing {key} translation for {locale}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn every_state_has_a_label_and_a_colour() {
        for state in [
            JobState::Queued,
            JobState::Running,
            JobState::Succeeded,
            JobState::Partial,
            JobState::Failed,
            JobState::Cancelled,
            JobState::Expired,
        ] {
            assert!(job_state_key(state).starts_with("JOBS.STATE."));
            assert!(job_state_modifier(state).starts_with("tp__task-status--"));
        }
    }
}
