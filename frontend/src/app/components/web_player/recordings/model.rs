use super::super::{
    progress::{
        is_watched_position, progress_list_complete, progress_percent_clamped, resume_position_secs, PlayProgressTarget,
    },
    titles::PlayRequest,
};
use shared::model::{RecordingKind, RecordingTaskDto, TransferStatusDto, WatchProgressDto, WatchProgressKind};
use std::{collections::HashMap, rc::Rc};

/// Kind filter of the recordings page. Live captures show only under `All`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordingFilter {
    #[default]
    All,
    Movies,
    Series,
}

impl RecordingFilter {
    pub const fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Movies => "movies",
            Self::Series => "series",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "all" => Some(Self::All),
            "movies" => Some(Self::Movies),
            "series" => Some(Self::Series),
            _ => None,
        }
    }

    pub const fn matches(self, kind: RecordingKind) -> bool {
        match self {
            Self::All => true,
            Self::Movies => matches!(kind, RecordingKind::Vod),
            Self::Series => matches!(kind, RecordingKind::Series),
        }
    }
}

/// Revision fence for snapshot answers. A refresh resets the fence so the
/// answer to the new request counts even when the server revision has not
/// moved; an older revision arriving after a newer one is dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotGuard {
    seen_revision: Option<u64>,
}

impl SnapshotGuard {
    pub const fn new() -> Self { Self { seen_revision: None } }

    pub fn reset(&mut self) { self.seen_revision = None; }

    /// Whether a snapshot with this revision may replace the shown list.
    /// Equal revisions count: byte progress can advance on one revision.
    pub fn accept(&mut self, revision: u64) -> bool {
        if self.seen_revision.is_some_and(|seen| revision < seen) {
            return false;
        }
        self.seen_revision = Some(revision);
        true
    }
}

/// The recordings of a new snapshot. Unchanged ones keep their `Rc`, so their cards are not drawn again
/// while a running recording reports its progress.
pub fn merge_tasks(previous: &[Rc<RecordingTaskDto>], incoming: &[RecordingTaskDto]) -> Vec<Rc<RecordingTaskDto>> {
    let known: HashMap<&str, &Rc<RecordingTaskDto>> = previous.iter().map(|task| (task.id.as_str(), task)).collect();
    incoming
        .iter()
        .filter(|task| is_shown(task))
        .map(|task| match known.get(task.id.as_str()) {
            Some(held) if ***held == *task => Rc::clone(held),
            _ => Rc::new(task.clone()),
        })
        .collect()
}

/// The list split for display: running recordings first, finished ones after.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecordingSections {
    pub running: Rc<Vec<Rc<RecordingTaskDto>>>,
    pub finished: Rc<Vec<Rc<RecordingTaskDto>>>,
}

impl RecordingSections {
    pub fn is_empty(&self) -> bool { self.running.is_empty() && self.finished.is_empty() }
}

pub const fn is_running(task: &RecordingTaskDto) -> bool { matches!(task.status, TransferStatusDto::Running) }

pub const fn is_finished(task: &RecordingTaskDto) -> bool { matches!(task.status, TransferStatusDto::Completed) }

/// Only running and finished recordings are shown. Failed and cancelled
/// ones never reach the page, and neither do the ones still waiting.
pub const fn is_shown(task: &RecordingTaskDto) -> bool { is_running(task) || is_finished(task) }

/// The moment a card is dated and sorted by: completion first, then the
/// programme window, then the scheduled window.
pub fn display_ts(task: &RecordingTaskDto) -> Option<i64> {
    task.completed_at.or(task.program_start).or(task.scheduled_start)
}

/// Window length in seconds: the scheduled window first, then the programme
/// window. `None` when neither window is usable or does not fit `u32`.
pub fn duration_secs(task: &RecordingTaskDto) -> Option<u32> {
    window_secs(task.scheduled_start, task.scheduled_end).or_else(|| window_secs(task.program_start, task.program_end))
}

fn window_secs(start: Option<i64>, end: Option<i64>) -> Option<u32> {
    let span = u64::try_from(end?.checked_sub(start?)?).ok()?;
    u32::try_from(span).ok()
}

/// Card size: the known total when present, else the bytes transferred.
pub fn size_bytes(task: &RecordingTaskDto) -> u64 { task.total_bytes.unwrap_or(task.transferred_bytes) }

/// The programme title when set, else the task title.
pub fn headline(task: &RecordingTaskDto) -> String {
    match task.program_title.as_deref().map(str::trim) {
        Some(title) if !title.is_empty() => title.to_string(),
        _ => task.title.clone(),
    }
}

/// The channel name, blank names dropped.
pub fn channel_label(task: &RecordingTaskDto) -> Option<String> {
    task.channel_name.as_deref().map(str::trim).filter(|name| !name.is_empty()).map(str::to_string)
}

/// Case-insensitive substring match over title, programme title and channel.
/// A blank query matches everything.
pub fn matches_search(task: &RecordingTaskDto, query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    let channel = task.channel_name.as_deref().unwrap_or_default();
    let programme = task.program_title.as_deref().unwrap_or_default();
    task.title.to_lowercase().contains(&needle)
        || programme.to_lowercase().contains(&needle)
        || channel.to_lowercase().contains(&needle)
}

/// Clock form of a length: `m:ss` under an hour, `h:mm:ss` from an hour up.
pub fn format_duration(secs: u32) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Newest first. The timestamp decides; the id (which starts with a
/// fixed-width creation stamp) breaks ties. Undated cards go last.
fn compare_newest_first(a: &RecordingTaskDto, b: &RecordingTaskDto) -> std::cmp::Ordering {
    display_ts(b).cmp(&display_ts(a)).then_with(|| b.id.cmp(&a.id))
}

fn sorted_group(mut items: Vec<Rc<RecordingTaskDto>>) -> Rc<Vec<Rc<RecordingTaskDto>>> {
    items.sort_by(|a, b| compare_newest_first(a, b));
    Rc::new(items)
}

/// Splits the shown recordings into the running group and the finished one,
/// each narrowed by kind filter and search text and sorted newest first.
pub fn partition_recordings(tasks: &[Rc<RecordingTaskDto>], filter: RecordingFilter, query: &str) -> RecordingSections {
    let mut running = Vec::new();
    let mut finished = Vec::new();
    for task in tasks {
        if !is_shown(task) || !filter.matches(task.kind) || !matches_search(task, query) {
            continue;
        }
        if is_running(task) {
            running.push(Rc::clone(task));
        } else {
            finished.push(Rc::clone(task));
        }
    }
    RecordingSections { running: sorted_group(running), finished: sorted_group(finished) }
}

/// Bar share of a recording card. A finished recording (watched flag, or in
/// the last 5% like a movie) shows no bar, and neither do an unseen
/// recording or one without a known length.
pub fn recording_progress_percent(dto: &WatchProgressDto) -> Option<u32> {
    if dto.watched || dto.position_secs == 0 || is_watched_position(dto.position_secs, dto.duration_secs, false) {
        return None;
    }
    progress_percent_clamped(dto.position_secs, dto.duration_secs)
}

/// Load state of the recording positions list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordingProgressState {
    /// Positions are being reloaded or could not be loaded yet; every entry is unknown.
    #[default]
    Loading,
    /// Loaded, but a missing entry stays unknown (capped list or an open save).
    Partial,
    /// Loaded in full; a missing entry was never watched.
    Complete,
}

/// Computes the load state for a fetched positions list.
pub const fn recording_progress_state(saves_finished: bool, received: usize) -> RecordingProgressState {
    if saves_finished && progress_list_complete(received) {
        RecordingProgressState::Complete
    } else {
        RecordingProgressState::Partial
    }
}

/// Start position for the primary button: the resume position of a stored
/// entry once loaded, `0` once a complete load proved there is none, `None` while unknown.
pub fn recording_resume_secs(dto: Option<&WatchProgressDto>, state: RecordingProgressState) -> Option<u32> {
    match state {
        RecordingProgressState::Loading => None,
        RecordingProgressState::Partial => {
            dto.map(|dto| resume_position_secs(dto.position_secs, dto.duration_secs, dto.watched))
        }
        RecordingProgressState::Complete => {
            dto.map_or(Some(0), |dto| Some(resume_position_secs(dto.position_secs, dto.duration_secs, dto.watched)))
        }
    }
}

/// Play request carrying the recording progress coordinates. `from_beginning`
/// forces the start; otherwise the stored position decides.
pub fn recording_play_request(
    task: &RecordingTaskDto,
    dto: Option<&WatchProgressDto>,
    state: RecordingProgressState,
    from_beginning: bool,
) -> PlayRequest {
    let start_secs = if from_beginning { Some(0) } else { recording_resume_secs(dto, state) };
    PlayRequest::recording(
        task.id.clone(),
        headline(task),
        task.vod_id.map(|item_id| PlayProgressTarget {
            kind: WatchProgressKind::Recording,
            item_id,
            series_id: None,
            start_secs,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{RecordingAllowedActions, RecordingVisibility, TaskPriorityDto};

    fn task(id: &str, status: TransferStatusDto, kind: RecordingKind) -> RecordingTaskDto {
        RecordingTaskDto {
            id: id.to_string(),
            title: format!("Title {id}"),
            kind,
            priority: TaskPriorityDto::Normal,
            status,
            retry_attempts: 0,
            transferred_bytes: 0,
            total_bytes: None,
            next_retry_at: None,
            error: None,
            restart_from_beginning_required: false,
            owner_id: None,
            visibility: RecordingVisibility::Private,
            channel_id: None,
            channel_name: None,
            program_title: None,
            program_start: None,
            program_end: None,
            scheduled_start: None,
            scheduled_end: None,
            pre_roll_secs: 0,
            post_roll_secs: 0,
            completed_at: None,
            filename: None,
            vod_id: None,
            epg: None,
            rule_id: None,
            occurrence_key: None,
            allowed_actions: RecordingAllowedActions::default(),
        }
    }

    fn finished(id: &str, kind: RecordingKind, completed_at: i64) -> RecordingTaskDto {
        let mut item = task(id, TransferStatusDto::Completed, kind);
        item.completed_at = Some(completed_at);
        item
    }

    fn rc(items: Vec<RecordingTaskDto>) -> Vec<Rc<RecordingTaskDto>> { items.into_iter().map(Rc::new).collect() }

    fn ids(items: &[Rc<RecordingTaskDto>]) -> Vec<&str> { items.iter().map(|item| item.id.as_str()).collect() }

    #[test]
    fn filter_ids_round_trip_and_unknown_is_none() {
        for filter in [RecordingFilter::All, RecordingFilter::Movies, RecordingFilter::Series] {
            assert_eq!(RecordingFilter::from_id(filter.id()), Some(filter));
        }
        assert_eq!(RecordingFilter::from_id("everything"), None);
        assert_eq!(RecordingFilter::default(), RecordingFilter::All);
    }

    #[test]
    fn filter_matches_movie_and_series_kinds_only() {
        assert!(RecordingFilter::All.matches(RecordingKind::Live));
        assert!(RecordingFilter::All.matches(RecordingKind::Vod));
        assert!(RecordingFilter::All.matches(RecordingKind::Series));
        assert!(RecordingFilter::Movies.matches(RecordingKind::Vod));
        assert!(!RecordingFilter::Movies.matches(RecordingKind::Series));
        assert!(!RecordingFilter::Movies.matches(RecordingKind::Live));
        assert!(RecordingFilter::Series.matches(RecordingKind::Series));
        assert!(!RecordingFilter::Series.matches(RecordingKind::Vod));
        assert!(!RecordingFilter::Series.matches(RecordingKind::Live));
    }

    #[test]
    fn guard_drops_older_revisions_and_keeps_equal_ones() {
        let mut guard = SnapshotGuard::new();
        assert!(guard.accept(7));
        assert!(!guard.accept(6));
        assert!(guard.accept(7), "progress can advance on the same revision");
        assert!(guard.accept(8));
        assert!(!guard.accept(7));
    }

    #[test]
    fn guard_reset_lets_the_same_revision_through_again() {
        let mut guard = SnapshotGuard::new();
        assert!(guard.accept(7));
        guard.reset();
        assert!(guard.accept(7));
        assert!(!guard.accept(6));
    }

    #[test]
    fn partition_shows_only_running_and_completed() {
        let mut failed = finished("failed", RecordingKind::Vod, 500);
        failed.status = TransferStatusDto::Failed;
        let mut cancelled = finished("cancelled", RecordingKind::Vod, 600);
        cancelled.status = TransferStatusDto::Cancelled;
        let queued = task("queued", TransferStatusDto::Queued, RecordingKind::Vod);
        let paused = task("paused", TransferStatusDto::Paused, RecordingKind::Series);
        let scheduled = task("scheduled", TransferStatusDto::Scheduled, RecordingKind::Live);
        let running = task("running", TransferStatusDto::Running, RecordingKind::Live);
        let done = finished("done", RecordingKind::Vod, 100);
        let sections = partition_recordings(
            &rc(vec![failed, cancelled, queued, paused, scheduled, running, done]),
            RecordingFilter::All,
            "",
        );
        assert_eq!(ids(&sections.running), ["running"]);
        assert_eq!(ids(&sections.finished), ["done"]);
    }

    #[test]
    fn partition_sorts_newest_first_with_id_tiebreak_and_undated_last() {
        let undated = task("undated", TransferStatusDto::Completed, RecordingKind::Vod);
        let tie_low = finished("2026-a", RecordingKind::Vod, 300);
        let tie_high = finished("2026-b", RecordingKind::Vod, 300);
        let newest = finished("newest", RecordingKind::Series, 900);
        let oldest = finished("oldest", RecordingKind::Live, 100);
        let sections =
            partition_recordings(&rc(vec![undated, tie_low, oldest, newest, tie_high]), RecordingFilter::All, "");
        assert_eq!(ids(&sections.finished), ["newest", "2026-b", "2026-a", "oldest", "undated"]);
    }

    #[test]
    fn partition_applies_kind_filter_in_both_groups() {
        let running_movie = task("run-movie", TransferStatusDto::Running, RecordingKind::Vod);
        let running_series = task("run-series", TransferStatusDto::Running, RecordingKind::Series);
        let done_live = finished("done-live", RecordingKind::Live, 10);
        let done_series = finished("done-series", RecordingKind::Series, 20);
        let items = rc(vec![running_movie, running_series, done_live, done_series]);

        let movies = partition_recordings(&items, RecordingFilter::Movies, "");
        assert_eq!(ids(&movies.running), ["run-movie"]);
        assert!(movies.finished.is_empty());

        let series = partition_recordings(&items, RecordingFilter::Series, "");
        assert_eq!(ids(&series.running), ["run-series"]);
        assert_eq!(ids(&series.finished), ["done-series"]);

        let all = partition_recordings(&items, RecordingFilter::All, "");
        assert_eq!(all.running.len(), 2);
        assert_eq!(all.finished.len(), 2);
    }

    #[test]
    fn search_matches_title_programme_and_channel_case_insensitively() {
        let mut item = finished("one", RecordingKind::Series, 10);
        item.title = "Task Name".to_string();
        item.program_title = Some("Evening Show".to_string());
        item.channel_name = Some("Channel One".to_string());
        assert!(matches_search(&item, "task name"));
        assert!(matches_search(&item, "EVENING"));
        assert!(matches_search(&item, "channel one"));
        assert!(matches_search(&item, "  show  "));
        assert!(!matches_search(&item, "movie"));
        assert!(matches_search(&item, ""));
        assert!(matches_search(&item, "   "));
    }

    #[test]
    fn partition_search_narrows_both_groups() {
        let mut running = task("run", TransferStatusDto::Running, RecordingKind::Vod);
        running.title = "Alpha Film".to_string();
        let mut done = finished("done", RecordingKind::Vod, 10);
        done.title = "Beta Film".to_string();
        let sections = partition_recordings(&rc(vec![running, done]), RecordingFilter::All, "beta");
        assert!(sections.running.is_empty());
        assert_eq!(ids(&sections.finished), ["done"]);
    }

    #[test]
    fn display_ts_prefers_completion_then_programme_then_schedule() {
        let mut item = task("one", TransferStatusDto::Completed, RecordingKind::Live);
        item.scheduled_start = Some(100);
        item.program_start = Some(200);
        item.completed_at = Some(300);
        assert_eq!(display_ts(&item), Some(300));
        item.completed_at = None;
        assert_eq!(display_ts(&item), Some(200));
        item.program_start = None;
        assert_eq!(display_ts(&item), Some(100));
        item.scheduled_start = None;
        assert_eq!(display_ts(&item), None);
    }

    #[test]
    fn duration_prefers_schedule_then_programme_and_drops_overflow() {
        let mut item = task("one", TransferStatusDto::Completed, RecordingKind::Live);
        item.scheduled_start = Some(0);
        item.scheduled_end = Some(3600);
        item.program_start = Some(0);
        item.program_end = Some(1800);
        assert_eq!(duration_secs(&item), Some(3600));
        item.scheduled_end = None;
        assert_eq!(duration_secs(&item), Some(1800));
        item.program_end = None;
        assert_eq!(duration_secs(&item), None);
        item.scheduled_start = Some(0);
        item.scheduled_end = Some(5_000_000_000);
        assert_eq!(duration_secs(&item), None, "a window past u32 seconds has no duration");
    }

    #[test]
    fn duration_drops_a_backwards_programme_window() {
        let mut item = task("one", TransferStatusDto::Completed, RecordingKind::Vod);
        item.program_start = Some(500);
        item.program_end = Some(100);
        assert_eq!(duration_secs(&item), None);
    }

    #[test]
    fn duration_falls_back_when_the_scheduled_window_is_backwards() {
        let mut item = task("one", TransferStatusDto::Completed, RecordingKind::Live);
        item.scheduled_start = Some(500);
        item.scheduled_end = Some(100);
        item.program_start = Some(0);
        item.program_end = Some(1800);
        assert_eq!(duration_secs(&item), Some(1800));
    }

    #[test]
    fn size_uses_total_when_known_else_transferred() {
        let mut item = task("one", TransferStatusDto::Completed, RecordingKind::Vod);
        item.transferred_bytes = 40;
        assert_eq!(size_bytes(&item), 40);
        item.total_bytes = Some(50);
        assert_eq!(size_bytes(&item), 50);
    }

    #[test]
    fn headline_and_channel_drop_blank_values() {
        let mut item = task("one", TransferStatusDto::Completed, RecordingKind::Series);
        item.title = "Fallback".to_string();
        item.program_title = Some("  ".to_string());
        item.channel_name = Some("  ".to_string());
        assert_eq!(headline(&item), "Fallback");
        assert_eq!(channel_label(&item), None);
        item.program_title = Some("Episode".to_string());
        item.channel_name = Some(" HBO ".to_string());
        assert_eq!(headline(&item), "Episode");
        assert_eq!(channel_label(&item).as_deref(), Some("HBO"));
    }

    #[test]
    fn format_duration_uses_clock_form() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(59), "0:59");
        assert_eq!(format_duration(60), "1:00");
        assert_eq!(format_duration(605), "10:05");
        assert_eq!(format_duration(3599), "59:59");
        assert_eq!(format_duration(3600), "1:00:00");
        assert_eq!(format_duration(3661), "1:01:01");
        assert_eq!(format_duration(73_800), "20:30:00");
    }

    #[test]
    fn unchanged_recordings_keep_their_cards() {
        let old = [Rc::new(finished("a", RecordingKind::Vod, 1)), Rc::new(finished("b", RecordingKind::Vod, 2))];
        let mut grown = finished("b", RecordingKind::Vod, 2);
        grown.transferred_bytes += 1;
        let waiting = task("c", TransferStatusDto::Queued, RecordingKind::Vod);
        let merged = merge_tasks(&old, &[finished("a", RecordingKind::Vod, 1), grown.clone(), waiting]);
        assert_eq!(merged.len(), 2, "one that waits is not kept");
        assert!(Rc::ptr_eq(&merged[0], &old[0]));
        assert_eq!(*merged[1], grown);
    }

    fn progress(position_secs: u32, duration_secs: Option<u32>, watched: bool) -> WatchProgressDto {
        WatchProgressDto {
            kind: WatchProgressKind::Recording,
            item_id: 42,
            position_secs,
            duration_secs,
            watched,
            series_id: None,
            updated_at: 1,
        }
    }

    #[test]
    fn recording_bar_hides_for_finished_unseen_and_unknown_length() {
        assert_eq!(recording_progress_percent(&progress(500, Some(1000), false)), Some(50));
        assert_eq!(recording_progress_percent(&progress(949, Some(1000), false)), Some(94));
        assert_eq!(recording_progress_percent(&progress(950, Some(1000), false)), None);
        assert_eq!(recording_progress_percent(&progress(10, Some(1000), true)), None);
        assert_eq!(recording_progress_percent(&progress(0, Some(1000), false)), None);
        assert_eq!(recording_progress_percent(&progress(500, None, false)), None);
        assert_eq!(recording_progress_percent(&progress(500, Some(0), false)), None);
    }

    #[test]
    fn recording_resume_follows_the_movie_borders() {
        let dto = progress(29, Some(1000), false);
        assert_eq!(recording_resume_secs(Some(&dto), RecordingProgressState::Complete), Some(0));
        let dto = progress(30, Some(1000), false);
        assert_eq!(recording_resume_secs(Some(&dto), RecordingProgressState::Complete), Some(30));
        let dto = progress(950, Some(1000), false);
        assert_eq!(recording_resume_secs(Some(&dto), RecordingProgressState::Complete), Some(0));
        let dto = progress(300, Some(1000), true);
        assert_eq!(recording_resume_secs(Some(&dto), RecordingProgressState::Complete), Some(0));
        assert_eq!(recording_resume_secs(None, RecordingProgressState::Complete), Some(0));
        assert_eq!(recording_resume_secs(None, RecordingProgressState::Loading), None);
        assert_eq!(recording_resume_secs(None, RecordingProgressState::Partial), None);
        let dto = progress(500, None, false);
        assert_eq!(recording_resume_secs(Some(&dto), RecordingProgressState::Loading), None);
        assert_eq!(recording_resume_secs(Some(&dto), RecordingProgressState::Partial), Some(500));
    }

    #[test]
    fn recording_progress_state_requires_done_saves_and_uncapped_list() {
        use super::super::super::progress::PROGRESS_LIST_LIMIT;

        assert_eq!(recording_progress_state(true, 0), RecordingProgressState::Complete);
        assert_eq!(recording_progress_state(true, PROGRESS_LIST_LIMIT - 1), RecordingProgressState::Complete);
        assert_eq!(recording_progress_state(true, PROGRESS_LIST_LIMIT), RecordingProgressState::Partial);
        assert_eq!(recording_progress_state(false, 0), RecordingProgressState::Partial);
    }

    #[test]
    fn recording_play_request_carries_the_number_and_start_choice() {
        let mut item = finished("rec-9", RecordingKind::Vod, 1);
        item.program_title = Some("Film".to_string());
        assert_eq!(recording_play_request(&item, None, RecordingProgressState::Complete, false).progress, None);
        item.vod_id = Some(42);
        let dto = progress(600, Some(1200), false);

        let resume = recording_play_request(&item, Some(&dto), RecordingProgressState::Complete, false);
        assert_eq!(resume.title, "Film");
        assert_eq!(
            resume.progress.map(|p| (p.kind, p.item_id, p.series_id, p.start_secs)),
            Some((WatchProgressKind::Recording, 42, None, Some(600)))
        );

        let beginning = recording_play_request(&item, Some(&dto), RecordingProgressState::Complete, true);
        assert_eq!(beginning.progress.map(|p| p.start_secs), Some(Some(0)));

        let unloaded = recording_play_request(&item, Some(&dto), RecordingProgressState::Loading, false);
        assert_eq!(unloaded.progress.map(|p| p.start_secs), Some(None));

        let partial_missing = recording_play_request(&item, None, RecordingProgressState::Partial, false);
        assert_eq!(partial_missing.progress.map(|p| p.start_secs), Some(None));
    }
}
