use super::{
    progress::{format_playback_time, PlaybackSample},
    stage::{PlaybackReport, WebPlayerStage},
    PastProgramme,
};
use crate::{
    app::components::{NumericRangeSlider, TextButton},
    i18n::use_translation,
};
use shared::model::{WebPlayerArchiveDto, WebPlayerTitleDto};
use std::rc::Rc;
use yew::prelude::*;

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
    /// Position under the finger while the bar is dragged.
    preview_secs: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArchiveChange {
    Seek(u32),
    SeekBy(i32),
    Preview(Option<u32>),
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
        Self { virtual_id, start_ts, length_secs, from_secs: 0, position_secs: 0, preview_secs: None }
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
        self.preview_secs = None;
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

    fn shown_secs(&self) -> u32 { self.preview_secs.unwrap_or(self.position_secs) }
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
                    ArchiveChange::Preview(secs) => next.preview_secs = secs,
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

fn whole_secs(value: f64) -> u32 { value.clamp(0.0, f64::from(u32::MAX)) as u32 }

#[derive(Properties, Clone, PartialEq)]
struct ArchiveBarProps {
    playback: ArchivePlayback,
    on_change: Callback<ArchiveChange>,
}

/// The position in a past programme. Dragging shows the time, letting go jumps there.
#[component]
fn ArchiveBar(props: &ArchiveBarProps) -> Html {
    let translate = use_translation();
    let on_seek = props.on_change.reform(|secs: f64| ArchiveChange::Seek(whole_secs(secs)));
    let on_preview = props.on_change.reform(|secs: f64| ArchiveChange::Preview(Some(whole_secs(secs))));
    // A bar released where it was picked up reports no change.
    let on_release = props.on_change.reform(|_: PointerEvent| ArchiveChange::Preview(None));
    let on_blur = props.on_change.reform(|_: FocusEvent| ArchiveChange::Preview(None));
    let playback = props.playback;
    let (shown, length) = (format_playback_time(playback.shown_secs()), format_playback_time(playback.length_secs));
    html! {
        <div class="tp__web-player-archive">
            <span class="tp__web-player-archive__time">{ &shown }</span>
            <span class="tp__web-player-archive__bar" onpointerup={on_release} onfocusout={on_blur}>
                <NumericRangeSlider
                    name="archive-position"
                    value={f64::from(playback.shown_secs())}
                    min={0.0}
                    max={f64::from(playback.length_secs)}
                    integer={true}
                    aria_label={translate.t("LABEL.WEB_PLAYER_POSITION")}
                    aria_valuetext={format!("{shown} / {length}")}
                    on_change={on_seek}
                    on_input={Some(on_preview)}
                />
            </span>
            <span class="tp__web-player-archive__time">{ &length }</span>
        </div>
    }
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
}

/// Plays a channel live or one of its past programmes. Both use the same stage, so a change hands over the place on
/// the server and the connection to the source.
#[component]
pub fn ChannelPlayer(props: &ChannelPlayerProps) -> Html {
    let translate = use_translation();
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
    let position = playback.map(|playback| html! { <ArchiveBar {playback} {on_change} /> });
    let item = playback.map_or(WebPlayerTitleDto::VirtualId(props.virtual_id), |playback| playback.title());
    html! {
        <WebPlayerStage
            {item}
            {tools}
            {position}
            on_playback={playback.map(|_| on_playback)}
            on_seek_by={playback.filter(|playback| playback.from_secs > 0).map(|_| on_seek_by)}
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
    fn a_programme_without_length_does_not_fail() {
        let mut playback = ArchivePlayback::new(7, START, START);
        playback.seek(10);
        assert_eq!(playback.length_secs, 1);
        assert_eq!(part(&playback), (0, 1));
    }
}
