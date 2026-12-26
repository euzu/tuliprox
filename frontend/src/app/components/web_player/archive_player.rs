use super::{
    channels::ChannelStep,
    guide_panel::{osd_enabled, osd_line, panel_window, store_osd_enabled, ProgrammePanel},
    home::running_programme,
    media::Attached,
    position_bar::PositionBar,
    progress::PlaybackSample,
    stage::{PlaybackReport, WebPlayerStage},
    PastProgramme,
};
use crate::{
    app::components::TextButton,
    i18n::{use_active_locale, use_translation},
    services::WebLiveService,
};
use gloo_timers::callback::Interval;
use shared::model::{UserLiveGuideChannelDto, UserLiveGuideProgrammeDto, WebPlayerArchiveDto, WebPlayerTitleDto};
use std::{cell::RefCell, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

/// A source that ends this close to the end of the programme is done.
const END_TOLERANCE_SECS: u32 = 60;
/// What a source must have shown before it is opened once more. Starts fall on full minutes, so less could be the same
/// minute again and again.
const PROGRESS_FOR_RESTART_SECS: u32 = 90;

/// Where the viewer is in a past programme.
///
/// The source plays from a point on and cannot jump, so every jump asks for a new part of the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArchivePlayback {
    virtual_id: u32,
    start_ts: i64,
    length_secs: u32,
    /// Second of the programme the part on stage was asked for.
    from_secs: u32,
    position_secs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArchiveChange {
    Seek(u32),
    SeekBy(i32),
    Played(WebPlayerTitleDto, PlaybackSample),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArchiveAction {
    /// Changes the place in the programme that begins as given.
    Change(ArchivePlayback, ArchiveChange),
    Leave,
}

/// The place in the programme on stage, once the viewer has got anywhere in it.
#[derive(Debug, Default, PartialEq, Eq)]
struct ArchivePlace(Option<ArchivePlayback>);

impl ArchivePlayback {
    fn new(virtual_id: u32, start_ts: i64, stop_ts: i64) -> Self {
        let length_secs = u32::try_from(stop_ts.saturating_sub(start_ts)).unwrap_or_default().max(1);
        Self { virtual_id, start_ts, length_secs, from_secs: 0, position_secs: 0 }
    }

    fn is_same_programme(&self, other: &Self) -> bool {
        (self.virtual_id, self.start_ts, self.length_secs) == (other.virtual_id, other.start_ts, other.length_secs)
    }

    fn title(&self) -> WebPlayerTitleDto {
        WebPlayerTitleDto::Archive(WebPlayerArchiveDto {
            virtual_id: self.virtual_id,
            start_ts: self.start_ts + i64::from(self.from_secs),
            duration_secs: self.length_secs - self.from_secs,
        })
    }

    /// The part begins with the full minute, so the first seconds may belong to the programme before.
    fn position_after(&self, played_secs: u32) -> u32 {
        let asked = self.start_ts + i64::from(self.from_secs);
        let position = asked - asked.rem_euclid(60) + i64::from(played_secs) - self.start_ts;
        u32::try_from(position.max(0)).unwrap_or(u32::MAX).min(self.length_secs)
    }

    fn seek(&mut self, target_secs: u32) {
        let last = self.length_secs - 1;
        let target = target_secs.min(last);
        self.position_secs = target;
        // The same second again would be the same title, which goes on instead of starting over.
        self.from_secs = if target != self.from_secs {
            target
        } else if target < last {
            target + 1
        } else {
            target.saturating_sub(1)
        };
    }

    fn played(&mut self, sample: PlaybackSample) {
        self.position_secs = self.position_after(sample.position_secs);
        let missing = self.length_secs - self.position_secs;
        if sample.ended && missing > END_TOLERANCE_SECS && sample.position_secs >= PROGRESS_FOR_RESTART_SECS {
            // The source gave up, for example during a long pause.
            self.seek(self.position_secs);
        }
    }
}

impl ArchivePlace {
    /// `beginning` is the programme at its start, also right after another one was chosen.
    fn of(&self, beginning: ArchivePlayback) -> ArchivePlayback {
        self.0.filter(|playback| playback.is_same_programme(&beginning)).unwrap_or(beginning)
    }
}

impl Reducible for ArchivePlace {
    type Action = ArchiveAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        let next = match action {
            ArchiveAction::Leave => None,
            ArchiveAction::Change(beginning, change) => {
                let mut next = self.of(beginning);
                match change {
                    ArchiveChange::Seek(secs) => next.seek(secs),
                    ArchiveChange::SeekBy(delta) => next.seek(next.position_secs.saturating_add_signed(delta)),
                    // A report of the part before says nothing about the new one.
                    ArchiveChange::Played(title, sample) if title == next.title() => next.played(sample),
                    ArchiveChange::Played(..) => {}
                }
                Some(next)
            }
        };
        if next == self.0 {
            self
        } else {
            Rc::new(Self(next))
        }
    }
}

/// Wait before an empty or failed guide is asked for again.
const GUIDE_RETRY_SECS: i64 = 300;

/// The moment the panel data goes stale: the end of the running programme, or the start of the next one.
pub(super) fn refresh_moment(programmes: &[UserLiveGuideProgrammeDto], now: i64) -> Option<i64> {
    running_programme(programmes, now).map_or_else(
        || programmes.iter().filter(|programme| programme.stop_ts > now).map(|programme| programme.start_ts).min(),
        |programme| Some(programme.stop_ts),
    )
}

fn fetch_live_guide(
    service: &Rc<WebLiveService>,
    virtual_id: u32,
    mine: u32,
    serial: &Rc<RefCell<u32>>,
    refresh_at: &Rc<RefCell<Option<i64>>>,
    guide: &UseStateHandle<Option<Rc<UserLiveGuideChannelDto>>>,
) {
    let (service, serial, refresh_at, guide) =
        (Rc::clone(service), Rc::clone(serial), Rc::clone(refresh_at), guide.clone());
    spawn_local(async move {
        let window = panel_window(chrono::Utc::now().timestamp());
        let loaded = service.guide(None, None, Some(virtual_id), 0, window).await.ok().flatten();
        if *serial.borrow() != mine {
            return;
        }
        let now = chrono::Utc::now().timestamp();
        let channel = loaded.and_then(|page| page.items.into_iter().next());
        // Without a programme to wait for, or after a failed request, it asks again a little later.
        let moment = channel.as_ref().and_then(|channel| refresh_moment(&channel.programmes, now));
        *refresh_at.borrow_mut() = Some(moment.unwrap_or(now + GUIDE_RETRY_SECS));
        guide.set(channel.map(Rc::new));
    });
}

/// Makes every answer that is still under way a late one.
fn next_serial(serial: &RefCell<u32>) -> u32 {
    let mut serial = serial.borrow_mut();
    *serial = serial.wrapping_add(1);
    *serial
}

/// The guide of one live channel over about a day, refreshed when the running programme ends.
/// A late answer of an earlier channel is dropped by the serial.
#[hook]
fn use_live_guide(virtual_id: Option<u32>) -> UseStateHandle<Option<Rc<UserLiveGuideChannelDto>>> {
    let guide = use_state(|| None::<Rc<UserLiveGuideChannelDto>>);
    let serial = use_mut_ref(|| 0_u32);
    let refresh_at = use_mut_ref(|| None::<i64>);
    let service = use_memo((), |()| Rc::new(WebLiveService::new()));
    {
        let (guide, serial, refresh_at, service) =
            (guide.clone(), serial.clone(), refresh_at.clone(), Rc::clone(&service));
        use_effect_with(virtual_id, move |virtual_id| {
            let mine = next_serial(&serial);
            guide.set(None);
            *refresh_at.borrow_mut() = None;
            if let Some(id) = *virtual_id {
                fetch_live_guide(&service, id, mine, &serial, &refresh_at, &guide);
            }
            let interval = virtual_id.map(|id| {
                let (serial, refresh_at, guide, service) =
                    (serial.clone(), refresh_at.clone(), guide.clone(), service.clone());
                Interval::new(1000, move || {
                    if refresh_at.borrow().is_some_and(|at| chrono::Utc::now().timestamp() >= at) {
                        *refresh_at.borrow_mut() = None;
                        fetch_live_guide(&service, id, mine, &serial, &refresh_at, &guide);
                    }
                })
            });
            move || {
                drop(interval);
                next_serial(&serial);
            }
        });
    }
    guide
}

#[derive(Properties, Clone, PartialEq)]
pub struct ChannelPlayerProps {
    pub virtual_id: u32,
    /// The past programme to play instead of what runs now.
    #[prop_or_default]
    pub past: Option<PastProgramme>,
    /// Buttons of the page around, shown first in the bar below the picture.
    #[prop_or_default]
    pub tools: Html,
    /// Channels to choose from in full screen.
    #[prop_or_default]
    pub channels: Option<Html>,
    /// Steps to the previous or next channel in full screen.
    #[prop_or_default]
    pub on_channel_step: Option<Callback<ChannelStep>>,
    /// Name of the live channel, for the heading of its programme panel while the guide loads.
    #[prop_or_default]
    pub channel_name: String,
    /// Called when the stop button of the stage ends the playback here.
    #[prop_or_default]
    pub on_stopped: Callback<()>,
    /// Hears the guide of the live channel, for the line below the picture.
    #[prop_or_default]
    pub on_programmes: Callback<Option<Rc<UserLiveGuideChannelDto>>>,
}

/// Plays a channel live or one of its past programmes. Both use the same stage, so a change hands over the place on
/// the server and the connection to the source.
#[component]
pub fn ChannelPlayer(props: &ChannelPlayerProps) -> Html {
    let translate = use_translation();
    let locale = use_active_locale();
    let place = use_reducer_eq(ArchivePlace::default);
    let beginning =
        props.past.as_ref().map(|past| ArchivePlayback::new(past.channel.virtual_id, past.start_ts, past.stop_ts));
    let playback = beginning.map(|beginning| place.of(beginning));
    {
        let dispatcher = place.dispatcher();
        use_effect_with(beginning, move |_| dispatcher.dispatch(ArchiveAction::Leave));
    }
    let on_change = {
        let dispatcher = place.dispatcher();
        use_callback(beginning, move |change: ArchiveChange, beginning| {
            if let Some(beginning) = *beginning {
                dispatcher.dispatch(ArchiveAction::Change(beginning, change));
            }
        })
    };
    let on_playback = {
        let on_change = on_change.clone();
        use_callback(on_change, |report: PlaybackReport, on_change| {
            on_change.emit(ArchiveChange::Played(report.title, report.sample));
        })
    };
    let on_seek_by = on_change.reform(ArchiveChange::SeekBy);
    let on_beginning = on_change.reform(|_: String| ArchiveChange::Seek(0));
    // A past programme starts again at its place when the page comes back from the cache.
    let returning = use_mut_ref(|| None::<(u32, Callback<ArchiveChange>)>);
    *returning.borrow_mut() = playback.map(|playback| (playback.position_secs, on_change.clone()));
    {
        let returning = returning.clone();
        use_effect_with((), move |()| {
            let page = Attached::page_return(move || {
                let playing = returning.borrow().clone();
                if let Some((secs, on_change)) = playing {
                    on_change.emit(ArchiveChange::Seek(secs));
                }
            });
            move || drop(page)
        });
    }
    let tools = html! {
        <>
            { props.tools.clone() }
            if playback.is_some() {
                <TextButton
                    name="archive-beginning"
                    icon="Refresh"
                    title={translate.t("LABEL.WEB_PLAYER_PLAY_FROM_BEGINNING")}
                    onclick={on_beginning}
                />
            }
        </>
    };
    let on_seek = on_change.reform(ArchiveChange::Seek);
    let position = playback.map(|playback| {
        html! {
            <PositionBar position_secs={playback.position_secs} length_secs={Some(playback.length_secs)} {on_seek} />
        }
    });
    let item = playback.map_or(WebPlayerTitleDto::VirtualId(props.virtual_id), |playback| playback.title());
    // Only the live picture carries a programme panel and line; an archive programme does not.
    let live_guide = use_live_guide(playback.is_none().then_some(props.virtual_id));
    let show_osd = use_state(osd_enabled);
    let on_osd_change = {
        let show_osd = show_osd.clone();
        Callback::from(move |enabled: bool| {
            store_osd_enabled(enabled);
            show_osd.set(enabled);
        })
    };
    {
        let on_programmes = props.on_programmes.clone();
        use_effect_with((*live_guide).clone(), move |guide| {
            on_programmes.emit(guide.clone());
            || ()
        });
    }
    let now_ts = chrono::Utc::now().timestamp();
    let live_osd = (*show_osd)
        .then(|| live_guide.as_ref().and_then(|guide| osd_line(&guide.name, &guide.programmes, now_ts, &locale.code)))
        .flatten();
    let guide_panel = playback.is_none().then(|| {
        let (channel_name, programmes) = match &*live_guide {
            Some(guide) => (guide.name.clone(), Rc::new(guide.programmes.clone())),
            None => (props.channel_name.clone(), Rc::new(Vec::new())),
        };
        html! {
            <ProgrammePanel {channel_name} {programmes} osd_enabled={*show_osd} {on_osd_change} />
        }
    });
    html! {
        <WebPlayerStage
            {item}
            {tools}
            channels={props.channels.clone()}
            on_channel_step={props.on_channel_step.clone()}
            {position}
            on_playback={playback.map(|_| on_playback)}
            on_seek_by={playback.filter(|playback| playback.from_secs > 0).map(|_| on_seek_by)}
            {guide_panel}
            {live_osd}
            on_stopped={props.on_stopped.clone()}
        />
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 1_700_000_000; // 20 seconds into a minute

    fn playback() -> ArchivePlayback { ArchivePlayback::new(7, START, START + 3600) }

    fn played(position_secs: u32, ended: bool) -> PlaybackSample {
        PlaybackSample { position_secs, duration_secs: None, ended }
    }

    fn part(playback: &ArchivePlayback) -> (i64, u32) {
        match playback.title() {
            WebPlayerTitleDto::Archive(part) => (part.start_ts - START, part.duration_secs),
            other => panic!("no archive: {other:?}"),
        }
    }

    #[test]
    fn every_guide_request_gets_its_own_number() {
        let serial = RefCell::new(u32::MAX);
        assert_eq!((next_serial(&serial), next_serial(&serial)), (0, 1));
    }

    #[test]
    fn the_position_counts_from_the_start_of_the_programme() {
        let mut playback = playback();
        assert_eq!(part(&playback), (0, 3600));
        playback.played(played(5, false));
        assert_eq!(playback.position_secs, 0, "still the end of the programme before");
        playback.played(played(80, false));
        assert_eq!(playback.position_secs, 60);
        playback.played(played(9000, false));
        assert_eq!(playback.position_secs, 3600);
    }

    #[test]
    fn a_jump_asks_for_the_rest_of_the_programme() {
        let mut playback = playback();
        playback.seek(1010);
        assert_eq!((part(&playback), playback.position_secs), ((1010, 2590), 1010));
        playback.played(played(0, false));
        assert_eq!(playback.position_secs, 1000, "the source began with the full minute");
        playback.seek(9999);
        assert_eq!(part(&playback), (3599, 1));
    }

    #[test]
    fn a_jump_to_the_same_second_starts_over() {
        let mut playback = playback();
        let before = playback.title();
        playback.seek(0);
        assert_ne!(playback.title(), before);
        assert_eq!(playback.position_secs, 0);
        playback.seek(3599);
        playback.seek(3599);
        assert_eq!(part(&playback), (3598, 2));
    }

    #[test]
    fn a_source_that_gives_up_is_opened_again_where_it_stopped() {
        let mut playback = playback();
        playback.played(played(620, true));
        assert_eq!(part(&playback), (600, 3000));
        let before = playback;
        playback.played(played(PROGRESS_FOR_RESTART_SECS - 1, true));
        assert_eq!(playback.from_secs, before.from_secs, "it does not get further");

        let mut done = self::playback();
        done.played(played(3600, true));
        assert_eq!(done.from_secs, 0, "the programme is over");
    }

    fn change(place: &Rc<ArchivePlace>, beginning: ArchivePlayback, change: ArchiveChange) -> Rc<ArchivePlace> {
        Rc::clone(place).reduce(ArchiveAction::Change(beginning, change))
    }

    #[test]
    fn a_report_of_the_part_before_is_ignored() {
        let first = playback();
        let jumped = change(&Rc::default(), first, ArchiveChange::Seek(1800));
        let same = change(&jumped, first, ArchiveChange::Played(first.title(), played(30, false)));
        assert!(Rc::ptr_eq(&jumped, &same));
        let title = jumped.of(first).title();
        let next = change(&jumped, first, ArchiveChange::Played(title, played(120, false)));
        assert!(next.of(first).position_secs > 1800);
    }

    #[test]
    fn another_programme_begins_at_its_start() {
        let first = playback();
        let jumped = change(&Rc::default(), first, ArchiveChange::Seek(1800));
        let second = ArchivePlayback::new(7, START + 3600, START + 7200);
        assert_eq!(jumped.of(second), second);
        assert_eq!(jumped.of(first).from_secs, 1800);
        assert_eq!(jumped.reduce(ArchiveAction::Leave).of(first), first);
    }

    #[test]
    fn a_key_goes_back_behind_the_start_of_the_part() {
        let first = playback();
        let jumped = change(&Rc::default(), first, ArchiveChange::Seek(1800));
        let back = change(&jumped, first, ArchiveChange::SeekBy(-10)).of(first);
        assert_eq!((back.position_secs, part(&back).0), (1790, 1790));
        assert_eq!(change(&Rc::default(), first, ArchiveChange::SeekBy(-10)).of(first).position_secs, 0);
    }

    #[test]
    fn the_refresh_moment_is_the_end_of_the_running_or_the_start_of_the_next_programme() {
        let programme = |start_ts, stop_ts| UserLiveGuideProgrammeDto {
            start: String::new(),
            start_ts,
            stop: String::new(),
            stop_ts,
            title: "P".to_string(),
            description: String::new(),
        };
        let programmes = vec![programme(100, 200), programme(200, 300)];
        assert_eq!(refresh_moment(&programmes, 150), Some(200));
        assert_eq!(refresh_moment(&programmes, 200), Some(300));
        assert_eq!(refresh_moment(&programmes, 50), Some(100));
        assert_eq!(refresh_moment(&programmes, 300), None);
        assert_eq!(refresh_moment(&[], 150), None);
    }

    #[test]
    fn a_programme_without_length_does_not_fail() {
        let mut playback = ArchivePlayback::new(7, START, START);
        playback.seek(10);
        assert_eq!(playback.length_secs, 1);
        assert_eq!(part(&playback), (0, 1));
    }
}
