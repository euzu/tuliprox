//! Selection rules of the Jobs page, kept free of Yew so they can be tested:
//! which shown jobs a caller may select, which of them a regex picks, and
//! how a bulk cancel reports its result. A job is its lane plus its id: the
//! same id in another lane is another job.

use super::job_format::job_offers_cancel;
use shared::model::{JobDto, JobLaneDto};
use std::collections::HashSet;

/// One job: its lane and its id.
pub type JobKey = (String, String);

/// The key of one job.
pub fn job_key(job: &JobDto) -> JobKey { (job.lane.clone(), job.id.clone()) }

/// The field a regex in the Jobs view runs against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobRegexTarget {
    #[default]
    Title,
    Source,
    Lane,
}

impl JobRegexTarget {
    /// The target behind a selector id; an unknown id reads as the title.
    pub fn from_id(id: &str) -> Self {
        match id {
            "source" => Self::Source,
            "lane" => Self::Lane,
            _ => Self::Title,
        }
    }

    /// The selector id of this target.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Source => "source",
            Self::Lane => "lane",
        }
    }

    /// The i18n key of this target's name.
    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Title => "JOBS.SELECTION.TARGET_TITLE",
            Self::Source => "JOBS.SELECTION.TARGET_SOURCE",
            Self::Lane => "JOBS.SELECTION.TARGET_LANE",
        }
    }
}

/// The regex filter the Jobs view shows. The selection keeps it so a stale
/// filter snapshot never drives a bulk action.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobRegexFilter {
    pub pattern: String,
    pub target: JobRegexTarget,
}

/// The jobs a caller may cancel in the shown lanes: waiting or running, still
/// cancellable, in a lane the caller may write. `failed_only` shows only the
/// waiting retries, like the panel; `only_lane` narrows to one lane when set.
pub fn selectable_jobs<'a>(
    lanes: impl IntoIterator<Item = &'a JobLaneDto>,
    can_write_lane: impl Fn(&str) -> bool,
    only_lane: Option<&str>,
    failed_only: bool,
) -> Vec<&'a JobDto> {
    let mut jobs = Vec::new();
    for lane in lanes {
        if only_lane.is_some_and(|only| lane.lane != only) || !can_write_lane(&lane.lane) {
            continue;
        }
        if !failed_only {
            jobs.extend(lane.running.iter().filter(|job| job_offers_cancel(job)));
        }
        jobs.extend(lane.queued.iter().filter(|job| job_offers_cancel(job) && (!failed_only || job.attempt > 1)));
    }
    jobs
}

/// The keys of [`selectable_jobs`].
pub fn selectable_job_keys<'a>(
    lanes: impl IntoIterator<Item = &'a JobLaneDto>,
    can_write_lane: impl Fn(&str) -> bool,
    only_lane: Option<&str>,
    failed_only: bool,
) -> Vec<JobKey> {
    selectable_jobs(lanes, can_write_lane, only_lane, failed_only).into_iter().map(job_key).collect()
}

/// The words of one job a regex can run against, as the row shows them. The
/// lane text holds the lane id and its translated title, so either matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobMatchText {
    pub key: JobKey,
    pub title: String,
    pub source: String,
    pub lane: String,
}

/// The match text of one job.
pub fn job_match_text(job: &JobDto, lane_title: &str, source_label: &str) -> JobMatchText {
    JobMatchText {
        key: job_key(job),
        title: job.summary.clone(),
        source: source_label.to_string(),
        lane: format!("{} {lane_title}", job.lane),
    }
}

/// Whether `text` matches `regex` at `target`.
pub fn job_matches_regex(text: &JobMatchText, target: JobRegexTarget, regex: &regex::Regex) -> bool {
    let haystack = match target {
        JobRegexTarget::Title => &text.title,
        JobRegexTarget::Source => &text.source,
        JobRegexTarget::Lane => &text.lane,
    };
    regex.is_match(haystack)
}

/// The keys of the texts `regex` matches at `target`, in input order.
pub fn matching_job_keys(texts: &[JobMatchText], target: JobRegexTarget, regex: &regex::Regex) -> Vec<JobKey> {
    texts.iter().filter(|text| job_matches_regex(text, target, regex)).map(|text| text.key.clone()).collect()
}

/// Whether every key of a shown section is selected. An empty section never
/// reads as selected.
pub fn section_all_selected(selected: &HashSet<JobKey>, section_keys: &[JobKey]) -> bool {
    !section_keys.is_empty() && section_keys.iter().all(|key| selected.contains(key))
}

/// What one bulk cancel request ended in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The server accepted the cancel.
    Cancelled,
    /// The job finished or left the queue before the request landed.
    Gone,
    /// The request failed for another reason.
    Failed,
}

/// The cancelled and could-not-be-cancelled counts of a bulk cancel. A job
/// that finished in the meantime counts as could not be cancelled, never as
/// a failure of the whole action: the rest still ran.
pub fn tally_cancel_outcomes(outcomes: &[CancelOutcome]) -> (usize, usize) {
    let cancelled = outcomes.iter().filter(|outcome| **outcome == CancelOutcome::Cancelled).count();
    (cancelled, outcomes.len() - cancelled)
}

/// How a bulk cancel toast speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkCancelToast {
    Success,
    Partial,
    Failed,
}

/// The i18n key and toast kind of a bulk cancel that cancelled `cancelled`
/// of `total` jobs.
pub fn bulk_cancel_message(cancelled: usize, total: usize) -> (&'static str, BulkCancelToast) {
    let failed = total.saturating_sub(cancelled);
    if cancelled > 0 && failed == 0 {
        ("JOBS.SELECTION.CANCEL_RESULT_ALL", BulkCancelToast::Success)
    } else if cancelled > 0 {
        ("JOBS.SELECTION.CANCEL_RESULT_PARTIAL", BulkCancelToast::Partial)
    } else {
        ("JOBS.SELECTION.CANCEL_RESULT_NONE", BulkCancelToast::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{JobLaneConfigDto, JobLaneMetricsDto, JobPriority, JobSourceDto, JobSourceKind, JobState};

    fn job(lane: &str, id: &str, state: JobState) -> JobDto {
        JobDto {
            id: id.to_string(),
            lane: lane.to_string(),
            state,
            source: JobSourceDto::new(JobSourceKind::Api),
            priority: JobPriority::Normal,
            summary: format!("work on {id}"),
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
            result: None,
        }
    }

    fn lane(name: &str, running: Vec<JobDto>, queued: Vec<JobDto>) -> JobLaneDto {
        JobLaneDto {
            lane: name.to_string(),
            settings: JobLaneConfigDto::default(),
            paused: false,
            queued,
            running,
            history: Vec::new(),
            metrics: JobLaneMetricsDto::default(),
        }
    }

    fn key(lane: &str, id: &str) -> JobKey { (lane.to_string(), id.to_string()) }

    #[test]
    fn a_job_key_is_its_lane_and_id() {
        let a = job("playlist_update", "j1", JobState::Queued);
        let b = job("library_scan", "j1", JobState::Queued);
        assert_eq!(job_key(&a), key("playlist_update", "j1"));
        assert_ne!(job_key(&a), job_key(&b), "the same id in another lane is another job");
    }

    #[test]
    fn only_cancellable_unfinished_jobs_of_writable_lanes_are_selectable() {
        let mut stopping = job("playlist_update", "run2", JobState::Running);
        stopping.cancel_requested = true;
        let mut stuck = job("playlist_update", "run3", JobState::Running);
        stuck.cancellable = false;
        let finished = job("playlist_update", "done", JobState::Succeeded);
        let lanes = [
            lane(
                "playlist_update",
                vec![job("playlist_update", "run1", JobState::Running), stopping, stuck],
                vec![job("playlist_update", "wait1", JobState::Queued), finished],
            ),
            lane("library_scan", vec![], vec![job("library_scan", "wait2", JobState::Queued)]),
        ];
        assert_eq!(
            selectable_job_keys(&lanes, |lane| lane == "playlist_update", None, false),
            vec![key("playlist_update", "run1"), key("playlist_update", "wait1")]
        );
        assert_eq!(
            selectable_job_keys(&lanes, |_| true, None, false),
            vec![key("playlist_update", "run1"), key("playlist_update", "wait1"), key("library_scan", "wait2")]
        );
        assert_eq!(
            selectable_job_keys(&lanes, |_| true, Some("library_scan"), false),
            vec![key("library_scan", "wait2")]
        );
        assert_eq!(selectable_job_keys(&lanes, |_| false, None, false), Vec::<JobKey>::new());
    }

    #[test]
    fn failed_only_keeps_only_the_waiting_retries() {
        let mut retry = job("playlist_update", "wait2", JobState::Queued);
        retry.attempt = 2;
        let lanes = [lane(
            "playlist_update",
            vec![job("playlist_update", "run1", JobState::Running)],
            vec![job("playlist_update", "wait1", JobState::Queued), retry],
        )];
        assert_eq!(
            selectable_job_keys(&lanes, |_| true, None, true),
            vec![key("playlist_update", "wait2")],
            "the panel hides running jobs and first attempts under failed only"
        );
    }

    #[test]
    fn regex_targets_match_title_source_and_lane() {
        let mut job = job("library_scan", "j1", JobState::Queued);
        job.summary = "Scan the media library".to_string();
        let text = job_match_text(&job, "Library scans", "Schedule - nightly");
        let by_title = regex::Regex::new("media").unwrap();
        let by_source = regex::Regex::new("nightly").unwrap();
        let by_lane_title = regex::Regex::new("Library").unwrap();
        let by_lane_id = regex::Regex::new("library_scan").unwrap();
        assert!(job_matches_regex(&text, JobRegexTarget::Title, &by_title));
        assert!(!job_matches_regex(&text, JobRegexTarget::Title, &by_source));
        assert!(job_matches_regex(&text, JobRegexTarget::Source, &by_source));
        assert!(!job_matches_regex(&text, JobRegexTarget::Source, &by_title));
        assert!(job_matches_regex(&text, JobRegexTarget::Lane, &by_lane_title));
        assert!(job_matches_regex(&text, JobRegexTarget::Lane, &by_lane_id));
        assert!(!job_matches_regex(&text, JobRegexTarget::Lane, &by_source));
    }

    #[test]
    fn matching_keys_keep_input_order_and_skip_misses() {
        let texts = vec![
            job_match_text(&job("a", "1", JobState::Queued), "A", "Api"),
            job_match_text(&job("a", "2", JobState::Queued), "A", "Api"),
            job_match_text(&job("b", "1", JobState::Queued), "B", "Api"),
        ];
        let regex = regex::Regex::new("work on 1").unwrap();
        assert_eq!(matching_job_keys(&texts, JobRegexTarget::Title, &regex), vec![key("a", "1"), key("b", "1")]);
        let none = regex::Regex::new("zzz").unwrap();
        assert_eq!(matching_job_keys(&texts, JobRegexTarget::Title, &none), Vec::<JobKey>::new());
    }

    #[test]
    fn regex_target_ids_round_trip() {
        for target in [JobRegexTarget::Title, JobRegexTarget::Source, JobRegexTarget::Lane] {
            assert_eq!(JobRegexTarget::from_id(target.id()), target);
        }
        assert_eq!(JobRegexTarget::from_id("other"), JobRegexTarget::Title);
        assert_eq!(JobRegexTarget::from_id(""), JobRegexTarget::Title);
    }

    #[test]
    fn a_section_reads_selected_only_when_nonempty_and_full() {
        let selected: HashSet<JobKey> = [key("a", "1"), key("a", "2")].into_iter().collect();
        assert!(!section_all_selected(&selected, &[]));
        assert!(!section_all_selected(&selected, &[key("a", "1"), key("a", "3")]));
        assert!(section_all_selected(&selected, &[key("a", "1"), key("a", "2")]));
    }

    #[test]
    fn tally_counts_gone_and_failed_as_could_not_be_cancelled() {
        use CancelOutcome::{Cancelled, Failed, Gone};
        assert_eq!(tally_cancel_outcomes(&[]), (0, 0));
        assert_eq!(tally_cancel_outcomes(&[Cancelled, Cancelled]), (2, 0));
        assert_eq!(tally_cancel_outcomes(&[Cancelled, Gone, Failed, Cancelled]), (2, 2));
        assert_eq!(tally_cancel_outcomes(&[Gone]), (0, 1));
    }

    #[test]
    fn bulk_message_follows_how_many_were_cancelled() {
        assert_eq!(bulk_cancel_message(3, 3), ("JOBS.SELECTION.CANCEL_RESULT_ALL", BulkCancelToast::Success));
        assert_eq!(bulk_cancel_message(1, 1), ("JOBS.SELECTION.CANCEL_RESULT_ALL", BulkCancelToast::Success));
        assert_eq!(bulk_cancel_message(2, 3), ("JOBS.SELECTION.CANCEL_RESULT_PARTIAL", BulkCancelToast::Partial));
        assert_eq!(bulk_cancel_message(0, 3), ("JOBS.SELECTION.CANCEL_RESULT_NONE", BulkCancelToast::Failed));
        assert_eq!(bulk_cancel_message(0, 0), ("JOBS.SELECTION.CANCEL_RESULT_NONE", BulkCancelToast::Failed));
    }
}
