use crate::services::SaveProgressOutcome;
use futures::{channel::oneshot, future::select};
use gloo_timers::future::TimeoutFuture;
use shared::model::{WatchProgressDto, WatchProgressKind, WatchProgressUpdateDto, WebPlayerPartDto};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::Future,
    pin::pin,
    rc::Rc,
};

pub const RESUME_MIN_SECS: u32 = 30;
pub const WATCHED_PERCENT: u64 = 95;
pub const SAVE_INTERVAL_MS: u32 = 15_000;
pub const SAVE_MIN_DELTA_SECS: u32 = 5;
/// Seconds that must play at a jump target before that place is saved.
const SEEK_PLAY_SECS: u32 = 5;
pub const PROGRESS_LIST_LIMIT: usize = 200;
const SAVE_WAIT_STEP_MS: u32 = 50;
const SAVE_WAIT_STEPS: usize = 40;
pub const STUCK_SAVE_MS: u32 = 10_000;

/// Whether a list of the newest positions holds all of them; a full page may have cut older ones off.
pub const fn progress_list_complete(received: usize) -> bool { received < PROGRESS_LIST_LIMIT }

/// Page-visit gate stopping progress requests after the first `403 Forbidden`.
#[derive(Debug, Clone, Default)]
pub struct WebProgressGate {
    forbidden: Rc<Cell<bool>>,
    saves: Rc<Cell<usize>>,
    waiters: Rc<RefCell<Vec<oneshot::Sender<()>>>>,
}

impl PartialEq for WebProgressGate {
    fn eq(&self, other: &Self) -> bool { Rc::ptr_eq(&self.forbidden, &other.forbidden) }
}

impl WebProgressGate {
    pub fn is_forbidden(&self) -> bool { self.forbidden.get() }

    pub fn mark_forbidden(&self) { self.forbidden.set(true); }

    pub fn save_started(&self) { self.saves.set(self.saves.get() + 1); }

    pub fn save_ended(&self) {
        let next = self.saves.get().saturating_sub(1);
        self.saves.set(next);
        if next == 0 {
            for tx in self.waiters.borrow_mut().drain(..) {
                let _ = tx.send(());
            }
        }
    }

    /// Lets the position of the title just left reach the server before it is read again.
    /// Returns `true` when all open saves ended before the wait ran out.
    pub async fn saves_done(&self) -> bool { self.wait_saves_with(TimeoutFuture::new).await }

    async fn wait_saves_with<F: Future<Output = ()>>(&self, mut wait: impl FnMut(u32) -> F) -> bool {
        for _ in 0..SAVE_WAIT_STEPS {
            if self.saves.get() == 0 {
                return true;
            }
            wait(SAVE_WAIT_STEP_MS).await;
        }
        self.saves.get() == 0
    }

    /// Waits until no save is open, or so long that the open one will not come back any more.
    pub async fn when_saves_done(&self) {
        select(pin!(self.all_saves_done()), TimeoutFuture::new(STUCK_SAVE_MS)).await;
    }

    async fn all_saves_done(&self) {
        if self.saves.get() == 0 {
            return;
        }
        let (tx, rx) = oneshot::channel();
        self.waiters.borrow_mut().push(tx);
        let _ = rx.await;
    }
}

/// Progress coordinates carried by `PlayRequest` for resumable titles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayProgressTarget {
    pub kind: WatchProgressKind,
    pub item_id: u32,
    pub series_id: Option<u32>,
    /// Known start position (`Some(0)` forces beginning); `None` reads saved progress on start.
    pub start_secs: Option<u32>,
}

/// Snapshot read from the `<video>` element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlaybackSample {
    pub position_secs: u32,
    pub duration_secs: Option<u32>,
    pub ended: bool,
}

/// What the end of the video means for a film that arrives in parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartEnd {
    Over,
    /// The length is not known, so this may be the end or a source that broke off.
    Unclear,
    /// The source gave up, for example during a long pause. It is opened again at this second.
    GoOn(u32),
    /// It gave up right away, so another try would do the same.
    Failed,
}

/// What a source must have shown before it is opened once more.
const PLAYED_FOR_RESTART_SECS: u32 = 90;

impl PlaybackSample {
    /// The place in the whole film, when the video shows only a part of it. The end of a part counts as the end of
    /// the film only when it is one.
    pub fn in_film(self, part: Option<WebPlayerPartDto>) -> Self {
        part.map_or(self, |part| Self {
            position_secs: part.offset_secs.saturating_add(self.position_secs),
            duration_secs: part.duration_secs,
            ended: self.ended && self.part_end(part) == PartEnd::Over,
        })
    }

    /// `self` is what the video shows, without the seconds before the part.
    pub fn part_end(self, part: WebPlayerPartDto) -> PartEnd {
        let position_secs = part.offset_secs.saturating_add(self.position_secs);
        if part.duration_secs.is_none() {
            PartEnd::Unclear
        } else if is_watched_position(position_secs, part.duration_secs, false) {
            PartEnd::Over
        } else if self.position_secs >= PLAYED_FOR_RESTART_SECS {
            PartEnd::GoOn(position_secs)
        } else {
            PartEnd::Failed
        }
    }
}

/// Queued or in-flight `PUT /api/v1/me/progress/{kind}/{item_id}` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveJob {
    /// Given by the queue, 0 before that.
    pub id: u64,
    pub generation: u64,
    pub kind: WatchProgressKind,
    pub item_id: u32,
    pub dto: WatchProgressUpdateDto,
}

/// Payload sent with `keepalive: true` when the browser page is closing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaveSavePayload {
    pub kind: WatchProgressKind,
    pub item_id: u32,
    pub dto: WatchProgressUpdateDto,
}

/// Formats playback seconds as `H:MM:SS` (for example `0:42:10`).
pub fn format_playback_time(seconds: u32) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    format!("{hours}:{minutes:02}:{secs:02}")
}

/// Whether `position_secs` counts as watched (`ended` or at least 95% of known positive length).
pub fn is_watched_position(position_secs: u32, duration_secs: Option<u32>, ended: bool) -> bool {
    if ended {
        return true;
    }
    match duration_secs {
        Some(duration) if duration > 0 => {
            u64::from(position_secs).saturating_mul(100) >= u64::from(duration).saturating_mul(WATCHED_PERCENT)
        }
        _ => false,
    }
}

/// The sample to save when leaving. A video that ended early reads `ended` in a fresh sample, but the
/// sample recorded at that end already counts as not ended at the same place, and that place counts.
pub fn effective_leave_sample(fresh: Option<PlaybackSample>, latest: Option<PlaybackSample>) -> Option<PlaybackSample> {
    match (fresh, latest) {
        (Some(fresh), Some(latest))
            if fresh.ended
                && !latest.ended
                && fresh.position_secs == latest.position_secs
                && fresh.duration_secs == latest.duration_secs =>
        {
            Some(latest)
        }
        (Some(fresh), _) => Some(fresh),
        (None, latest) => latest,
    }
}

/// Computes the resume position in seconds, returning `0` when the title should start from the beginning.
pub fn resume_position_secs(position_secs: u32, duration_secs: Option<u32>, watched: bool) -> u32 {
    if watched || position_secs < RESUME_MIN_SECS {
        return 0;
    }
    if is_watched_position(position_secs, duration_secs, false) {
        return 0;
    }
    position_secs
}

/// Watched share in percent clamped to `100`, or `None` when length is missing or zero.
pub fn progress_percent_clamped(position_secs: u32, duration_secs: Option<u32>) -> Option<u32> {
    let duration = duration_secs.filter(|&d| d > 0)?;
    let percent = u64::from(position_secs).saturating_mul(100) / u64::from(duration);
    Some(u32::try_from(percent.min(100)).unwrap_or(100))
}

/// Progress bar width percentage for an episode card in the series detail view.
pub fn episode_progress_percent(progress: &WatchProgressDto) -> Option<u32> {
    if progress.watched {
        return Some(100);
    }
    if progress.position_secs == 0 {
        return None;
    }
    progress_percent_clamped(progress.position_secs, progress.duration_secs)
}

pub fn position_changed_enough(previous_secs: Option<u32>, current_secs: u32) -> bool {
    current_secs.abs_diff(previous_secs.unwrap_or(0)) >= SAVE_MIN_DELTA_SECS
}

#[derive(Debug, Clone)]
struct ActiveTitle {
    kind: WatchProgressKind,
    item_id: u32,
    series_id: Option<u32>,
    last_saved_pos: Option<u32>,
    last_saved_watched: bool,
    latest_sample: Option<PlaybackSample>,
    saved_entry: Option<(u32, Option<u32>, bool)>,
    video_duration_secs: Option<u32>,
    resume_applied: bool,
    /// The title goes on right where it was left, also close to its start or end.
    exact_start: bool,
    /// Place of the last jump, held back until 5s played there.
    seek_hold: Option<u32>,
}

impl ActiveTitle {
    fn from_target(target: PlayProgressTarget) -> Self {
        let (last_saved_pos, saved_entry, resume_applied) = match target.start_secs {
            Some(0) => (Some(0), None, true),
            Some(pos) => (Some(pos), Some((pos, None, false)), false),
            None => (None, None, false),
        };
        Self {
            kind: target.kind,
            item_id: target.item_id,
            series_id: (target.kind == WatchProgressKind::Episode).then_some(target.series_id).flatten(),
            last_saved_pos,
            last_saved_watched: false,
            latest_sample: None,
            saved_entry,
            video_duration_secs: None,
            resume_applied,
            exact_start: false,
            seek_hold: None,
        }
    }

    fn resolve_resume_if_ready(&mut self) -> Option<u32> {
        if self.resume_applied {
            return None;
        }
        let duration = self.video_duration_secs?;
        let (saved_pos, saved_dur, watched) = self.saved_entry?;
        self.resume_applied = true;
        let effective_dur = Some(duration).or(saved_dur);
        let target = if self.exact_start && saved_pos < duration {
            saved_pos
        } else {
            resume_position_secs(saved_pos, effective_dur, watched)
        };
        self.last_saved_pos = Some(target);
        // What was seen before the jump stands at the start of the video and is no reached place.
        self.latest_sample = None;
        (target > 0).then_some(target)
    }

    /// Whether `sample` still sits at a jump target where less than 5s played.
    /// The end of the title always counts.
    fn seek_blocks(&self, sample: PlaybackSample) -> bool {
        !sample.ended && self.seek_hold.is_some_and(|at| sample.position_secs < at.saturating_add(SEEK_PLAY_SECS))
    }

    /// Records `sample` as the latest one. A sample from the held place once 5s played
    /// there (or the end) releases the hold.
    fn note_sample(&mut self, sample: PlaybackSample) {
        if !self.seek_blocks(sample) {
            self.seek_hold = None;
        }
        self.latest_sample = Some(sample);
    }

    fn build_save_job(&self, generation: u64, sample: PlaybackSample) -> Option<SaveJob> {
        // Until the title went on at its saved position, the picture stands at the start.
        if self.item_id == 0 || !self.resume_applied {
            return None;
        }
        // After a jump nothing was played at the new place yet, so the last played
        // position stays saved until 5s played there.
        if self.seek_blocks(sample) {
            return None;
        }
        let watched = is_watched_position(sample.position_secs, sample.duration_secs, sample.ended);
        let moved_enough = position_changed_enough(self.last_saved_pos, sample.position_secs);
        let newly_watched = watched && !self.last_saved_watched && (sample.ended || sample.position_secs > 0);
        if !moved_enough && !newly_watched {
            return None;
        }
        let duration_secs = sample.duration_secs.filter(|&d| d > 0);
        Some(SaveJob {
            id: 0,
            generation,
            kind: self.kind,
            item_id: self.item_id,
            dto: WatchProgressUpdateDto {
                position_secs: sample.position_secs,
                duration_secs,
                watched: Some(watched),
                series_id: self.series_id,
                age_secs: None,
            },
        })
    }
}

/// Pure state machine coordinating resume lookup and serialized progress saves across title switches.
#[derive(Debug, Default)]
pub struct ProgressSaveState {
    generation: u64,
    next_job_id: u64,
    active: Option<ActiveTitle>,
    in_flight: Option<SaveJob>,
    pending: VecDeque<SaveJob>,
    forbidden: bool,
}

impl ProgressSaveState {
    pub fn set_forbidden(&mut self, forbidden: bool) {
        if forbidden {
            self.forbidden = true;
            self.pending.clear();
            if let Some(active) = &mut self.active {
                active.resume_applied = true;
            }
        }
    }

    #[cfg(test)]
    pub const fn is_forbidden(&self) -> bool { self.forbidden }

    pub const fn current_generation(&self) -> u64 { self.generation }

    /// Last known position of the title, once it went on at its saved one.
    pub fn reached_secs(&self) -> Option<u32> {
        let active = self.active.as_ref().filter(|active| active.resume_applied)?;
        active.latest_sample.map(|sample| sample.position_secs)
    }

    /// Where the title is on leaving the page. A `fresh` sample of the video counts before the last recorded one,
    /// which may be some seconds old, but not at the very start of the `part` it shows, where it may not have
    /// loaded its place yet.
    pub fn leaving_secs(&self, fresh: Option<PlaybackSample>, part: Option<WebPlayerPartDto>) -> Option<u32> {
        self.active
            .as_ref()
            .filter(|active| active.resume_applied)
            .and(fresh)
            .filter(|sample| sample.position_secs > 0)
            .map(|sample| sample.in_film(part).position_secs)
            .or_else(|| self.reached_secs())
    }

    /// Switches to `target` (or stops when `None`). Returns `true` when `GET /me/progress` should be fetched.
    pub fn begin_title(&mut self, target: Option<PlayProgressTarget>) -> bool {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.active = target.filter(|t| t.item_id > 0).map(ActiveTitle::from_target);
        !self.forbidden
            && self.active.as_ref().is_some_and(|active| active.saved_entry.is_none() && !active.resume_applied)
    }

    /// The title just begun was only interrupted, so it goes on at its start position without the rules of a resume.
    pub fn start_exactly(&mut self) {
        if let Some(active) = &mut self.active {
            active.exact_start = true;
        }
    }

    /// Applies the loaded progress record if `generation` is still current.
    pub fn on_progress_loaded(
        &mut self,
        generation: u64,
        result: Result<Option<WatchProgressDto>, bool>,
    ) -> Option<u32> {
        if generation != self.generation {
            return None;
        }
        match result {
            Err(true) => {
                self.set_forbidden(true);
                None
            }
            // The stored position is unknown, so nothing may be saved over it.
            Err(false) => None,
            Ok(None) => {
                if let Some(active) = &mut self.active {
                    active.resume_applied = true;
                    active.last_saved_pos = Some(0);
                }
                None
            }
            Ok(Some(dto)) => {
                let active = self.active.as_mut()?;
                active.saved_entry = Some((dto.position_secs, dto.duration_secs, dto.watched));
                active.last_saved_watched = dto.watched;
                active.resolve_resume_if_ready()
            }
        }
    }

    /// Records the known `<video>` duration and returns a seek target when initial resume should happen now.
    pub fn on_video_duration(&mut self, duration_secs: Option<u32>) -> Option<u32> {
        let duration = duration_secs.filter(|&d| d > 0)?;
        let active = self.active.as_mut()?;
        active.video_duration_secs = Some(duration);
        active.resolve_resume_if_ready()
    }

    /// The title goes on at another place, which counts as reached from now on.
    pub fn go_on_at(&mut self, secs: u32) {
        if let Some(active) = &mut self.active {
            let sample = active.latest_sample.unwrap_or_default();
            active.latest_sample = Some(PlaybackSample { position_secs: secs, ended: false, ..sample });
            active.seek_hold = Some(secs);
        }
    }

    /// The viewer jumped to `secs`. That place is saved only after 5s played there,
    /// so leaving right after the jump keeps the last played position.
    pub fn note_seek(&mut self, secs: u32) {
        if let Some(active) = &mut self.active {
            active.seek_hold = Some(secs);
        }
    }

    /// Records a playback sample (15s tick, pause, seek, end, or title leave) and returns a job to start if idle.
    pub fn record_sample(&mut self, sample: PlaybackSample) -> Option<SaveJob> {
        if self.forbidden {
            return None;
        }
        let generation = self.generation;
        let active = self.active.as_mut()?;
        active.note_sample(sample);
        let job = active.build_save_job(generation, sample)?;
        self.enqueue_job(job)
    }

    /// Flushes the active title (using `sample` or the latest known sample) when leaving or switching titles.
    pub fn flush_active(&mut self, sample: Option<PlaybackSample>) -> Option<SaveJob> {
        if self.forbidden {
            return None;
        }
        let generation = self.generation;
        let active = self.active.as_mut()?;
        let effective = effective_leave_sample(sample, active.latest_sample)?;
        active.note_sample(effective);
        let job = active.build_save_job(generation, effective)?;
        self.enqueue_job(job)
    }

    /// Builds a `keepalive` payload when the browser page closes and marks the active title as flushed.
    pub fn prepare_leave_keepalive(&mut self, sample: Option<PlaybackSample>) -> Option<LeaveSavePayload> {
        if self.forbidden {
            return None;
        }
        let (kind, item_id) = {
            let active = self.active.as_ref()?;
            (active.kind, active.item_id)
        };
        let queued = self.take_pending_for(kind, item_id);
        let generation = self.generation;
        let active = self.active.as_mut()?;
        let sample_job = effective_leave_sample(sample, active.latest_sample)
            .and_then(|effective| active.build_save_job(generation, effective));
        let chosen = sample_job.or(queued)?;
        active.last_saved_pos = Some(chosen.dto.position_secs);
        active.last_saved_watched = chosen.dto.watched.unwrap_or(false);
        active.latest_sample = None;
        Some(LeaveSavePayload { kind: chosen.kind, item_id: chosen.item_id, dto: chosen.dto })
    }

    /// Completes the current in-flight save and returns the next queued job to start, if any.
    /// The answer of a save the queue has moved past changes nothing: a newer job may be
    /// flying already, and this answer speaks for an older position.
    pub fn finish_save(&mut self, completed: &SaveJob, outcome: SaveProgressOutcome) -> Option<SaveJob> {
        if !self.flies(completed) {
            return None;
        }
        self.in_flight = None;
        match outcome {
            SaveProgressOutcome::Forbidden => {
                self.set_forbidden(true);
                return None;
            }
            SaveProgressOutcome::Saved => {
                if completed.generation == self.generation {
                    if let Some(active) = &mut self.active {
                        active.last_saved_pos = Some(completed.dto.position_secs);
                        active.last_saved_watched = completed.dto.watched.unwrap_or(false);
                    }
                }
            }
            SaveProgressOutcome::Failed => {}
        }
        self.take_next_job()
    }

    /// Gives up on the in-flight save that hung and returns the next queued job to start,
    /// if any. Nothing is recorded for the stuck job, so the next sample asks again.
    /// Its late answer is turned away by `finish_save`.
    pub fn expire_stuck_save(&mut self, stuck: &SaveJob) -> Option<SaveJob> {
        if !self.flies(stuck) {
            return None;
        }
        self.in_flight = None;
        self.take_next_job()
    }

    /// Whether `job` is the save flying now, by the number it got in the queue.
    fn flies(&self, job: &SaveJob) -> bool { self.in_flight.as_ref().is_some_and(|flying| flying.id == job.id) }

    /// Pops the next queued job that still needs sending, marks it flying, and returns it.
    fn take_next_job(&mut self) -> Option<SaveJob> {
        while let Some(next) = self.pending.pop_front() {
            if self.forbidden {
                self.pending.clear();
                return None;
            }
            if next.generation == self.generation {
                if let Some(active) = &self.active {
                    let fake_sample = PlaybackSample {
                        position_secs: next.dto.position_secs,
                        duration_secs: next.dto.duration_secs,
                        ended: next.dto.watched == Some(true),
                    };
                    if active.build_save_job(self.generation, fake_sample).is_none() {
                        continue;
                    }
                }
            }
            self.in_flight = Some(next.clone());
            return Some(next);
        }
        None
    }

    fn enqueue_job(&mut self, mut job: SaveJob) -> Option<SaveJob> {
        self.next_job_id += 1;
        job.id = self.next_job_id;
        if self.in_flight.is_none() {
            self.in_flight = Some(job.clone());
            return Some(job);
        }
        if let Some(existing) =
            self.pending.iter_mut().find(|item| item.kind == job.kind && item.item_id == job.item_id)
        {
            *existing = job;
        } else {
            self.pending.push_back(job);
        }
        None
    }

    fn take_pending_for(&mut self, kind: WatchProgressKind, item_id: u32) -> Option<SaveJob> {
        let idx = self.pending.iter().position(|item| item.kind == kind && item.item_id == item_id)?;
        self.pending.remove(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movie_target(item_id: u32, start_secs: Option<u32>) -> PlayProgressTarget {
        PlayProgressTarget { kind: WatchProgressKind::Movie, item_id, series_id: None, start_secs }
    }

    fn episode_target(item_id: u32, series_id: u32, start_secs: Option<u32>) -> PlayProgressTarget {
        PlayProgressTarget { kind: WatchProgressKind::Episode, item_id, series_id: Some(series_id), start_secs }
    }

    fn sample(position_secs: u32, duration_secs: Option<u32>, ended: bool) -> PlaybackSample {
        PlaybackSample { position_secs, duration_secs, ended }
    }

    #[test]
    fn going_on_elsewhere_never_saves_the_place_before() {
        let mut state = ProgressSaveState::default();
        assert!(state.begin_title(Some(movie_target(7, None))));
        let generation = state.current_generation();
        let stored = WatchProgressDto {
            kind: WatchProgressKind::Movie,
            item_id: 7,
            position_secs: 300,
            duration_secs: Some(5400),
            watched: false,
            series_id: None,
            updated_at: 1,
        };
        assert_eq!(state.on_progress_loaded(generation, Ok(Some(stored))), None);
        assert_eq!(state.on_video_duration(Some(5400)), Some(300));
        state.go_on_at(300);
        assert_eq!(state.flush_active(None), None, "the stored place stays");
        assert_eq!(state.reached_secs(), Some(300));

        state.go_on_at(1200);
        assert_eq!(state.flush_active(None), None, "nothing was played there yet");
        assert_eq!(state.record_sample(sample(1204, Some(5400), false)), None);
        let saved = state.record_sample(sample(1205, Some(5400), false)).map(|job| job.dto.position_secs);
        assert_eq!(saved, Some(1205));
    }

    #[test]
    fn format_playback_time_formats_h_mm_ss() {
        assert_eq!(format_playback_time(0), "0:00:00");
        assert_eq!(format_playback_time(30), "0:00:30");
        assert_eq!(format_playback_time(2530), "0:42:10");
        assert_eq!(format_playback_time(3661), "1:01:01");
        assert_eq!(format_playback_time(36_000), "10:00:00");
    }

    #[test]
    fn resume_and_watched_respect_30s_5pct_95pct_and_unknown_length_borders() {
        // 30s border.
        assert_eq!(resume_position_secs(29, Some(1000), false), 0);
        assert_eq!(resume_position_secs(30, Some(1000), false), 30);

        // Last 5% / 95% border on 1000s duration.
        assert_eq!(resume_position_secs(949, Some(1000), false), 949);
        assert_eq!(resume_position_secs(950, Some(1000), false), 0);
        assert!(!is_watched_position(949, Some(1000), false));
        assert!(is_watched_position(950, Some(1000), false));

        // Watched flag forces start from beginning.
        assert_eq!(resume_position_secs(300, Some(1000), true), 0);

        // Unknown length: cannot compute 5%/95%, only <30s, watched, or ended apply.
        assert_eq!(resume_position_secs(29, None, false), 0);
        assert_eq!(resume_position_secs(30, None, false), 30);
        assert_eq!(resume_position_secs(500, Some(0), false), 500);
        assert!(!is_watched_position(500, None, false));
        assert!(is_watched_position(500, None, true));
        assert!(is_watched_position(10, Some(0), true));
    }

    #[test]
    fn a_part_counts_from_its_place_in_the_film() {
        let part = WebPlayerPartDto { offset_secs: 600, duration_secs: Some(6000) };
        assert_eq!(sample(30, Some(90), false).in_film(None), sample(30, Some(90), false));
        assert_eq!(sample(30, Some(90), false).in_film(Some(part)), sample(630, Some(6000), false));
        let unknown = WebPlayerPartDto { duration_secs: None, ..part };
        let ended = sample(30, Some(90), true).in_film(Some(unknown));
        assert_eq!(ended, sample(630, None, false), "it may have broken off");
    }

    #[test]
    fn a_part_that_ends_early_does_not_end_the_film() {
        let part = WebPlayerPartDto { offset_secs: 600, duration_secs: Some(6000) };
        assert_eq!(sample(5100, None, true).part_end(part), PartEnd::Over, "95 percent count as watched");
        assert_eq!(sample(5099, None, true).part_end(part), PartEnd::GoOn(5699));
        assert_eq!(sample(90, None, true).part_end(part), PartEnd::GoOn(690));
        assert_eq!(sample(89, None, true).part_end(part), PartEnd::Failed);
        let unknown = WebPlayerPartDto { duration_secs: None, ..part };
        assert_eq!(sample(10, None, true).part_end(unknown), PartEnd::Unclear);
    }

    #[test]
    fn a_film_that_broke_off_is_not_saved_as_watched_on_the_return() {
        let unknown = WebPlayerPartDto { offset_secs: 600, duration_secs: None };
        let early = WebPlayerPartDto { offset_secs: 600, duration_secs: Some(6000) };
        for part in [unknown, early] {
            let ended = sample(120, None, true).in_film(Some(part));
            assert_eq!((ended.position_secs, ended.ended), (720, false));
            let mut state = ProgressSaveState::default();
            state.begin_title(Some(movie_target(7, Some(0))));
            state.record_sample(ended);
            assert_eq!(state.prepare_leave_keepalive(Some(ended)).and_then(|saved| saved.dto.watched), Some(false));
            assert_eq!(state.flush_active(Some(ended)), None, "nothing new on the return");
        }
        assert!(sample(5100, None, true).in_film(Some(early)).ended, "the end of the film is one");
    }

    #[test]
    fn a_return_goes_on_exactly_where_the_title_was_left() {
        let place = |start, exact| {
            let mut state = ProgressSaveState::default();
            state.begin_title(Some(movie_target(7, Some(start))));
            if exact {
                state.start_exactly();
            }
            state.on_video_duration(Some(6000))
        };
        assert_eq!((place(12, true), place(12, false)), (Some(12), None));
        assert_eq!((place(5900, true), place(5900, false)), (Some(5900), None));
        assert_eq!(place(6000, true), None, "over, so from the start");
    }

    #[test]
    fn the_reached_position_is_known_after_the_resume() {
        let mut state = ProgressSaveState::default();
        assert_eq!(state.reached_secs(), None);
        state.begin_title(Some(movie_target(7, Some(300))));
        state.record_sample(sample(0, Some(6000), false));
        assert_eq!(state.reached_secs(), None, "still at the start of the video");
        assert_eq!(state.on_video_duration(Some(6000)), Some(300));
        assert_eq!(state.reached_secs(), None, "the place before the resume does not count");
        state.record_sample(sample(420, Some(6000), false));
        assert_eq!(state.reached_secs(), Some(420));
        let fresh = |position_secs| Some(PlaybackSample { position_secs, ..PlaybackSample::default() });
        assert_eq!(state.leaving_secs(fresh(431), None), Some(431), "newer than the last recorded place");
        assert_eq!(state.leaving_secs(fresh(0), None), Some(420), "the video has not loaded its place");
        assert_eq!(state.leaving_secs(None, None), Some(420));
        let part = Some(WebPlayerPartDto { offset_secs: 390, duration_secs: Some(6000) });
        assert_eq!(state.leaving_secs(fresh(41), part), Some(431));
        assert_eq!(state.leaving_secs(fresh(0), part), Some(420), "the start of a part is not the place either");
    }

    #[test]
    fn position_change_requires_at_least_five_seconds() {
        assert!(!position_changed_enough(None, 4));
        assert!(position_changed_enough(None, 5));
        assert!(!position_changed_enough(Some(100), 104));
        assert!(position_changed_enough(Some(100), 105));
        assert!(!position_changed_enough(Some(100), 96));
        assert!(position_changed_enough(Some(100), 95));
    }

    #[test]
    fn one_save_at_a_time_and_newest_position_wins() {
        let mut state = ProgressSaveState::default();
        assert!(!state.begin_title(Some(movie_target(10, Some(0)))));

        // < 5s ignored.
        assert_eq!(state.record_sample(sample(4, Some(1000), false)), None);

        // First >= 5s starts immediately.
        let job1 = state.record_sample(sample(15, Some(1000), false)).expect("first save");
        assert_eq!(job1.dto.position_secs, 15);
        assert_eq!(job1.dto.watched, Some(false));

        // Subsequent updates while in flight replace each other with newest.
        assert_eq!(state.record_sample(sample(30, Some(1000), false)), None);
        assert_eq!(state.record_sample(sample(120, Some(1000), false)), None);

        let job2 = state.finish_save(&job1, SaveProgressOutcome::Saved).expect("newest queued save");
        assert_eq!(job2.dto.position_secs, 120);
        assert_eq!(state.finish_save(&job2, SaveProgressOutcome::Saved), None);

        // Subsequent < 5s delta after 120 is skipped.
        assert_eq!(state.record_sample(sample(124, Some(1000), false)), None);
        // Reaching 95% marks watched even within 5s of 120? 950 >= 120+5 anyway; test ended right after.
        let job3 = state.record_sample(sample(950, Some(1000), false)).expect("95% watched");
        assert_eq!(job3.dto.watched, Some(true));
        assert_eq!(state.finish_save(&job3, SaveProgressOutcome::Saved), None);
    }

    #[test]
    fn failed_save_is_silent_and_retries_on_next_trigger_while_403_stops_all() {
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(episode_target(201, 200, Some(0))));

        let job1 = state.record_sample(sample(15, Some(600), false)).expect("first save");
        // Transient failure leaves last_saved_pos untouched so next sample retries.
        assert_eq!(state.finish_save(&job1, SaveProgressOutcome::Failed), None);

        let retry = state.record_sample(sample(15, Some(600), false)).expect("retries after failure");
        assert_eq!(retry.dto.series_id, Some(200));
        assert_eq!(state.finish_save(&retry, SaveProgressOutcome::Forbidden), None);
        assert!(state.is_forbidden());

        // Nothing more sent after 403.
        assert_eq!(state.record_sample(sample(60, Some(600), false)), None);
        assert!(!state.begin_title(Some(movie_target(11, None))));
        assert_eq!(state.prepare_leave_keepalive(Some(sample(90, Some(600), false))), None);
    }

    #[test]
    fn title_change_with_pending_save_isolates_new_title_and_flushes_old_title() {
        let mut state = ProgressSaveState::default();
        assert!(!state.begin_title(Some(movie_target(10, Some(0)))));
        let gen1 = state.current_generation();

        // Title 10 starts in-flight save at 30s and queues newer position at 90s.
        let in_flight = state.record_sample(sample(30, Some(1000), false)).expect("title 10 save");
        assert_eq!(state.record_sample(sample(90, Some(1000), false)), None);

        // Flush on leaving title 10 updates its queued newest position to 105s.
        assert_eq!(state.flush_active(Some(sample(105, Some(1000), false))), None);

        // Switch to title 20 (which needs a GET lookup).
        assert!(state.begin_title(Some(movie_target(20, None))));
        let gen2 = state.current_generation();
        assert_ne!(gen1, gen2);

        // Late GET response for title 10 is dropped.
        let late_dto = WatchProgressDto {
            kind: WatchProgressKind::Movie,
            item_id: 10,
            position_secs: 400,
            duration_secs: Some(1000),
            watched: false,
            series_id: None,
            updated_at: 1,
        };
        assert_eq!(state.on_progress_loaded(gen1, Ok(Some(late_dto))), None);

        // Title 10's in-flight finishes -> starts title 10's queued 105s save, and does NOT set title 20's position.
        let flushed = state.finish_save(&in_flight, SaveProgressOutcome::Saved).expect("title 10 flushed save");
        assert_eq!(flushed.item_id, 10);
        assert_eq!(flushed.dto.position_secs, 105);

        // Title 20 starts at 0 and pauses at 6s (would have been skipped if title 10's 30s leaked into title 20).
        assert_eq!(state.on_progress_loaded(gen2, Ok(None)), None);
        assert_eq!(state.record_sample(sample(6, Some(1000), false)), None); // queued behind title 10's flushed save
        let title20_save = state.finish_save(&flushed, SaveProgressOutcome::Saved).expect("title 20 save");
        assert_eq!(title20_save.item_id, 20);
        assert_eq!(title20_save.dto.position_secs, 6);
    }

    #[test]
    fn resume_applies_once_regardless_of_metadata_or_lookup_order() {
        // Case 1: GET arrives before video duration.
        let mut state = ProgressSaveState::default();
        assert!(state.begin_title(Some(movie_target(1, None))));
        let gen = state.current_generation();
        let dto = WatchProgressDto {
            kind: WatchProgressKind::Movie,
            item_id: 1,
            position_secs: 2530,
            duration_secs: Some(5000),
            watched: false,
            series_id: None,
            updated_at: 1,
        };
        assert_eq!(state.on_progress_loaded(gen, Ok(Some(dto))), None);
        assert_eq!(state.on_video_duration(Some(5000)), Some(2530));
        // Second durationchange does not re-seek.
        assert_eq!(state.on_video_duration(Some(5000)), None);

        // Case 2: Video duration arrives before GET.
        assert!(state.begin_title(Some(movie_target(2, None))));
        let gen2 = state.current_generation();
        assert_eq!(state.on_video_duration(Some(1000)), None);
        let dto2 = WatchProgressDto {
            kind: WatchProgressKind::Movie,
            item_id: 2,
            position_secs: 950,
            duration_secs: Some(1000),
            watched: false,
            series_id: None,
            updated_at: 1,
        };
        // At 95%, starts from beginning (None = no seek).
        assert_eq!(state.on_progress_loaded(gen2, Ok(Some(dto2))), None);
    }

    #[test]
    fn keepalive_on_leave_flushes_pending_and_prevents_duplicate_save() {
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(episode_target(55, 50, Some(0))));
        let leave = state.prepare_leave_keepalive(Some(sample(45, Some(1200), false))).expect("keepalive");
        assert_eq!(leave.kind, WatchProgressKind::Episode);
        assert_eq!(leave.item_id, 55);
        assert_eq!(leave.dto.position_secs, 45);
        assert_eq!(leave.dto.series_id, Some(50));
        assert_eq!(leave.dto.watched, Some(false));
        assert_eq!(state.prepare_leave_keepalive(None), None);
    }

    #[test]
    fn episode_progress_percent_reflects_watched_and_known_duration() {
        let dto = |position_secs, duration_secs, watched| WatchProgressDto {
            kind: WatchProgressKind::Episode,
            item_id: 1,
            position_secs,
            duration_secs,
            watched,
            series_id: Some(10),
            updated_at: 1,
        };
        assert_eq!(episode_progress_percent(&dto(0, Some(100), false)), None);
        assert_eq!(episode_progress_percent(&dto(50, Some(100), false)), Some(50));
        assert_eq!(episode_progress_percent(&dto(50, None, false)), None);
        assert_eq!(episode_progress_percent(&dto(10, None, true)), Some(100));
    }

    #[test]
    fn a_title_left_before_it_went_on_keeps_its_saved_position() {
        let mut state = ProgressSaveState::default();
        let target =
            PlayProgressTarget { kind: WatchProgressKind::Movie, item_id: 7, series_id: None, start_secs: Some(600) };
        state.begin_title(Some(target));
        let start = PlaybackSample { position_secs: 0, duration_secs: None, ended: false };
        assert_eq!(state.record_sample(start), None);
        assert_eq!(state.flush_active(Some(start)), None);
        assert_eq!(state.on_video_duration(Some(5400)), Some(600));
        let later = PlaybackSample { position_secs: 620, duration_secs: Some(5400), ended: false };
        assert_eq!(state.record_sample(later).map(|job| job.dto.position_secs), Some(620));
    }

    #[test]
    fn nothing_is_saved_while_the_stored_position_is_unknown() {
        let mut state = ProgressSaveState::default();
        assert!(state.begin_title(Some(movie_target(10, None))));
        let generation = state.current_generation();
        assert_eq!(state.on_video_duration(Some(1000)), None);
        assert_eq!(state.on_progress_loaded(generation, Err(false)), None);
        assert_eq!(state.record_sample(sample(5, Some(1000), false)), None);
        assert_eq!(state.flush_active(Some(sample(20, Some(1000), false))), None);
        assert!(state.prepare_leave_keepalive(Some(sample(25, Some(1000), false))).is_none());
    }

    #[test]
    fn gate_saves_done_reports_whether_open_saves_finished() {
        use futures::{executor::block_on, FutureExt};

        let gate = WebProgressGate::default();
        assert!(block_on(gate.wait_saves_with(|_| async {})));

        gate.save_started();
        let mut polls = 0usize;
        let done = block_on(gate.wait_saves_with(|_| {
            polls += 1;
            async {}
        }));
        assert!(!done);
        assert_eq!(polls, SAVE_WAIT_STEPS);

        let mut waiting = pin!(gate.all_saves_done());
        assert_eq!(waiting.as_mut().now_or_never(), None);
        gate.save_ended();
        assert_eq!(waiting.as_mut().now_or_never(), Some(()));
        assert!(block_on(gate.wait_saves_with(|_| async {})));
    }

    #[test]
    fn late_answer_of_a_replaced_save_does_not_change_newer_state() {
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(movie_target(10, Some(0))));
        let job1 = state.record_sample(sample(15, Some(1000), false)).expect("first save");
        assert_eq!(state.record_sample(sample(120, Some(1000), false)), None);
        let job2 = state.finish_save(&job1, SaveProgressOutcome::Failed).expect("second save");
        assert_eq!(job2.dto.position_secs, 120);
        assert_eq!(state.record_sample(sample(180, Some(1000), false)), None);
        assert_eq!(state.finish_save(&job1, SaveProgressOutcome::Saved), None, "late answer starts nothing");
        let job3 = state.finish_save(&job2, SaveProgressOutcome::Saved).expect("queued save");
        assert_eq!(job3.dto.position_secs, 180);
        assert_eq!(state.finish_save(&job3, SaveProgressOutcome::Saved), None);
        assert_eq!(state.record_sample(sample(184, Some(1000), false)), None);
        assert_eq!(state.record_sample(sample(185, Some(1000), false)).map(|job| job.dto.position_secs), Some(185));
    }

    #[test]
    fn stuck_save_expires_and_the_queue_goes_on() {
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(movie_target(10, Some(0))));
        let stuck = state.record_sample(sample(15, Some(1000), false)).expect("first save");
        assert_eq!(state.record_sample(sample(120, Some(1000), false)), None);
        let next = state.expire_stuck_save(&stuck).expect("queued save starts");
        assert_eq!(next.dto.position_secs, 120);
        assert_eq!(state.expire_stuck_save(&stuck), None, "already replaced");
        assert_eq!(state.record_sample(sample(180, Some(1000), false)), None, "the next save still flies");
        assert_eq!(state.finish_save(&stuck, SaveProgressOutcome::Saved), None, "late answer");
        let queued = state.finish_save(&next, SaveProgressOutcome::Saved).expect("queued save");
        assert_eq!(queued.dto.position_secs, 180);
        assert_eq!(state.finish_save(&queued, SaveProgressOutcome::Saved), None);
        assert_eq!(state.record_sample(sample(184, Some(1000), false)), None);
        let retry = state.record_sample(sample(185, Some(1000), false)).expect("save at 185");
        assert_eq!(state.expire_stuck_save(&retry), None, "nothing queued behind it");
        assert_eq!(
            state.record_sample(sample(185, Some(1000), false)).map(|job| job.dto.position_secs),
            Some(185),
            "expiry recorded nothing, so the same place is asked again"
        );
    }

    #[test]
    fn seek_holds_the_save_until_five_seconds_were_played_there() {
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(movie_target(10, Some(0))));
        let played = state.record_sample(sample(100, Some(1000), false)).expect("played save");
        assert_eq!(state.finish_save(&played, SaveProgressOutcome::Saved), None);

        state.note_seek(500);
        assert_eq!(state.record_sample(sample(500, Some(1000), false)), None, "the jump place itself");
        assert_eq!(state.record_sample(sample(504, Some(1000), false)), None, "less than 5s played there");
        assert_eq!(state.flush_active(Some(sample(504, Some(1000), false))), None, "leaving keeps 100");
        assert_eq!(state.prepare_leave_keepalive(Some(sample(504, Some(1000), false))), None);

        let jumped = state.record_sample(sample(505, Some(1000), false)).expect("save after 5s there");
        assert_eq!(jumped.dto.position_secs, 505);
        assert_eq!(state.finish_save(&jumped, SaveProgressOutcome::Saved), None);

        state.note_seek(200);
        assert_eq!(state.record_sample(sample(204, Some(1000), false)), None, "backwards jump held too");
        assert_eq!(state.record_sample(sample(205, Some(1000), false)).map(|job| job.dto.position_secs), Some(205));
    }

    #[test]
    fn an_early_end_counts_on_leaving_and_a_real_end_still_watches() {
        let early = sample(500, Some(1000), false);
        let ended = sample(500, Some(1000), true);
        assert_eq!(effective_leave_sample(Some(ended), Some(early)), Some(early), "the early end counts");
        assert_eq!(effective_leave_sample(Some(ended), Some(ended)), Some(ended), "a real end stays");
        assert_eq!(
            effective_leave_sample(Some(sample(700, Some(1000), true)), Some(early)),
            Some(sample(700, Some(1000), true))
        );
        assert_eq!(effective_leave_sample(Some(sample(500, None, true)), Some(early)), Some(sample(500, None, true)));
        assert_eq!(
            effective_leave_sample(Some(sample(600, Some(1000), false)), Some(early)),
            Some(sample(600, Some(1000), false))
        );
        assert_eq!(effective_leave_sample(None, Some(early)), Some(early));
        assert_eq!(effective_leave_sample(None, None), None);

        // Leaving by switch after the early end saves that place unwatched.
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(movie_target(10, Some(0))));
        let first = state.record_sample(sample(100, Some(1000), false)).expect("save at 100");
        assert_eq!(state.record_sample(early), None, "queued behind the save at 100");
        assert_eq!(state.flush_active(Some(ended)), None, "flushing replaces the queued save");
        let queued = state.finish_save(&first, SaveProgressOutcome::Saved).expect("flushed save");
        assert_eq!((queued.dto.position_secs, queued.dto.watched), (500, Some(false)));

        // Leaving the page by keepalive counts the same way.
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(movie_target(10, Some(0))));
        let first = state.record_sample(sample(100, Some(1000), false)).expect("save at 100");
        assert_eq!(state.finish_save(&first, SaveProgressOutcome::Saved), None);
        let _at_end = state.record_sample(early).expect("save at the early end");
        let leave = state.prepare_leave_keepalive(Some(ended)).expect("keepalive");
        assert_eq!((leave.dto.position_secs, leave.dto.watched), (500, Some(false)));
        assert_eq!(state.prepare_leave_keepalive(None), None, "no second save");

        // The real end of the film still counts as watched on the way out.
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(movie_target(10, Some(0))));
        let first = state.record_sample(sample(100, Some(1000), false)).expect("save at 100");
        assert_eq!(state.finish_save(&first, SaveProgressOutcome::Saved), None);
        let real = state.record_sample(ended).expect("save at the end");
        assert_eq!((real.dto.position_secs, real.dto.watched), (500, Some(true)));
        assert_eq!(state.finish_save(&real, SaveProgressOutcome::Saved), None);
        assert_eq!(state.flush_active(Some(ended)), None, "already saved watched");
    }

    #[test]
    fn ended_after_a_seek_saves_at_once() {
        let mut state = ProgressSaveState::default();
        state.begin_title(Some(movie_target(10, Some(0))));
        let played = state.record_sample(sample(100, Some(1000), false)).expect("played save");
        assert_eq!(state.finish_save(&played, SaveProgressOutcome::Saved), None);
        state.note_seek(500);
        let ended = state.record_sample(sample(502, Some(1000), true)).expect("end saves");
        assert_eq!(ended.dto.position_secs, 502);
        assert_eq!(ended.dto.watched, Some(true));
    }
}
