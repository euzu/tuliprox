//! The player dialog of the streams view and the playlist explorer.

use super::{
    web_player::{
        media::{self, Attached, TitleFailure},
        stage::Problem,
    },
    CustomDialog, LoadingIndicator, NoContent, TextButton,
};
use crate::{
    i18n::use_translation,
    services::{get_token, WebPlayerService},
};
use gloo_timers::callback::Interval;
use shared::model::{
    Permission, PlaylistItemType, PlaylistPlayerStartDto, StreamInfo, WebPlayerModeDto, WebPlayerSessionDto,
    WebPlayerStartDto, WebPlayerTitleDto,
};
use std::{cell::RefCell, rc::Rc};
use web_sys::Element;
use yew::{platform::spawn_local, prelude::*};

/// What the routes behind the dialog demand.
pub const PLAY_PERMISSION: Permission = Permission::PlaylistRead;
/// How many sources of a group the browser may fail at, the server takes no more.
const MAX_FAILED_SOURCES: usize = 64;

/// Whether an entry is something to play. The server decides how, and whether this browser can.
const fn is_playable(item_type: PlaylistItemType) -> bool {
    !matches!(
        item_type,
        PlaylistItemType::LiveDash
            | PlaylistItemType::Catchup
            | PlaylistItemType::SeriesInfo
            | PlaylistItemType::LocalSeriesInfo
    )
}

/// One entry an administrator can play from the streams page or the explorer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayTarget {
    pub title: String,
    pub target_id: u16,
    pub virtual_id: u32,
}

impl PlayTarget {
    /// The target for an entry, or `None` when it cannot be played.
    #[must_use]
    pub fn new(title: &str, target_id: u16, virtual_id: u32, item_type: PlaylistItemType) -> Option<Self> {
        let title = title.trim();
        (!title.is_empty() && virtual_id != 0 && is_playable(item_type)).then(|| Self {
            title: title.to_string(),
            target_id,
            virtual_id,
        })
    }

    /// The target for a stream card, or `None` when its entry cannot be played.
    #[must_use]
    pub fn for_stream(stream: &StreamInfo) -> Option<Self> {
        let channel = &stream.channel;
        let member_title = stream.member_info.as_ref().map(|member| member.title.as_ref());
        let titles = [Some(channel.title.as_ref()), member_title];
        let title = titles.into_iter().flatten().find(|title| !title.trim().is_empty())?;
        Self::new(title, channel.target_id, channel.client_virtual_id(), channel.item_type)
    }
}

/// The playback behind one dialog. It outlives the renders, so a late answer finds out that it is no longer wanted.
#[derive(Default)]
struct Playback {
    /// Grows with every start and with the end, an answer for an earlier number is too late.
    number: u32,
    session: Option<String>,
    /// What the browser could not play of a failover group.
    failed_sources: Vec<u32>,
}

impl Playback {
    /// Begins the next start and returns its number and the session it replaces.
    fn begin(&mut self) -> (u32, Option<String>) {
        self.number = self.number.wrapping_add(1);
        (self.number, self.session.take())
    }

    fn is_wanted(&self, number: u32) -> bool { self.number == number }

    fn end(&mut self) -> Option<String> {
        self.failed_sources.clear();
        self.begin().1
    }

    /// Notes that the browser cannot play `source`. `false` when there is nothing else to try.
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
}

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Loading,
    Playing(Rc<WebPlayerSessionDto>),
    Failed(Problem),
}

#[derive(Clone)]
struct Runner {
    service: Rc<WebPlayerService>,
    playback: Rc<RefCell<Playback>>,
    phase: UseStateSetter<Phase>,
}

impl Runner {
    /// Plays `target` in place of what ran before.
    fn open(&self, target: &PlayTarget) {
        self.playback.borrow_mut().failed_sources.clear();
        self.start(target);
    }

    fn start(&self, target: &PlayTarget) {
        let (number, replaces) = self.playback.borrow_mut().begin();
        let request = PlaylistPlayerStartDto {
            target_id: target.target_id,
            start: WebPlayerStartDto {
                title: WebPlayerTitleDto::VirtualId(target.virtual_id),
                client: media::client(),
                replaces: replaces.clone(),
                start_secs: None,
                failed_sources: self.playback.borrow().failed_sources.clone(),
                avoid_sources: Vec::new(),
            },
        };
        self.phase.set(Phase::Loading);
        let runner = self.clone();
        spawn_local(async move {
            let answer = runner.service.start(&request).await;
            let is_wanted = runner.playback.borrow().is_wanted(number);
            match answer {
                Ok(Some(session)) if is_wanted => {
                    runner.playback.borrow_mut().session = Some(session.session_id.clone());
                    runner.phase.set(Phase::Playing(Rc::new(session)));
                }
                Ok(Some(session)) => runner.stop(Some(session.session_id)).await,
                Ok(None) if is_wanted => runner.phase.set(Phase::Failed(Problem::Server)),
                Ok(None) => {}
                Err(failure) => {
                    // A refused start leaves the session before untouched.
                    runner.stop(replaces).await;
                    if is_wanted {
                        runner.phase.set(Phase::Failed(Problem::of_answer(failure.body)));
                    }
                }
            }
        });
    }

    async fn stop(&self, session: Option<String>) {
        if let Some(session) = session {
            // The session ends by itself when this request is lost.
            let _ = self.service.stop(&session).await;
        }
    }

    fn end(&self) {
        let session = self.playback.borrow_mut().end();
        if session.is_some() {
            let runner = self.clone();
            spawn_local(async move { runner.stop(session).await });
        }
    }

    /// The page goes away, only a request that outlives it reaches the server.
    fn leave_page(&self) {
        if let Some(session) = self.playback.borrow_mut().end() {
            media::stop_on_leave(&self.service.session_path(&session), get_token());
        }
    }

    fn fail(&self, session: &WebPlayerSessionDto, target: &PlayTarget, failure: TitleFailure) {
        if self.playback.borrow().session.as_deref() != Some(session.session_id.as_str()) {
            return;
        }
        if self.playback.borrow_mut().next_source_for(&failure, session.fixed_source, session.source) {
            self.start(target);
            return;
        }
        self.show_problem(session, Problem::of_failure(failure));
    }

    fn show_problem(&self, session: &WebPlayerSessionDto, problem: Problem) {
        if self.playback.borrow().session.as_deref() == Some(session.session_id.as_str()) {
            self.end();
            self.phase.set(Phase::Failed(problem));
        }
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct PlayPreviewDialogProps {
    pub target: PlayTarget,
    pub on_close: Callback<()>,
}

/// The picture of one playlist entry in a dialog, for the administrator. It takes a place of the web player and gives
/// it back when the dialog closes.
#[component]
pub fn PlayPreviewDialog(props: &PlayPreviewDialogProps) -> Html {
    let translate = use_translation();
    let phase = use_state(|| Phase::Loading);
    let video = use_node_ref();
    let runner = {
        let phase = phase.setter();
        use_memo((), move |()| Runner {
            service: Rc::new(WebPlayerService::for_playlist()),
            playback: Rc::default(),
            phase,
        })
    };

    {
        let runner = Rc::clone(&runner);
        use_effect_with(props.target.clone(), move |target| {
            runner.open(target);
            || ()
        });
    }

    let session = match &*phase {
        Phase::Playing(session) => Some(Rc::clone(session)),
        Phase::Loading | Phase::Failed(_) => None,
    };
    {
        let (runner, video, target) = (Rc::clone(&runner), video.clone(), props.target.clone());
        use_effect_with(session.clone(), move |session| {
            let running = session.clone().zip(video.cast::<Element>()).map(|(session, video)| {
                let (failing, failed) = (Rc::clone(&runner), Rc::clone(&session));
                let failed_target = target.clone();
                let title = Attached::title(
                    &video,
                    &session.url,
                    session.mode == WebPlayerModeDto::Hls,
                    runner.service.library_path(),
                    0,
                    session.is_live,
                    move |failure| failing.fail(&failed, &failed_target, failure),
                );
                let heartbeat = Interval::new(session.heartbeat_secs.max(1) * 1000, move || {
                    let (runner, session) = (Rc::clone(&runner), Rc::clone(&session));
                    spawn_local(async move {
                        // A failed request is tried again with the next beat.
                        if matches!(runner.service.heartbeat(&session.session_id).await, Ok(false)) {
                            runner.show_problem(&session, Problem::Playback);
                        }
                    });
                });
                (title, heartbeat)
            });
            move || drop(running)
        });
    }

    {
        let (runner, on_close) = (Rc::clone(&runner), props.on_close.clone());
        use_effect_with((), move |()| {
            let leaving = Rc::clone(&runner);
            let page = Attached::page_leave(move || {
                leaving.leave_page();
                on_close.emit(());
            });
            move || {
                drop(page);
                runner.end();
            }
        });
    }

    let screen = match &*phase {
        Phase::Loading => html! { <LoadingIndicator loading={true} /> },
        Phase::Playing(session) => html! {
            <video key={session.session_id.clone()} ref={video} controls={true} playsinline={true}
                aria-label={props.target.title.clone()} />
        },
        Phase::Failed(problem) => html! { <NoContent icon="Warn" text={translate.t(problem.text_key())} /> },
    };

    html! {
        <CustomDialog
            class="tp__play-preview-dialog"
            open={true}
            modal={true}
            close_on_backdrop_click={true}
            on_close={Some(props.on_close.clone())}
            aria_label={Some(props.target.title.clone())}
        >
            <h2>{ props.target.title.clone() }</h2>
            <p class="tp__play-preview-dialog__note">{ translate.t("MESSAGES.PLAY_PREVIEW_PROVIDER_CONNECTION") }</p>
            <div class="tp__play-preview-dialog__screen">{ screen }</div>
            <div class="tp__dialog__toolbar">
                <div class="tp__dialog__toolbar-left"></div>
                <div class="tp__dialog__toolbar-right">
                    <TextButton name="close-play-preview" title={translate.t("LABEL.CLOSE")}
                        onclick={props.on_close.reform(|_: String| ())} />
                </div>
            </div>
        </CustomDialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{WebPlayerErrorDto, WebPlayerRefusalDto};

    #[test]
    fn a_target_needs_a_title_an_id_and_something_to_play() {
        for item_type in [
            PlaylistItemType::Live,
            PlaylistItemType::LiveUnknown,
            PlaylistItemType::LiveHls,
            PlaylistItemType::Video,
            PlaylistItemType::Series,
            PlaylistItemType::LocalVideo,
            PlaylistItemType::LocalSeries,
        ] {
            assert!(PlayTarget::new("Title", 1, 42, item_type).is_some(), "{item_type:?}");
        }
        for item_type in [
            PlaylistItemType::LiveDash,
            PlaylistItemType::Catchup,
            PlaylistItemType::SeriesInfo,
            PlaylistItemType::LocalSeriesInfo,
        ] {
            assert_eq!(PlayTarget::new("Title", 1, 42, item_type), None, "{item_type:?}");
        }
        assert_eq!(PlayTarget::new("  ", 1, 42, PlaylistItemType::Live), None);
        assert_eq!(PlayTarget::new("Title", 1, 0, PlaylistItemType::Live), None);
    }

    #[test]
    fn a_late_answer_is_not_wanted_after_the_next_start_or_the_end() {
        let mut playback = Playback::default();
        let (first, _) = playback.begin();
        assert!(playback.is_wanted(first));
        playback.session = Some("a".to_string());
        let (second, replaced) = playback.begin();
        assert_eq!(replaced.as_deref(), Some("a"));
        assert!(!playback.is_wanted(first));
        playback.session = Some("b".to_string());
        assert_eq!(playback.end().as_deref(), Some("b"));
        assert!(!playback.is_wanted(second));
        assert_eq!(playback.end(), None, "ended already");
    }

    #[test]
    fn every_source_of_a_group_is_tried_once() {
        let mut playback = Playback::default();
        assert!(!playback.give_up(None), "a plain channel has no other source");
        assert!(playback.give_up(Some(7)));
        assert!(playback.give_up(Some(8)));
        assert!(!playback.give_up(Some(7)));
        playback.end();
        assert!(playback.give_up(Some(7)), "the next entry starts afresh");
    }

    #[test]
    fn a_fixed_source_goes_on_with_the_next_source_when_it_fails() {
        let refused = |error| TitleFailure::Ended(Some(WebPlayerErrorDto { error }));
        let mut playback = Playback::default();
        assert!(!playback.next_source_for(&refused(WebPlayerRefusalDto::SourceFailed), false, Some(7)));
        assert!(!playback.next_source_for(&TitleFailure::Ended(None), false, Some(7)));
        assert_eq!(playback.failed_sources, Vec::<u32>::new());
        assert!(playback.next_source_for(&refused(WebPlayerRefusalDto::SourceFailed), true, Some(7)));
        assert!(playback.next_source_for(&TitleFailure::Ended(None), true, Some(8)));
        assert!(!playback.next_source_for(&refused(WebPlayerRefusalDto::PlacesTaken), true, Some(9)));
        assert_eq!(playback.failed_sources, vec![7, 8]);

        let mut playback = Playback::default();
        for source in 1..=64 {
            assert!(playback.give_up(Some(source)), "{source}");
        }
        assert!(!playback.give_up(Some(65)), "the tries stay bounded");
    }
}
