//! Racing session segments: practice, qualifying, sprint and race.
//!
//! A race weekend is one event served as one channel per session. Which
//! sessions a stream covers is decided from its own name and, when the name
//! says nothing, from the stream's clock:
//!
//! | Evidence | Sessions covered |
//! | --- | --- |
//! | a session word (`Free Practice 3`, `Qualifying`, `Race`, `Day 3`) | that session (or its class variants) |
//! | a guide programme slot | the sessions the slot airs |
//! | a driver/feed name with a clock inside a session | that one session |
//! | nothing | every non-practice session |
//!
//! Practice is left out of the blind fan-out: providers rarely carry a
//! dedicated practice feed, so a generic stream on a Practice channel is more
//! likely dead air than a real source.
//!
//! Everything here is pure; session start times live on the event.

use crate::{
    lifecycle::timing::{session_duration_hours_for, session_window_unix},
    matching::result::MatchMethod,
    model::Event,
};
use chrono::{NaiveDate, NaiveTime};
use chrono_tz::Tz;
use std::collections::BTreeMap;

/// How far a guide programme's instant may sit from a session's window and
/// still count as covering it.
pub const RACING_ANCHOR_TOLERANCE_SECONDS: i64 = 90 * 60;

/// Canonical session order, earliest to latest within a weekend.
pub const SESSION_ORDER: [&str; 7] = ["fp1", "fp2", "fp3", "sprint_qualifying", "sprint", "qualifying", "race"];

fn compile(pattern: &str) -> Option<fancy_regex::Regex> {
    fancy_regex::RegexBuilder::new(pattern).case_insensitive(true).build().ok()
}

fn matches(regex: &Option<fancy_regex::Regex>, text: &str) -> bool {
    regex.as_ref().is_some_and(|regex| regex.is_match(text).unwrap_or(false))
}

fn strip_metadata(stream_name: &str) -> String {
    static PATTERN: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    let Some(regex) = PATTERN.get_or_init(|| {
        compile(
            r"(?:\s*@\s*\d{1,2}\s+[A-Za-z]{3}.*$)|(?:\s*@\s*[A-Za-z]{3}\s+\d{1,2}.*$)|(?:\s*\(\d{4}-\d{2}-\d{2}[^)]*\))|(?:\s*\[[^\]]*\d{3,4}p[^\]]*\])|(?:\s*\((?:english|spanish|french|german|italian|uhd|4k|hd)\))",
        )
    }) else {
        return stream_name.to_string();
    };
    let mut text = stream_name.to_string();
    for _ in 0..8 {
        let next = regex.replace_all(&text, "").trim().to_string();
        if next == text {
            break;
        }
        text = next;
    }
    text
}

/// The stream name minus trailing timestamps, quality and language tags. Used
/// only for session detection; the name itself is never rewritten.
#[must_use]
pub fn strip_stream_metadata(stream_name: &str) -> String { strip_metadata(stream_name) }

fn isolate_session_label(stream_name: &str) -> String {
    let segment = stream_name.rsplit('|').next().unwrap_or(stream_name);
    segment.split(':').next().unwrap_or(segment).trim().to_string()
}

fn classify_session_label(label: &str) -> Option<String> {
    if label.is_empty() {
        return None;
    }
    let lowered = label.to_ascii_lowercase();
    match lowered.as_str() {
        "race" | "feature race" => return Some("race".to_string()),
        "sprint" | "sprint race" => return Some("sprint".to_string()),
        "sprint qualifying" => return Some("sprint_qualifying".to_string()),
        "warm up" | "warmup" => return Some("warmup".to_string()),
        _ => {}
    }
    static FREE_PRACTICE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static QUALIFYING: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static HYPERPOLE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static PROLOGUE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    if let Some(regex) = FREE_PRACTICE.get_or_init(|| compile(r"^(?:free\s*practice|practice|fp)\s*(\d*)$")) {
        if let Ok(Some(found)) = regex.captures(label) {
            return Some(match found.get(1).map(|value| value.as_str()).unwrap_or("") {
                "" => "practice".to_string(),
                number => format!("fp{number}"),
            });
        }
    }
    if matches(QUALIFYING.get_or_init(|| compile(r"^(?:hyperpole\s+)?qualifying(?:\s*[-–]\s*(.+))?$")), label) {
        return Some("qualifying".to_string());
    }
    if matches(HYPERPOLE.get_or_init(|| compile(r"^hyperpole\s*(\d*)\s*(?:[-–]\s*(.+))?$")), label) {
        return Some("hyperpole".to_string());
    }
    if matches(PROLOGUE.get_or_init(|| compile(r"prologue")), label) {
        return Some("prologue".to_string());
    }
    None
}

fn session_category_from_trailing_keyword(label: &str) -> Option<String> {
    static FREE_PRACTICE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static SPRINT_QUALIFYING: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static HYPERPOLE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static WARMUP: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static QUALIFYING: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static SPRINT_RACE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static RACE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static SPRINT: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();

    if let Some(regex) = FREE_PRACTICE.get_or_init(|| compile(r"\b(?:free\s*practice|practice|fp)\s*(\d?)\s*$")) {
        if let Ok(Some(found)) = regex.captures(label) {
            return Some(match found.get(1).map(|value| value.as_str()).unwrap_or("") {
                "" => "practice".to_string(),
                number => format!("fp{number}"),
            });
        }
    }
    let checks: [(&std::sync::OnceLock<Option<fancy_regex::Regex>>, &str, &str); 7] = [
        (&SPRINT_QUALIFYING, r"\bsprint\s*qualifying\s*$", "sprint_qualifying"),
        (&HYPERPOLE, r"\bhyperpole\s*$", "hyperpole"),
        (&WARMUP, r"\bwarm[\s-]?up\s*$", "warmup"),
        (&QUALIFYING, r"\bqualifying\s*$", "qualifying"),
        (&SPRINT_RACE, r"\bsprint\s*race\s*$", "sprint"),
        (&RACE, r"\brace\s*$", "race"),
        (&SPRINT, r"\bsprint\s*$", "sprint"),
    ];
    for (cell, pattern, category) in checks {
        if matches(cell.get_or_init(|| compile(pattern)), label) {
            return Some(category.to_string());
        }
    }
    None
}

fn session_category_anywhere(stream_name: &str) -> Option<String> {
    let text = strip_metadata(stream_name);
    static SPRINT_QUALI: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static FP: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static FP_BARE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static QUALI: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static SPRINT: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    if matches(SPRINT_QUALI.get_or_init(|| compile(r"\bsprint\s*(?:qualifying|shootout)\b")), &text) {
        return Some("sprint_qualifying".to_string());
    }
    if let Some(regex) = FP.get_or_init(|| compile(r"\b(?:free\s*practice|practice|fp)\s*#?\s*(\d)\b")) {
        if let Ok(Some(found)) = regex.captures(&text) {
            if let Some(number) = found.get(1) {
                return Some(format!("fp{}", number.as_str()));
            }
        }
    }
    if matches(FP_BARE.get_or_init(|| compile(r"\b(?:free\s*practice|practice)\b(?!\s*#?\s*\d)")), &text) {
        return Some("practice".to_string());
    }
    if matches(QUALI.get_or_init(|| compile(r"\bqualifying\b")), &text) {
        return Some("qualifying".to_string());
    }
    if matches(SPRINT.get_or_init(|| compile(r"\bsprint(?:\s*race)?\b")), &text) {
        return Some("sprint".to_string());
    }
    None
}

/// The session category a stream's own name encodes, if it clearly names one.
///
/// Returns a coarse category (`fp3`, `qualifying`, `race`, ...), not
/// necessarily an exact session code: a bare "Qualifying" covers every class
/// variant of that session through [`session_in_category`].
#[must_use]
pub fn session_category_from_stream_name(stream_name: &str) -> Option<String> {
    let label = isolate_session_label(&strip_metadata(stream_name));
    if label.is_empty() {
        return None;
    }
    if let Some(category) = classify_session_label(&label) {
        return Some(category);
    }
    if let Some(category) = session_category_from_trailing_keyword(&label) {
        return Some(category);
    }
    for segment in stream_name.split('|') {
        for field in segment.split(':').take(2) {
            if let Some(category) = classify_session_label(field.trim()) {
                return Some(category);
            }
        }
    }
    session_category_anywhere(stream_name)
}

/// Whether a session code belongs to a coarse category.
///
/// Numbered practice sessions match only themselves; every other category also
/// covers its class-suffixed variants, and a bare qualifying category covers
/// hyperpole.
#[must_use]
pub fn session_in_category(session_code: &str, category: &str) -> bool {
    if category.starts_with("fp") {
        return session_code == category;
    }
    if category == "qualifying" && (session_code == "hyperpole" || session_code.starts_with("hyperpole_")) {
        return true;
    }
    session_code == category || session_code.starts_with(&format!("{category}_"))
}

/// Whether a session code is a practice session.
#[must_use]
pub fn is_practice_session(session_code: &str) -> bool { session_code.starts_with("fp") || session_code == "practice" }

/// Whether the event's channels are one per session.
#[must_use]
pub fn has_session_channels(event: &Event) -> bool {
    !event.sessions.is_empty() && (event.sport == "racing" || event.sport == "cricket")
}

fn test_day_from_stream_name(stream_name: &str) -> Option<String> {
    static PATTERN: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    let Some(regex) = PATTERN.get_or_init(|| compile(r"\bday\s*(\d)\b")) else { return None };
    let text = strip_metadata(stream_name);
    let found = regex.captures(&text).ok().flatten()?;
    Some(format!("day{}", found.get(1)?.as_str()))
}

/// The UTC window of a racing session (or the event when the code is absent).
#[must_use]
pub fn get_session_times(event: &Event, session_code: &str, sport_durations: &BTreeMap<String, f64>) -> (i64, i64) {
    session_window_unix(event, session_code, sport_durations)
}

/// The session of `event` airing nearest `instant`.
///
/// Distance is zero inside a session's window, else the gap to the nearest
/// edge. An event with no sessions reads `(None, i64::MAX)`.
#[must_use]
pub fn nearest_session(
    event: &Event,
    instant_unix: i64,
    sport_durations: &BTreeMap<String, f64>,
) -> (Option<String>, i64) {
    let mut best: Option<(String, i64)> = None;
    for session in &event.sessions {
        let (start, end) = get_session_times(event, &session.code, sport_durations);
        let distance = if start <= instant_unix && instant_unix <= end {
            0
        } else if instant_unix < start {
            start.saturating_sub(instant_unix)
        } else {
            instant_unix.saturating_sub(end)
        };
        if best.as_ref().is_none_or(|(_, best_distance)| distance < *best_distance) {
            best = Some((session.code.clone(), distance));
        }
    }
    best.map_or((None, i64::MAX), |(code, distance)| (Some(code), distance))
}

/// One matched racing stream entering session expansion.
#[derive(Debug, Clone, PartialEq)]
pub struct RacingMatch<'a> {
    pub stream_name: &'a str,
    pub stream_id: i64,
    pub event: &'a Event,
    pub match_method: Option<MatchMethod>,
    /// A guide programme's broadcast start, unix seconds.
    pub epg_program_start: Option<i64>,
    /// A guide programme's broadcast end, unix seconds.
    pub epg_program_end: Option<i64>,
    /// The clock the stream name states, when it states one.
    pub stream_time: Option<NaiveTime>,
    /// The day the stream name states, when it states one.
    pub stream_date: Option<NaiveDate>,
    /// The zone the stream's clock is written in, when known.
    pub stream_tz: Option<Tz>,
}

impl<'a> RacingMatch<'a> {
    /// A stream matched by name, with no guide slot.
    #[must_use]
    pub fn named(stream_name: &'a str, stream_id: i64, event: &'a Event) -> Self {
        Self {
            stream_name,
            stream_id,
            event,
            match_method: None,
            epg_program_start: None,
            epg_program_end: None,
            stream_time: None,
            stream_date: None,
            stream_tz: None,
        }
    }
}

/// One channel entry a racing stream was expanded into.
#[derive(Debug, Clone, PartialEq)]
pub struct RacingSegment<'a> {
    pub stream_name: &'a str,
    pub stream_id: i64,
    pub event: &'a Event,
    /// The session code; empty for a stream matched to a non-session event.
    pub segment: String,
    pub segment_display: String,
    pub start_unix: i64,
    pub end_unix: i64,
}

/// Tuning for session expansion.
#[derive(Debug, Clone, Default)]
pub struct RacingSegmentOptions<'a> {
    /// Per-sport durations; only `racing` is read.
    pub sport_durations: Option<&'a BTreeMap<String, f64>>,
    /// The group's stream timezone, used to read a clock in a stream name.
    pub stream_timezone: Option<&'a str>,
    /// The user's timezone, the last fallback for reading a clock.
    pub user_tz: Option<Tz>,
}

fn stream_timezone(options: &RacingSegmentOptions<'_>, stream_tz: Option<Tz>) -> Tz {
    stream_tz
        .or_else(|| options.stream_timezone.and_then(|name| name.parse::<Tz>().ok()))
        .or(options.user_tz)
        .unwrap_or(Tz::UTC)
}

fn session_from_stream_time(
    matched: &RacingMatch<'_>,
    options: &RacingSegmentOptions<'_>,
    sport_durations: &BTreeMap<String, f64>,
) -> Option<String> {
    let stream_time = matched.stream_time?;
    let tz = stream_timezone(options, matched.stream_tz);
    let mut days: Vec<NaiveDate> = Vec::new();
    if let Some(date) = matched.stream_date {
        days.push(date);
    }
    if days.is_empty() {
        days = matched
            .event
            .sessions
            .iter()
            .filter_map(|session| crate::time::local_date(&tz, session.start_unix))
            .collect();
        days.sort_unstable();
        days.dedup();
    }
    let mut best: Option<(i64, String)> = None;
    for day in days {
        let Some(instant) = crate::lifecycle::timing::local_instant_unix(&tz, day, stream_time) else {
            continue;
        };
        let (code, distance) = nearest_session(matched.event, instant, sport_durations);
        if let Some(code) = code {
            if best.as_ref().is_none_or(|(best_distance, _)| distance < *best_distance) {
                best = Some((distance, code));
            }
        }
    }
    let (distance, code) = best?;
    (distance <= RACING_ANCHOR_TOLERANCE_SECONDS).then_some(code)
}

/// Expands matched racing streams into one entry per session channel.
///
/// A stream matched to a non-session event passes through as one entry with an
/// empty segment.
#[must_use]
pub fn expand_racing_segments<'a>(
    matches: &'a [RacingMatch<'a>],
    options: &RacingSegmentOptions<'_>,
) -> Vec<RacingSegment<'a>> {
    let empty = BTreeMap::new();
    let sport_durations = options.sport_durations.unwrap_or(&empty);
    let mut result = Vec::new();

    for matched in matches {
        let event = matched.event;
        if !has_session_channels(event) {
            result.push(RacingSegment {
                stream_name: matched.stream_name,
                stream_id: matched.stream_id,
                event,
                segment: String::new(),
                segment_display: String::new(),
                start_unix: event.start_unix,
                end_unix: event.end_unix(),
            });
            continue;
        }

        let mut sessions: Vec<_> = event.sessions.iter().collect();
        sessions.sort_by_key(|session| session.start_unix);

        let is_cricket = event.sport == "cricket";
        let day = if is_cricket { test_day_from_stream_name(matched.stream_name) } else { None };
        let category = if is_cricket { None } else { session_category_from_stream_name(matched.stream_name) };

        let scoped: Option<Vec<_>> = if let Some(day) = day {
            let scoped: Vec<_> = sessions.iter().copied().filter(|session| session.code == day).collect();
            if scoped.is_empty() {
                continue;
            }
            Some(scoped)
        } else if let Some(category) = category {
            let scoped: Vec<_> =
                sessions.iter().copied().filter(|session| session_in_category(&session.code, &category)).collect();
            if scoped.is_empty() {
                continue;
            }
            Some(scoped)
        } else if matched.match_method == Some(MatchMethod::Epg) && matched.epg_program_start.is_some() {
            let program_start = matched.epg_program_start.unwrap_or(event.start_unix);
            let program_end = matched.epg_program_end.unwrap_or(program_start);
            let mut overlapping: Vec<_> = sessions
                .iter()
                .copied()
                .filter(|session| {
                    let (start, end) = get_session_times(event, &session.code, sport_durations);
                    start <= program_end && program_start <= end
                })
                .collect();
            if overlapping.is_empty() {
                let (code, distance) = nearest_session(event, program_start, sport_durations);
                if distance <= RACING_ANCHOR_TOLERANCE_SECONDS {
                    if let Some(code) = code {
                        overlapping = sessions.iter().copied().filter(|session| session.code == code).collect();
                    }
                }
            }
            if overlapping.is_empty() {
                continue;
            }
            Some(overlapping)
        } else {
            session_from_stream_time(matched, options, sport_durations)
                .map(|code| sessions.iter().copied().filter(|session| session.code == code).collect())
        };

        let sessions = scoped.unwrap_or_else(|| {
            sessions.iter().copied().filter(|session| !is_practice_session(&session.code)).collect()
        });

        for session in sessions {
            let (start_unix, end_unix) = get_session_times(event, &session.code, sport_durations);
            result.push(RacingSegment {
                stream_name: matched.stream_name,
                stream_id: matched.stream_id,
                event,
                segment: session.code.clone(),
                segment_display: session.name.clone(),
                start_unix,
                end_unix,
            });
        }
    }
    result
}

/// The fixed duration (hours) of a session code, resolved like a channel window.
#[must_use]
pub fn session_duration_hours(
    session_code: &str,
    sport_durations: &BTreeMap<String, f64>,
    league: &str,
    event_name: &str,
) -> f64 {
    session_duration_hours_for(session_code, sport_durations, league, event_name)
}
