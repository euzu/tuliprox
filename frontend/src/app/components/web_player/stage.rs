use super::{
    home::is_forbidden_error,
    media::{self, Attached, AttachedProgress, VideoEventKind, VideoProgressPayload, VideoSnapshot},
    progress::{PlayProgressTarget, ProgressSaveState, SAVE_INTERVAL_MS},
    WebProgressGate,
};
use crate::{
    app::components::{LoadingIndicator, NoContent},
    i18n::use_translation,
    services::{get_token, SaveProgressOutcome, WebPlayerService, WebProgressService},
};
use gloo_timers::{callback::Interval, future::TimeoutFuture};
use shared::model::{WatchProgressDto, WebPlayerModeDto, WebPlayerRefusalDto, WebPlayerSessionDto, WebPlayerStartDto};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};
use web_sys::Element;
use yew::{platform::spawn_local, prelude::*};

/// Waits between the tries to read a stored position.
const LOAD_RETRY_MS: [u32; 3] = [500, 1_500, 4_000];

/// Why nothing plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Problem {
    Refused(WebPlayerRefusalDto),
    /// No answer from the server, or an unexpected one.
    Server,
    /// The browser or the source gave up.
    Playback,
}

impl Problem {
    const fn text_key(self) -> &'static str {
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
    Loading,
    Playing(Rc<WebPlayerSessionDto>),
    Failed(Problem),
}

/// The title that shall play and the session the server holds for this page.
///
/// One start runs at a time. A title chosen meanwhile is started afterwards and takes over the place of the one before,
/// so quick switching never holds two places.
#[derive(Default)]
struct Wish {
    title: Option<u32>,
    /// What stays on the page when nothing shall play.
    problem: Option<Problem>,
    /// Grows with every wish, also for the same title again.
    number: u32,
    session: Option<String>,
    starting: bool,
}

impl Wish {
    /// Whether `session` is what plays now. Once the next title is asked for, the end of the one before says nothing.
    fn plays(&self, session: &str) -> bool { !self.starting && self.session.as_deref() == Some(session) }
}

fn nothing(problem: Option<Problem>) -> Shown { problem.map_or(Shown::Idle, Shown::Failed) }

struct ProgressObserver {
    attached: AttachedProgress,
    _interval: Interval,
}

struct ProgressRunner {
    service: WebProgressService,
    gate: WebProgressGate,
    state: RefCell<ProgressSaveState>,
    video: RefCell<Option<Element>>,
    observer: RefCell<Option<Weak<ProgressObserver>>>,
}

impl ProgressRunner {
    fn new(gate: WebProgressGate) -> Self {
        let mut state = ProgressSaveState::default();
        if gate.is_forbidden() {
            state.set_forbidden(true);
        }
        Self {
            service: WebProgressService::new(),
            gate,
            state: RefCell::new(state),
            video: RefCell::default(),
            observer: RefCell::default(),
        }
    }

    fn sync_forbidden(&self) {
        if self.gate.is_forbidden() {
            self.state.borrow_mut().set_forbidden(true);
        }
    }

    fn active_sample(&self) -> Option<super::progress::PlaybackSample> {
        self.observer
            .borrow()
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|obs| obs.attached.snapshot())
            .map(VideoSnapshot::sample)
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
                        if let Some(video) = runner.video.borrow().as_ref() {
                            media::seek_to(video, f64::from(secs));
                        }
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

    fn attach_session(self: &Rc<Self>, video: &Element, enabled: bool) -> Option<(u64, Rc<ProgressObserver>)> {
        if !enabled {
            *self.video.borrow_mut() = None;
            *self.observer.borrow_mut() = None;
            return None;
        }
        *self.video.borrow_mut() = Some(video.clone());
        let generation = self.state.borrow().current_generation();
        let runner_events = Rc::clone(self);
        let video_events = video.clone();
        let attached = AttachedProgress::attach(video, move |payload: VideoProgressPayload| {
            runner_events.handle_video_event(&video_events, payload);
        });
        let runner_tick = Rc::clone(self);
        let interval = Interval::new(SAVE_INTERVAL_MS, move || runner_tick.on_tick());
        let observer = Rc::new(ProgressObserver { attached, _interval: interval });
        *self.observer.borrow_mut() = Some(Rc::downgrade(&observer));
        Some((generation, observer))
    }

    fn handle_video_event(self: &Rc<Self>, video: &Element, payload: VideoProgressPayload) {
        self.sync_forbidden();
        match payload.kind {
            VideoEventKind::Metadata => {
                let seek = self.state.borrow_mut().on_video_duration(payload.duration);
                if let Some(secs) = seek {
                    media::seek_to(video, f64::from(secs));
                }
            }
            VideoEventKind::Pause | VideoEventKind::Seeked | VideoEventKind::Ended => {
                let job = self.state.borrow_mut().record_sample(payload.sample());
                if let Some(job) = job {
                    self.spawn_save(job);
                }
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
            let job = self.state.borrow_mut().record_sample(snap.sample());
            if let Some(job) = job {
                self.spawn_save(job);
            }
        }
    }

    fn detach_session(self: &Rc<Self>, session_generation: u64, observer: Rc<ProgressObserver>) {
        let sample = observer.attached.snapshot().map(VideoSnapshot::sample);
        if self.state.borrow().current_generation() == session_generation {
            let flush_job = self.state.borrow_mut().flush_active(sample);
            if let Some(job) = flush_job {
                self.spawn_save(job);
            }
        }
        *self.video.borrow_mut() = None;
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

    fn spawn_save(self: &Rc<Self>, job: super::progress::SaveJob) {
        let runner = Rc::clone(self);
        runner.gate.save_started();
        spawn_local(async move {
            let mut current = Some(job);
            while let Some(job) = current {
                let outcome = runner.service.save(job.kind, job.item_id, &job.dto).await;
                if outcome == SaveProgressOutcome::Forbidden {
                    runner.gate.mark_forbidden();
                }
                current = runner.state.borrow_mut().finish_save(&job, outcome);
            }
            runner.gate.save_ended();
        });
    }
}

struct Player {
    service: WebPlayerService,
    wish: RefCell<Wish>,
    shown: UseStateSetter<Shown>,
    progress: Rc<ProgressRunner>,
}

impl Player {
    fn play(self: &Rc<Self>, title: Option<u32>, progress: Option<PlayProgressTarget>) {
        self.progress.start_title(title.and(progress));
        self.change(title, None);
    }

    fn change(self: &Rc<Self>, title: Option<u32>, problem: Option<Problem>) {
        let start = {
            let mut wish = self.wish.borrow_mut();
            wish.title = title;
            wish.problem = problem;
            wish.number = wish.number.wrapping_add(1);
            !std::mem::replace(&mut wish.starting, true)
        };
        self.shown.set(if title.is_some() { Shown::Loading } else { nothing(problem) });
        if start {
            let player = Rc::clone(self);
            spawn_local(async move { player.run().await });
        }
    }

    async fn run(&self) {
        loop {
            let (title, problem, number, previous) = {
                let wish = self.wish.borrow();
                (wish.title, wish.problem, wish.number, wish.session.clone())
            };
            let shown = if let Some(virtual_id) = title {
                self.start(virtual_id, previous).await
            } else {
                self.stop(previous).await;
                nothing(problem)
            };
            let mut wish = self.wish.borrow_mut();
            if wish.number == number {
                wish.starting = false;
                drop(wish);
                self.shown.set(shown);
                return;
            }
        }
    }

    async fn start(&self, virtual_id: u32, previous: Option<String>) -> Shown {
        let request = WebPlayerStartDto { virtual_id, client: media::client(), replaces: previous.clone() };
        match self.service.start(&request).await {
            Ok(Some(session)) => {
                self.wish.borrow_mut().session = Some(session.session_id.clone());
                Shown::Playing(Rc::new(session))
            }
            Ok(None) => Shown::Failed(Problem::Server),
            Err(failure) => {
                // The page shows no title now, so the one before gives its place back.
                self.stop(previous).await;
                Shown::Failed(failure.body.map_or(Problem::Server, |body| Problem::Refused(body.error)))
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
            self.change(None, Some(problem));
        }
    }

    fn leave_page(&self) {
        self.progress.leave_page();
        if let Some(session) = self.wish.borrow_mut().session.take() {
            media::stop_on_leave(&self.service.session_path(&session), get_token());
        }
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerStageProps {
    /// The title to play; `None` stops.
    pub virtual_id: Option<u32>,
    /// Watch progress coordinates for movies and episodes; `None` for live channels.
    #[prop_or_default]
    pub progress: Option<PlayProgressTarget>,
}

/// The picture of the web player: starts the title, keeps its place on the server and gives it back.
#[component]
pub fn WebPlayerStage(props: &WebPlayerStageProps) -> Html {
    let translate = use_translation();
    let shown = use_state(|| Shown::Idle);
    let video = use_node_ref();
    let fallback_gate = use_memo((), |()| WebProgressGate::default());
    let progress_gate = use_context::<WebProgressGate>().unwrap_or_else(|| (*fallback_gate).clone());
    let player = {
        let shown = shown.setter();
        use_memo(progress_gate, move |gate| {
            Rc::new(Player {
                service: WebPlayerService::new(),
                wish: RefCell::default(),
                shown,
                progress: Rc::new(ProgressRunner::new(gate.clone())),
            })
        })
    };

    {
        let player = Rc::clone(&player);
        use_effect_with((props.virtual_id, props.progress), move |(virtual_id, progress)| {
            player.play(*virtual_id, *progress);
        });
    }
    {
        let player = Rc::clone(&player);
        use_effect_with((), move |()| {
            let leaving = Rc::clone(&player);
            let page = Attached::page_leave(move || leaving.leave_page());
            move || {
                drop(page);
                player.play(None, None);
            }
        });
    }

    let session = match &*shown {
        Shown::Playing(session) => Some(Rc::clone(session)),
        _ => None,
    };
    let progress_enabled = props.progress.is_some();
    {
        let player = Rc::clone(&player);
        let video = video.clone();
        use_effect_with(session.clone(), move |session| {
            let running = session.as_ref().zip(video.cast::<Element>()).map(|(session, video)| {
                let failing = (Rc::clone(&player), session.session_id.clone());
                let title = Attached::title(
                    &video,
                    &session.url,
                    session.mode == WebPlayerModeDto::Hls,
                    player.service.library_path(),
                    move |answer| {
                        failing
                            .0
                            .fail(&failing.1, answer.map_or(Problem::Playback, |body| Problem::Refused(body.error)));
                    },
                );
                let (heartbeat_player, id) = (Rc::clone(&player), session.session_id.clone());
                let heartbeat = Interval::new(session.heartbeat_secs.max(1) * 1000, move || {
                    let (player, id) = (Rc::clone(&heartbeat_player), id.clone());
                    spawn_local(async move {
                        // A failed request is tried again with the next beat.
                        if matches!(player.service.heartbeat(&id).await, Ok(false)) {
                            player.fail(&id, Problem::Playback);
                        }
                    });
                });
                let observer = player.progress.attach_session(&video, progress_enabled);
                (title, heartbeat, observer, Rc::clone(&player.progress))
            });
            move || {
                if let Some((title, heartbeat, observer, progress)) = running {
                    if let Some((session_gen, obs)) = observer {
                        progress.detach_session(session_gen, obs);
                    }
                    drop(heartbeat);
                    drop(title);
                }
            }
        });
    }

    let retry = {
        let (player, virtual_id, progress) = (Rc::clone(&player), props.virtual_id, props.progress);
        Callback::from(move |()| player.play(virtual_id, progress))
    };
    html! {
        <div class="tp__web-player-stage">
            {
                match &*shown {
                    Shown::Playing(session) => html! {
                        <video key={session.session_id.clone()} ref={video} controls={true} playsinline={true}
                            aria-label={session.title.clone()} />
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
                    Shown::Loading => html! { <LoadingIndicator loading={true} /> },
                    Shown::Idle => Html::default(),
                }
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_the_title_before_does_not_stop_the_next_one() {
        let mut wish = Wish { session: Some("a".to_string()), ..Wish::default() };
        assert!(wish.plays("a"));
        assert!(!wish.plays("b"));
        wish.starting = true;
        assert!(!wish.plays("a"));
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
}
