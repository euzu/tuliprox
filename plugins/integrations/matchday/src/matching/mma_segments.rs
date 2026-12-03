//! MMA card segments: early prelims, prelims and main card.
//!
//! A card is one event served as up to three channels. The segment a stream
//! belongs to comes from its own name (`Main Card`, `Prelims`, `Early
//! Prelims`, `Combined`) and, when it names no segment, from the clock in the
//! name against the card's bout-level start times. A segment the card does not
//! have is mapped to the nearest one it does.
//!
//! The clock is read in three tiers, most specific first: the zone the stream
//! names (`9PM ET`), the group's stream timezone, then the user's timezone.
//! A clock more than [`MAX_SEGMENT_TIME_DISTANCE_MINUTES`] from every segment
//! is not evidence and is ignored.
//!
//! Everything here is pure: bout times arrive inside the event and the clocks
//! are parameters.

use crate::{
    matching::{
        classifier::{detect_card_segment, is_combat_sports_excluded},
        constants,
        detection::DetectionKeywords,
    },
    model::Event,
};
use chrono::{NaiveDate, NaiveTime};
use chrono_tz::Tz;
use std::collections::BTreeMap;

/// Segment codes, earliest first.
pub const SEGMENT_ORDER: [&str; 3] = ["early_prelims", "prelims", "main_card"];

/// How far a stream's clock may sit from a segment start and still name it.
pub const MAX_SEGMENT_TIME_DISTANCE_MINUTES: i64 = 60;

/// The suffix a segment adds to a channel name: the main card is the default
/// channel and carries no suffix.
#[must_use]
pub fn segment_display_name(segment: &str) -> &'static str {
    match segment {
        "early_prelims" => "Early Prelims",
        "prelims" => "Prelims",
        _ => "",
    }
}

/// Whether the event is a card split into segments. Keyed on sport, so every
/// promotion gets the split and boxing (which carries no bout times) stays out.
#[must_use]
pub fn is_mma_event(event: &Event) -> bool { event.sport.trim().eq_ignore_ascii_case("mma") }

/// The segment a card actually has, given the one the stream named.
///
/// An event with no bout data keeps the detected segment. A detected segment
/// the card does not carry moves forward to the next one it does, then back,
/// then to the main card, then to whatever exists.
#[must_use]
pub fn canonicalize_segment(detected: &str, event: &Event) -> String {
    if event.segment_times.is_empty() || event.segment_times.contains_key(detected) {
        return detected.to_string();
    }
    let Some(position) = SEGMENT_ORDER.iter().position(|segment| *segment == detected) else {
        return if event.segment_times.contains_key("main_card") {
            "main_card".to_string()
        } else {
            event.segment_times.keys().next().cloned().unwrap_or_default()
        };
    };
    if let Some(found) = SEGMENT_ORDER[position..].iter().find(|segment| event.segment_times.contains_key(**segment)) {
        return (*found).to_string();
    }
    if let Some(found) =
        SEGMENT_ORDER[..position].iter().rev().find(|segment| event.segment_times.contains_key(**segment))
    {
        return (*found).to_string();
    }
    if event.segment_times.contains_key("main_card") {
        return "main_card".to_string();
    }
    event.segment_times.keys().next().cloned().unwrap_or_default()
}

fn timezone_from_abbreviation(abbreviation: &str) -> Option<String> {
    constants::timezone_name(&abbreviation.to_uppercase()).map(str::to_string)
}

fn am_pm_hour(hour: u32, am_pm: &str) -> u32 {
    match am_pm.to_ascii_uppercase().as_str() {
        "PM" if hour < 12 => hour + 12,
        "AM" if hour == 12 => 0,
        _ => hour,
    }
}

/// The clock and timezone a stream name states, if any.
///
/// Recognises `5:30 PM ET`, `5:30PM EST`, `10pm`, `10 pm EST` and a bare
/// 24-hour `22:30`. A bare `H:MM` only counts when it reads as a clock (an
/// hour of 10 or more, or before 6), so a card number never reads as a time.
#[must_use]
pub fn extract_time_and_tz_from_stream(stream_name: &str) -> (Option<NaiveTime>, Option<String>) {
    if stream_name.trim().is_empty() {
        return (None, None);
    }
    static WITH_MINUTES: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static NO_MINUTES: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static BARE: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();

    let with_minutes = WITH_MINUTES.get_or_init(|| {
        fancy_regex::RegexBuilder::new(r"\b(\d{1,2}):(\d{2})\s*(am|pm)\s*([A-Za-z]{1,5})?\b")
            .case_insensitive(true)
            .build()
            .ok()
    });
    if let Some(regex) = with_minutes {
        if let Ok(Some(found)) = regex.captures(stream_name) {
            let hour = found.get(1).and_then(|value| value.as_str().parse::<u32>().ok());
            let minute = found.get(2).and_then(|value| value.as_str().parse::<u32>().ok());
            let am_pm = found.get(3).map(|value| value.as_str().to_string());
            if let (Some(hour), Some(minute), Some(am_pm)) = (hour, minute, am_pm) {
                let zone = found.get(4).and_then(|value| timezone_from_abbreviation(value.as_str()));
                return (NaiveTime::from_hms_opt(am_pm_hour(hour, &am_pm), minute, 0), zone);
            }
        }
    }

    let no_minutes = NO_MINUTES.get_or_init(|| {
        fancy_regex::RegexBuilder::new(r"\b(\d{1,2})\s*(am|pm)\s*([A-Za-z]{1,5})?\b")
            .case_insensitive(true)
            .build()
            .ok()
    });
    if let Some(regex) = no_minutes {
        if let Ok(Some(found)) = regex.captures(stream_name) {
            let hour = found.get(1).and_then(|value| value.as_str().parse::<u32>().ok());
            let am_pm = found.get(2).map(|value| value.as_str().to_string());
            if let (Some(hour), Some(am_pm)) = (hour, am_pm) {
                let zone = found.get(3).and_then(|value| timezone_from_abbreviation(value.as_str()));
                return (NaiveTime::from_hms_opt(am_pm_hour(hour, &am_pm), 0, 0), zone);
            }
        }
    }

    let bare = BARE.get_or_init(|| fancy_regex::RegexBuilder::new(r"\b([01]?\d|2[0-3]):([0-5]\d)\b").build().ok());
    if let Some(regex) = bare {
        if let Ok(Some(found)) = regex.captures(stream_name) {
            let hour = found.get(1).and_then(|value| value.as_str().parse::<u32>().ok());
            let minute = found.get(2).and_then(|value| value.as_str().parse::<u32>().ok());
            if let (Some(hour), Some(minute)) = (hour, minute) {
                if !(6..10).contains(&hour) {
                    return (NaiveTime::from_hms_opt(hour, minute, 0), None);
                }
            }
        }
    }
    (None, None)
}

fn effective_timezone(extracted_tz: Option<&str>, group_tz: Option<&str>, user_tz: Tz) -> Tz {
    extracted_tz
        .and_then(|name| name.parse::<Tz>().ok())
        .or_else(|| group_tz.and_then(|name| name.parse::<Tz>().ok()))
        .unwrap_or(user_tz)
}

fn first_segment_unix(event: &Event) -> Option<i64> { event.segment_times.values().next().copied() }

fn reference_date(event: &Event) -> Option<NaiveDate> {
    first_segment_unix(event).and_then(|unix| crate::time::local_date(&Tz::UTC, unix))
}

/// The segment whose start is nearest the stream's clock, when the clock is
/// close enough to name it.
#[must_use]
pub fn determine_segment_from_time(
    stream_time: NaiveTime,
    event: &Event,
    extracted_tz: Option<&str>,
    group_tz: Option<&str>,
    user_tz: Tz,
) -> Option<String> {
    let date = reference_date(event)?;
    let tz = effective_timezone(extracted_tz, group_tz, user_tz);
    let stream_unix = crate::lifecycle::timing::local_instant_unix(&tz, date, stream_time)?;
    let mut best: Option<(&str, u64)> = None;
    for (code, unix) in &event.segment_times {
        let distance = stream_unix.abs_diff(*unix);
        if best.is_none_or(|(_, best_distance)| distance < best_distance) {
            best = Some((code.as_str(), distance));
        }
    }
    let (code, distance) = best?;
    if i64::try_from(distance / 60).unwrap_or(i64::MAX) > MAX_SEGMENT_TIME_DISTANCE_MINUTES {
        return None;
    }
    Some(code.to_string())
}

/// Reassigns a `prelims` stream to `early_prelims` when its clock is closer to
/// the earlier segment. Other segments are unambiguous and pass through.
#[must_use]
pub fn disambiguate_prelims_by_time(
    detected_segment: &str,
    stream_time: Option<NaiveTime>,
    event: &Event,
    extracted_tz: Option<&str>,
    group_tz: Option<&str>,
    user_tz: Tz,
) -> String {
    if detected_segment != "prelims" {
        return detected_segment.to_string();
    }
    let Some(stream_time) = stream_time else { return detected_segment.to_string() };
    let (Some(early_unix), Some(prelims_unix)) =
        (event.segment_times.get("early_prelims"), event.segment_times.get("prelims"))
    else {
        return detected_segment.to_string();
    };
    let Some(date) = crate::time::local_date(&Tz::UTC, *early_unix) else { return detected_segment.to_string() };
    let tz = effective_timezone(extracted_tz, group_tz, user_tz);
    let Some(stream_unix) = crate::lifecycle::timing::local_instant_unix(&tz, date, stream_time) else {
        return detected_segment.to_string();
    };
    if stream_unix.abs_diff(*early_unix) < stream_unix.abs_diff(*prelims_unix) {
        "early_prelims".to_string()
    } else {
        detected_segment.to_string()
    }
}

fn hours_to_seconds(hours: f64) -> i64 { (hours * 3600.0) as i64 }

fn mma_duration_hours(sport_durations: &BTreeMap<String, f64>) -> f64 {
    sport_durations.get("mma").copied().unwrap_or_else(|| crate::model::sport_duration_hours("mma"))
}

fn estimate_segment_times_fallback(event: &Event, segment: &str, mma_duration: f64) -> (i64, i64) {
    if let Some(main_card_start) = event.main_card_start {
        let prelims_start = main_card_start.saturating_sub(hours_to_seconds(1.5));
        if segment == "early_prelims" {
            return (event.start_unix, prelims_start);
        }
        if segment == "prelims" {
            return (event.start_unix.max(prelims_start), main_card_start);
        }
        return (main_card_start, main_card_start.saturating_add(hours_to_seconds(mma_duration / 2.0)));
    }
    let segment_duration = hours_to_seconds(mma_duration / 3.0);
    if segment == "early_prelims" {
        return (event.start_unix, event.start_unix.saturating_add(segment_duration));
    }
    if segment == "prelims" {
        let start = event.start_unix.saturating_add(segment_duration);
        return (start, start.saturating_add(segment_duration));
    }
    let start = event.start_unix.saturating_add(segment_duration.saturating_mul(2));
    (start, start.saturating_add(segment_duration))
}

/// The start and end of one segment of a card.
#[must_use]
pub fn get_segment_times(event: &Event, segment: &str, sport_durations: &BTreeMap<String, f64>) -> (i64, i64) {
    let mma_duration = mma_duration_hours(sport_durations);
    let Some(start) = event.segment_times.get(segment).copied() else {
        return estimate_segment_times_fallback(event, segment, mma_duration);
    };
    let present: Vec<&str> =
        SEGMENT_ORDER.iter().copied().filter(|code| event.segment_times.contains_key(*code)).collect();
    let position = present.iter().position(|code| *code == segment);
    let end = match position {
        Some(index) if index + 1 < present.len() => {
            event.segment_times.get(present[index + 1]).copied().unwrap_or(start)
        }
        Some(_) => start.saturating_add(hours_to_seconds(mma_duration / 2.0)),
        None => start.saturating_add(hours_to_seconds(mma_duration / 3.0)),
    };
    (start, end)
}

/// One matched stream entering card expansion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardMatch<'a> {
    pub stream_name: &'a str,
    pub stream_id: i64,
    pub event: &'a Event,
    /// The segment classification detected on the stream name.
    pub card_segment: Option<&'a str>,
}

/// One channel entry a card was expanded into.
#[derive(Debug, Clone, PartialEq)]
pub struct CardSegment<'a> {
    pub stream_name: &'a str,
    pub stream_id: i64,
    pub event: &'a Event,
    pub segment: String,
    pub segment_display: String,
    pub start_unix: i64,
    pub end_unix: i64,
}

/// Tuning for card expansion.
#[derive(Debug, Clone, Copy, Default)]
pub struct MmaSegmentOptions<'a> {
    /// Per-sport durations; only `mma` is read.
    pub sport_durations: Option<&'a BTreeMap<String, f64>>,
    /// The group's stream timezone, used to read a clock in a stream name.
    pub stream_timezone: Option<&'a str>,
    /// The user's timezone, the last fallback for reading a clock.
    pub user_tz: Option<Tz>,
    /// Exclusion keywords (weigh-ins, press conferences). Built-ins apply when
    /// absent.
    pub keywords: Option<&'a DetectionKeywords>,
}

struct PendingSegment<'a> {
    stream_name: &'a str,
    stream_id: i64,
    inferred: bool,
}

/// Expands matched card streams into one entry per segment channel.
///
/// Streams matched to a non-MMA event pass through as one entry carrying their
/// existing segment (if any). A stream naming no segment defaults to the main
/// card; when a card carries no bout times at all and every stream defaulted,
/// that segment covers the whole event instead of an estimate.
#[must_use]
pub fn expand_mma_segments<'a>(matches: &'a [CardMatch<'a>], options: &MmaSegmentOptions<'_>) -> Vec<CardSegment<'a>> {
    let builtin;
    let keywords = match options.keywords {
        Some(keywords) => keywords,
        None => {
            builtin = DetectionKeywords::builtin();
            builtin
        }
    };
    let empty_durations = BTreeMap::new();
    let durations = options.sport_durations.unwrap_or(&empty_durations);
    let mma_hours = mma_duration_hours(durations);
    let user_tz = options.user_tz.unwrap_or(Tz::UTC);

    let mut result = Vec::new();
    let mut order: Vec<&str> = Vec::new();
    let mut grouped: BTreeMap<&str, BTreeMap<String, Vec<PendingSegment<'_>>>> = BTreeMap::new();

    for card in matches {
        if !is_mma_event(card.event) {
            let segment = card.card_segment.unwrap_or_default().to_string();
            result.push(CardSegment {
                stream_name: card.stream_name,
                stream_id: card.stream_id,
                event: card.event,
                segment_display: segment_display_name(&segment).to_string(),
                segment,
                start_unix: card.event.start_unix,
                end_unix: card.event.end_unix(),
            });
            continue;
        }
        if is_combat_sports_excluded(card.stream_name, keywords) {
            continue;
        }

        let mut inferred = false;
        let mut segment = card
            .card_segment
            .map(str::to_string)
            .or_else(|| detect_card_segment(card.stream_name, keywords).map(|segment| segment.to_string()));
        if segment.as_deref() == Some("combined") {
            segment = Some("main_card".to_string());
            inferred = true;
        }
        if segment.is_none() {
            let (time, timezone) = extract_time_and_tz_from_stream(card.stream_name);
            if let Some(time) = time {
                segment = determine_segment_from_time(
                    time,
                    card.event,
                    timezone.as_deref(),
                    options.stream_timezone,
                    user_tz,
                );
            }
        }
        if segment.is_none() {
            segment = Some("main_card".to_string());
            inferred = true;
        }
        if segment.as_deref() == Some("prelims") {
            let (time, timezone) = extract_time_and_tz_from_stream(card.stream_name);
            if let Some(time) = time {
                segment = Some(disambiguate_prelims_by_time(
                    "prelims",
                    Some(time),
                    card.event,
                    timezone.as_deref(),
                    options.stream_timezone,
                    user_tz,
                ));
            }
        }
        let Some(segment) = segment else { continue };
        let segment = canonicalize_segment(&segment, card.event);
        let event_id = card.event.id.as_str();
        if !grouped.contains_key(event_id) {
            order.push(event_id);
        }
        grouped.entry(event_id).or_default().entry(segment).or_default().push(PendingSegment {
            stream_name: card.stream_name,
            stream_id: card.stream_id,
            inferred,
        });
    }

    for event_id in order {
        let Some(segments) = grouped.get(event_id) else { continue };
        let Some(event) = matches.iter().find(|card| card.event.id == event_id).map(|card| card.event) else {
            continue;
        };
        for segment in SEGMENT_ORDER {
            let Some(pending) = segments.get(segment) else { continue };
            if pending.is_empty() {
                continue;
            }
            let (start_unix, end_unix) = if event.segment_times.is_empty() && pending.iter().all(|entry| entry.inferred)
            {
                (event.start_unix, event.start_unix.saturating_add(hours_to_seconds(mma_hours)))
            } else {
                get_segment_times(event, segment, durations)
            };
            for entry in pending {
                result.push(CardSegment {
                    stream_name: entry.stream_name,
                    stream_id: entry.stream_id,
                    event,
                    segment: segment.to_string(),
                    segment_display: segment_display_name(segment).to_string(),
                    start_unix,
                    end_unix,
                });
            }
        }
        for (segment, pending) in segments {
            if SEGMENT_ORDER.contains(&segment.as_str()) {
                continue;
            }
            for entry in pending {
                result.push(CardSegment {
                    stream_name: entry.stream_name,
                    stream_id: entry.stream_id,
                    event,
                    segment: segment.clone(),
                    segment_display: segment_display_name(segment).to_string(),
                    start_unix: event.start_unix,
                    end_unix: event.end_unix(),
                });
            }
        }
    }
    result
}
