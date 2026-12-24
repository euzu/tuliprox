use super::media::{self, Attached};
use crate::{
    app::components::{LoadingIndicator, NoContent},
    i18n::use_translation,
    services::{get_token, WebPlayerService},
};
use gloo_timers::callback::Interval;
use shared::model::{WebPlayerModeDto, WebPlayerRefusalDto, WebPlayerSessionDto, WebPlayerStartDto};
use std::{cell::RefCell, rc::Rc};
use web_sys::Element;
use yew::{platform::spawn_local, prelude::*};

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

struct Player {
    service: WebPlayerService,
    wish: RefCell<Wish>,
    shown: UseStateSetter<Shown>,
}

impl Player {
    fn play(self: &Rc<Self>, title: Option<u32>) { self.change(title, None); }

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
        if let Some(session) = self.wish.borrow_mut().session.take() {
            media::stop_on_leave(&self.service.session_path(&session), get_token());
        }
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerStageProps {
    /// The title to play; `None` stops.
    pub virtual_id: Option<u32>,
}

/// The picture of the web player: starts the title, keeps its place on the server and gives it back.
#[component]
pub fn WebPlayerStage(props: &WebPlayerStageProps) -> Html {
    let translate = use_translation();
    let shown = use_state(|| Shown::Idle);
    let video = use_node_ref();
    let player = {
        let shown = shown.setter();
        use_memo((), move |()| Rc::new(Player { service: WebPlayerService::new(), wish: RefCell::default(), shown }))
    };

    {
        let player = Rc::clone(&player);
        use_effect_with(props.virtual_id, move |virtual_id| player.play(*virtual_id));
    }
    {
        let player = Rc::clone(&player);
        use_effect_with((), move |()| {
            let leaving = Rc::clone(&player);
            let page = Attached::page_leave(move || leaving.leave_page());
            move || {
                drop(page);
                player.play(None);
            }
        });
    }

    let session = match &*shown {
        Shown::Playing(session) => Some(Rc::clone(session)),
        _ => None,
    };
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
                let (player, id) = (Rc::clone(&player), session.session_id.clone());
                let heartbeat = Interval::new(session.heartbeat_secs.max(1) * 1000, move || {
                    let (player, id) = (Rc::clone(&player), id.clone());
                    spawn_local(async move {
                        // A failed request is tried again with the next beat.
                        if matches!(player.service.heartbeat(&id).await, Ok(false)) {
                            player.fail(&id, Problem::Playback);
                        }
                    });
                });
                (title, heartbeat)
            });
            move || drop(running)
        });
    }

    let retry = {
        let (player, virtual_id) = (Rc::clone(&player), props.virtual_id);
        Callback::from(move |()| player.play(virtual_id))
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
