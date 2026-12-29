//! When an event channel is created and deleted.
//!
//! Creation is either `same_day` (the first instant of the event's local day)
//! or `before_event` (the event start less a buffer); a league may override
//! both. Deletion is either `after_event` (the estimated end plus a post
//! buffer) or `same_day` (the first instant after 23:59 of the end's local
//! day, unless the event crosses local midnight — then the post buffer wins
//! so a late game is not kept for almost a whole day).
//!
//! Every instant is UTC unix seconds; the calendar is the configured
//! timezone. Event ends are estimates: a sport's usual length, the event
//! template's custom duration, or a racing session's own window.

use crate::{
    filler::{event_end_unix, is_event_postponed, sport_duration},
    matching::result::ExcludedReason,
    model::{Event, RacingSession, StatusState},
    time::{day_start_unix, local_date, resolve_tz, shift},
};
use chrono::{NaiveDate, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The longest pre-event buffer a league override may carry: 336 hours.
pub const MAX_PRE_BUFFER_HOURS: i64 = 336;

/// The longest pre-event buffer in minutes (336 hours).
pub const MAX_PRE_BUFFER_MINUTES: i64 = MAX_PRE_BUFFER_HOURS * 60;

/// Default minutes between the create threshold and the event start.
pub const DEFAULT_PRE_BUFFER_MINUTES: i64 = 60;

/// Default minutes a channel outlives the event end.
pub const DEFAULT_POST_BUFFER_MINUTES: i64 = 60;

/// Used when neither the template nor the sport duration table has an answer.
pub const DEFAULT_DURATION_HOURS: f64 = crate::model::DEFAULT_DURATION_HOURS;

/// A final status that never arrives still expires a channel this long after
/// the estimated end.
pub const FINAL_FALLBACK_SECONDS: i64 = 2 * 3600;

/// The live window assumed when a channel carries no delete instant.
pub const LIVE_FALLBACK_SECONDS: i64 = 6 * 3600;

/// The timezone name used when the settings name none.
pub const DEFAULT_TIMEZONE: &str = "America/New_York";

/// Fixed length of a non-race racing session.
const SESSION_DURATION_HOURS: &[(&str, f64)] = &[
    ("fp1", 1.0),
    ("fp2", 1.0),
    ("fp3", 1.0),
    ("practice", 1.0),
    ("sprint_qualifying", 1.0),
    ("sprint", 1.0),
    ("qualifying", 1.0),
    ("warmup", 1.0),
    ("hyperpole", 1.0),
];

/// Endurance series whose race length outlives the generic racing default.
const LEAGUE_RACE_DURATION_HOURS: &[(&str, f64)] = &[("wec", 6.0), ("imsa", 2.75)];

/// Endurance classics whose duration the name does not spell out.
const NAMED_RACE_DURATIONS: &[(&str, f64)] = &[("petit le mans", 10.0)];

/// Word numbers used in classic race names ("Twelve Hours of Sebring").
const WORD_NUMBERS: &[(&str, f64)] = &[
    ("one", 1.0),
    ("two", 2.0),
    ("three", 3.0),
    ("four", 4.0),
    ("five", 5.0),
    ("six", 6.0),
    ("seven", 7.0),
    ("eight", 8.0),
    ("nine", 9.0),
    ("ten", 10.0),
    ("eleven", 11.0),
    ("twelve", 12.0),
    ("twenty-four", 24.0),
    ("twenty four", 24.0),
];

/// Fixed length of one day of a cricket Test.
const CRICKET_TEST_DAY_HOURS: f64 = 7.0;

/// How a channel's creation instant is derived.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateTiming {
    /// The first instant of the event's local day.
    #[default]
    SameDay,
    /// The event start less the pre-event buffer.
    BeforeEvent,
}

/// How a channel's deletion instant is derived.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteTiming {
    /// The first instant after 23:59 of the event end's local day.
    #[default]
    SameDay,
    /// The event end plus the post-event buffer.
    AfterEvent,
}

/// A league's own creation window. An absent buffer inherits the global one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeagueCreateOverride {
    pub timing: CreateTiming,
    pub buffer_minutes: Option<i64>,
}

/// An out-of-range buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingError {
    pub minutes: i64,
}

impl std::fmt::Display for TimingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "pre-event buffer {} minutes is outside 0..={}", self.minutes, MAX_PRE_BUFFER_MINUTES)
    }
}

impl std::error::Error for TimingError {}

/// Creation and deletion timing, with the durations event ends are estimated
/// from.
#[derive(Debug, Clone, PartialEq)]
pub struct TimingSettings {
    pub create: CreateTiming,
    pub delete: DeleteTiming,
    pub pre_buffer_minutes: i64,
    pub post_buffer_minutes: i64,
    pub default_duration_hours: f64,
    /// Sport code to usual duration in hours, overriding the stored defaults.
    pub sport_durations: BTreeMap<String, f64>,
    /// Final events still get channels while this is on.
    pub include_final_events: bool,
    /// Postponed events still get channels while this is on.
    pub create_postponed: bool,
    /// League code to its own creation window.
    pub league_create_overrides: BTreeMap<String, LeagueCreateOverride>,
    /// IANA timezone name; empty reads as [`DEFAULT_TIMEZONE`].
    pub timezone: String,
}

impl Default for TimingSettings {
    fn default() -> Self {
        Self {
            create: CreateTiming::SameDay,
            delete: DeleteTiming::SameDay,
            pre_buffer_minutes: DEFAULT_PRE_BUFFER_MINUTES,
            post_buffer_minutes: DEFAULT_POST_BUFFER_MINUTES,
            default_duration_hours: DEFAULT_DURATION_HOURS,
            sport_durations: BTreeMap::new(),
            include_final_events: false,
            create_postponed: true,
            league_create_overrides: BTreeMap::new(),
            timezone: DEFAULT_TIMEZONE.to_string(),
        }
    }
}

/// Accepts a pre-event buffer within `0..=336` hours.
pub fn validate_pre_buffer_minutes(minutes: i64) -> Result<i64, TimingError> {
    if (0..=MAX_PRE_BUFFER_MINUTES).contains(&minutes) {
        Ok(minutes)
    } else {
        Err(TimingError { minutes })
    }
}

impl TimingSettings {
    /// The timezone the calendar rules use.
    #[must_use]
    pub fn timezone(&self) -> Tz { resolve_tz(&self.timezone).unwrap_or(Tz::UTC) }

    /// Sets the global pre-event buffer, refusing values outside 0..=336 h.
    pub fn set_pre_buffer_minutes(&mut self, minutes: i64) -> Result<(), TimingError> {
        self.pre_buffer_minutes = validate_pre_buffer_minutes(minutes)?;
        Ok(())
    }

    /// Sets a league's creation window. A buffer is kept only for
    /// `before_event`; `same_day` has no use for one.
    pub fn set_league_create_override(
        &mut self,
        league: &str,
        timing: CreateTiming,
        buffer_minutes: Option<i64>,
    ) -> Result<(), TimingError> {
        let buffer_minutes = match (timing, buffer_minutes) {
            (CreateTiming::BeforeEvent, Some(minutes)) => Some(validate_pre_buffer_minutes(minutes)?),
            (CreateTiming::BeforeEvent, None) => None,
            (CreateTiming::SameDay, _) => None,
        };
        let league = league.trim();
        if league.is_empty() {
            return Ok(());
        }
        self.league_create_overrides
            .insert(league.to_ascii_lowercase(), LeagueCreateOverride { timing, buffer_minutes });
        Ok(())
    }

    /// Drops a league's creation window.
    pub fn remove_league_create_override(&mut self, league: &str) {
        self.league_create_overrides.remove(&league.trim().to_ascii_lowercase());
    }

    /// The creation timing and buffer that apply to `league`.
    #[must_use]
    pub fn create_rule(&self, league: &str) -> (CreateTiming, i64) {
        match self.league_create_overrides.get(&league.trim().to_ascii_lowercase()) {
            Some(override_rule) => {
                (override_rule.timing, override_rule.buffer_minutes.unwrap_or(self.pre_buffer_minutes))
            }
            None => (self.create, self.pre_buffer_minutes),
        }
    }

    /// How long an event of `sport` usually runs.
    #[must_use]
    pub fn duration(&self, sport: &str) -> f64 {
        sport_duration(sport, &self.sport_durations, self.default_duration_hours)
    }
}

/// A lifecycle verdict with the threshold it was decided against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleDecision {
    pub should_act: bool,
    pub reason: String,
    pub threshold_unix: Option<i64>,
}

impl LifecycleDecision {
    fn act(reason: String, threshold: Option<i64>) -> Self {
        Self { should_act: true, reason, threshold_unix: threshold }
    }

    fn hold(reason: String, threshold: Option<i64>) -> Self {
        Self { should_act: false, reason, threshold_unix: threshold }
    }
}

/// The instants a channel's lifecycle is judged against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleWindow {
    pub create_at_unix: i64,
    pub end_at_unix: i64,
    pub delete_at_unix: Option<i64>,
}

/// The racing sessions a per-session channel covers, earliest first.
///
/// A code may run more than once in a weekend; those runnings share one
/// channel, which spans from the first start to the last end.
#[must_use]
pub fn segment_sessions<'a>(event: &'a Event, segment: Option<&str>) -> Vec<&'a RacingSession> {
    let Some(code) = segment.map(str::trim).filter(|code| !code.is_empty()) else {
        return Vec::new();
    };
    let mut sessions: Vec<&RacingSession> =
        event.sessions.iter().filter(|session| session.code.eq_ignore_ascii_case(code)).collect();
    sessions.sort_by_key(|session| session.start_unix);
    sessions
}

/// The instant a segment's own channel is anchored to: its first session, or
/// a card segment's start from the event's segment table.
#[must_use]
pub fn segment_start_unix(event: &Event, segment: Option<&str>) -> Option<i64> {
    if let Some(session) = segment_sessions(event, segment).first() {
        return Some(session.start_unix);
    }
    let code = segment.map(str::trim).filter(|code| !code.is_empty())?;
    event.segment_times.get(code).copied()
}

/// Whether a template's custom duration describes this session. A race and
/// each day of a Test are; practice and qualifying keep their own windows.
#[must_use]
pub fn session_takes_template_duration(code: &str) -> bool {
    code.eq_ignore_ascii_case("race") || code.to_ascii_lowercase().starts_with("day")
}

/// An explicit duration written into an event name ("24 Hours of Le Mans",
/// "Mobil 1 Twelve Hours of Sebring"), in hours.
#[must_use]
pub fn parse_duration_from_name(name: &str) -> Option<f64> {
    let lowered = name.to_ascii_lowercase();
    if let Some((_, hours)) = NAMED_RACE_DURATIONS.iter().find(|(phrase, _)| lowered.contains(phrase)) {
        return Some(*hours);
    }
    let words: Vec<&str> = lowered.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-').collect();
    for (index, word) in words.iter().enumerate() {
        let next = words.get(index + 1).copied().unwrap_or("");
        if !(next == "hour" || next == "hours") {
            continue;
        }
        if let Ok(number) = word.parse::<f64>() {
            return Some(number);
        }
        if let Some((_, number)) = WORD_NUMBERS.iter().find(|(token, _)| token == word) {
            return Some(*number);
        }
    }
    None
}

/// The duration (hours) of one session code, given explicit sport durations.
///
/// A race takes an explicit duration written in the event name first
/// (“24 Hours of Le Mans”), then the endurance-series fallback, then the
/// configured racing duration. A Test day is fixed; every other session
/// (practice, qualifying, sprint) has its own fixed length.
#[must_use]
pub fn session_duration_hours_for(
    code: &str,
    sport_durations: &BTreeMap<String, f64>,
    league: &str,
    event_name: &str,
) -> f64 {
    if code.eq_ignore_ascii_case("race") {
        if let Some(hours) = parse_duration_from_name(event_name) {
            return hours;
        }
        let league = league.trim().to_ascii_lowercase();
        if let Some((_, hours)) = LEAGUE_RACE_DURATION_HOURS.iter().find(|(code, _)| *code == league) {
            return *hours;
        }
        return sport_durations.get("racing").copied().unwrap_or(3.0);
    }
    if code.to_ascii_lowercase().starts_with("day") {
        return CRICKET_TEST_DAY_HOURS;
    }
    let lowered = code.to_ascii_lowercase();
    SESSION_DURATION_HOURS.iter().find(|(name, _)| *name == lowered).map_or(1.0, |(_, hours)| *hours)
}

/// The UTC window of a racing session, or of the event when the code is not
/// one of its sessions.
#[must_use]
pub fn session_window_unix(event: &Event, code: &str, sport_durations: &BTreeMap<String, f64>) -> (i64, i64) {
    let start = event
        .sessions
        .iter()
        .find(|session| session.code.eq_ignore_ascii_case(code))
        .map_or(event.start_unix, |session| session.start_unix);
    let hours = session_duration_hours_for(code, sport_durations, &event.league, &event.name);
    (start, start.saturating_add((hours * 3600.0) as i64))
}

fn session_duration_hours(code: &str, settings: &TimingSettings, league: &str, event_name: &str) -> f64 {
    session_duration_hours_for(code, &settings.sport_durations, league, event_name)
}

/// Seconds in a positive duration, when it is at least one second long.
#[must_use]
pub fn positive_duration_seconds(hours: f64) -> Option<i64> {
    if !hours.is_finite() || hours <= 0.0 {
        return None;
    }
    let seconds = hours * 3600.0;
    if !seconds.is_finite() || seconds >= 9_223_372_036_854_775_808.0 {
        return None;
    }
    let secs = seconds as i64;
    (secs > 0).then_some(secs)
}

fn normalize_duration_override(duration_override: Option<f64>) -> Option<f64> {
    duration_override.filter(|hours| *hours == 0.0 || positive_duration_seconds(*hours).is_some())
}

/// When the event plausibly ends.
///
/// A session event anchors to its own session: the segment's sessions when it
/// names any, otherwise the weekend's last. The template's custom duration
/// replaces the derived one for the race (or a Test day) only. A card segment
/// ends where the next segment starts, and the last segment a duration after its
/// own start. Without sessions or segment times, an unannounced start time runs
/// to the next local midnight.
#[must_use]
pub fn event_end_at(
    event: &Event,
    duration_override: Option<f64>,
    segment: Option<&str>,
    settings: &TimingSettings,
) -> i64 {
    let duration_override = normalize_duration_override(duration_override);
    if !event.sessions.is_empty() {
        let matches = segment_sessions(event, segment);
        let session =
            matches.last().copied().or_else(|| event.sessions.iter().max_by_key(|session| session.start_unix));
        if let Some(session) = session {
            let hours = if session_takes_template_duration(&session.code) {
                duration_override
                    .unwrap_or_else(|| session_duration_hours(&session.code, settings, &event.league, &event.name))
            } else {
                session_duration_hours(&session.code, settings, &event.league, &event.name)
            };
            return session.start_unix.saturating_add((hours * 3600.0) as i64);
        }
    }
    let code = segment.map(str::trim).filter(|code| !code.is_empty());
    if let Some(end) = code.and_then(|code| card_segment_end_at(event, code, duration_override, settings)) {
        return end;
    }
    let hours = duration_override.unwrap_or_else(|| settings.duration(&event.sport));
    event_end_unix(event, hours, &settings.timezone())
}

/// The end of one card segment: the start of the next segment in time, or a
/// duration after its own start when it is the last one. A segment never ends
/// before its own start.
fn card_segment_end_at(
    event: &Event,
    code: &str,
    duration_override: Option<f64>,
    settings: &TimingSettings,
) -> Option<i64> {
    let duration_override = normalize_duration_override(duration_override);
    let start = event.segment_times.get(code).copied()?;
    let next = event
        .segment_times
        .iter()
        .filter(|(other, unix)| other.as_str() != code && **unix > start)
        .map(|(_, unix)| *unix)
        .min();
    let end = match next {
        Some(next) => next,
        None => {
            let hours = duration_override.unwrap_or_else(|| settings.duration(&event.sport));
            start.saturating_add((hours * 3600.0) as i64)
        }
    };
    Some(end.max(start))
}

/// Whether an event's start and end fall on different local days.
#[must_use]
pub fn crosses_midnight(tz: &Tz, start_unix: i64, end_unix: i64) -> bool {
    match (local_date(tz, start_unix), local_date(tz, end_unix)) {
        (Some(start), Some(end)) => start != end,
        _ => false,
    }
}

/// The first instant of the local day after `unix`.
fn next_local_day_start(tz: &Tz, unix: i64) -> Option<i64> {
    let date = local_date(tz, unix)?;
    day_start_unix(tz, shift(date, 1)?)
}

fn create_threshold_at(event: &Event, anchor: i64, settings: &TimingSettings) -> i64 {
    let (timing, buffer_minutes) = settings.create_rule(&event.league);
    match timing {
        CreateTiming::BeforeEvent => anchor.saturating_sub(buffer_minutes.saturating_mul(60)),
        CreateTiming::SameDay => {
            let tz = settings.timezone();
            local_date(&tz, anchor).and_then(|date| day_start_unix(&tz, date)).unwrap_or(anchor)
        }
    }
}

/// When the channel becomes creatable.
///
/// A session channel anchors to its own session's start; without one the
/// event's start is the anchor.
#[must_use]
pub fn create_threshold_unix(event: &Event, segment: Option<&str>, settings: &TimingSettings) -> i64 {
    let anchor = segment_start_unix(event, segment).unwrap_or(event.start_unix);
    create_threshold_at(event, anchor, settings)
}

/// When the event becomes creatable, anchored to the event's own start.
///
/// The timing verdict judges the whole event this way; a racing weekend's
/// per-session channels refine the anchor through
/// [`create_threshold_unix`].
#[must_use]
pub fn event_create_threshold_unix(event: &Event, settings: &TimingSettings) -> i64 {
    create_threshold_at(event, event.start_unix, settings)
}

/// When the channel is past due.
///
/// `same_day` deletes at the first instant after 23:59 of the event end's
/// local day. An event that crosses local midnight uses the post buffer
/// instead, so a game ending at 00:30 is not held for another 23.5 hours.
#[must_use]
pub fn delete_threshold_unix(
    event: &Event,
    duration_override: Option<f64>,
    segment: Option<&str>,
    settings: &TimingSettings,
) -> Option<i64> {
    let tz = settings.timezone();
    let start = segment_start_unix(event, segment).unwrap_or(event.start_unix);
    let end = event_end_at(event, duration_override, segment, settings);
    let buffered = end.saturating_add(settings.post_buffer_minutes.saturating_mul(60));
    match settings.delete {
        DeleteTiming::AfterEvent => Some(buffered),
        DeleteTiming::SameDay => {
            if crosses_midnight(&tz, start, end) {
                Some(buffered)
            } else {
                next_local_day_start(&tz, end)
            }
        }
    }
}

/// Both lifecycle instants for an event segment.
#[must_use]
pub fn lifecycle_window(
    event: &Event,
    duration_override: Option<f64>,
    segment: Option<&str>,
    settings: &TimingSettings,
) -> LifecycleWindow {
    LifecycleWindow {
        create_at_unix: create_threshold_unix(event, segment, settings),
        end_at_unix: event_end_at(event, duration_override, segment, settings),
        delete_at_unix: delete_threshold_unix(event, duration_override, segment, settings),
    }
}

fn describe(unix: i64) -> String { crate::time::iso8601(unix).unwrap_or_else(|| unix.to_string()) }

/// Whether a new channel may be created now.
///
/// The delete threshold is checked first so a run that meets an already-finished
/// event does not create a channel and delete it minutes later.
#[must_use]
pub fn should_create(
    event: &Event,
    segment: Option<&str>,
    duration_override: Option<f64>,
    settings: &TimingSettings,
    now_unix: i64,
) -> LifecycleDecision {
    let create_at = create_threshold_unix(event, segment, settings);
    if let Some(delete_at) = delete_threshold_unix(event, duration_override, segment, settings) {
        if now_unix >= delete_at {
            return LifecycleDecision::hold(
                format!("Past delete threshold ({})", describe(delete_at)),
                Some(delete_at),
            );
        }
    }
    if now_unix >= create_at {
        LifecycleDecision::act(format!("Create threshold reached ({})", describe(create_at)), Some(create_at))
    } else {
        LifecycleDecision::hold(format!("Before create threshold ({})", describe(create_at)), Some(create_at))
    }
}

/// Whether the channel is past due for deletion.
#[must_use]
pub fn should_delete(
    event: &Event,
    duration_override: Option<f64>,
    segment: Option<&str>,
    settings: &TimingSettings,
    now_unix: i64,
) -> LifecycleDecision {
    let Some(delete_at) = delete_threshold_unix(event, duration_override, segment, settings) else {
        return LifecycleDecision::hold("Could not calculate delete time".to_string(), None);
    };
    if now_unix >= delete_at {
        LifecycleDecision::act(format!("Delete threshold reached ({})", describe(delete_at)), Some(delete_at))
    } else {
        LifecycleDecision::hold(format!("Before delete threshold ({})", describe(delete_at)), Some(delete_at))
    }
}

/// Why a matched event falls outside its lifecycle window, or `None` when the
/// event is eligible.
///
/// A postponed event is reported as such before the window, because it keeps
/// its original start time and "before window" or "already ended" would hide
/// the real reason. A final event — by status, or by sitting two hours past
/// its estimated end — is reported unless final events are included.
#[must_use]
pub fn categorize_event_timing(
    event: &Event,
    duration_override: Option<f64>,
    segment: Option<&str>,
    settings: &TimingSettings,
    now_unix: i64,
) -> Option<ExcludedReason> {
    if !settings.create_postponed && is_event_postponed(event) {
        return Some(ExcludedReason::EventPostponed);
    }
    if let Some(delete_at) = delete_threshold_unix(event, duration_override, segment, settings) {
        if now_unix >= delete_at {
            return Some(ExcludedReason::EventPast);
        }
    }
    let create_at = event_create_threshold_unix(event, settings);
    if now_unix < create_at {
        return Some(ExcludedReason::BeforeWindow);
    }
    let end_at = event_end_at(event, duration_override, segment, settings);
    let is_final = event.is_final() || now_unix > end_at.saturating_add(FINAL_FALLBACK_SECONDS);
    if is_final && !settings.include_final_events {
        return Some(ExcludedReason::EventFinal);
    }
    None
}

/// Whether a live channel's event is inside its live window
/// `[start, delete]`, the interval in which its first stream is pinned.
///
/// A missing delete instant falls back to six hours after the start — the
/// conservative team-sport bound. Unknown timing is never live, so a channel
/// without a start cannot be frozen forever.
#[must_use]
pub fn is_channel_event_live(event_start_unix: Option<i64>, delete_at_unix: Option<i64>, now_unix: i64) -> bool {
    let Some(start) = event_start_unix else {
        return false;
    };
    let end = delete_at_unix.unwrap_or_else(|| start.saturating_add(LIVE_FALLBACK_SECONDS));
    start <= now_unix && now_unix <= end
}

/// Whether an event has started and is not over.
///
/// The provider's status is the authority when it is known: `live` is in
/// progress; `final`, `cancelled` and `postponed` are not, whatever the clock
/// says. A `scheduled` event is in progress once the clock passes its start.
/// With no status, the clock decides against the end estimate, falling back to
/// the sport's usual duration. This is deliberately narrower than the live
/// window: a finished game releases its streams during the post buffer.
#[must_use]
pub fn event_in_progress(
    event_start_unix: Option<i64>,
    end_estimate_unix: Option<i64>,
    status: Option<StatusState>,
    sport: &str,
    settings: &TimingSettings,
    now_unix: i64,
) -> bool {
    let Some(start) = event_start_unix else {
        return false;
    };
    if now_unix < start {
        return false;
    }
    match status {
        Some(StatusState::Live) => return true,
        Some(StatusState::Final | StatusState::Cancelled | StatusState::Postponed) => return false,
        _ => {}
    }
    let end = end_estimate_unix.unwrap_or_else(|| {
        let hours = if sport.trim().is_empty() { settings.default_duration_hours } else { settings.duration(sport) };
        start.saturating_add((hours * 3600.0) as i64)
    });
    now_unix < end
}

/// The UTC instant of a local clock time on a calendar day in `tz`.
///
/// An ambiguous local time (the repeated hour of a DST fall-back) resolves to
/// its first occurrence; a skipped local time (the missing hour of a spring
/// forward) has no instant and reads `None`.
#[must_use]
pub fn local_instant_unix(tz: &Tz, date: NaiveDate, time: NaiveTime) -> Option<i64> {
    match tz.from_local_datetime(&date.and_time(time)) {
        chrono::LocalResult::Single(instant) => Some(instant.timestamp()),
        chrono::LocalResult::Ambiguous(earliest, _) => Some(earliest.timestamp()),
        chrono::LocalResult::None => None,
    }
}

/// The local (timezone-aware) hour and minute of an instant.
#[must_use]
pub fn local_hour_minute(tz: &Tz, unix: i64) -> Option<(u32, u32)> {
    chrono::DateTime::<Utc>::from_timestamp(unix, 0)
        .map(|instant| instant.with_timezone(tz))
        .map(|local| (local.hour(), local.minute()))
}

/// The days of play (`day1` ..) of an event played over more than one day, such as
/// a cricket Test, in order. Empty for every other event.
#[must_use]
pub fn match_days(event: &Event) -> Vec<&RacingSession> {
    let is_day = |code: &str| {
        code.strip_prefix("day").is_some_and(|day| !day.is_empty() && day.bytes().all(|byte| byte.is_ascii_digit()))
    };
    let mut days: Vec<&RacingSession> = event.sessions.iter().filter(|session| is_day(&session.code)).collect();
    if days.len() < 2 {
        return Vec::new();
    }
    days.sort_by_key(|session| session.start_unix);
    days
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RacingSession, StatusState, Team};

    fn tz(name: &str) -> Tz { resolve_tz(name).expect("test timezone") }

    fn unix(text: &str) -> i64 { crate::time::rfc3339_unix(text).expect("test instant") }

    fn team(id: &str, name: &str, league: &str, sport: &str) -> Team {
        Team {
            id: id.to_string(),
            provider: "espn".to_string(),
            name: name.to_string(),
            short_name: name.to_string(),
            abbreviation: name.chars().take(3).collect::<String>().to_uppercase(),
            league: league.to_string(),
            sport: sport.to_string(),
            ..Team::default()
        }
    }

    fn game(league: &str, sport: &str, start_unix: i64) -> Event {
        Event {
            id: format!("{league}-game"),
            league: league.to_string(),
            sport: sport.to_string(),
            name: "Away at Home".to_string(),
            short_name: "AWY @ HOM".to_string(),
            start_unix,
            home: team("home", "Home", league, sport),
            away: team("away", "Away", league, sport),
            status: crate::model::Status { state: StatusState::Scheduled, ..Default::default() },
            ..Event::default()
        }
    }

    fn utc_settings() -> TimingSettings { TimingSettings { timezone: "UTC".to_string(), ..TimingSettings::default() } }

    // --- Per-league creation windows ------------------------------------

    const GAME_START: &str = "2026-10-11T17:00:00Z";
    const THURSDAY: &str = "2026-10-08T22:00:00Z";
    const SUNDAY_MORNING: &str = "2026-10-11T00:01:00Z";

    #[test]
    fn a_league_can_open_days_early_while_the_rest_stay_same_day() {
        let mut settings = utc_settings();
        settings.set_league_create_override("nfl", CreateTiming::BeforeEvent, Some(72 * 60)).unwrap();
        let nfl = game("nfl", "football", unix(GAME_START));
        let mlb = game("mlb", "baseball", unix(GAME_START));
        let now = unix(THURSDAY);

        assert!(should_create(&nfl, None, None, &settings, now).should_act);
        assert!(!should_create(&mlb, None, None, &settings, now).should_act);
        assert_eq!(categorize_event_timing(&nfl, None, None, &settings, now), None);
        assert_eq!(categorize_event_timing(&mlb, None, None, &settings, now), Some(ExcludedReason::BeforeWindow));
    }

    #[test]
    fn a_league_can_stay_same_day_under_a_wide_global_window() {
        let mut settings = utc_settings();
        settings.create = CreateTiming::BeforeEvent;
        settings.pre_buffer_minutes = 72 * 60;
        settings.set_league_create_override("mlb", CreateTiming::SameDay, None).unwrap();
        let nfl = game("nfl", "football", unix(GAME_START));
        let mlb = game("mlb", "baseball", unix(GAME_START));

        assert!(should_create(&nfl, None, None, &settings, unix(THURSDAY)).should_act);
        assert!(!should_create(&mlb, None, None, &settings, unix(THURSDAY)).should_act);
        assert!(should_create(&mlb, None, None, &settings, unix(SUNDAY_MORNING)).should_act);
    }

    #[test]
    fn a_league_before_event_without_a_buffer_uses_the_global_buffer() {
        let mut settings = utc_settings();
        settings.pre_buffer_minutes = 72 * 60;
        settings.set_league_create_override("nfl", CreateTiming::BeforeEvent, None).unwrap();
        let nfl = game("nfl", "football", unix(GAME_START));
        assert!(should_create(&nfl, None, None, &settings, unix(THURSDAY)).should_act);
    }

    #[test]
    fn a_zero_buffer_is_an_override_not_a_missing_one() {
        let mut settings = utc_settings();
        settings.pre_buffer_minutes = 72 * 60;
        settings.set_league_create_override("nfl", CreateTiming::BeforeEvent, Some(0)).unwrap();
        let nfl = game("nfl", "football", unix(GAME_START));
        // One hour before the game: no pre-buffer, so the window has not opened.
        assert!(!should_create(&nfl, None, None, &settings, unix("2026-10-11T16:00:00Z")).should_act);
        assert!(should_create(&nfl, None, None, &settings, unix("2026-10-11T17:00:00Z")).should_act);
    }

    #[test]
    fn the_override_does_not_move_the_delete_threshold() {
        let plain = utc_settings();
        let mut overridden = utc_settings();
        overridden.set_league_create_override("nfl", CreateTiming::BeforeEvent, Some(72 * 60)).unwrap();
        let nfl = game("nfl", "football", unix(GAME_START));
        assert_eq!(
            delete_threshold_unix(&nfl, None, None, &overridden),
            delete_threshold_unix(&nfl, None, None, &plain)
        );
    }

    #[test]
    fn a_buffer_is_dropped_unless_the_timing_is_before_event() {
        let mut settings = utc_settings();
        settings.set_league_create_override("mlb", CreateTiming::SameDay, Some(4320)).unwrap();
        assert_eq!(settings.league_create_overrides.get("mlb").and_then(|o| o.buffer_minutes), None);
    }

    #[test]
    fn the_buffer_is_bounded_to_a_week_of_hours() {
        assert!(validate_pre_buffer_minutes(0).is_ok());
        assert!(validate_pre_buffer_minutes(MAX_PRE_BUFFER_MINUTES).is_ok());
        assert!(validate_pre_buffer_minutes(-1).is_err());
        assert!(validate_pre_buffer_minutes(MAX_PRE_BUFFER_MINUTES + 1).is_err());
        let mut settings = utc_settings();
        assert_eq!(settings.set_pre_buffer_minutes(20_161).unwrap_err().minutes, 20_161);
        assert_eq!(settings.pre_buffer_minutes, DEFAULT_PRE_BUFFER_MINUTES);
    }

    // --- Racing sessions ------------------------------------------------

    fn sprint_weekend() -> Event {
        let mut event = game("f1", "racing", unix("2026-08-21T11:30:00Z"));
        event.sessions = vec![
            RacingSession {
                code: "fp1".to_string(),
                name: "Practice 1".to_string(),
                start_unix: unix("2026-08-21T11:30:00Z"),
                ..Default::default()
            },
            RacingSession {
                code: "sprint_qualifying".to_string(),
                name: "Sprint Qualifying".to_string(),
                start_unix: unix("2026-08-21T15:30:00Z"),
                ..Default::default()
            },
            RacingSession {
                code: "sprint".to_string(),
                name: "Sprint".to_string(),
                start_unix: unix("2026-08-22T11:00:00Z"),
                ..Default::default()
            },
            RacingSession {
                code: "qualifying".to_string(),
                name: "Qualifying".to_string(),
                start_unix: unix("2026-08-22T15:00:00Z"),
                ..Default::default()
            },
            RacingSession {
                code: "race".to_string(),
                name: "Race".to_string(),
                start_unix: unix("2026-08-23T15:00:00Z"),
                ..Default::default()
            },
        ];
        event
    }

    fn racing_settings(delete: DeleteTiming, post: i64) -> TimingSettings {
        let mut settings = utc_settings();
        settings.delete = delete;
        settings.post_buffer_minutes = post;
        settings.default_duration_hours = 3.0;
        settings.sport_durations.insert("racing".to_string(), 3.0);
        settings
    }

    #[test]
    fn each_session_ends_after_its_own_window() {
        let settings = racing_settings(DeleteTiming::AfterEvent, 30);
        let event = sprint_weekend();
        for (code, start, hours) in [
            ("fp1", "2026-08-21T11:30:00Z", 1.0),
            ("sprint_qualifying", "2026-08-21T15:30:00Z", 1.0),
            ("sprint", "2026-08-22T11:00:00Z", 1.0),
            ("qualifying", "2026-08-22T15:00:00Z", 1.0),
            ("race", "2026-08-23T15:00:00Z", 3.0),
        ] {
            let expected_end = unix(start) + (hours * 3600.0) as i64;
            assert_eq!(event_end_at(&event, None, Some(code), &settings), expected_end, "{code}");
            assert_eq!(
                delete_threshold_unix(&event, None, Some(code), &settings),
                Some(expected_end + 30 * 60),
                "{code}"
            );
        }
    }

    #[test]
    fn the_race_channel_is_unchanged_without_a_segment() {
        let settings = racing_settings(DeleteTiming::AfterEvent, 30);
        let event = sprint_weekend();
        assert_eq!(
            delete_threshold_unix(&event, None, None, &settings),
            delete_threshold_unix(&event, None, Some("race"), &settings)
        );
    }

    #[test]
    fn no_segment_keeps_the_last_session() {
        let settings = racing_settings(DeleteTiming::AfterEvent, 30);
        let event = sprint_weekend();
        let race_end = unix("2026-08-23T15:00:00Z") + 3 * 3600;
        assert_eq!(event_end_at(&event, None, None, &settings), race_end);
        assert_eq!(delete_threshold_unix(&event, None, None, &settings), Some(race_end + 1800));
    }

    #[test]
    fn an_unknown_segment_falls_back_to_the_last_session() {
        let settings = racing_settings(DeleteTiming::AfterEvent, 30);
        let event = sprint_weekend();
        for segment in ["fp3", "prelims", "main_card", ""] {
            assert_eq!(
                event_end_at(&event, None, Some(segment), &settings),
                event_end_at(&event, None, None, &settings),
                "{segment}"
            );
        }
    }

    #[test]
    fn the_custom_duration_describes_the_race_only() {
        let settings = racing_settings(DeleteTiming::AfterEvent, 30);
        let event = sprint_weekend();
        assert_eq!(event_end_at(&event, Some(11.0), Some("race"), &settings), unix("2026-08-23T15:00:00Z") + 11 * 3600);
        assert_eq!(event_end_at(&event, Some(11.0), Some("sprint"), &settings), unix("2026-08-22T11:00:00Z") + 3600);
    }

    #[test]
    fn same_day_delete_uses_the_session_day() {
        let settings = racing_settings(DeleteTiming::SameDay, 60);
        let event = sprint_weekend();
        assert_eq!(delete_threshold_unix(&event, None, Some("sprint"), &settings), Some(unix("2026-08-23T00:00:00Z")));
        assert_eq!(delete_threshold_unix(&event, None, Some("race"), &settings), Some(unix("2026-08-24T00:00:00Z")));
    }

    #[test]
    fn a_midnight_crossing_session_uses_its_buffer() {
        let mut settings = racing_settings(DeleteTiming::SameDay, 60);
        settings.timezone = "UTC".to_string();
        let mut event = sprint_weekend();
        event.sessions.push(RacingSession {
            code: "fp3".to_string(),
            name: "FP3".to_string(),
            start_unix: unix("2026-08-22T23:30:00Z"),
            ..Default::default()
        });
        assert_eq!(delete_threshold_unix(&event, None, Some("fp3"), &settings), Some(unix("2026-08-23T01:30:00Z")));
    }

    // --- Card segments --------------------------------------------------

    /// A card of three segments: early prelims, prelims and the main card.
    fn three_segment_card() -> Event {
        let mut card = game("ufc", "mma", unix("2026-11-29T01:00:00Z"));
        card.segment_times = BTreeMap::from([
            ("early_prelims".to_string(), unix("2026-11-29T01:00:00Z")),
            ("prelims".to_string(), unix("2026-11-29T03:00:00Z")),
            ("main_card".to_string(), unix("2026-11-29T05:00:00Z")),
        ]);
        card
    }

    #[test]
    fn a_card_segment_ends_at_the_next_segment_start() {
        let settings = utc_settings();
        let card = three_segment_card();
        assert_eq!(event_end_at(&card, None, Some("early_prelims"), &settings), unix("2026-11-29T03:00:00Z"));
        assert_eq!(event_end_at(&card, None, Some("prelims"), &settings), unix("2026-11-29T05:00:00Z"));
        assert_eq!(
            event_end_at(&card, None, Some("main_card"), &settings),
            unix("2026-11-29T05:00:00Z") + 5 * 3600,
            "the last segment ends a sport duration after its own start"
        );
        assert_eq!(
            event_end_at(&card, Some(2.0), Some("main_card"), &settings),
            unix("2026-11-29T05:00:00Z") + 2 * 3600,
            "a duration override describes the last segment"
        );
        assert_eq!(
            event_end_at(&card, Some(2.0), None, &settings),
            unix("2026-11-29T01:00:00Z") + 2 * 3600,
            "without a segment the card runs from its own start"
        );
    }

    #[test]
    fn a_card_segment_ends_at_the_next_segment_across_a_gap() {
        let settings = utc_settings();
        let mut card = game("ufc", "mma", unix("2026-11-29T01:00:00Z"));
        card.segment_times = BTreeMap::from([
            ("early_prelims".to_string(), unix("2026-11-29T01:00:00Z")),
            ("main_card".to_string(), unix("2026-11-29T05:00:00Z")),
        ]);
        assert_eq!(
            event_end_at(&card, None, Some("early_prelims"), &settings),
            unix("2026-11-29T05:00:00Z"),
            "a card without prelims hands the early prelims the main-card start"
        );
        assert_eq!(
            event_end_at(&card, Some(0.0), Some("main_card"), &settings),
            unix("2026-11-29T05:00:00Z"),
            "a zero duration never ends a segment before its own start"
        );
    }

    #[test]
    fn huge_duration_hours_have_no_positive_seconds() {
        assert_eq!(positive_duration_seconds(f64::MAX), None);
        assert_eq!(positive_duration_seconds(1e308), None);
    }

    #[test]
    fn a_sub_second_override_falls_back_to_the_test_day_length() {
        let settings = utc_settings();
        let mut event = game("cricket-test", "cricket", unix("2026-12-26T10:00:00Z"));
        event.sessions = (0..3)
            .map(|day| RacingSession {
                code: format!("day{}", day + 1),
                name: format!("Day {}", day + 1),
                start_unix: unix("2026-12-26T10:00:00Z") + day * 86_400,
                ..RacingSession::default()
            })
            .collect();
        let last_day_start = unix("2026-12-28T10:00:00Z");
        let expected = last_day_start + 7 * 3600;
        assert_eq!(event_end_at(&event, Some(0.0001), None, &settings), expected);
        assert_eq!(event_end_at(&event, Some(-1.0), None, &settings), expected);
        assert_eq!(event_end_at(&event, Some(f64::NAN), None, &settings), expected);
        assert_eq!(event_end_at(&event, Some(f64::INFINITY), None, &settings), expected);
        let card = three_segment_card();
        assert_eq!(
            event_end_at(&card, Some(0.0), Some("main_card"), &settings),
            unix("2026-11-29T05:00:00Z"),
            "a zero duration still ends a segment at its own start"
        );
    }

    #[test]
    fn a_repeated_session_code_spans_its_runnings() {
        let settings = racing_settings(DeleteTiming::AfterEvent, 30);
        let mut event = sprint_weekend();
        event.sessions = vec![
            RacingSession {
                code: "race".to_string(),
                name: "Race".to_string(),
                start_unix: unix("2026-08-22T03:00:00Z"),
                ..Default::default()
            },
            RacingSession {
                code: "race".to_string(),
                name: "Race".to_string(),
                start_unix: unix("2026-08-23T05:00:00Z"),
                ..Default::default()
            },
            RacingSession {
                code: "race".to_string(),
                name: "Race".to_string(),
                start_unix: unix("2026-08-23T15:00:00Z"),
                ..Default::default()
            },
        ];
        assert_eq!(event_end_at(&event, None, Some("race"), &settings), unix("2026-08-23T15:00:00Z") + 3 * 3600);
        // Between the first and last runnings the shared channel is still live.
        assert_eq!(categorize_event_timing(&event, None, Some("race"), &settings, unix("2026-08-23T09:00:00Z")), None);
    }

    #[test]
    fn a_finished_sprint_is_past_while_the_race_is_upcoming() {
        let mut settings = racing_settings(DeleteTiming::AfterEvent, 30);
        settings.include_final_events = true;
        let event = sprint_weekend();
        let saturday_evening = unix("2026-08-22T20:00:00Z");
        assert_eq!(
            categorize_event_timing(&event, None, Some("sprint"), &settings, saturday_evening),
            Some(ExcludedReason::EventPast)
        );
        assert_eq!(categorize_event_timing(&event, None, Some("race"), &settings, saturday_evening), None);
        assert_eq!(categorize_event_timing(&event, None, None, &settings, saturday_evening), None);
    }

    #[test]
    fn a_practice_channel_is_past_the_morning_after() {
        let mut settings = racing_settings(DeleteTiming::AfterEvent, 30);
        settings.include_final_events = true;
        let event = sprint_weekend();
        let saturday_morning = unix("2026-08-22T08:00:00Z");
        assert_eq!(
            categorize_event_timing(&event, None, Some("fp1"), &settings, saturday_morning),
            Some(ExcludedReason::EventPast)
        );
        assert_eq!(categorize_event_timing(&event, None, Some("sprint"), &settings, saturday_morning), None);
    }

    #[test]
    fn the_create_guard_refuses_a_finished_session_but_not_the_race() {
        let settings = racing_settings(DeleteTiming::AfterEvent, 30);
        let event = sprint_weekend();
        let saturday_evening = unix("2026-08-22T20:00:00Z");
        let sprint = should_create(&event, Some("sprint"), None, &settings, saturday_evening);
        assert!(!sprint.should_act);
        assert!(sprint.reason.starts_with("Past delete threshold"));
        let race = should_create(&event, Some("race"), None, &settings, saturday_evening);
        assert!(!race.reason.starts_with("Past delete threshold"));
    }

    #[test]
    fn race_duration_comes_from_the_name_then_the_league() {
        assert_eq!(parse_duration_from_name("24 Hours of Le Mans"), Some(24.0));
        assert_eq!(parse_duration_from_name("Mobil 1 Twelve Hours of Sebring"), Some(12.0));
        assert_eq!(parse_duration_from_name("Petit Le Mans"), Some(10.0));
        assert_eq!(parse_duration_from_name("Iowa Corn 350"), None);

        let mut settings = racing_settings(DeleteTiming::AfterEvent, 30);
        settings.sport_durations.insert("racing".to_string(), 2.5);
        let mut event = sprint_weekend();
        event.sport = "racing".to_string();
        event.league = "wec".to_string();
        event.sessions = vec![RacingSession {
            code: "race".to_string(),
            name: "Race".to_string(),
            start_unix: unix("2026-08-23T15:00:00Z"),
            ..Default::default()
        }];
        assert_eq!(event_end_at(&event, None, Some("race"), &settings), unix("2026-08-23T15:00:00Z") + 6 * 3600);
        event.league = "f1".to_string();
        event.name = "24 Hours of Le Mans".to_string();
        assert_eq!(event_end_at(&event, None, Some("race"), &settings), unix("2026-08-23T15:00:00Z") + 24 * 3600);
    }

    #[test]
    fn the_create_threshold_anchors_to_the_session_start() {
        let mut settings = utc_settings();
        settings.create = CreateTiming::BeforeEvent;
        settings.pre_buffer_minutes = 1440;
        let mut event = game("nascar-cup", "racing", unix("2026-08-21T22:00:00Z"));
        event.sessions = vec![
            RacingSession {
                code: "practice".to_string(),
                name: "Practice".to_string(),
                start_unix: unix("2026-08-21T22:00:00Z"),
                ..Default::default()
            },
            RacingSession {
                code: "race".to_string(),
                name: "Race".to_string(),
                start_unix: unix("2026-08-23T18:30:00Z"),
                ..Default::default()
            },
        ];
        let friday_evening = unix("2026-08-21T22:30:00Z");
        assert!(should_create(&event, Some("practice"), None, &settings, friday_evening).should_act);
        assert!(!should_create(&event, Some("race"), None, &settings, friday_evening).should_act);
        let saturday_evening = unix("2026-08-22T19:00:00Z");
        assert!(should_create(&event, Some("race"), None, &settings, saturday_evening).should_act);
    }

    #[test]
    fn same_day_anchors_to_the_session_day() {
        let settings = utc_settings();
        let mut event = game("nascar-cup", "racing", unix("2026-08-21T22:00:00Z"));
        event.sessions = vec![
            RacingSession {
                code: "practice".to_string(),
                name: "Practice".to_string(),
                start_unix: unix("2026-08-21T22:00:00Z"),
                ..Default::default()
            },
            RacingSession {
                code: "race".to_string(),
                name: "Race".to_string(),
                start_unix: unix("2026-08-23T18:30:00Z"),
                ..Default::default()
            },
        ];
        let friday_night = unix("2026-08-21T23:00:00Z");
        assert!(should_create(&event, Some("practice"), None, &settings, friday_night).should_act);
        assert!(!should_create(&event, Some("race"), None, &settings, friday_night).should_act);
        assert!(should_create(&event, Some("race"), None, &settings, unix("2026-08-23T00:01:00Z")).should_act);
    }

    #[test]
    fn no_segment_keeps_the_event_anchored_behavior() {
        let mut settings = utc_settings();
        settings.create = CreateTiming::BeforeEvent;
        settings.pre_buffer_minutes = 60;
        let event = game("nascar-cup", "racing", unix("2026-08-21T22:00:00Z"));
        assert!(should_create(&event, None, None, &settings, unix("2026-08-21T21:30:00Z")).should_act);
    }

    // --- Local days, midnight crossover, DST ----------------------------

    #[test]
    fn same_day_uses_the_local_day_in_a_non_utc_zone() {
        let settings = TimingSettings { timezone: "Europe/Berlin".to_string(), ..utc_settings() };
        // 2026-06-18T20:30Z is 22:30 CEST; 3.5h later is 02:00 CEST on the 19th.
        let event = game("nfl", "football", unix("2026-06-18T20:30:00Z"));
        assert_eq!(create_threshold_unix(&event, None, &settings), unix("2026-06-17T22:00:00Z"));
        // The post-midnight end makes this a midnight crossover, so the post
        // buffer decides instead of the next local midnight.
        let mut settings = settings;
        settings.post_buffer_minutes = 60;
        assert_eq!(delete_threshold_unix(&event, None, None, &settings), Some(unix("2026-06-19T01:00:00Z")));
    }

    #[test]
    fn a_non_crossing_event_deletes_at_the_next_local_midnight() {
        let settings = TimingSettings { timezone: "America/New_York".to_string(), ..utc_settings() };
        // 20:00 EDT start (00:00Z on the 19th), 3.5h later = 23:30 EDT, same day.
        let event = game("nfl", "football", unix("2026-09-19T00:00:00Z"));
        assert_eq!(
            delete_threshold_unix(&event, None, None, &settings),
            Some(unix("2026-09-19T04:00:00Z")),
            "the first instant after 23:59 EDT is midnight EDT"
        );
    }

    #[test]
    fn the_delete_day_accounts_for_the_dst_change() {
        // Berlin's spring-forward day is 23 hours long; the delete threshold
        // follows the local clock, not a fixed 24h offset.
        let settings = TimingSettings { timezone: "Europe/Berlin".to_string(), ..utc_settings() };
        let spring = game("nfl", "football", unix("2027-03-28T10:00:00Z")); // 12:00 CEST
        assert_eq!(delete_threshold_unix(&spring, None, None, &settings), Some(unix("2027-03-28T22:00:00Z")));
        // Autumn: the day is 25 hours long.
        let autumn = game("nfl", "football", unix("2026-10-25T11:00:00Z")); // 12:00 CET
        assert_eq!(delete_threshold_unix(&autumn, None, None, &settings), Some(unix("2026-10-25T23:00:00Z")));
    }

    #[test]
    fn an_unannounced_time_runs_to_the_next_local_midnight() {
        let settings = TimingSettings { timezone: "America/New_York".to_string(), ..utc_settings() };
        let mut event = game("nfl", "football", unix("2026-10-17T04:00:00Z"));
        event.time_tbd = true;
        assert_eq!(event_end_at(&event, None, None, &settings), unix("2026-10-18T04:00:00Z"));
        assert_eq!(delete_threshold_unix(&event, None, None, &settings), Some(unix("2026-10-18T05:00:00Z")));
    }

    // --- Categorisation and postponed events ----------------------------

    fn event_at(now_offset_hours: i64, status: StatusState) -> Event {
        let start = 1_800_000_000 + now_offset_hours * 3600;
        let mut event = game("mlb", "baseball", start);
        event.status.state = status;
        event
    }

    #[test]
    fn postponed_events_are_excluded_when_creating_them_is_off() {
        let mut settings = utc_settings();
        assert_eq!(
            categorize_event_timing(&event_at(1, StatusState::Postponed), None, None, &settings, 1_800_000_000),
            None
        );
        settings.create_postponed = false;
        assert_eq!(
            categorize_event_timing(&event_at(1, StatusState::Postponed), None, None, &settings, 1_800_000_000),
            Some(ExcludedReason::EventPostponed)
        );
    }

    #[test]
    fn the_postponed_reason_wins_over_the_window() {
        let mut settings = utc_settings();
        settings.create_postponed = false;
        let past = event_at(-3 * 24, StatusState::Postponed);
        assert_eq!(
            categorize_event_timing(&past, None, None, &settings, 1_800_000_000),
            Some(ExcludedReason::EventPostponed)
        );
    }

    #[test]
    fn final_events_are_excluded_unless_requested() {
        let mut settings = utc_settings();
        let event = event_at(-1, StatusState::Final);
        let now = 1_800_000_000;
        assert_eq!(categorize_event_timing(&event, None, None, &settings, now), Some(ExcludedReason::EventFinal));
        settings.include_final_events = true;
        assert_eq!(categorize_event_timing(&event, None, None, &settings, now), None);
    }

    #[test]
    fn a_stale_scheduled_event_finalizes_on_the_clock() {
        let settings = utc_settings();
        let mut event = game("mlb", "baseball", 1_800_000_000);
        event.time_tbd = false;
        let now = 1_800_000_000 + 10 * 3600 + FINAL_FALLBACK_SECONDS + 1;
        assert_eq!(categorize_event_timing(&event, None, None, &settings, now), Some(ExcludedReason::EventFinal));
    }

    #[test]
    fn final_and_before_window_are_ordered_as_before() {
        let settings = utc_settings();
        let event = event_at(30, StatusState::Final);
        assert_eq!(
            categorize_event_timing(&event, None, None, &settings, 1_800_000_000),
            Some(ExcludedReason::BeforeWindow)
        );
    }

    // --- Live window ----------------------------------------------------

    const LIVE_NOW: i64 = 1_800_100_000;

    #[test]
    fn a_live_channel_is_inside_its_window() {
        assert!(is_channel_event_live(Some(LIVE_NOW - 3600), Some(LIVE_NOW + 7200), LIVE_NOW));
        assert!(!is_channel_event_live(Some(LIVE_NOW + 3600), Some(LIVE_NOW + 4 * 3600), LIVE_NOW));
        assert!(!is_channel_event_live(Some(LIVE_NOW - 8 * 3600), Some(LIVE_NOW - 3600), LIVE_NOW));
    }

    #[test]
    fn the_live_window_boundaries_are_inclusive() {
        assert!(is_channel_event_live(Some(LIVE_NOW), Some(LIVE_NOW + 3 * 3600), LIVE_NOW));
        assert!(is_channel_event_live(Some(LIVE_NOW - 3 * 3600), Some(LIVE_NOW), LIVE_NOW));
    }

    #[test]
    fn unknown_timing_is_never_live() {
        assert!(!is_channel_event_live(None, Some(LIVE_NOW + 7200), LIVE_NOW));
    }

    #[test]
    fn a_missing_delete_instant_falls_back_to_six_hours() {
        assert!(is_channel_event_live(Some(LIVE_NOW - 2 * 3600), None, LIVE_NOW));
        assert!(!is_channel_event_live(Some(LIVE_NOW - 8 * 3600), None, LIVE_NOW));
    }

    #[test]
    fn an_event_in_progress_follows_the_provider_status_first() {
        let settings = utc_settings();
        let start = LIVE_NOW - 3600;
        assert!(event_in_progress(
            Some(start),
            Some(LIVE_NOW + 3600),
            Some(StatusState::Live),
            "baseball",
            &settings,
            LIVE_NOW
        ));
        assert!(!event_in_progress(
            Some(start),
            Some(LIVE_NOW + 3600),
            Some(StatusState::Final),
            "baseball",
            &settings,
            LIVE_NOW
        ));
        assert!(!event_in_progress(
            Some(start),
            Some(LIVE_NOW + 3600),
            Some(StatusState::Postponed),
            "baseball",
            &settings,
            LIVE_NOW
        ));
    }

    #[test]
    fn an_event_in_progress_without_a_status_uses_the_end_estimate() {
        let settings = utc_settings();
        let start = LIVE_NOW - 3600;
        assert!(event_in_progress(Some(start), Some(LIVE_NOW + 60), None, "baseball", &settings, LIVE_NOW));
        assert!(!event_in_progress(Some(start), Some(LIVE_NOW - 60), None, "baseball", &settings, LIVE_NOW));
        assert!(!event_in_progress(Some(LIVE_NOW + 60), None, None, "baseball", &settings, LIVE_NOW));
    }

    #[test]
    fn local_hour_minute_reads_the_configured_zone() {
        let instant = unix("2026-06-18T22:30:00Z");
        assert_eq!(local_hour_minute(&tz("Europe/Berlin"), instant), Some((0, 30)));
        assert_eq!(local_hour_minute(&tz("UTC"), instant), Some((22, 30)));
    }
}
