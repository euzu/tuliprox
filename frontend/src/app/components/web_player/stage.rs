use super::{
    avoid_sources::{forget_avoid_source, played_long_enough, remember_avoid_source, stored_avoid_source_ids},
    channels::ChannelStep,
    controls::{
        action_for_key, channel_step_for_swipe, shortcut_help, AutoplayCountdown, BarVisibility, KeyGuard,
        PlayerAction, NEXT_EPISODE_COUNTDOWN_SECS,
    },
    home::is_forbidden_error,
    live_menu::WebPlayerLiveMenu,
    media::{
        self, Attached, AttachedProgress, AttachedTracks, TitleFailure, VideoEventKind, VideoProgressPayload,
        VideoTracksPayload,
    },
    position_bar::FilmBar,
    progress::{
        PartEnd, PlayProgressTarget, PlaybackSample, ProgressSaveState, SaveJob, SAVE_INTERVAL_MS, STUCK_SAVE_MS,
    },
    sources::WebPlayerSources,
    tracks::{
        store_audio_preference, store_subtitle_off, store_subtitle_preference, StoredChoice, StoredTrackPreferences,
        WebPlayerTracks,
    },
    PlayRequest, RequestGuard, WebProgressGate,
};
use crate::{
    app::components::{range_slider::RangeSlider, CustomDialog, LoadingIndicator, NoContent, TextButton},
    hooks::use_key_down,
    i18n::{use_active_locale, use_translation, YewI18n},
    services::{get_token, SaveProgressOutcome, WebPlayerService, WebProgressService},
};
use futures::future::{select, Either};
use gloo_events::EventListener;
use gloo_timers::{
    callback::{Interval, Timeout},
    future::TimeoutFuture,
};
use shared::model::{
    UserFailoverMemberDto, WatchProgressDto, WebPlayerClientDto, WebPlayerErrorDto, WebPlayerModeDto, WebPlayerPartDto,
    WebPlayerRefusalDto, WebPlayerSessionDto, WebPlayerStartDto, WebPlayerTitleDto,
};
use std::{
    cell::{Cell, RefCell},
    pin::pin,
    rc::{Rc, Weak},
};
use wasm_bindgen::JsCast;
use web_sys::{window, Element, FocusEvent, MouseEvent, PointerEvent};
use yew::{platform::spawn_local, prelude::*};

const REPORT_INTERVAL_MS: u32 = 1000;
/// How many sources of a group the browser may fail at, the server takes no more.
const MAX_FAILED_SOURCES: usize = 64;
/// Waits between the tries to read a stored position.
const LOAD_RETRY_MS: [u32; 3] = [500, 1_500, 4_000];
/// Height of the strip at the lower edge of the picture where the browser controls live.
const SWIPE_LOWER_EDGE_PX: f64 = 96.0;
/// How long the name of a new channel shows in the full screen bar.
const NOW_NAME_MS: u32 = 3_000;
/// How long the programme line over the picture shows outside full screen.
const OSD_SHOW_MS: u32 = 5_000;

fn now_ms() -> u64 { window().and_then(|win| win.performance()).map_or(0, |perf| perf.now().max(0.0) as u64) }

/// Why nothing plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Problem {
    Refused(WebPlayerRefusalDto),
    /// No answer from the server, or an unexpected one.
    Server,
    /// The browser or the source gave up.
    Playback,
}

impl Problem {
    /// The problem behind a refused start, with the answer of the server if there is one.
    pub(crate) fn of_answer(answer: Option<WebPlayerErrorDto>) -> Self {
        answer.map_or(Self::Server, |body| Self::Refused(body.error))
    }

    /// The problem behind a picture that ended early.
    pub(crate) fn of_failure(failure: TitleFailure) -> Self {
        match failure {
            TitleFailure::Ended(Some(answer)) => Self::Refused(answer.error),
            TitleFailure::Undecodable | TitleFailure::Ended(None) => Self::Playback,
        }
    }

    pub(crate) const fn text_key(self) -> &'static str {
        match self {
            Self::Refused(WebPlayerRefusalDto::FeatureDisabled) => "MESSAGES.WEB_PLAYER.FEATURE_DISABLED",
            Self::Refused(WebPlayerRefusalDto::NotFound) => "MESSAGES.WEB_PLAYER.NOT_FOUND",
            Self::Refused(WebPlayerRefusalDto::PlacesTaken) => "MESSAGES.WEB_PLAYER.PLACES_TAKEN",
            Self::Refused(WebPlayerRefusalDto::UnsupportedContainer) => "MESSAGES.WEB_PLAYER.UNSUPPORTED_CONTAINER",
            Self::Refused(WebPlayerRefusalDto::UnsupportedVideo) => "MESSAGES.WEB_PLAYER.UNSUPPORTED_VIDEO",
            Self::Refused(WebPlayerRefusalDto::UnsupportedAudio) => "MESSAGES.WEB_PLAYER.UNSUPPORTED_AUDIO",
            Self::Refused(WebPlayerRefusalDto::SourceFailed) | Self::Playback => "MESSAGES.WEB_PLAYER.PLAYBACK",
            Self::Server => "MESSAGES.WEB_PLAYER.SERVER",
        }
    }

    /// Whether another try with the same title can help.
    const fn can_retry(self) -> bool {
        matches!(
            self,
            Self::Server
                | Self::Playback
                | Self::Refused(WebPlayerRefusalDto::PlacesTaken | WebPlayerRefusalDto::SourceFailed)
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Shown {
    Idle,
    /// With the part a jump in a film leads to.
    Loading(Option<WebPlayerPartDto>),
    Playing(Rc<WebPlayerSessionDto>),
    Failed(Problem),
}

/// The title that shall play and the session the server holds for this page.
///
/// One start runs at a time. A title chosen meanwhile is started afterwards and takes over the place of the one before,
/// so quick switching never holds two places.
#[derive(Default)]
struct Wish {
    title: Option<WebPlayerTitleDto>,
    /// Second of a film to begin with.
    start_secs: Option<u32>,
    /// Member of a failover group the viewer picked instead of the group itself.
    picked: Option<u32>,
    /// What the browser could not play of the group.
    failed_sources: Vec<u32>,
    /// Members this browser could not decode in earlier sessions; a new start skips them.
    avoid_sources: Vec<u32>,
    /// What stays on the page when nothing shall play.
    problem: Option<Problem>,
    /// Progress coordinates of `title`, for starting it again after the page was kept.
    progress: Option<PlayProgressTarget>,
    /// The page was hidden and its session stopped; the next show starts the title again.
    left: bool,
    /// `progress` names a place the picture had reached, not one saved before.
    reached: bool,
    /// Grows with every wish, also for the same title again.
    number: u32,
    session: Option<String>,
    starting: bool,
}

impl Wish {
    /// Whether `session` is what plays now. Once the next title is asked for, the end of the one before says nothing.
    fn plays(&self, session: &str) -> bool { !self.starting && self.session.as_deref() == Some(session) }

    /// Whether `session` plays `title`.
    fn is_of(&self, session: &WebPlayerSessionDto, title: &WebPlayerTitleDto) -> bool {
        self.plays(&session.session_id) && self.title.as_ref() == Some(title)
    }

    /// What an early end at `secs` leads to. `gone` tells that the server no longer keeps `session`.
    fn early_end(&self, session: &str, secs: u32, gone: bool) -> EarlyEnd {
        if !self.plays(session) {
            EarlyEnd::MovedOn
        } else if gone {
            EarlyEnd::Stop
        } else {
            EarlyEnd::GoOn(secs)
        }
    }

    /// Notes that the browser cannot play `source`. `false` when nothing is left to try.
    fn give_up(&mut self, source: Option<u32>) -> bool {
        let Some(source) = source.filter(|source| !self.failed_sources.contains(source)) else { return false };
        self.failed_sources.push(source);
        self.failed_sources.len() <= MAX_FAILED_SOURCES
    }

    /// Notes `source` after a format refusal, or after a source failure of a fixed member.
    /// `false` when nothing is left to try or the failure gives no reason to try another source.
    fn next_source_for(&mut self, failure: &TitleFailure, fixed_source: bool, source: Option<u32>) -> bool {
        (failure.is_about_format() || (fixed_source && failure.is_source_failure())) && self.give_up(source)
    }

    /// Seconds from the start of `part` to the wanted place: a part begins with the keyframe before it.
    fn begin_at(&self, part: Option<WebPlayerPartDto>) -> u32 {
        let ahead = part.zip(self.start_secs).map_or(0, |(part, secs)| secs.saturating_sub(part.offset_secs));
        // More than that is no keyframe, the server began somewhere else on purpose.
        if ahead < MAX_KEYFRAME_SECS {
            ahead
        } else {
            0
        }
    }

    /// Whether `part` was opened for `secs`, so that nothing is left to jump to.
    fn begins_at(&self, part: Option<WebPlayerPartDto>, secs: u32) -> bool {
        self.start_secs == Some(secs) && part.is_some_and(|part| part.offset_secs + self.begin_at(Some(part)) == secs)
    }

    fn request(&self) -> Option<WebPlayerStartDto> {
        let title = self.picked.map(WebPlayerTitleDto::VirtualId).or_else(|| self.title.clone());
        Some(WebPlayerStartDto {
            title: self.title.as_ref().and(title)?,
            client: WebPlayerClientDto::default(),
            replaces: self.session.clone(),
            start_secs: self.start_secs,
            failed_sources: self.failed_sources.clone(),
            avoid_sources: self.avoid_sources.clone(),
        })
    }

    /// The page goes away: notes the place for the return and gives the session to stop. The session stays noted, so
    /// that the next start replaces it when the stop is still on its way.
    fn leave(&mut self, reached: Option<u32>) -> Option<String> {
        if let Some(progress) = self.progress.as_mut() {
            progress.start_secs = reached.or(progress.start_secs);
        }
        self.reached |= reached.is_some();
        self.left = true;
        self.session.clone()
    }
}

/// The member to remember for this browser: the session played one member of a group and the browser could not
/// decode it, although the server expected it to play. One that ran for `played_secs` before only had a bad moment.
fn undecodable_member(session: &WebPlayerSessionDto, failure: &TitleFailure, played_secs: u32) -> Option<u32> {
    (matches!(failure, TitleFailure::Undecodable) && session.fixed_source && !played_long_enough(played_secs))
        .then_some(session.source)
        .flatten()
}

/// How long the server may take to tell whether it still keeps the session.
const GO_ON_WAIT_MS: u32 = 5_000;

/// No film has keyframes further apart.
const MAX_KEYFRAME_SECS: u32 = 60;

fn nothing(problem: Option<Problem>) -> Shown { problem.map_or(Shown::Idle, Shown::Failed) }

/// Whether the stage starts `title` again when the page comes back from the back/forward cache. A past programme is
/// started by the archive player, which knows its place.
fn restarts_on_return(left: bool, title: Option<&WebPlayerTitleDto>) -> bool {
    left && title.is_some_and(|title| !matches!(title, WebPlayerTitleDto::Archive(_)))
}

/// Whether `action` works on the picture, so it needs the `<video>` element.
fn needs_video(action: PlayerAction) -> bool {
    matches!(
        action,
        PlayerAction::TogglePlay
            | PlayerAction::ToggleMute
            | PlayerAction::SeekBy(_)
            | PlayerAction::TogglePictureInPicture
    )
}

/// Whether the bar shows for a video that was just attached: it has not played yet, or it ended.
fn paused_at_attach(playing: bool, ended: bool) -> bool { ended || !playing }

/// Whether `client_y` is in the strip at the lower edge of a screen ending at `bottom`.
fn hits_lower_edge(client_y: f64, bottom: f64) -> bool { client_y > bottom - SWIPE_LOWER_EDGE_PX }

/// What an early end of the picture leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EarlyEnd {
    /// Open the film again at this second.
    GoOn(u32),
    /// The server ended the session, so the page stops and the viewer starts again by hand.
    Stop,
    /// Another session plays or is being started already.
    MovedOn,
}

struct ProgressObserver {
    attached: AttachedProgress,
    part: Option<WebPlayerPartDto>,
    _interval: Interval,
}

impl ProgressObserver {
    fn sample(&self) -> Option<PlaybackSample> { Some(self.attached.snapshot()?.sample().in_film(self.part)) }
}

struct ProgressRunner {
    player: Weak<Player>,
    service: WebProgressService,
    gate: WebProgressGate,
    state: RefCell<ProgressSaveState>,
    observer: RefCell<Option<Weak<ProgressObserver>>>,
    /// Whether the picture of this session has played. A start that the browser refused
    /// sends no heartbeat, so its place on the server ends by itself.
    has_played: Cell<bool>,
    /// Told whether the picture ended (`true`) or plays again (`false`).
    ended_mirror: Rc<RefCell<Option<Callback<bool>>>>,
    /// Told whether the picture is paused (`true`) or playing (`false`).
    paused_mirror: Rc<RefCell<Option<Callback<bool>>>>,
}

impl ProgressRunner {
    fn new(gate: WebProgressGate, player: Weak<Player>) -> Self {
        let mut state = ProgressSaveState::default();
        if gate.is_forbidden() {
            state.set_forbidden(true);
        }
        Self {
            player,
            service: WebProgressService::new(),
            gate,
            state: RefCell::new(state),
            observer: RefCell::default(),
            has_played: Cell::default(),
            ended_mirror: Rc::default(),
            paused_mirror: Rc::default(),
        }
    }

    fn sync_forbidden(&self) {
        if self.gate.is_forbidden() {
            self.state.borrow_mut().set_forbidden(true);
        }
    }

    fn leaving_secs(&self) -> Option<u32> {
        let observer = self.observer.borrow().as_ref().and_then(Weak::upgrade);
        let shown = observer.as_ref().and_then(|observer| Some(observer.attached.snapshot()?.sample()));
        self.state.borrow().leaving_secs(shown, observer.and_then(|observer| observer.part))
    }

    fn active_sample(&self) -> Option<PlaybackSample> {
        self.observer.borrow().as_ref().and_then(Weak::upgrade)?.sample()
    }

    fn seek_to(&self, secs: u32) {
        if let Some(player) = self.player.upgrade() {
            player.seek_to(secs);
        }
    }

    fn start_title(self: &Rc<Self>, target: Option<PlayProgressTarget>) -> u64 {
        let sample = self.active_sample();
        let flush_job = self.state.borrow_mut().flush_active(sample);
        if let Some(job) = flush_job {
            self.spawn_save(job);
        }
        self.sync_forbidden();
        let should_fetch = self.state.borrow_mut().begin_title(target);
        let generation = self.state.borrow().current_generation();
        if should_fetch {
            if let Some(target) = target {
                let runner = Rc::clone(self);
                spawn_local(async move {
                    // The title may just have been left, with its position still on the way.
                    runner.gate.saves_done().await;
                    let mapped = runner.load_progress(target).await;
                    let seek = runner.state.borrow_mut().on_progress_loaded(generation, mapped);
                    if let Some(secs) = seek {
                        runner.seek_to(secs);
                    }
                });
            }
        }
        generation
    }

    /// The stored record of `target`. A passing error is tried again, since nothing is saved without an answer.
    async fn load_progress(&self, target: PlayProgressTarget) -> Result<Option<WatchProgressDto>, bool> {
        for wait_ms in LOAD_RETRY_MS {
            match self.service.get_one(target.kind, target.item_id).await {
                Ok(dto) => return Ok(dto),
                Err(err) if is_forbidden_error(&err) => {
                    self.gate.mark_forbidden();
                    return Err(true);
                }
                Err(_) => TimeoutFuture::new(wait_ms).await,
            }
        }
        Err(false)
    }

    fn attach_session(self: &Rc<Self>, video: &Element, part: Option<WebPlayerPartDto>) -> (u64, Rc<ProgressObserver>) {
        self.has_played.set(false);
        let generation = self.state.borrow().current_generation();
        let runner_events = Rc::clone(self);
        let attached = AttachedProgress::attach(video, move |payload: VideoProgressPayload| {
            runner_events.handle_video_event(part, payload);
        });
        let runner_tick = Rc::clone(self);
        let interval = Interval::new(SAVE_INTERVAL_MS, move || runner_tick.on_tick());
        let observer = Rc::new(ProgressObserver { attached, part, _interval: interval });
        *self.observer.borrow_mut() = Some(Rc::downgrade(&observer));
        (generation, observer)
    }

    fn emit_paused(&self, paused: bool) {
        let mirror = self.paused_mirror.borrow().clone();
        if let Some(mirror) = mirror {
            mirror.emit(paused);
        }
    }

    fn emit_ended(&self, ended: bool) {
        let mirror = self.ended_mirror.borrow().clone();
        if let Some(mirror) = mirror {
            mirror.emit(ended);
        }
    }

    fn record(self: &Rc<Self>, sample: PlaybackSample) {
        let job = self.state.borrow_mut().record_sample(sample);
        if let Some(job) = job {
            self.spawn_save(job);
        }
    }

    fn handle_video_event(self: &Rc<Self>, part: Option<WebPlayerPartDto>, payload: VideoProgressPayload) {
        self.sync_forbidden();
        if self.observer.borrow().is_none() {
            return;
        }
        let sample = payload.sample().in_film(part);
        match payload.kind {
            VideoEventKind::Metadata => {
                // A film of unknown length can still go on at its saved position.
                let length = part.map_or(payload.duration, |part| part.duration_secs.or(Some(u32::MAX)));
                let seek = self.state.borrow_mut().on_video_duration(length);
                let begins_there =
                    |secs| self.player.upgrade().is_some_and(|player| player.wish.borrow().begins_at(part, secs));
                if let Some(secs) = seek.filter(|secs| !begins_there(*secs)) {
                    self.seek_to(secs);
                }
            }
            VideoEventKind::Pause => {
                self.emit_paused(true);
                self.record(sample);
            }
            // A jump alone saves nothing; 5s must play at the new place first.
            VideoEventKind::Seeking => self.state.borrow_mut().note_seek(sample.position_secs),
            VideoEventKind::Ended => match part.map_or(PartEnd::Over, |part| payload.sample().part_end(part)) {
                PartEnd::Over => {
                    self.record(sample);
                    self.emit_paused(true);
                    self.emit_ended(true);
                }
                // Neither watched nor a reason for the next episode. The place stays saved and play goes on by hand.
                PartEnd::Unclear => {
                    self.record(sample);
                    self.emit_paused(true);
                }
                early => {
                    self.record(sample);
                    if let Some(player) = self.player.upgrade() {
                        if let PartEnd::GoOn(secs) = early {
                            player.go_on(secs);
                        } else {
                            player.change(None, None, Some(Problem::Playback));
                        }
                    }
                }
            },
            VideoEventKind::Play => {
                self.has_played.set(true);
                self.emit_paused(false);
                self.emit_ended(false);
            }
        }
    }

    fn on_tick(self: &Rc<Self>) {
        self.sync_forbidden();
        let Some(observer) = self.observer.borrow().as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let Some(snap) = observer.attached.snapshot() else {
            return;
        };
        if snap.playing && !snap.ended {
            self.record(snap.sample().in_film(observer.part));
        }
    }

    /// The picture on stage makes room for the film from `secs` on, so where it stands does not count any more.
    fn go_on_at(&self, secs: u32) {
        *self.observer.borrow_mut() = None;
        self.state.borrow_mut().go_on_at(secs);
    }

    fn detach_session(self: &Rc<Self>, session_generation: u64, observer: Rc<ProgressObserver>) {
        let sample = self.observer.borrow().as_ref().and_then(|_| observer.sample());
        if self.state.borrow().current_generation() == session_generation {
            let flush_job = self.state.borrow_mut().flush_active(sample);
            if let Some(job) = flush_job {
                self.spawn_save(job);
            }
        }
        *self.observer.borrow_mut() = None;
        drop(observer);
    }

    fn leave_page(&self) {
        self.sync_forbidden();
        let sample = self.active_sample();
        if let Some(payload) = self.state.borrow_mut().prepare_leave_keepalive(sample) {
            if let Ok(body_json) = serde_json::to_string(&payload.dto) {
                media::save_progress_on_leave(
                    &self.service.item_path(payload.kind, payload.item_id),
                    get_token(),
                    &body_json,
                );
            }
        }
    }

    fn spawn_save(self: &Rc<Self>, job: SaveJob) {
        let runner = Rc::clone(self);
        runner.gate.save_started();
        spawn_local(async move {
            let mut current = Some(job);
            while let Some(job) = current {
                let service = runner.service.clone();
                let (kind, item_id, dto) = (job.kind, job.item_id, job.dto.clone());
                let save = Box::pin(async move { service.save(kind, item_id, &dto).await });
                match select(save, TimeoutFuture::new(STUCK_SAVE_MS)).await {
                    Either::Left((outcome, _)) => {
                        if outcome == SaveProgressOutcome::Forbidden {
                            runner.gate.mark_forbidden();
                        }
                        current = runner.state.borrow_mut().finish_save(&job, outcome);
                    }
                    Either::Right(((), save)) => {
                        // Taken back, so that it cannot overwrite the newer place of the next save.
                        drop(save);
                        current = runner.state.borrow_mut().expire_stuck_save(&job);
                    }
                }
            }
            runner.gate.save_ended();
        });
    }
}

struct Player {
    service: WebPlayerService,
    wish: RefCell<Wish>,
    /// Seconds the running member of a group has played in this session.
    played_secs: Cell<u32>,
    shown: UseStateSetter<Shown>,
    progress: Rc<ProgressRunner>,
    /// The picture while a title plays.
    video: RefCell<Option<Element>>,
    /// Set for a film the browser cannot jump in by itself.
    part: Cell<Option<WebPlayerPartDto>>,
}

impl Player {
    fn play(self: &Rc<Self>, title: Option<WebPlayerTitleDto>, progress: Option<PlayProgressTarget>) {
        self.progress.start_title(title.as_ref().and(progress));
        self.part.set(None);
        {
            let mut wish = self.wish.borrow_mut();
            wish.progress = progress;
            wish.reached = false;
            wish.left = false;
        }
        self.choose(None);
        self.change(title, progress.and_then(|progress| progress.start_secs), None);
    }

    /// The next start asks for this member of the group, and for every one the browser failed at before again.
    fn choose(&self, picked: Option<u32>) {
        let mut wish = self.wish.borrow_mut();
        wish.picked = picked;
        wish.failed_sources.clear();
    }

    /// Plays another member of the failover group on stage.
    fn play_source(self: &Rc<Self>, title: WebPlayerTitleDto, member_vid: u32) {
        self.choose(Some(member_vid));
        self.change(Some(title), None, None);
    }

    /// Plays the title again after a problem, where it stopped.
    fn retry(self: &Rc<Self>, title: WebPlayerTitleDto, progress: Option<PlayProgressTarget>) {
        self.wish.borrow_mut().failed_sources.clear();
        let reached = self.progress.state.borrow().reached_secs();
        let progress =
            progress.map(|target| PlayProgressTarget { start_secs: reached.or(target.start_secs), ..target });
        self.play(Some(title), progress);
    }

    fn seek_to(self: &Rc<Self>, secs: u32) {
        let video = self.video.borrow().clone();
        let Some(part) = self.part.get() else {
            if let Some(video) = video {
                media::seek_to(&video, f64::from(secs));
            }
            return;
        };
        let secs = part.duration_secs.map_or(secs, |length| secs.min(length.saturating_sub(1)));
        let is_loaded = video
            .zip(secs.checked_sub(part.offset_secs))
            .is_some_and(|(video, secs)| media::seek_loaded(&video, f64::from(secs)));
        if !is_loaded {
            self.jump(secs);
        }
    }

    fn seek_by(self: &Rc<Self>, video: &Element, delta_secs: i32) {
        if let Some(part) = self.part.get() {
            let position = part.offset_secs.saturating_add(media::position(video));
            self.seek_to(position.saturating_add_signed(delta_secs));
        } else {
            media::seek_by(video, f64::from(delta_secs));
        }
    }

    /// Goes on at `secs` after an early end, unless the server ended the session meanwhile.
    /// Only a clear refusal of the heartbeat counts as gone; a failed request goes on as a source break.
    fn go_on(self: &Rc<Self>, secs: u32) {
        let Some(session_id) = self.wish.borrow().session.clone() else {
            return;
        };
        let player = Rc::clone(self);
        spawn_local(async move {
            // An answer that does not come is no refusal.
            let heartbeat = pin!(player.service.heartbeat(&session_id));
            let answer = select(heartbeat, TimeoutFuture::new(GO_ON_WAIT_MS)).await;
            let gone = matches!(answer, Either::Left((Ok(false), _)));
            let decision = player.wish.borrow().early_end(&session_id, secs, gone);
            match decision {
                EarlyEnd::GoOn(secs) => player.jump(secs),
                EarlyEnd::Stop => player.fail(&session_id, Problem::Playback),
                EarlyEnd::MovedOn => {}
            }
        });
    }

    /// Asks for the film from `secs` on.
    fn jump(self: &Rc<Self>, secs: u32) {
        let title = self.wish.borrow().title.clone();
        if let Some(part) = self.part.get().filter(|_| title.is_some()) {
            self.progress.go_on_at(secs);
            self.part.set(Some(WebPlayerPartDto { offset_secs: secs, ..part }));
            self.change(title, Some(secs), None);
        }
    }

    fn change(self: &Rc<Self>, title: Option<WebPlayerTitleDto>, start_secs: Option<u32>, problem: Option<Problem>) {
        let shown = if title.is_some() { Shown::Loading(self.part.get()) } else { nothing(problem) };
        let start = {
            let mut wish = self.wish.borrow_mut();
            wish.title = title;
            wish.start_secs = start_secs;
            wish.problem = problem;
            wish.number = wish.number.wrapping_add(1);
            !std::mem::replace(&mut wish.starting, true)
        };
        self.shown.set(shown);
        if start {
            let player = Rc::clone(self);
            spawn_local(async move { player.run().await });
        }
    }

    async fn run(&self) {
        loop {
            let (request, problem, number, previous) = {
                let wish = self.wish.borrow();
                (wish.request(), wish.problem, wish.number, wish.session.clone())
            };
            let shown = if let Some(request) = request {
                self.start(WebPlayerStartDto { client: media::client(), ..request }).await
            } else {
                self.stop(previous).await;
                nothing(problem)
            };
            let mut wish = self.wish.borrow_mut();
            if wish.number == number {
                wish.starting = false;
                drop(wish);
                if let Shown::Playing(session) = &shown {
                    self.part.set(session.part);
                }
                self.shown.set(shown);
                return;
            }
        }
    }

    async fn start(&self, request: WebPlayerStartDto) -> Shown {
        match self.service.start(&request).await {
            Ok(Some(session)) => {
                let left = {
                    let mut wish = self.wish.borrow_mut();
                    wish.session = Some(session.session_id.clone());
                    wish.left
                };
                if left {
                    // The page went away while this start was on its way.
                    media::stop_on_leave(&self.service.session_path(&session.session_id), get_token());
                }
                Shown::Playing(Rc::new(session))
            }
            Ok(None) => Shown::Failed(Problem::Server),
            Err(failure) => {
                // The page shows no title now, so the one before gives its place back.
                self.stop(request.replaces).await;
                Shown::Failed(Problem::of_answer(failure.body))
            }
        }
    }

    async fn stop(&self, session: Option<String>) {
        if let Some(session) = session {
            self.wish.borrow_mut().session = None;
            let _ = self.service.stop(&session).await;
        }
    }

    fn fail(self: &Rc<Self>, session: &str, problem: Problem) {
        let plays = self.wish.borrow().plays(session);
        if plays {
            self.change(None, None, Some(problem));
        }
    }

    /// The picture of `session` ended early. When the format is the reason, or the session plays a fixed
    /// member and the source failed, the next member of its failover group gets a try.
    fn ended_early(self: &Rc<Self>, session: &WebPlayerSessionDto, failure: TitleFailure) {
        let title = {
            let mut wish = self.wish.borrow_mut();
            if !wish.plays(&session.session_id) {
                return;
            }
            if let Some(member) = undecodable_member(session, &failure, self.played_secs.get()) {
                remember_avoid_source(member);
                wish.avoid_sources = stored_avoid_source_ids();
            }
            wish.title.clone().filter(|_| wish.next_source_for(&failure, session.fixed_source, session.source))
        };
        if title.is_some() {
            self.change(title, None, None);
        } else {
            self.fail(&session.session_id, Problem::of_failure(failure));
        }
    }

    fn leave_page(&self) {
        // Saving the place forgets it, so it is read first.
        let reached = self.progress.leaving_secs();
        self.progress.leave_page();
        let session = self.wish.borrow_mut().leave(reached);
        if let Some(session) = session {
            media::stop_on_leave(&self.service.session_path(&session), get_token());
        }
    }

    /// Starts the stopped title again when the page comes back, with the source that was chosen.
    fn return_page(self: &Rc<Self>) {
        let (left, reached, title, progress) = {
            let mut wish = self.wish.borrow_mut();
            (std::mem::take(&mut wish.left), wish.reached, wish.title.clone(), wish.progress)
        };
        if let Some(title) = title.filter(|title| restarts_on_return(left, Some(title))) {
            self.progress.start_title(progress);
            // Left before anything played, the saved place counts as at the first start.
            if reached {
                self.progress.state.borrow_mut().start_exactly();
            }
            self.part.set(None);
            self.change(Some(title), progress.and_then(|progress| progress.start_secs), None);
        }
    }
}

/// What the picture shows, told once a second while a title is on stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackReport {
    pub title: WebPlayerTitleDto,
    pub sample: PlaybackSample,
}

struct PlaybackReporter {
    _attached: Rc<AttachedProgress>,
    _interval: Interval,
}

impl PlaybackReporter {
    fn attach(video: &Element, title: WebPlayerTitleDto, on_playback: Callback<PlaybackReport>) -> Self {
        let attached = Rc::new(AttachedProgress::attach(video, |_| ()));
        let observed = Rc::clone(&attached);
        let interval = Interval::new(REPORT_INTERVAL_MS, move || {
            if let Some(snapshot) = observed.snapshot() {
                on_playback.emit(PlaybackReport { title: title.clone(), sample: snapshot.sample() });
            }
        });
        Self { _attached: attached, _interval: interval }
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerStageProps {
    /// The title to play.
    pub item: WebPlayerTitleDto,
    /// Watch progress coordinates for movies and episodes; `None` for live channels.
    #[prop_or_default]
    pub progress: Option<PlayProgressTarget>,
    /// Episode to offer when this one ends; `None` for movies, channels and the last episode.
    #[prop_or_default]
    pub next_episode: Option<Rc<PlayRequest>>,
    /// Asked to play `next_episode` instead of the title on stage.
    #[prop_or_default]
    pub on_next_episode: Callback<PlayRequest>,
    /// Buttons of the page around, shown first in the bar below the picture.
    #[prop_or_default]
    pub tools: Html,
    /// Channels to choose from at the side of the picture in full screen.
    #[prop_or_default]
    pub channels: Option<Html>,
    /// Position bar for a stream whose length only the page around knows. It takes the place of the one of the browser.
    #[prop_or_default]
    pub position: Option<Html>,
    /// Hears what the picture shows. It has to stay the same callback while a title is on stage.
    #[prop_or_default]
    pub on_playback: Option<Callback<PlaybackReport>>,
    /// Takes jumps by key, in seconds, that lead behind the start of the picture.
    #[prop_or_default]
    pub on_seek_by: Option<Callback<i32>>,
    /// Steps to the previous or next channel; `None` outside live TV.
    #[prop_or_default]
    pub on_channel_step: Option<Callback<ChannelStep>>,
    /// Programme panel of a live channel, over the picture while open; `None` outside live TV.
    #[prop_or_default]
    pub guide_panel: Option<Html>,
    /// Channel and running programme as one line, shown when a live channel starts.
    #[prop_or_default]
    pub live_osd: Option<String>,
    /// Called when the stop button ends the title here, so the page around can show its idle state.
    #[prop_or_default]
    pub on_stopped: Callback<()>,
}

/// What the next-episode panel shows and answers.
struct NextPanelArgs<'a> {
    translate: &'a YewI18n,
    title: &'a str,
    seconds: u32,
    on_play_next: Callback<String>,
    on_cancel_next: Callback<String>,
}

fn next_episode_panel(args: NextPanelArgs<'_>) -> Html {
    let NextPanelArgs { translate, title, seconds, on_play_next, on_cancel_next } = args;
    html! {
        <div class="tp__web-player-stage__next-panel">
            <strong>{ title }</strong>
            <span>{ translate.t("LABEL.WEB_PLAYER_NEXT_EPISODE_IN").replace("{seconds}", &seconds.to_string()) }</span>
            <TextButton
                class="primary"
                name="play-next-episode"
                icon="Play"
                title={translate.t("LABEL.WEB_PLAYER_PLAY_NEXT_NOW")}
                onclick={on_play_next}
            />
            <TextButton name="cancel-next-episode" title={translate.t("LABEL.CANCEL")} onclick={on_cancel_next} />
        </div>
    }
}

/// What the stage toolbar shows and answers.
struct StageToolbarArgs<'a> {
    translate: &'a YewI18n,
    pip_enabled: bool,
    fullscreen: bool,
    on_fullscreen: Callback<String>,
    on_picture: Callback<String>,
    on_help: Callback<String>,
    on_stop: Callback<String>,
}

fn stage_toolbar(args: StageToolbarArgs<'_>) -> Html {
    let StageToolbarArgs { translate, pip_enabled, fullscreen, on_fullscreen, on_picture, on_help, on_stop } = args;
    let fullscreen_label = translate.t(fullscreen_key(fullscreen));
    html! {
        <>
            <TextButton
                name="stop"
                icon="Stop"
                title={translate.t("LABEL.WEB_PLAYER_STOP")}
                hint={translate.t("LABEL.WEB_PLAYER_STOP")}
                onclick={on_stop}
            />
            if pip_enabled {
                <TextButton
                    name="picture-in-picture"
                    icon="Video"
                    title={translate.t("LABEL.WEB_PLAYER_PICTURE_IN_PICTURE")}
                    hint={translate.t("LABEL.WEB_PLAYER_PICTURE_IN_PICTURE")}
                    onclick={on_picture}
                />
            }
            <TextButton
                name="shortcuts-help"
                icon="Help"
                class="tp__web-player-stage__shortcuts"
                title={translate.t("LABEL.WEB_PLAYER_SHORTCUTS")}
                hint={translate.t("LABEL.WEB_PLAYER_SHORTCUTS")}
                onclick={on_help}
            />
            <TextButton
                name="fullscreen"
                icon="Expand"
                title={fullscreen_label.clone()}
                hint={fullscreen_label}
                onclick={on_fullscreen}
            />
        </>
    }
}

const fn fullscreen_key(fullscreen: bool) -> &'static str {
    if fullscreen {
        "LABEL.WEB_PLAYER_EXIT_FULLSCREEN"
    } else {
        "LABEL.WEB_PLAYER_FULLSCREEN"
    }
}

/// What the bar over the picture of a channel shows and answers.
struct LiveBarArgs<'a> {
    translate: &'a YewI18n,
    title: Option<String>,
    /// `None` while there is no picture, so only the choices show.
    playing: Option<bool>,
    /// In percent, 0 while muted.
    loudness: u8,
    /// Whether the page can set the loudness; without it, mute is all there is.
    loudness_settable: bool,
    pip_enabled: bool,
    fullscreen: bool,
    /// Channel steps, channel list and the tools of the page around: always in the line.
    staying: Html,
    /// Track menus, source menu and guide button: in the line on a wide picture,
    /// in the live menu on a narrow one.
    extra: Html,
    /// The menu with the extra buttons, shown only on a narrow picture.
    menu: Html,
    on_play_pause: Callback<String>,
    on_stop: Callback<String>,
    on_mute: Callback<String>,
    on_loudness: Callback<u8>,
    on_picture: Callback<String>,
    on_help: Callback<String>,
    on_fullscreen: Callback<String>,
    on_focus_in: Callback<FocusEvent>,
    on_focus_out: Callback<FocusEvent>,
}

/// The bar over the picture of a channel. It has no position and no time: a channel has neither.
fn live_bar(args: LiveBarArgs<'_>) -> Html {
    let LiveBarArgs {
        translate,
        title,
        playing,
        loudness,
        loudness_settable,
        pip_enabled,
        fullscreen,
        staying,
        extra,
        menu,
        on_play_pause,
        on_stop,
        on_mute,
        on_loudness,
        on_picture,
        on_help,
        on_fullscreen,
        on_focus_in,
        on_focus_out,
    } = args;
    let fullscreen_label = translate.t(fullscreen_key(fullscreen));
    html! {
        <div class="tp__web-player-stage__live-bar" onfocusin={on_focus_in} onfocusout={on_focus_out}>
            if let Some(playing) = playing {
                <TextButton
                    name="play-pause"
                    icon={if playing { "Pause" } else { "Play" }}
                    title={translate.t(if playing { "LABEL.MUSIC_PAUSE" } else { "LABEL.WEB_PLAYER_PLAY" })}
                    hint={translate.t(if playing { "LABEL.MUSIC_PAUSE" } else { "LABEL.WEB_PLAYER_PLAY" })}
                    onclick={on_play_pause}
                />
                <TextButton
                    name="stop"
                    icon="Stop"
                    title={translate.t("LABEL.WEB_PLAYER_STOP")}
                    hint={translate.t("LABEL.WEB_PLAYER_STOP")}
                    onclick={on_stop}
                />
                <TextButton
                    name="mute"
                    icon={if loudness == 0 { "VolumeOff" } else { "Volume" }}
                    title={translate.t(if loudness == 0 { "LABEL.MUSIC_UNMUTE" } else { "LABEL.MUSIC_MUTE" })}
                    hint={translate.t(if loudness == 0 { "LABEL.MUSIC_UNMUTE" } else { "LABEL.MUSIC_MUTE" })}
                    onclick={on_mute}
                />
                if loudness_settable {
                    <div class="tp__web-player-stage__loudness">
                        <RangeSlider
                            name="loudness"
                            value={loudness}
                            aria_label={translate.t("LABEL.MUSIC_VOLUME")}
                            aria_valuetext={format!("{loudness}%")}
                            on_change={on_loudness}
                        />
                    </div>
                }
            }
            <span class="tp__web-player-stage__live-title">{ title.unwrap_or_default() }</span>
            { staying }
            <span class="tp__web-player-stage__live-bar-extra">
                { extra }
                if pip_enabled && playing.is_some() {
                    <TextButton
                        name="picture-in-picture"
                        icon="Video"
                        title={translate.t("LABEL.WEB_PLAYER_PICTURE_IN_PICTURE")}
                        hint={translate.t("LABEL.WEB_PLAYER_PICTURE_IN_PICTURE")}
                        onclick={on_picture}
                    />
                }
                <TextButton
                    name="shortcuts-help"
                    icon="Help"
                    class="tp__web-player-stage__shortcuts"
                    title={translate.t("LABEL.WEB_PLAYER_SHORTCUTS")}
                    hint={translate.t("LABEL.WEB_PLAYER_SHORTCUTS")}
                    onclick={on_help}
                />
            </span>
            { menu }
            <TextButton
                name="live-fullscreen"
                icon="Expand"
                title={fullscreen_label.clone()}
                hint={fullscreen_label}
                onclick={on_fullscreen}
            />
        </div>
    }
}

/// Does `action` with the picture, if there is one.
fn with_video(video: &NodeRef, action: fn(&Element)) -> Callback<String> {
    let video = video.clone();
    Callback::from(move |_: String| {
        if let Some(video) = video.cast::<Element>() {
            action(&video);
        }
    })
}

/// Facts the bar timer and handlers read. Refreshed on every render, so no closure goes stale.
#[derive(Default)]
struct BarFacts {
    visibility: BarVisibility,
    paused: bool,
    channels_open: bool,
    help_open: bool,
    guide_open: bool,
}

impl BarFacts {
    fn visible(&self, now: u64, fullscreen: bool) -> bool {
        let menu_open = self.help_open || self.guide_open || media::popup_menu_open() || media::dialog_open();
        self.visibility.visible(now, fullscreen, self.channels_open, menu_open, self.paused)
    }
}

/// Told by the channel list over the picture that a channel was chosen, so the list closes. Groups leave it open.
#[derive(Clone, PartialEq)]
pub(super) struct ChannelChosen(pub Callback<()>);

/// One touch swipe on the picture: its start, how many pointers are down and the click it must not become.
#[derive(Default)]
struct SwipeTrack {
    start: Option<(i32, f64, f64)>,
    active: usize,
    multiple: bool,
    blocked: bool,
    suppress_click_at: u64,
}

/// Whether the event hit something on the picture that has a use of its own: the channel list, the live bar, a button
/// or, with `browser_controls`, the controls of the browser at the lower edge.
fn beside_picture(event: &MouseEvent, browser_controls: bool) -> bool {
    let Some(target) = event.target().and_then(|target| target.dyn_into::<Element>().ok()) else {
        return true;
    };
    if target
        .closest(".tp__web-player-stage__channels, .tp__web-player-stage__guide-panel, .tp__web-player-stage__live-bar, button")
        .ok()
        .flatten()
        .is_some()
    {
        return true;
    }
    if !browser_controls {
        return false;
    }
    // Yew listens at the root, so the event target chain, not the current target, holds the screen.
    let bottom = target
        .closest(".tp__web-player-stage__screen")
        .ok()
        .flatten()
        .map(|element| element.get_bounding_client_rect().bottom());
    bottom.is_none_or(|bottom| hits_lower_edge(f64::from(event.client_y()), bottom))
}

/// What the shortcuts dialog shows and answers.
struct ShortcutsDialogArgs<'a> {
    translate: &'a YewI18n,
    is_live: bool,
    channel_step: bool,
    on_close: Callback<()>,
    on_close_named: Callback<String>,
}

fn shortcuts_dialog(args: ShortcutsDialogArgs<'_>) -> Html {
    let ShortcutsDialogArgs { translate, is_live, channel_step, on_close, on_close_named } = args;
    html! {
        <CustomDialog
            class="tp__content-dialog"
            open={true}
            modal={true}
            close_on_backdrop_click={true}
            on_close={Some(on_close)}
            aria_label={translate.t("LABEL.WEB_PLAYER_SHORTCUTS")}
        >
            <h2>{ translate.t("LABEL.WEB_PLAYER_SHORTCUTS") }</h2>
            <div class="tp__web-player-stage__help">
                { for shortcut_help(is_live, channel_step).map(|(keys, label_key)| html! {
                    <>
                        <strong>{ keys }</strong>
                        <span>{ translate.t(label_key) }</span>
                    </>
                }) }
            </div>
            <div class="tp__dialog__toolbar">
                <div class="tp__dialog__toolbar-left"></div>
                <div class="tp__dialog__toolbar-right">
                    <TextButton name="close-shortcuts" title={translate.t("LABEL.CLOSE")} onclick={on_close_named} />
                </div>
            </div>
        </CustomDialog>
    }
}

/// The picture of the web player: starts the title, keeps its place on the server and gives it back.
#[component]
pub fn WebPlayerStage(props: &WebPlayerStageProps) -> Html {
    let translate = use_translation();
    let locale = use_active_locale();
    let tracks = use_state(|| Rc::new(VideoTracksPayload::default()));
    let tracks_holder = use_memo((), |()| Rc::new(RefCell::new(None::<AttachedTracks>)));
    let tracks_guard = use_memo((), |()| Rc::new(RefCell::new(RequestGuard::new())));
    let shown = use_state(|| Shown::Idle);
    let video = use_node_ref();
    let fallback_gate = use_memo((), |()| WebProgressGate::default());
    let progress_gate = use_context::<WebProgressGate>().unwrap_or_else(|| (*fallback_gate).clone());
    let player = {
        let shown = shown.setter();
        use_memo(progress_gate, move |gate| {
            Rc::new_cyclic(|player| Player {
                service: WebPlayerService::new(),
                wish: RefCell::new(Wish { avoid_sources: stored_avoid_source_ids(), ..Wish::default() }),
                played_secs: Cell::new(0),
                shown,
                progress: Rc::new(ProgressRunner::new(gate.clone(), player.clone())),
                video: RefCell::default(),
                part: Cell::default(),
            })
        })
    };

    let stage_ref = use_node_ref();
    let ended = use_state(|| false);
    let panel_cancelled = use_state(|| false);
    let countdown = use_state(AutoplayCountdown::default);
    // The running countdown timer, so Cancel can stop it before the next render.
    let countdown_interval = use_mut_ref(|| None::<Interval>);
    let help_open = use_state(|| false);
    let guide_open = use_state(|| false);
    let channels_open = use_state(|| false);
    let channels_ref = use_node_ref();
    let paused = use_state(|| true);
    let is_fullscreen = use_state(media::is_fullscreen);
    let is_live = props.progress.is_none() && matches!(props.item, WebPlayerTitleDto::VirtualId(_));
    // A channel has no length and no place, so its picture gets a bar of its own instead of the one of the browser.
    let bar_over_picture = is_live || *is_fullscreen;
    let loudness = use_state_eq(|| 100_u8);
    let bar_shown = use_state_eq(|| true);
    let bar_facts = use_mut_ref(BarFacts::default);
    let swipe = use_mut_ref(SwipeTrack::default);
    let now_name = use_state_eq(|| None::<String>);
    let name_session = use_mut_ref(|| None::<String>);
    let osd_shown = use_state_eq(|| None::<String>);
    // The session the programme line over the picture was shown for.
    let osd_guard = use_mut_ref(|| None::<String>);
    let known_sources = use_mut_ref(|| None::<(WebPlayerTitleDto, Vec<UserFailoverMemberDto>)>);
    let pip_enabled = use_memo((), |()| media::picture_in_picture_enabled());
    let volume_settable = use_memo((), |()| media::volume_settable());
    {
        // The runner lives in the memo above; the mirror always holds the newest setters.
        let (ended, panel_cancelled, countdown) = (ended.clone(), panel_cancelled.clone(), countdown.clone());
        *player.progress.ended_mirror.borrow_mut() = Some(Callback::from(move |is_ended: bool| {
            ended.set(is_ended);
            if !is_ended {
                panel_cancelled.set(false);
                countdown.set(AutoplayCountdown::default());
            }
        }));
        let paused = paused.clone();
        *player.progress.paused_mirror.borrow_mut() =
            Some(Callback::from(move |is_paused: bool| paused.set(is_paused)));
    }
    {
        let (ended, panel_cancelled, countdown, guide_open) =
            (ended.clone(), panel_cancelled.clone(), countdown.clone(), guide_open.clone());
        let next_id = props.next_episode.as_ref().map(|request| request.item.clone());
        use_effect_with((props.item.clone(), next_id), move |_| {
            ended.set(false);
            panel_cancelled.set(false);
            countdown.set(AutoplayCountdown::default());
            guide_open.set(false);
            || ()
        });
    }
    let panel_active = *ended && !*panel_cancelled && props.next_episode.is_some();
    {
        let (countdown, next_episode, on_next_episode) =
            (countdown.clone(), props.next_episode.clone(), props.on_next_episode.clone());
        let interval_ref = countdown_interval.clone();
        use_effect_with(panel_active, move |active| {
            if *active {
                // The state handle keeps the value of its render, so the timer counts on its own.
                let mut current = AutoplayCountdown::start(NEXT_EPISODE_COUNTDOWN_SECS);
                countdown.set(current);
                let shown = countdown.setter();
                let tick = move || {
                    let done = current.tick();
                    shown.set(current);
                    if let Some(next) = next_episode.as_ref().filter(|_| done) {
                        on_next_episode.emit((**next).clone());
                    }
                };
                *interval_ref.borrow_mut() = Some(Interval::new(1000, tick));
            }
            let taken_ref = interval_ref.clone();
            move || drop(taken_ref.borrow_mut().take())
        });
    }
    {
        let (player, video_ref, stage_ref) = (Rc::clone(&player), video.clone(), stage_ref.clone());
        let bar_facts = bar_facts.clone();
        let bar_shown = bar_shown.clone();
        let dialog_shown = *help_open;
        let pip = *pip_enabled;
        let on_seek_by = props.on_seek_by.clone();
        let on_channel_step = props.on_channel_step.clone();
        let channels_open = props.channels.is_some().then(|| channels_open.clone());
        let is_open = channels_open.as_deref().copied();
        let guide_open_state = guide_open.clone();
        let guide_is_open = *guide_open;
        use_key_down(
            (dialog_shown, is_live, pip, on_seek_by.clone(), on_channel_step.clone(), is_open, guide_is_open),
            move |event: &KeyboardEvent| {
                bar_facts.borrow_mut().visibility.activity(now_ms());
                bar_shown.set(true);
                if dialog_shown {
                    return;
                }
                let mut guard = KeyGuard::of(event, is_live, pip);
                // In full screen Escape leaves it; outside, it closes the programme panel.
                let leaves_panel = guide_is_open && !guard.default_prevented && !guard.target_blocked;
                if event.key() == "Escape" && leaves_panel && !media::is_fullscreen() {
                    guide_open_state.set(false);
                    return;
                }
                guard.channel_step = on_channel_step.is_some();
                let Some(action) = action_for_key(&event.key(), guard) else {
                    return;
                };
                // A channel that loads or failed has no picture; only its keys still answer.
                let video = video_ref.cast::<Element>();
                if needs_video(action) && video.is_none() {
                    return;
                }
                event.prevent_default();
                if event.repeat() && !action.repeats() {
                    return;
                }
                match action {
                    PlayerAction::TogglePlay => {
                        if let Some(video) = &video {
                            media::toggle_play(video);
                        }
                    }
                    PlayerAction::ToggleMute => {
                        if let Some(video) = &video {
                            media::toggle_mute(video);
                        }
                    }
                    PlayerAction::SeekBy(delta) => {
                        if let Some(video) = &video {
                            match &on_seek_by {
                                Some(on_seek_by) if media::position(video).checked_add_signed(delta).is_none() => {
                                    on_seek_by.emit(delta);
                                }
                                _ => player.seek_by(video, delta),
                            }
                        }
                    }
                    PlayerAction::ToggleFullscreen => {
                        if let Some(stage) = stage_ref.cast::<Element>() {
                            media::toggle_fullscreen(&stage);
                        }
                    }
                    PlayerAction::TogglePictureInPicture => {
                        if let Some(video) = &video {
                            media::toggle_picture_in_picture(video);
                        }
                    }
                    PlayerAction::ToggleChannels => {
                        if let Some(open) = channels_open.as_ref().filter(|_| media::is_fullscreen()) {
                            open.set(!**open);
                        }
                    }
                    PlayerAction::ChannelUp => {
                        if let Some(on_channel_step) = &on_channel_step {
                            on_channel_step.emit(ChannelStep::Up);
                        }
                    }
                    PlayerAction::ChannelDown => {
                        if let Some(on_channel_step) = &on_channel_step {
                            on_channel_step.emit(ChannelStep::Down);
                        }
                    }
                }
            },
        );
    }

    {
        // The list belongs to the full screen, so it is closed when that ends. A browser that ignores controlslist
        // shows the bare video with its own controls; it refuses a change to the stage without another click.
        let channels_open = channels_open.setter();
        let is_fullscreen = is_fullscreen.setter();
        let bar_facts = bar_facts.clone();
        let bar_shown = bar_shown.setter();
        use_effect_with((), move |()| {
            let listener = window().and_then(|win| win.document()).map(|document| {
                EventListener::new(&document, "fullscreenchange", move |_| {
                    if media::fullscreen_is_video() {
                        return;
                    }
                    let fullscreen = media::is_fullscreen();
                    is_fullscreen.set(fullscreen);
                    if fullscreen {
                        bar_facts.borrow_mut().visibility.activity(now_ms());
                        bar_shown.set(true);
                    } else {
                        channels_open.set(false);
                    }
                })
            });
            move || drop(listener)
        });
    }
    {
        // The list closes with every choice, so it opens where the running channel is.
        let channels_ref = channels_ref.clone();
        use_effect_with(*channels_open, move |open| {
            let list = channels_ref.cast::<Element>().filter(|_| *open);
            let row =
                list.as_ref().and_then(|list| list.query_selector(".tp__web-live__channel.active").ok().flatten());
            if let (Some(list), Some(row)) = (list, row) {
                let (list_rect, row_rect) = (list.get_bounding_client_rect(), row.get_bounding_client_rect());
                // A third from the top, so the first rows still leave the group button in view.
                #[allow(clippy::cast_possible_truncation)]
                list.set_scroll_top((row_rect.top() - list_rect.top() - list_rect.height() / 3.0) as i32);
            }
        });
    }
    {
        // The timer only feeds the facts; BarVisibility decides.
        let (bar_facts, bar_shown) = (bar_facts.clone(), bar_shown.clone());
        use_effect_with(bar_over_picture, move |over_picture| {
            let interval = (*over_picture).then(|| {
                let (facts, shown) = (bar_facts.clone(), bar_shown.clone());
                Interval::new(250, move || {
                    let visible = facts.borrow().visible(now_ms(), true);
                    shown.set(visible);
                })
            });
            move || drop(interval)
        });
    }
    {
        let player = Rc::clone(&player);
        use_effect_with((props.item.clone(), props.progress), move |(item, progress)| {
            player.play(Some(item.clone()), *progress);
        });
    }
    {
        let player = Rc::clone(&player);
        use_effect_with((), move |()| {
            let leaving = Rc::clone(&player);
            let page = Attached::page_leave(move || leaving.leave_page());
            let returning = Rc::clone(&player);
            let back = Attached::page_return(move || returning.return_page());
            move || {
                drop(page);
                drop(back);
                player.play(None, None);
            }
        });
    }

    let session = match &*shown {
        Shown::Playing(session) => Some(Rc::clone(session)),
        _ => None,
    };
    {
        // The newest facts, so the bar timer never reads the render of an old closure.
        let mut facts = bar_facts.borrow_mut();
        facts.paused = *paused;
        facts.channels_open = *channels_open && props.channels.is_some();
        facts.help_open = *help_open;
        facts.guide_open = *guide_open && props.guide_panel.is_some();
    }
    {
        let (now_name, name_session) = (now_name.clone(), name_session.clone());
        let (bar_facts, bar_shown) = (bar_facts.clone(), bar_shown.setter());
        // The programme line takes the place of the channel name in the full screen bar.
        let named = session.as_ref().map(|session| {
            (session.session_id.clone(), props.live_osd.clone().unwrap_or_else(|| session.title.clone()))
        });
        use_effect_with(named, move |named| {
            if named.is_some() {
                // A slow channel starts long after the last touch, its bar shows anyway.
                bar_facts.borrow_mut().visibility.activity(now_ms());
                bar_shown.set(true);
            }
            let show = named.as_ref().filter(|(id, title)| {
                let first = name_session.borrow().is_none();
                *name_session.borrow_mut() = Some(id.clone());
                !first && !title.is_empty()
            });
            let timeout = show.map(|(_, title)| {
                now_name.set(Some(title.clone()));
                let clear = now_name.setter();
                Timeout::new(NOW_NAME_MS, move || clear.set(None))
            });
            if timeout.is_none() {
                now_name.set(None);
            }
            move || drop(timeout)
        });
    }
    {
        // The same line over the picture outside full screen, for a little longer than in the bar.
        let (osd_shown, osd_guard) = (osd_shown.clone(), osd_guard.clone());
        let named = session.as_ref().map(|session| session.session_id.clone()).zip(props.live_osd.clone());
        use_effect_with(named, move |named| {
            let timeout = named.as_ref().and_then(|(session_id, text)| {
                if osd_guard.borrow().as_ref() == Some(session_id) {
                    osd_shown.set(None);
                    return None;
                }
                *osd_guard.borrow_mut() = Some(session_id.clone());
                osd_shown.set(Some(text.clone()));
                let clear = osd_shown.setter();
                Some(Timeout::new(OSD_SHOW_MS, move || clear.set(None)))
            });
            move || drop(timeout)
        });
    }
    let report = props.on_playback.clone().map(|on_playback| (props.item.clone(), on_playback));
    {
        let player = Rc::clone(&player);
        let video = video.clone();
        let (tracks_holder, tracks_guard, tracks_state) =
            ((*tracks_holder).clone(), (*tracks_guard).clone(), tracks.clone());
        let paused = paused.clone();
        let loudness = loudness.setter();
        use_effect_with(session.clone(), move |session| {
            let running = session.as_ref().zip(video.cast::<Element>()).map(|(session, video)| {
                let failing = (Rc::clone(&player), Rc::clone(session));
                let title = Attached::title(
                    &video,
                    &session.url,
                    session.mode == WebPlayerModeDto::Hls,
                    player.service.library_path(),
                    player.wish.borrow().begin_at(session.part),
                    session.is_live,
                    move |failure| {
                        let (player, session) = &failing;
                        player.ended_early(session, failure);
                    },
                );
                let (heartbeat_player, id) = (Rc::clone(&player), session.session_id.clone());
                let heartbeat = Interval::new(session.heartbeat_secs.max(1) * 1000, move || {
                    if !heartbeat_player.progress.has_played.get() {
                        return;
                    }
                    let (player, id) = (Rc::clone(&heartbeat_player), id.clone());
                    spawn_local(async move {
                        // A failed request is tried again with the next beat.
                        if matches!(player.service.heartbeat(&id).await, Ok(false)) {
                            player.fail(&id, Problem::Playback);
                        }
                    });
                });
                let sound = {
                    let loudness = loudness.clone();
                    Attached::loudness(&video, move |percent| loudness.set(percent))
                };
                let observer = player.progress.attach_session(&video, session.part);
                // A member that plays here for a few seconds can be decoded after all, so it leaves the avoid list.
                player.played_secs.set(0);
                let played_forget = session.fixed_source.then_some(session.source).flatten().map(|member| {
                    let observed = Rc::clone(&observer.1);
                    let player_forget = Rc::clone(&player);
                    Interval::new(1000, move || {
                        if !observed.attached.snapshot().is_some_and(|snapshot| snapshot.playing && !snapshot.ended) {
                            return;
                        }
                        let played_secs = player_forget.played_secs.get().saturating_add(1);
                        player_forget.played_secs.set(played_secs);
                        if played_long_enough(played_secs) {
                            let mut wish = player_forget.wish.borrow_mut();
                            if wish.avoid_sources.contains(&member) {
                                wish.avoid_sources.retain(|stored| *stored != member);
                                drop(wish);
                                forget_avoid_source(member);
                            }
                        }
                    })
                });
                *player.video.borrow_mut() = Some(video.clone());
                let reporter = report.map(|(title, on_playback)| PlaybackReporter::attach(&video, title, on_playback));
                let holder = Rc::clone(&tracks_holder);
                let guard = Rc::clone(&tracks_guard);
                let generation = guard.borrow_mut().begin();
                paused.set(
                    observer
                        .1
                        .attached
                        .snapshot()
                        .is_none_or(|snapshot| paused_at_attach(snapshot.playing, snapshot.ended)),
                );
                tracks_state.set(Rc::new(VideoTracksPayload::default()));
                let (callback_holder, callback_guard, callback_state) =
                    (Rc::clone(&holder), Rc::clone(&guard), tracks_state.clone());
                let (mut stored_audio, mut stored_subtitles) = (StoredChoice::default(), StoredChoice::default());
                let attached_tracks = AttachedTracks::attach(&video, move |payload: VideoTracksPayload| {
                    if !callback_guard.borrow().is_current(generation) {
                        return;
                    }
                    let stored = StoredTrackPreferences::load();
                    let audio_choice = stored_audio.for_tracks(&payload.audio, &stored.audio);
                    let subtitle_choice = stored_subtitles.for_tracks(&payload.subtitles, &stored.subtitles);
                    callback_state.set(Rc::new(payload));
                    if let Some(Some(id)) = audio_choice {
                        if let Some(handle) = callback_holder.borrow().as_ref() {
                            handle.choose_audio(&id);
                        }
                    }
                    if let Some(choice) = subtitle_choice {
                        if let Some(handle) = callback_holder.borrow().as_ref() {
                            handle.choose_subtitle(choice.as_deref());
                        }
                    }
                });
                *holder.borrow_mut() = Some(attached_tracks);
                (
                    title,
                    (heartbeat, reporter, sound, played_forget),
                    observer,
                    Rc::clone(&player),
                    holder,
                    tracks_state.clone(),
                )
            });
            move || {
                if let Some((title, timers, observer, player, holder, tracks_state)) = running {
                    *holder.borrow_mut() = None;
                    // The menu must never offer the tracks of the source that just ended.
                    tracks_state.set(Rc::new(VideoTracksPayload::default()));
                    let (generation, observer) = observer;
                    player.progress.detach_session(generation, observer);
                    *player.video.borrow_mut() = None;
                    drop(timers);
                    drop(title);
                }
            }
        });
    }

    let on_choose_audio = {
        let holder = (*tracks_holder).clone();
        let payload = (*tracks).clone();
        use_callback(payload.clone(), move |id: String, _| {
            if let Some(track) = payload.audio.iter().find(|track| track.id == id) {
                store_audio_preference(track);
            }
            if let Some(handle) = holder.borrow().as_ref() {
                handle.choose_audio(&id);
            }
        })
    };
    let on_choose_subtitle = {
        let holder = (*tracks_holder).clone();
        let payload = (*tracks).clone();
        use_callback(payload.clone(), move |choice: Option<String>, _| {
            match &choice {
                Some(id) => {
                    if let Some(track) = payload.subtitles.iter().find(|track| track.id == *id) {
                        store_subtitle_preference(track);
                    }
                }
                None => store_subtitle_off(),
            }
            if let Some(handle) = holder.borrow().as_ref() {
                handle.choose_subtitle(choice.as_deref());
            }
        })
    };

    let poke_bar = {
        let (facts, shown) = (bar_facts.clone(), bar_shown.clone());
        Callback::from(move |_: PointerEvent| {
            facts.borrow_mut().visibility.activity(now_ms());
            shown.set(true);
        })
    };
    let bar_focus_in = {
        let (facts, shown) = (bar_facts.clone(), bar_shown.clone());
        Callback::from(move |event: FocusEvent| {
            facts.borrow_mut().visibility.set_focus_inside(media::has_visible_focus(event.target()));
            shown.set(true);
        })
    };
    let bar_focus_out = {
        let (facts, shown) = (bar_facts.clone(), bar_shown.clone());
        Callback::from(move |_: FocusEvent| {
            let visible = {
                let mut facts = facts.borrow_mut();
                facts.visibility.set_focus_inside(false);
                facts.visible(now_ms(), bar_over_picture)
            };
            shown.set(visible);
        })
    };
    let on_swipe_down = {
        let swipe = swipe.clone();
        Callback::from(move |event: PointerEvent| {
            // Only fingers count: the release of a mouse button may happen outside of the picture.
            if event.pointer_type() != "touch" {
                return;
            }
            let mut track = swipe.borrow_mut();
            track.active = track.active.saturating_add(1);
            if track.active > 1 {
                track.multiple = true;
            }
            if track.start.is_none() {
                let blocked = beside_picture(&event, !is_live);
                let (active, multiple, suppress) = (track.active, track.multiple, track.suppress_click_at);
                *track = SwipeTrack {
                    start: Some((event.pointer_id(), f64::from(event.client_x()), f64::from(event.client_y()))),
                    active,
                    multiple,
                    blocked,
                    suppress_click_at: suppress,
                };
            }
        })
    };
    let on_swipe_up = {
        let (swipe, step_cb, fullscreen) = (swipe.clone(), props.on_channel_step.clone(), *is_fullscreen);
        Callback::from(move |event: PointerEvent| {
            if event.pointer_type() != "touch" {
                return;
            }
            let (start, multiple, blocked) = {
                let mut track = swipe.borrow_mut();
                track.active = track.active.saturating_sub(1);
                let start = track.start.filter(|(id, _, _)| *id == event.pointer_id());
                if start.is_some() {
                    track.start = None;
                }
                let values = (start, track.multiple, track.blocked);
                if track.active == 0 {
                    track.multiple = false;
                    track.blocked = false;
                }
                values
            };
            let Some((_, start_x, start_y)) = start else { return };
            if !fullscreen {
                return;
            }
            let pointers = if multiple { 2 } else { 1 };
            let step = channel_step_for_swipe(
                f64::from(event.client_x()) - start_x,
                f64::from(event.client_y()) - start_y,
                pointers,
                blocked,
            );
            if let Some(step) = step.filter(|_| step_cb.is_some()) {
                if let Some(step_cb) = &step_cb {
                    step_cb.emit(step);
                }
                swipe.borrow_mut().suppress_click_at = now_ms();
            }
        })
    };
    let on_swipe_cancel = {
        let swipe = swipe.clone();
        Callback::from(move |event: PointerEvent| {
            if event.pointer_type() != "touch" {
                return;
            }
            let mut track = swipe.borrow_mut();
            track.active = track.active.saturating_sub(1);
            if track.start.as_ref().is_some_and(|(id, _, _)| *id == event.pointer_id()) {
                track.start = None;
            }
            if track.active == 0 {
                track.multiple = false;
                track.blocked = false;
            }
        })
    };
    let on_screen_click = {
        let (swipe, video) = (swipe.clone(), video.clone());
        Callback::from(move |event: MouseEvent| {
            let mut track = swipe.borrow_mut();
            if track.suppress_click_at > 0 && now_ms().saturating_sub(track.suppress_click_at) < 500 {
                track.suppress_click_at = 0;
                drop(track);
                event.prevent_default();
                event.stop_propagation();
                return;
            }
            drop(track);
            // The controls of the browser do this on their own. A finger only brings the bar.
            let by_mouse = event.dyn_ref::<PointerEvent>().is_some_and(|click| click.pointer_type() == "mouse");
            if is_live && by_mouse && !beside_picture(&event, false) {
                if let Some(video) = video.cast::<Element>() {
                    media::toggle_play(&video);
                }
            }
        })
    };
    let on_screen_dblclick = {
        let stage_ref = stage_ref.clone();
        Callback::from(move |event: MouseEvent| {
            if !beside_picture(&event, !is_live) {
                if let Some(stage) = stage_ref.cast::<Element>() {
                    media::toggle_fullscreen(&stage);
                }
            }
        })
    };
    let channel_steps = props.on_channel_step.as_ref().map_or_else(Html::default, |step| {
        let up = step.reform(|_: String| ChannelStep::Up);
        let down = step.reform(|_: String| ChannelStep::Down);
        html! {
            <>
                <TextButton
                    name="channel-down"
                    icon="ChevronDown"
                    title={translate.t("LABEL.WEB_PLAYER_CHANNEL_DOWN")}
                    hint={translate.t("LABEL.WEB_PLAYER_CHANNEL_DOWN")}
                    onclick={down}
                />
                <TextButton
                    name="channel-up"
                    icon="ChevronUp"
                    title={translate.t("LABEL.WEB_PLAYER_CHANNEL_UP")}
                    hint={translate.t("LABEL.WEB_PLAYER_CHANNEL_UP")}
                    onclick={up}
                />
            </>
        }
    });

    let retry = {
        let (player, item, progress) = (Rc::clone(&player), props.item.clone(), props.progress);
        Callback::from(move |()| player.retry(item.clone(), progress))
    };
    let on_fullscreen = {
        let stage_ref = stage_ref.clone();
        Callback::from(move |_: String| {
            if let Some(stage) = stage_ref.cast::<Element>() {
                media::toggle_fullscreen(&stage);
            }
        })
    };
    let on_picture = {
        let video_ref = video.clone();
        Callback::from(move |_: String| {
            if let Some(video) = video_ref.cast::<Element>() {
                media::toggle_picture_in_picture(&video);
            }
        })
    };
    let on_stop = {
        let (player, on_stopped) = (Rc::clone(&player), props.on_stopped.clone());
        Callback::from(move |_: String| {
            player.play(None, None);
            on_stopped.emit(());
        })
    };
    let on_toggle_guide = {
        let guide_open = guide_open.clone();
        Callback::from(move |_: String| guide_open.set(!*guide_open))
    };
    let on_help_open = {
        let help_open = help_open.clone();
        Callback::from(move |_: String| help_open.set(true))
    };
    let on_help_close = {
        let help_open = help_open.clone();
        Callback::from(move |()| help_open.set(false))
    };
    let on_help_close_named = {
        let help_open = help_open.clone();
        Callback::from(move |_: String| help_open.set(false))
    };
    let on_play_next = {
        let (next, on_next, ended, countdown) =
            (props.next_episode.clone(), props.on_next_episode.clone(), ended.clone(), countdown.clone());
        let interval_ref = countdown_interval.clone();
        Callback::from(move |_: String| {
            drop(interval_ref.borrow_mut().take());
            countdown.set(AutoplayCountdown::default());
            ended.set(false);
            if let Some(next) = &next {
                on_next.emit((**next).clone());
            }
        })
    };
    let on_cancel_next = {
        let (panel_cancelled, countdown) = (panel_cancelled.clone(), countdown.clone());
        let interval_ref = countdown_interval.clone();
        Callback::from(move |_: String| {
            // Stop the timer now: its own count would otherwise fire until the cleanup runs.
            drop(interval_ref.borrow_mut().take());
            panel_cancelled.set(true);
            countdown.set(AutoplayCountdown::default());
        })
    };
    let on_seek = {
        let player = Rc::clone(&player);
        use_callback((), move |secs: u32, ()| player.seek_to(secs))
    };
    let part = match &*shown {
        Shown::Playing(session) => session.part,
        Shown::Loading(part) => *part,
        Shown::Idle | Shown::Failed(_) => None,
    };
    let position = props
        .position
        .clone()
        .or_else(|| part.map(|part| html! { <FilmBar {part} video={video.clone()} {on_seek} /> }));
    // Always one node: a child that comes and goes would make a new video element of the one before it.
    let next_panel = props.next_episode.as_ref().filter(|_| panel_active).map_or_else(Html::default, |next| {
        next_episode_panel(NextPanelArgs {
            translate: &translate,
            title: &next.title,
            seconds: countdown.remaining(),
            on_play_next,
            on_cancel_next,
        })
    });
    // The members stay on offer while another one starts and after a problem.
    let sources = {
        let mut known = known_sources.borrow_mut();
        // Right after a change the session on the page still belongs to the title before.
        if let Some(session) = session.as_ref().filter(|session| player.wish.borrow().is_of(session, &props.item)) {
            *known = Some((props.item.clone(), session.sources.clone()));
        }
        known.as_ref().filter(|(title, _)| *title == props.item).map(|(_, sources)| sources.clone()).unwrap_or_default()
    };
    let on_source = {
        let (player, item) = (Rc::clone(&player), props.item.clone());
        Callback::from(move |member_vid: u32| player.play_source(item.clone(), member_vid))
    };
    let on_channels = {
        let channels_open = channels_open.clone();
        Callback::from(move |_: String| channels_open.set(!*channels_open))
    };
    let on_chosen = {
        let channels_open = channels_open.setter();
        use_callback((), move |(), ()| channels_open.set(false))
    };
    let channels = props.channels.clone().filter(|_| *channels_open).map_or_else(Html::default, |channels| {
        html! {
            <div class="tp__web-player-stage__channels" ref={channels_ref}>
                <ContextProvider<ChannelChosen> context={ChannelChosen(on_chosen)}>{ channels }</ContextProvider<ChannelChosen>>
            </div>
        }
    });
    let on_play_pause = with_video(&video, media::toggle_play);
    let on_mute = with_video(&video, media::toggle_mute);
    let on_loudness = {
        let video = video.clone();
        Callback::from(move |percent: u8| {
            if let Some(video) = video.cast::<Element>() {
                media::set_loudness(&video, percent);
            }
        })
    };
    let track_menus = session.as_ref().map_or_else(Html::default, |_| {
        html! {
            <WebPlayerTracks
                tracks={(*tracks).clone()}
                locale={locale.code.clone()}
                on_choose_audio={on_choose_audio.clone()}
                on_choose_subtitle={on_choose_subtitle.clone()}
            />
        }
    });
    let source_menu = html! { <WebPlayerSources sources={sources.clone()} on_source={on_source.clone()} /> };
    // Always one node each: a child that comes and goes would make a new video element of the one before it.
    let guide_button = props.guide_panel.as_ref().map_or_else(Html::default, |_| {
        html! {
            <TextButton
                name="programme-guide"
                icon="Epg"
                title={translate.t("LABEL.PLAYLIST_EPG")}
                hint={translate.t("LABEL.PLAYLIST_EPG")}
                aria_pressed={Some(guide_open.to_string())}
                onclick={on_toggle_guide.clone()}
            />
        }
    });
    let guide_panel_node = (*guide_open).then(|| props.guide_panel.clone()).flatten().unwrap_or_else(Html::default);
    let channels_button = props.channels.as_ref().map_or_else(Html::default, |_| {
        html! {
            <TextButton
                name="channels"
                icon="Playlist"
                title={translate.t("LABEL.WEB_PLAYER_HOME_CHANNELS")}
                hint={translate.t("LABEL.WEB_PLAYER_HOME_CHANNELS")}
                class="tp__web-player-stage__channels-button"
                aria_pressed={Some(channels_open.to_string())}
                onclick={on_channels}
            />
        }
    });
    // Either the bar over the picture or the one below it, so no button is there twice.
    let (live_bar, bar_below) = if is_live {
        let menu = html! {
            <WebPlayerLiveMenu
                sources={sources.clone()}
                on_source={on_source.clone()}
                tracks={(*tracks).clone()}
                locale={locale.code.clone()}
                on_choose_audio={on_choose_audio.clone()}
                on_choose_subtitle={on_choose_subtitle.clone()}
                guide_open={*guide_open}
                show_guide={props.guide_panel.is_some()}
                show_picture={*pip_enabled && session.is_some()}
                on_toggle_guide={on_toggle_guide.clone()}
                on_picture={on_picture.clone()}
                on_help={on_help_open.clone()}
            />
        };
        let bar = live_bar(LiveBarArgs {
            translate: &translate,
            title: props.live_osd.clone().or_else(|| session.as_ref().map(|session| session.title.clone())),
            playing: session.is_some().then_some(!*paused),
            loudness: *loudness,
            loudness_settable: *volume_settable,
            pip_enabled: *pip_enabled,
            fullscreen: *is_fullscreen,
            staying: html! {
                <>
                    { channel_steps }
                    { channels_button }
                    { props.tools.clone() }
                </>
            },
            extra: html! {
                <>
                    { track_menus }
                    { source_menu }
                    { guide_button }
                </>
            },
            menu,
            on_play_pause,
            on_stop,
            on_mute,
            on_loudness,
            on_picture,
            on_help: on_help_open,
            on_fullscreen,
            on_focus_in: bar_focus_in,
            on_focus_out: bar_focus_out,
        });
        (bar, Html::default())
    } else {
        let toolbar = session.as_ref().map_or_else(Html::default, |_| {
            stage_toolbar(StageToolbarArgs {
                translate: &translate,
                pip_enabled: *pip_enabled,
                fullscreen: *is_fullscreen,
                on_fullscreen,
                on_picture,
                on_help: on_help_open,
                on_stop,
            })
        });
        let bar = html! {
            <div class="tp__web-player-stage__bar" onfocusin={bar_focus_in} onfocusout={bar_focus_out}>
                <div class="tp__web-player-stage__now">{ (*now_name).clone().filter(|_| *is_fullscreen).unwrap_or_default() }</div>
                { position.clone().unwrap_or_default() }
                <div class="tp__web-player-stage__toolbar">
                    { channel_steps }
                    { channels_button }
                    { props.tools.clone() }
                    { track_menus }
                    { source_menu }
                    { toolbar }
                </div>
            </div>
        };
        (Html::default(), bar)
    };
    let osd_node = (*osd_shown)
        .clone()
        .filter(|_| session.is_some() && props.live_osd.is_some())
        .map_or_else(Html::default, |text| html! { <div class="tp__web-player-stage__osd">{ text }</div> });
    let help_dialog = if *help_open {
        shortcuts_dialog(ShortcutsDialogArgs {
            translate: &translate,
            is_live,
            channel_step: props.on_channel_step.is_some(),
            on_close: on_help_close,
            on_close_named: on_help_close_named,
        })
    } else {
        Html::default()
    };
    html! {
        <div class={classes!(
            "tp__web-player-stage",
            position.as_ref().map(|_| "tp__web-player-stage--positioned"),
            is_live.then_some("tp__web-player-stage--live"),
            (bar_over_picture && !*bar_shown).then_some("tp__web-player-stage--bar-hidden"),
        )} ref={stage_ref} onpointermove={poke_bar.clone()} onpointerdown={poke_bar}>
            <div class="tp__web-player-stage__screen" onpointerdown={on_swipe_down} onpointerup={on_swipe_up}
                onpointercancel={on_swipe_cancel} onclick={on_screen_click} ondblclick={on_screen_dblclick}>
                {
                    match &*shown {
                        Shown::Playing(session) => html! {
                            <video key={session.session_id.clone()} ref={video} controls={!is_live} playsinline={true}
                                controlslist="nofullscreen" aria-label={session.title.clone()} />
                        },
                        Shown::Failed(problem) => html! {
                            <NoContent
                                icon="Warn"
                                text={translate.t(problem.text_key())}
                                action_label={if problem.can_retry() { translate.t("LABEL.RETRY") } else { String::new() }}
                                action_icon="Refresh"
                                onaction={problem.can_retry().then_some(retry)}
                            />
                        },
                        Shown::Loading(_) => html! { <LoadingIndicator loading={true} /> },
                        Shown::Idle => Html::default(),
                    }
                }
                { next_panel }
                { channels }
                { guide_panel_node }
                { osd_node }
                { live_bar }
            </div>
            { bar_below }
            { help_dialog }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::WebPlayerArchiveDto;

    #[test]
    fn coming_back_starts_what_was_stopped() {
        let film = WebPlayerTitleDto::VirtualId(7);
        let archive =
            WebPlayerTitleDto::Archive(WebPlayerArchiveDto { virtual_id: 7, start_ts: 100, duration_secs: 3600 });
        assert!(restarts_on_return(true, Some(&film)));
        assert!(restarts_on_return(true, Some(&WebPlayerTitleDto::RecordingId("r1".to_string()))));
        assert!(!restarts_on_return(false, Some(&film)), "never left");
        assert!(!restarts_on_return(true, None), "no title wanted");
        assert!(!restarts_on_return(true, Some(&archive)), "the archive player starts it");
    }

    #[test]
    fn leaving_keeps_the_place_the_source_and_the_session_to_replace() {
        let target = PlayProgressTarget {
            kind: shared::model::WatchProgressKind::Movie,
            item_id: 7,
            series_id: None,
            start_secs: Some(500),
        };
        let mut wish = Wish {
            title: Some(WebPlayerTitleDto::VirtualId(7)),
            progress: Some(target),
            picked: Some(8),
            session: Some("s1".to_string()),
            ..Wish::default()
        };
        wish.leave(None);
        assert!(!wish.reached, "nothing played yet, the saved place counts as at the first start");
        assert_eq!(wish.leave(Some(800)).as_deref(), Some("s1"));
        assert_eq!(wish.progress.and_then(|progress| progress.start_secs), Some(800));
        let request = wish.request().expect("still wanted");
        assert_eq!((request.title, request.replaces.as_deref()), (WebPlayerTitleDto::VirtualId(8), Some("s1")));
        wish.leave(None);
        assert_eq!(wish.progress.and_then(|progress| progress.start_secs), Some(800), "no picture, the place stays");
        assert!(wish.reached, "the place is still the one that was reached");
    }

    #[test]
    fn only_actions_on_the_picture_need_the_video_element() {
        assert!(needs_video(PlayerAction::TogglePlay));
        assert!(needs_video(PlayerAction::ToggleMute));
        assert!(needs_video(PlayerAction::SeekBy(10)));
        assert!(needs_video(PlayerAction::SeekBy(-10)));
        assert!(needs_video(PlayerAction::TogglePictureInPicture));
        assert!(!needs_video(PlayerAction::ToggleFullscreen));
        assert!(!needs_video(PlayerAction::ToggleChannels));
        assert!(!needs_video(PlayerAction::ChannelUp));
        assert!(!needs_video(PlayerAction::ChannelDown));
    }

    #[test]
    fn a_video_that_has_not_started_keeps_the_bar() {
        assert!(paused_at_attach(false, false), "loading or autoplay refused");
        assert!(!paused_at_attach(true, false), "playing");
        assert!(paused_at_attach(false, true), "ended");
        assert!(paused_at_attach(true, true), "ended is never playing");
    }

    #[test]
    fn the_lower_edge_of_the_screen_is_ninety_six_pixels() {
        assert!(!hits_lower_edge(0.0, 1000.0));
        assert!(!hits_lower_edge(904.0, 1000.0), "exactly at the edge");
        assert!(hits_lower_edge(905.0, 1000.0), "inside the strip");
        assert!(hits_lower_edge(1000.0, 1000.0), "at the bottom");
    }

    #[test]
    fn a_part_begins_at_the_wanted_second_not_at_its_keyframe() {
        let wish = |start_secs| Wish { start_secs, ..Wish::default() };
        let part = |offset_secs| Some(WebPlayerPartDto { offset_secs, duration_secs: Some(6000) });
        assert_eq!(wish(Some(30)).begin_at(part(24)), 6);
        assert_eq!(wish(Some(30)).begin_at(part(30)), 0);
        assert_eq!(wish(Some(30)).begin_at(part(31)), 0, "a clock that is slightly ahead");
        assert_eq!(wish(Some(7000)).begin_at(part(0)), 0, "the server began the film again");
        assert_eq!(wish(None).begin_at(part(0)), 0);
        assert_eq!(wish(Some(30)).begin_at(None), 0, "a file finds the place by itself");

        assert!(wish(Some(30)).begins_at(part(24), 30), "a second start would open the film twice");
        assert!(wish(Some(30)).begins_at(part(30), 30));
        assert!(!wish(Some(30)).begins_at(part(24), 40), "another place was saved meanwhile");
        assert!(!wish(None).begins_at(part(0), 30), "the saved place was not known at the start");
        assert!(!wish(Some(7000)).begins_at(part(0), 7000));
        assert!(!wish(Some(30)).begins_at(None, 30));
    }

    #[test]
    fn the_end_of_the_title_before_does_not_stop_the_next_one() {
        let mut wish = Wish { session: Some("a".to_string()), ..Wish::default() };
        assert!(wish.plays("a"));
        assert!(!wish.plays("b"));
        wish.starting = true;
        assert!(!wish.plays("a"));
    }

    #[test]
    fn an_early_end_goes_on_only_when_the_server_still_keeps_the_session() {
        let mut wish = Wish { session: Some("a".to_string()), ..Wish::default() };
        assert_eq!(wish.early_end("a", 690, false), EarlyEnd::GoOn(690), "the source merely broke off");
        assert_eq!(wish.early_end("a", 690, true), EarlyEnd::Stop, "the server ended the session");
        assert_eq!(wish.early_end("b", 690, false), EarlyEnd::MovedOn, "another session plays already");
        wish.starting = true;
        assert_eq!(wish.early_end("a", 690, false), EarlyEnd::MovedOn, "the next start is already running");
    }

    #[test]
    fn a_group_goes_on_with_what_the_browser_has_not_failed_at() {
        let mut wish = Wish { title: Some(WebPlayerTitleDto::VirtualId(7)), ..Wish::default() };
        assert!(!wish.give_up(None), "a plain channel has no other source");
        assert!(wish.give_up(Some(7)));
        assert!(wish.give_up(Some(8)));
        assert!(!wish.give_up(Some(8)), "a source that failed twice ends the search");
        let request = wish.request().expect("request");
        assert_eq!((request.title, request.failed_sources), (WebPlayerTitleDto::VirtualId(7), vec![7, 8]));
        assert_eq!(request.avoid_sources, Vec::<u32>::new());

        wish.avoid_sources = vec![9, 10];
        let request = wish.request().expect("request");
        assert_eq!(request.avoid_sources, vec![9, 10], "avoided members are sent with every start");
        assert_eq!(request.failed_sources, vec![7, 8], "the failed sources of this wish stay as they are");

        wish.picked = Some(9);
        assert_eq!(wish.request().map(|request| request.title), Some(WebPlayerTitleDto::VirtualId(9)));
        wish.title = None;
        assert_eq!(wish.request(), None);
    }

    #[test]
    fn web_only_an_undecodable_fixed_member_is_remembered() {
        let session = |fixed_source: bool, source: Option<u32>| WebPlayerSessionDto {
            session_id: "s1".to_string(),
            mode: WebPlayerModeDto::Hls,
            url: "/stream/s1/7.m3u8".to_string(),
            title: "Channel".to_string(),
            is_live: true,
            heartbeat_secs: 20,
            part: None,
            source,
            sources: Vec::new(),
            fixed_source,
        };
        assert_eq!(undecodable_member(&session(true, Some(8)), &TitleFailure::Undecodable, 4), Some(8));
        assert_eq!(
            undecodable_member(&session(false, Some(7)), &TitleFailure::Undecodable, 4),
            None,
            "the group itself"
        );
        assert_eq!(undecodable_member(&session(true, None), &TitleFailure::Undecodable, 4), None);
        let refused = TitleFailure::Ended(Some(WebPlayerErrorDto { error: WebPlayerRefusalDto::UnsupportedVideo }));
        assert_eq!(
            undecodable_member(&session(true, Some(8)), &refused, 0),
            None,
            "a refusal of the server is not remembered"
        );
        assert_eq!(undecodable_member(&session(true, Some(8)), &TitleFailure::Ended(None), 0), None);
        assert_eq!(
            undecodable_member(&session(true, Some(8)), &TitleFailure::Undecodable, 5),
            None,
            "it played, so the browser can decode it"
        );
    }

    #[test]
    fn a_format_the_server_or_the_browser_refuses_leads_to_the_next_source() {
        let refused = |error| TitleFailure::Ended(Some(WebPlayerErrorDto { error }));
        assert!(TitleFailure::Undecodable.is_about_format());
        assert!(refused(WebPlayerRefusalDto::UnsupportedVideo).is_about_format());
        assert!(refused(WebPlayerRefusalDto::UnsupportedAudio).is_about_format());
        assert!(!refused(WebPlayerRefusalDto::SourceFailed).is_about_format());
        assert!(!TitleFailure::Ended(None).is_about_format());
        assert!(refused(WebPlayerRefusalDto::SourceFailed).is_source_failure());
        assert!(TitleFailure::Ended(None).is_source_failure());
        assert!(!TitleFailure::Undecodable.is_source_failure());
        assert!(!refused(WebPlayerRefusalDto::UnsupportedVideo).is_source_failure());
        assert_eq!(
            Problem::of_failure(refused(WebPlayerRefusalDto::UnsupportedVideo)),
            Problem::Refused(WebPlayerRefusalDto::UnsupportedVideo)
        );
        assert_eq!(Problem::of_failure(TitleFailure::Undecodable), Problem::Playback);
    }

    #[test]
    fn only_passing_problems_offer_another_try() {
        assert!(Problem::Server.can_retry());
        assert!(Problem::Playback.can_retry());
        assert!(Problem::Refused(WebPlayerRefusalDto::PlacesTaken).can_retry());
        assert!(Problem::Refused(WebPlayerRefusalDto::SourceFailed).can_retry());
        for refusal in [
            WebPlayerRefusalDto::FeatureDisabled,
            WebPlayerRefusalDto::NotFound,
            WebPlayerRefusalDto::UnsupportedContainer,
            WebPlayerRefusalDto::UnsupportedVideo,
            WebPlayerRefusalDto::UnsupportedAudio,
        ] {
            assert!(!Problem::Refused(refusal).can_retry(), "{refusal:?}");
        }
    }

    #[test]
    fn a_fixed_source_goes_on_with_the_next_source_when_it_fails() {
        let refused = |error| TitleFailure::Ended(Some(WebPlayerErrorDto { error }));
        let mut wish = Wish { title: Some(WebPlayerTitleDto::VirtualId(7)), ..Wish::default() };
        assert!(!wish.next_source_for(&refused(WebPlayerRefusalDto::SourceFailed), false, Some(7)));
        assert!(!wish.next_source_for(&TitleFailure::Ended(None), false, Some(7)));
        assert_eq!(wish.failed_sources, Vec::<u32>::new());
        assert!(wish.next_source_for(&refused(WebPlayerRefusalDto::SourceFailed), true, Some(7)));
        assert!(!wish.next_source_for(&refused(WebPlayerRefusalDto::SourceFailed), true, Some(7)), "twice");
        assert!(wish.next_source_for(&TitleFailure::Ended(None), true, Some(8)));
        assert!(!wish.next_source_for(&refused(WebPlayerRefusalDto::PlacesTaken), true, Some(9)));
        assert!(!wish.next_source_for(&refused(WebPlayerRefusalDto::NotFound), true, Some(9)));
        assert_eq!(wish.failed_sources, vec![7, 8]);

        let mut wish = Wish::default();
        for source in 1..=64 {
            assert!(wish.give_up(Some(source)), "{source}");
        }
        assert!(!wish.give_up(Some(65)), "the tries stay bounded");
    }
}
