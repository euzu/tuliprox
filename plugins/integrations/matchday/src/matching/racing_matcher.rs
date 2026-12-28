//! Racing event matching: which race weekend a stream names.
//!
//! A race weekend spans several days, so a stream matches any event whose
//! session window covers the target day — not only the event's nominal start
//! date. Within that window the stream is resolved by name:
//!
//! | Strategy | Evidence | Method |
//! | --- | --- | --- |
//! | one covering event | the weekend is the league's only race that day, and the stream names a series or a session, or its clock lands in a session | [`MatchMethod::Direct`] |
//! | many covering events | the best event name, short name or circuit name score | [`MatchMethod::Fuzzy`] |
//! | many covering events | exactly one event's venue country is named | [`MatchMethod::Fuzzy`] |
//!
//! Three gates keep archival and unrelated text off a live weekend: a text
//! that names a season year must match a candidate's year, a guide programme's
//! instant must sit near a real session, and a NASCAR league the stream does
//! not name is not evidence by the bare word "NASCAR".
//!
//! Everything here is pure: the candidate events, the target day and the guide
//! instant arrive as parameters.

use crate::{
    matching::{
        classifier::{detect_nascar_series, detect_racing_series_leagues},
        fuzz::token_set_ratio,
        normalizer::{normalize_text, NormalizedStream},
        racing_segments::{session_category_from_stream_name, RACING_ANCHOR_TOLERANCE_SECONDS},
        result::{FailedReason, MatchMethod, MatchOutcome},
    },
    model::Event,
};
use chrono::{Datelike, NaiveDate, NaiveTime};
use chrono_tz::Tz;
use std::collections::BTreeMap;

/// Minimum score for a racing event name match.
pub const RACING_MATCH_THRESHOLD: f64 = 70.0;

/// Minimum score needed even when a single event covers the day: a stream with
/// no real connection to racing must not win by elimination.
pub const SINGLE_EVENT_SANITY_THRESHOLD: f64 = 50.0;

/// The NASCAR series leagues the umbrella word "NASCAR" covers.
pub const NASCAR_SERIES_WORDS: [&str; 3] = ["nascar-cup", "nascar-xfinity", "nascar-truck"];

/// Tuning for racing matching.
#[derive(Debug, Clone, PartialEq)]
pub struct RacingSettings {
    pub match_threshold: f64,
    pub single_event_sanity_threshold: f64,
    pub anchor_tolerance_seconds: i64,
}

impl Default for RacingSettings {
    fn default() -> Self {
        Self {
            match_threshold: RACING_MATCH_THRESHOLD,
            single_event_sanity_threshold: SINGLE_EVENT_SANITY_THRESHOLD,
            anchor_tolerance_seconds: RACING_ANCHOR_TOLERANCE_SECONDS,
        }
    }
}

/// Everything one racing match needs besides the candidates.
#[derive(Debug, Clone, Copy)]
pub struct RacingQuery<'a> {
    /// The raw stream name, used for name scoring and year evidence.
    pub stream_name: &'a str,
    /// The stream's normalized components: written date, clock and zone.
    pub normalized: &'a NormalizedStream,
    /// The day to match against.
    pub target_date: NaiveDate,
    /// The user's timezone: the calendar sessions are compared on.
    pub user_tz: Tz,
    /// The zone the stream's written date and clock are in, when known.
    pub stream_tz: Option<Tz>,
    /// A guide programme's broadcast instant, when matching against one.
    pub anchor_unix: Option<i64>,
    pub sport_durations: &'a BTreeMap<String, f64>,
}

/// Every plausible season year (`1950..=2049`) named in `text`.
///
/// Deliberately not a bare four-digit run: resolutions, bitrates and channel
/// numbers must not read as years.
#[must_use]
pub fn years_in_text(text: &str) -> Vec<i32> {
    static PATTERN: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    let Some(regex) = PATTERN.get_or_init(|| {
        fancy_regex::RegexBuilder::new(r"\b(19[5-9]\d|20[0-4]\d)\b").case_insensitive(false).build().ok()
    }) else {
        return Vec::new();
    };
    let mut years: Vec<i32> = Vec::new();
    for found in regex.find_iter(text).flatten() {
        if let Ok(year) = found.as_str().parse::<i32>() {
            if !years.contains(&year) {
                years.push(year);
            }
        }
    }
    years
}

/// Appends each adjacent token pair fused into one token.
///
/// Guides and providers disagree on compound spelling ("Faith Fest 250" vs
/// "FaithFest 250"); the fused bigrams let either spelling grow the other's
/// compound form without loosening the threshold.
#[must_use]
pub fn augment_compounds(normalized: &str) -> String {
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    let mut augmented: Vec<String> = tokens.iter().map(|token| (*token).to_string()).collect();
    for pair in tokens.windows(2) {
        if let [left, right] = pair {
            augmented.push(format!("{left}{right}"));
        }
    }
    augmented.join(" ")
}

/// The best score of a normalized stream against an event's own names.
#[must_use]
pub fn event_name_score(stream_normalized: &str, stream_augmented: &str, event: &Event) -> f64 {
    let mut best = 0.0_f64;
    let candidates = [event.name.as_str(), event.short_name.as_str(), event.circuit_name.as_deref().unwrap_or("")];
    for candidate in candidates {
        if candidate.is_empty() {
            continue;
        }
        let candidate_normalized = normalize_text(candidate);
        best = best.max(token_set_ratio(stream_normalized, &candidate_normalized));
        best = best.max(token_set_ratio(stream_augmented, &augment_compounds(&candidate_normalized)));
    }
    best
}

/// Whether a weak name score may bind to the one event covering the day.
///
/// The generic "grand prix" evidence that classifies a stream as racing is not
/// enough: below the normal name floor the stream must name a series or a
/// session.
#[must_use]
pub fn single_event_evidence(stream_name: &str) -> bool {
    if stream_name.trim().is_empty() {
        return false;
    }
    detect_racing_series_leagues(stream_name).is_some() || session_category_from_stream_name(stream_name).is_some()
}

fn nascar_series_unnamed(league: &str, stream_name: &str) -> bool {
    NASCAR_SERIES_WORDS.contains(&league) && !detect_nascar_series(stream_name).iter().any(|named| named == league)
}

fn event_date_in(tz: &Tz, unix: i64) -> Option<NaiveDate> { crate::time::local_date(tz, unix) }

/// Whether a race weekend's session window covers `target_date`.
#[must_use]
pub fn covers_date(event: &Event, target_date: NaiveDate, user_tz: Tz) -> bool {
    if event.sessions.is_empty() {
        return event_date_in(&user_tz, event.start_unix) == Some(target_date);
    }
    if event_date_in(&user_tz, event.start_unix) == Some(target_date) {
        return true;
    }
    event.sessions.iter().any(|session| event_date_in(&user_tz, session.start_unix) == Some(target_date))
}

/// Whether some session of `event` is airing near `anchor_unix`.
#[must_use]
pub fn covers_instant(
    event: &Event,
    anchor_unix: i64,
    sport_durations: &BTreeMap<String, f64>,
    settings: &RacingSettings,
) -> bool {
    let tolerance = settings.anchor_tolerance_seconds;
    if event.sessions.is_empty() {
        return event.start_unix.abs_diff(anchor_unix) <= u64::try_from(tolerance).unwrap_or(0);
    }
    event.sessions.iter().any(|session| {
        let (start, end) = crate::matching::racing_segments::get_session_times(event, &session.code, sport_durations);
        start.saturating_sub(tolerance) <= anchor_unix && anchor_unix <= end.saturating_add(tolerance)
    })
}

/// The day a stream writes, read on the user's calendar.
///
/// A written date needs a written clock and a known zone to be shifted; a bare
/// date is a whole day in the stream's zone and stands as written.
#[must_use]
pub fn gate_date(normalized: &NormalizedStream, stream_tz: Option<Tz>, user_tz: Tz) -> Option<NaiveDate> {
    let written = normalized.extracted_date?;
    let Some(time) = normalized.extracted_time else { return Some(written) };
    let Some(stream_tz) = stream_tz else { return Some(written) };
    instant_in_user_tz(&stream_tz, user_tz, written, time).or(Some(written))
}

fn instant_in_user_tz(stream_tz: &Tz, user_tz: Tz, date: NaiveDate, time: NaiveTime) -> Option<NaiveDate> {
    let unix = crate::lifecycle::timing::local_instant_unix(stream_tz, date, time)?;
    crate::time::local_date(&user_tz, unix)
}

fn stream_instant_covered(query: &RacingQuery<'_>, event: &Event, settings: &RacingSettings) -> bool {
    let Some(time) = query.normalized.extracted_time else { return false };
    if event.sessions.is_empty() {
        return false;
    }
    let tz = query.stream_tz.unwrap_or(query.user_tz);
    let day = query.normalized.extracted_date.unwrap_or(query.target_date);
    let Some(instant) = crate::lifecycle::timing::local_instant_unix(&tz, day, time) else { return false };
    covers_instant(event, instant, query.sport_durations, settings)
}

/// Matches a stream against a set of racing events already known to cover the
/// day.
#[must_use]
pub fn match_to_event(
    query: &RacingQuery<'_>,
    events: &[&Event],
    league: &str,
    settings: &RacingSettings,
) -> MatchOutcome {
    let stream_normalized = normalize_text(query.stream_name);
    let stream_augmented = augment_compounds(&stream_normalized);
    let mut best_score = 0.0_f64;
    let mut best_event: Option<&Event> = None;
    let mut country_scores: BTreeMap<&str, f64> = BTreeMap::new();

    for event in events {
        let score = event_name_score(&stream_normalized, &stream_augmented, event);
        if score > best_score {
            best_score = score;
            best_event = Some(event);
        }
        if let Some(country) = event.venue.as_ref().and_then(|venue| venue.country.as_deref()) {
            country_scores.insert(event.id.as_str(), token_set_ratio(&stream_normalized, &normalize_text(country)));
        }
    }

    if events.len() == 1 && best_score < settings.single_event_sanity_threshold {
        best_score = best_score.max(country_scores.get(events[0].id.as_str()).copied().unwrap_or(0.0));
    }
    let timed_evidence = events.len() == 1
        && best_score < settings.single_event_sanity_threshold
        && !nascar_series_unnamed(league, query.stream_name)
        && single_event_evidence(query.stream_name)
        && stream_instant_covered(query, events[0], settings);
    if events.len() == 1
        && (timed_evidence
            || (best_score >= settings.single_event_sanity_threshold && single_event_evidence(query.stream_name)))
    {
        let mut outcome = MatchOutcome::matched(MatchMethod::Direct, events[0].clone()).with_detected_league(league);
        outcome.time_only = timed_evidence;
        return outcome;
    }

    if let Some(event) = best_event {
        if best_score >= settings.match_threshold {
            return MatchOutcome::matched(MatchMethod::Fuzzy, event.clone())
                .with_detected_league(league)
                .with_confidence(best_score / 100.0);
        }
    }

    let country_hits: Vec<(&str, f64)> = country_scores
        .iter()
        .filter(|(_, score)| **score >= settings.match_threshold)
        .map(|(id, score)| (*id, *score))
        .collect();
    if let [(id, score)] = country_hits.as_slice() {
        if let Some(event) = events.iter().find(|event| event.id == *id) {
            return MatchOutcome::matched(MatchMethod::Fuzzy, (*event).clone())
                .with_detected_league(league)
                .with_confidence(score / 100.0);
        }
    }

    MatchOutcome::failed(FailedReason::NoRacingMatch).with_detail(&format!("Could not match to any {league} event"))
}

/// Everything one racing match needs besides the candidates.
#[derive(Debug, Clone, Copy)]
pub struct RacingMatchOptions<'a> {
    /// The user's timezone: the calendar sessions are compared on.
    pub user_tz: Tz,
    /// The zone the stream's written date and clock are in, when known.
    pub stream_tz: Option<Tz>,
    /// A guide programme's broadcast instant, when matching against one.
    pub anchor_unix: Option<i64>,
    pub sport_durations: &'a BTreeMap<String, f64>,
    pub settings: &'a RacingSettings,
}

/// Matches one racing stream against a league's events.
#[must_use]
pub fn match_racing(
    classified: &crate::matching::classifier::ClassifiedStream,
    league: &str,
    target_date: NaiveDate,
    events: &[&Event],
    options: &RacingMatchOptions<'_>,
) -> MatchOutcome {
    let normalized = &classified.normalized;
    let stream_name = &normalized.original;
    let stream_tz = super::stream_timezone(normalized.extracted_tz.as_deref(), options.stream_tz);
    let user_tz = options.user_tz;
    let anchor_unix = options.anchor_unix;
    let sport_durations = options.sport_durations;
    let settings = options.settings;
    let match_date = gate_date(normalized, stream_tz, user_tz)
        .or_else(|| anchor_unix.and_then(|unix| crate::time::local_date(&user_tz, unix)))
        .unwrap_or(target_date);

    if events.is_empty() {
        return MatchOutcome::failed(FailedReason::NoRacingMatch)
            .with_stream_name(stream_name)
            .with_detail(&format!("No {league} events for {match_date}"));
    }

    let mut window_events: Vec<&Event> =
        events.iter().copied().filter(|event| covers_date(event, match_date, user_tz)).collect();
    if window_events.is_empty() {
        return MatchOutcome::failed(FailedReason::NoRacingMatch)
            .with_stream_name(stream_name)
            .with_detail(&format!("No {league} events covering {match_date}"));
    }

    let years = years_in_text(stream_name);
    if !years.is_empty() {
        window_events.retain(|event| {
            crate::time::local_date(&Tz::UTC, event.start_unix).is_some_and(|date| years.contains(&date.year()))
        });
        if window_events.is_empty() {
            let mut list = years.clone();
            list.sort_unstable();
            return MatchOutcome::failed(FailedReason::NoRacingMatch).with_stream_name(stream_name).with_detail(
                &format!("Text names year(s) {list:?} matching no {league} event covering {match_date} (archival?)"),
            );
        }
    }

    if let Some(anchor_unix) = anchor_unix {
        window_events.retain(|event| covers_instant(event, anchor_unix, sport_durations, settings));
        if window_events.is_empty() {
            return MatchOutcome::failed(FailedReason::NoRacingMatch)
                .with_stream_name(stream_name)
                .with_detail(&format!("No {league} session airing near {anchor_unix}"));
        }
    }

    let query = RacingQuery {
        stream_name,
        normalized,
        target_date: match_date,
        user_tz,
        stream_tz,
        anchor_unix,
        sport_durations,
    };
    match_to_event(&query, &window_events, league, settings).with_stream_name(stream_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matching::{
        classifier::{ClassifiedStream, StreamCategory},
        normalizer::NormalizedStream,
    };

    fn racing_stream(date: NaiveDate, hour: u32, tz: &str) -> ClassifiedStream {
        ClassifiedStream {
            category: StreamCategory::RacingEvent,
            normalized: NormalizedStream {
                original: "NASCAR Cup Series 2026".to_string(),
                normalized: "nascar cup series".to_string(),
                extracted_date: Some(date),
                extracted_date_trusted: true,
                extracted_time: NaiveTime::from_hms_opt(hour, 0, 0),
                extracted_tz: Some(tz.to_string()),
                provider_prefix: None,
            },
            team1: None,
            team2: None,
            separator_found: None,
            event_hint: None,
            card_segment: None,
            league_hint: None,
            sport_hint: None,
            custom_regex_used: false,
            feed_hint: None,
            feed_team_hint: None,
            feed_text: String::new(),
            matchup_split: None,
        }
    }

    #[test]
    fn the_streams_own_zone_wins_over_the_configured_source_zone() {
        let date = NaiveDate::from_ymd_opt(2026, 3, 15).expect("a valid test date");
        // 22:00 New York on the 15th is 02:00Z on the 16th; 22:00 Tokyo is 13:00Z on the 15th.
        let classified = racing_stream(date, 22, "America/New_York");
        let durations = BTreeMap::new();
        let options = RacingMatchOptions {
            user_tz: Tz::UTC,
            stream_tz: Some("Asia/Tokyo".parse().expect("a valid zone")),
            anchor_unix: None,
            sport_durations: &durations,
            settings: &RacingSettings::default(),
        };
        let outcome = match_racing(&classified, "nascar-cup", date, &[], &options);
        assert_eq!(outcome.failed_reason, Some(FailedReason::NoRacingMatch));
        assert_eq!(
            outcome.detail.as_deref(),
            Some("No nascar-cup events for 2026-03-16"),
            "the name's zone, not the configured one, sets the day"
        );
    }
}
