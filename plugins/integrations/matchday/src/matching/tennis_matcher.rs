//! Tennis matching: which per-match event a stream names.
//!
//! Two shapes are matched:
//!
//! * a **player pair** (`Wimbledon: Zheng vs Norrie`) resolves to one match.
//!   Streams name players by surname, sometimes with tournament or court
//!   prefixes, so a side matches when the player's surname tokens are a subset
//!   of the parsed side's tokens, or by full-name similarity.
//! * a **court or round day feed** (`Wimbledon Day #6 No 1 Court`) covers a
//!   whole slate and fans out to every match on that court, in that round, for
//!   the day.
//!
//! Both sides must clear the threshold on the same event, so a one-sided
//! surname hit never matches. Three veto-only guards narrow the pool: the
//! tournament the stream names, the draw it declares, and whether a side is
//! written as a singles player or a doubles pair.
//!
//! Everything here is pure: the day's matches arrive as parameters and the
//! programme window is passed in unix seconds.

use crate::{
    matching::{
        classifier::ClassifiedStream,
        fuzz::token_set_ratio,
        normalizer::normalize_text,
        result::{FailedReason, MatchMethod, MatchOutcome},
    },
    model::{Event, Team},
};
use chrono::NaiveDate;
use chrono_tz::Tz;
use std::collections::{BTreeMap, BTreeSet};

/// Minimum per-side score for a tennis player-name match.
pub const TENNIS_MATCH_THRESHOLD: f64 = 75.0;

/// How far back the widened-date fallback looks.
pub const FALLBACK_LOOKBACK_DAYS: i64 = 4;

/// Tuning for tennis matching.
#[derive(Debug, Clone, PartialEq)]
pub struct TennisSettings {
    pub match_threshold: f64,
    /// Only match grand-slam tournaments; smaller tournaments never enter the pool.
    pub majors_only: bool,
    pub fallback_lookback_days: i64,
    /// Default length of one match, for a day feed's per-match window.
    pub match_duration_hours: f64,
}

impl Default for TennisSettings {
    fn default() -> Self {
        Self {
            match_threshold: TENNIS_MATCH_THRESHOLD,
            majors_only: false,
            fallback_lookback_days: FALLBACK_LOOKBACK_DAYS,
            match_duration_hours: 3.0,
        }
    }
}

/// Everything one pair match needs besides the day's events.
#[derive(Debug, Clone, Copy)]
pub struct TennisContext<'a> {
    pub stream_name: &'a str,
    pub target_date: NaiveDate,
    pub user_tz: Tz,
    pub classified: &'a ClassifiedStream,
}

/// Tokens too generic to identify a tournament on their own.
const GENERIC_TOURNAMENT_TOKENS: [&str; 20] = [
    "atp",
    "wta",
    "tour",
    "tennis",
    "open",
    "cup",
    "championship",
    "championships",
    "masters",
    "classic",
    "international",
    "invitational",
    "presented",
    "by",
    "the",
    "for",
    "of",
    "and",
    "at",
    "in",
];

const VENUE_COURT_WORDS: [&str; 8] = ["court", "courts", "centre", "center", "stadium", "arena", "show", "grandstand"];

/// The tournament identity the guard compares: the stable id, else the name.
#[must_use]
pub fn tournament_key(event: &Event) -> String {
    event
        .tournament_id
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| event.tournament_name.clone().filter(|value| !value.is_empty()))
        .unwrap_or_default()
}

/// The normalized city of an event's venue: the text before the first comma.
///
/// A venue without a comma is a bare stadium name, not a city.
#[must_use]
pub fn venue_city(event: &Event) -> String {
    let Some(venue) = event.venue.as_ref() else { return String::new() };
    let Some((city, _)) = venue.name.split_once(',') else { return String::new() };
    normalize_text(city)
}

/// Tournament keys the stream text names, drawn from the candidate pool.
///
/// A tournament is named when one of its distinctive name tokens (generic
/// words excluded, at least three characters) appears in the stream text, or
/// when its whole normalized name appears as a phrase. With
/// `include_venue_city`, a venue city also names the tournament as a whole
/// phrase.
#[must_use]
pub fn named_tournaments(text: &str, pool: &[&Event], include_venue_city: bool) -> BTreeSet<String> {
    let text_tokens: BTreeSet<&str> = text.split_whitespace().collect();
    let padded_text = format!(" {text} ");
    let mut named = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for event in pool {
        let key = tournament_key(event);
        let tournament_name = event.tournament_name.clone().unwrap_or_default();
        if key.is_empty() || tournament_name.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        let normalized = normalize_text(&tournament_name);
        let distinctive: BTreeSet<&str> = normalized
            .split_whitespace()
            .filter(|token| !GENERIC_TOURNAMENT_TOKENS.contains(token) && token.chars().count() >= 3)
            .collect();
        let city = if include_venue_city { venue_city(event) } else { String::new() };
        let city_ok = city.split_whitespace().any(|token| {
            !GENERIC_TOURNAMENT_TOKENS.contains(&token)
                && !VENUE_COURT_WORDS.contains(&token)
                && token.chars().count() >= 3
        });
        let token_hit = distinctive.iter().any(|token| text_tokens.contains(token));
        let name_hit = !normalized.is_empty() && padded_text.contains(&format!(" {normalized} "));
        let city_hit = city_ok && !city.is_empty() && padded_text.contains(&format!(" {city} "));
        if token_hit || name_hit || city_hit {
            named.insert(key);
        }
    }
    named
}

/// Splits the pool into (kept, vetoed) by the tournaments the stream names.
///
/// Veto-only: a stream that names no pooled tournament keeps the whole pool.
#[must_use]
pub fn tournament_guard<'a>(
    text: &str,
    pool: &[&'a Event],
    include_venue_city: bool,
) -> (Vec<&'a Event>, Vec<&'a Event>) {
    let named = named_tournaments(text, pool, include_venue_city);
    if named.is_empty() {
        return (pool.to_vec(), Vec::new());
    }
    let mut kept = Vec::new();
    let mut vetoed = Vec::new();
    for event in pool {
        if named.contains(&tournament_key(event)) {
            kept.push(*event);
        } else {
            vetoed.push(*event);
        }
    }
    (kept, vetoed)
}

type CourtKey = fn(&fancy_regex::Captures<'_>) -> Option<String>;

fn court_patterns() -> &'static Vec<(fancy_regex::Regex, CourtKey)> {
    static PATTERNS: std::sync::OnceLock<Vec<(fancy_regex::Regex, CourtKey)>> = std::sync::OnceLock::new();
    PATTERNS.get_or_init(|| {
        fn compile(pattern: &str) -> Option<fancy_regex::Regex> {
            fancy_regex::RegexBuilder::new(pattern).case_insensitive(true).build().ok()
        }
        let specs: [(Option<fancy_regex::Regex>, CourtKey); 9] = [
            (compile(r"\barthur\s+ashe(?:\s+stadium)?\b"), |_| Some("ashe".to_string())),
            (compile(r"\b(?:louis\s+armstr?ong(?:\s+stadium)?|armstr?ong\s+stadium)\b"), |_| {
                Some("armstrong".to_string())
            }),
            (compile(r"\bgrandstand\b"), |_| Some("grandstand".to_string())),
            (compile(r"\bcent(?:re|er)\s+court\b"), |_| Some("centre".to_string())),
            (compile(r"\bshow\s+court\s+(\d{1,2})\b"), |found| {
                found.get(1).map(|value| format!("show {}", value.as_str()))
            }),
            (compile(r"\bno\s*(\d{1,2})\s+court\b"), |found| found.get(1).map(|value| value.as_str().to_string())),
            (compile(r"\bcourt\s+no\s*(\d{1,2})\b"), |found| found.get(1).map(|value| value.as_str().to_string())),
            (compile(r"\bcourt\s+(\d{1,2})\b"), |found| found.get(1).map(|value| value.as_str().to_string())),
            (compile(r"\bstadium\s+(\d{1,2})\b"), |found| found.get(1).map(|value| value.as_str().to_string())),
        ];
        specs.into_iter().filter_map(|(regex, key)| Some((regex?, key))).collect()
    })
}

/// All canonical court keys a normalized stream name mentions.
#[must_use]
pub fn extract_courts(text: &str) -> BTreeSet<String> {
    let mut courts = BTreeSet::new();
    let mut claimed: Vec<(usize, usize)> = Vec::new();
    for (regex, key) in court_patterns() {
        for found in regex.captures_iter(text).flatten() {
            let Some(whole) = found.get(0) else { continue };
            let span = (whole.start(), whole.end());
            if claimed.iter().any(|(start, end)| span.0 < *end && *start < span.1) {
                continue;
            }
            claimed.push(span);
            if let Some(key) = key(&found) {
                courts.insert(key);
            }
        }
    }
    courts
}

/// Whether a raw stream name names a court. Rounds are never evidence: they
/// appear in every sport's stream names.
#[must_use]
pub fn has_court_evidence(text: &str) -> bool { !extract_courts(&normalize_text(text)).is_empty() }

/// The canonical key of an ESPN venue court value.
#[must_use]
pub fn court_key(court: &str) -> Option<String> {
    let courts = extract_courts(&normalize_text(court));
    if courts.len() == 1 {
        courts.into_iter().next()
    } else {
        None
    }
}

/// The canonical round label a normalized stream name mentions.
#[must_use]
pub fn extract_round(text: &str) -> Option<String> {
    fn compile(pattern: &str) -> Option<fancy_regex::Regex> {
        fancy_regex::RegexBuilder::new(pattern).case_insensitive(true).build().ok()
    }
    if let Some(regex) = compile(r"\b(first|second|third|fourth)\s+round\b") {
        if let Ok(Some(found)) = regex.captures(text) {
            let ordinal = match found.get(1).map(|value| value.as_str().to_ascii_lowercase()).as_deref() {
                Some("first") => "1",
                Some("second") => "2",
                Some("third") => "3",
                _ => "4",
            };
            return Some(format!("round {ordinal}"));
        }
    }
    if let Some(regex) = compile(r"\bround\s+(\d{1,2})\b") {
        if let Ok(Some(found)) = regex.captures(text) {
            if let Some(number) = found.get(1) {
                return Some(format!("round {}", number.as_str()));
            }
        }
    }
    if compile(r"\bquarter\s*finals?\b").is_some_and(|regex| regex.is_match(text).unwrap_or(false)) {
        return Some("quarterfinals".to_string());
    }
    if compile(r"\bsemi\s*finals?\b").is_some_and(|regex| regex.is_match(text).unwrap_or(false)) {
        return Some("semifinals".to_string());
    }
    if compile(r"(?<!\bde\s)(?<!\bof\s)\bfinals?\b").is_some_and(|regex| regex.is_match(text).unwrap_or(false)) {
        return Some("final".to_string());
    }
    None
}

/// The canonical key of an ESPN round display name.
#[must_use]
pub fn round_key(round_name: Option<&str>) -> Option<String> {
    round_name.map(normalize_text).and_then(|text| extract_round(&text))
}

/// The (gender, type) a feed stream declares, e.g. `("women", "singles")`.
///
/// "Mixed" implies doubles with no gender split and suppresses the gender hint.
#[must_use]
pub fn draw_hints(text: &str) -> (Option<String>, Option<String>) {
    fn any(regex: &Option<fancy_regex::Regex>, text: &str) -> bool {
        regex.as_ref().is_some_and(|regex| regex.is_match(text).unwrap_or(false))
    }
    fn compile(pattern: &str) -> Option<fancy_regex::Regex> {
        fancy_regex::RegexBuilder::new(pattern).case_insensitive(true).build().ok()
    }
    static GENDER: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static MENS: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static MIXED: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static SINGLES: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static DOUBLES: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();

    let draw_type = if any(SINGLES.get_or_init(|| compile(r"\bsingles\b")), text) {
        Some("singles".to_string())
    } else if any(DOUBLES.get_or_init(|| compile(r"\bdoubles\b")), text) {
        Some("doubles".to_string())
    } else {
        None
    };
    if any(MIXED.get_or_init(|| compile(r"\bmixed\b")), text) {
        return (None, Some("mixed".to_string()));
    }
    let gender = if any(MENS.get_or_init(|| compile(r"\b(?:gentlemens?|mens?)\b")), text) {
        Some("men".to_string())
    } else if any(GENDER.get_or_init(|| compile(r"\b(?:ladies|womens?)\b")), text) {
        Some("women".to_string())
    } else {
        None
    };
    (gender, draw_type)
}

/// Canonical (gender, type) for an ESPN grouping display name.
#[must_use]
pub fn draw_key(draw_type: Option<&str>) -> (Option<String>, Option<String>) {
    draw_type.map(|value| draw_hints(&normalize_text(value))).unwrap_or((None, None))
}

fn surname_tokens(player: &Team) -> BTreeSet<String> {
    normalize_text(&player.abbreviation.replace(['/', '_'], " ")).split_whitespace().map(str::to_string).collect()
}

/// Whether a raw parsed side names a doubles pair. `None` means it cannot tell:
/// `_` joins pairs in some feeds but also appears in lazy singles naming.
#[must_use]
pub fn parsed_side_is_pair(raw_side: Option<&str>) -> Option<bool> {
    let raw_side = raw_side?;
    if raw_side.contains('/') || raw_side.contains('&') {
        return Some(true);
    }
    if raw_side.contains('_') {
        return None;
    }
    Some(false)
}

/// Scores one parsed side against one player, `0..=100`.
#[must_use]
pub fn side_score(parsed: &str, player: &Team, parsed_pair: Option<bool>) -> i64 {
    if parsed.is_empty() {
        return 0;
    }
    let player_is_pair = player.abbreviation.contains('/');
    if player_is_pair && parsed_pair == Some(false) {
        return 0;
    }
    if !player_is_pair && parsed_pair == Some(true) {
        return 0;
    }
    let parsed_flat = parsed.replace(['_', '/', '&'], " ");
    let parsed_tokens: BTreeSet<&str> = parsed_flat.split_whitespace().collect();
    let surnames = surname_tokens(player);
    if !surnames.is_empty() && surnames.iter().all(|token| parsed_tokens.contains(token.as_str())) {
        return 100;
    }
    if player_is_pair {
        return 0;
    }
    truncate_score(token_set_ratio(&parsed_flat, &normalize_text(&player.name)))
}

fn truncate_score(score: f64) -> i64 { score as i64 }

/// Scores a parsed pair against an event's two players.
///
/// The result is the better orientation's weaker side, so both sides must
/// match the same event.
#[must_use]
pub fn pair_score(team1: &str, team2: &str, home: &Team, away: &Team, pair1: Option<bool>, pair2: Option<bool>) -> i64 {
    let straight = side_score(team1, home, pair1).min(side_score(team2, away, pair2));
    let swapped = side_score(team1, away, pair1).min(side_score(team2, home, pair2));
    straight.max(swapped)
}

fn stream_instant(ctx: &TennisContext<'_>) -> Option<i64> {
    let time = ctx.classified.normalized.extracted_time?;
    crate::lifecycle::timing::local_instant_unix(&ctx.user_tz, ctx.target_date, time)
}

/// Matches a parsed player pair against the pool of matches.
#[must_use]
pub fn match_to_event(
    ctx: &TennisContext<'_>,
    events: &[&Event],
    league: &str,
    require_unique: bool,
    settings: &TennisSettings,
) -> MatchOutcome {
    let raw1 = ctx.classified.team1.as_deref().unwrap_or("");
    let raw2 = ctx.classified.team2.as_deref().unwrap_or("");
    let team1 = normalize_text(raw1);
    let team2 = normalize_text(raw2);
    let pair1 = parsed_side_is_pair(ctx.classified.team1.as_deref());
    let pair2 = parsed_side_is_pair(ctx.classified.team2.as_deref());
    let instant = stream_instant(ctx);

    let (candidates, vetoed) = tournament_guard(&normalize_text(ctx.stream_name), events, false);
    let score = |event: &Event| pair_score(&team1, &team2, &event.home, &event.away, pair1, pair2);

    let scored: Vec<(i64, &Event)> = candidates
        .iter()
        .filter_map(|event| {
            let score = score(event);
            (score as f64 >= settings.match_threshold).then_some((score, *event))
        })
        .collect();

    if scored.is_empty() {
        let vetoed_hit = vetoed.iter().find(|event| (score(event) as f64) >= settings.match_threshold);
        if let Some(event) = vetoed_hit {
            return MatchOutcome::failed(FailedReason::TennisTournamentMismatch)
                .with_detail(&format!("Players match '{}' but the stream names a different tournament", event.name));
        }
        return MatchOutcome::failed(FailedReason::NoTennisMatch).with_detail(&format!(
            "No {league} match found for players '{}' / '{}'",
            ctx.classified.team1.as_deref().unwrap_or(""),
            ctx.classified.team2.as_deref().unwrap_or("")
        ));
    }

    let top_score = scored.iter().map(|(score, _)| *score).max().unwrap_or(0);
    let mut top_events: Vec<&Event> =
        scored.iter().filter(|(score, _)| *score == top_score).map(|(_, event)| *event).collect();

    if require_unique && top_events.len() > 1 {
        return MatchOutcome::failed(FailedReason::NoTennisMatch).with_detail(&format!(
            "Ambiguous: {} {league} matches share the top player-name score in the widened date window",
            top_events.len()
        ));
    }
    if top_events.len() > 1 {
        if let Some(instant) = instant {
            top_events.sort_by_key(|event| event.start_unix.abs_diff(instant));
        }
    }
    let Some(event) = top_events.first() else {
        return MatchOutcome::failed(FailedReason::NoTennisMatch);
    };
    let method = if top_score == 100 { MatchMethod::Direct } else { MatchMethod::Fuzzy };
    MatchOutcome::matched(method, (*event).clone())
        .with_detected_league(league)
        .with_confidence(top_score as f64 / 100.0)
}

fn apply_majors(events: Vec<&Event>, majors_only: bool) -> Vec<&Event> {
    if majors_only {
        events.into_iter().filter(|event| event.is_major).collect()
    } else {
        events
    }
}

fn events_for_local_date<'a>(
    events: &'a [Event],
    day: NaiveDate,
    user_tz: Tz,
    settings: &TennisSettings,
) -> Vec<&'a Event> {
    let on_day: Vec<&Event> =
        events.iter().filter(|event| crate::time::local_date(&user_tz, event.start_unix) == Some(day)).collect();
    apply_majors(on_day, settings.majors_only)
}

fn events_for_window<'a>(
    events: &'a [Event],
    day: NaiveDate,
    user_tz: Tz,
    settings: &TennisSettings,
) -> Vec<&'a Event> {
    let start = crate::time::shift(day, -settings.fallback_lookback_days);
    let end = crate::time::shift(day, 1);
    let (Some(start), Some(end)) = (start, end) else { return Vec::new() };
    let in_window: Vec<&Event> = events
        .iter()
        .filter(|event| {
            crate::time::local_date(&user_tz, event.start_unix).is_some_and(|date| start <= date && date <= end)
        })
        .collect();
    apply_majors(in_window, settings.majors_only)
}

/// Matches a player-pair stream to one of a league's per-match events.
#[must_use]
pub fn match_tennis(
    classified: &ClassifiedStream,
    league: &str,
    target_date: NaiveDate,
    events: &[Event],
    user_tz: Tz,
    settings: &TennisSettings,
) -> MatchOutcome {
    let stream_name = &classified.normalized.original;
    if classified.team1.is_none() || classified.team2.is_none() {
        return MatchOutcome::failed(FailedReason::NoTennisMatch)
            .with_stream_name(stream_name)
            .with_detail("No player pair extracted (court/round feeds route via match_feed)");
    }
    let match_date = classified.normalized.extracted_date.unwrap_or(target_date);
    let ctx = TennisContext { stream_name, target_date: match_date, user_tz, classified };

    let day_events = events_for_local_date(events, match_date, user_tz, settings);
    let mut result =
        if day_events.is_empty() { None } else { Some(match_to_event(&ctx, &day_events, league, false, settings)) };

    if result.as_ref().is_none_or(|outcome| !outcome.is_matched()) {
        let widened = events_for_window(events, match_date, user_tz, settings);
        if !widened.is_empty() {
            let fallback = match_to_event(&ctx, &widened, league, true, settings);
            if fallback.is_matched() {
                result = Some(fallback);
            }
        }
    }

    match result {
        Some(outcome) => outcome.with_stream_name(stream_name),
        None => MatchOutcome::failed(FailedReason::NoTennisMatch)
            .with_stream_name(stream_name)
            .with_detail(&format!("No {league} matches for {match_date}")),
    }
}

/// Matches a court, round or draw day feed to every match it covers.
#[must_use]
pub fn match_feed(
    classified: &ClassifiedStream,
    leagues: &[String],
    target_date: NaiveDate,
    events_by_league: &BTreeMap<String, Vec<Event>>,
    user_tz: Tz,
    settings: &TennisSettings,
) -> Vec<MatchOutcome> {
    let stream_name = &classified.normalized.original;
    let text = normalize_text(classified.event_hint.as_deref().unwrap_or(stream_name));
    let courts = extract_courts(&text);
    let round_label = extract_round(&text);
    if courts.is_empty() && round_label.is_none() {
        return vec![MatchOutcome::failed(FailedReason::NoTennisMatch)
            .with_stream_name(stream_name)
            .with_detail("Ambient tennis feed (no court/round/player info to match)")];
    }
    let match_date = classified.normalized.extracted_date.unwrap_or(target_date);

    let mut pool: Vec<&Event> = Vec::new();
    for league in leagues {
        let Some(events) = events_by_league.get(league) else { continue };
        pool.extend(events_for_local_date(events, match_date, user_tz, settings));
    }
    let (kept, _vetoed) = tournament_guard(&text, &pool, true);
    let pool = kept;
    let (gender_hint, type_hint) = if courts.is_empty() { draw_hints(&text) } else { (None, None) };

    let mut candidates: Vec<&Event> = Vec::new();
    for event in pool {
        if !courts.is_empty() {
            let event_court = event.court.as_deref().and_then(court_key);
            if event_court.as_ref().is_none_or(|court| !courts.contains(court)) {
                continue;
            }
        }
        if let Some(round_label) = &round_label {
            if round_key(event.round_name.as_deref()).as_deref() != Some(round_label.as_str()) {
                continue;
            }
        }
        if gender_hint.is_some() || type_hint.is_some() {
            let (event_gender, event_type) = draw_key(event.draw_type.as_deref());
            if let Some(gender) = &gender_hint {
                if event_gender.as_ref().is_some_and(|value| value != gender) {
                    continue;
                }
            }
            if let Some(draw_type) = &type_hint {
                if event_type.as_ref().is_some_and(|value| value != draw_type) {
                    continue;
                }
            }
        }
        candidates.push(event);
    }

    if candidates.is_empty() {
        let what = if courts.is_empty() {
            format!("round '{}'", round_label.unwrap_or_default())
        } else {
            format!("courts {courts:?}")
        };
        return vec![MatchOutcome::failed(FailedReason::NoTennisMatch)
            .with_stream_name(stream_name)
            .with_detail(&format!("No tennis matches on {what} for {match_date}"))];
    }

    let duration = (settings.match_duration_hours * 3600.0) as i64;
    candidates.sort_by_key(|event| event.start_unix);
    candidates
        .into_iter()
        .map(|event| {
            let mut outcome = MatchOutcome::matched(MatchMethod::Direct, event.clone())
                .with_detected_league(&event.league)
                .with_confidence(0.9)
                .with_stream_name(stream_name);
            outcome.epg_program_start = Some(event.start_unix);
            outcome.epg_program_end = Some(event.start_unix.saturating_add(duration));
            outcome
        })
        .collect()
}

/// Matches a guide programme to the matches it can bind to.
///
/// A programme may bind only when its text names a pooled tournament and also
/// names a player pair or a court. Anything less is a matchup-unknown failure:
/// a programme never fans out across a whole tournament.
#[must_use]
pub fn match_program(
    classified: &ClassifiedStream,
    program_text: &str,
    leagues: &[String],
    program_window: (i64, i64),
    user_tz: Tz,
    events_by_league: &BTreeMap<String, Vec<Event>>,
    settings: &TennisSettings,
) -> Vec<MatchOutcome> {
    let stream_name = &classified.normalized.original;
    let text = normalize_text(program_text);
    let (program_start_unix, program_end_unix) = program_window;
    let Some(program_date) = crate::time::local_date(&user_tz, program_start_unix) else {
        return vec![MatchOutcome::failed(FailedReason::TennisMatchupUnknown)
            .with_stream_name(stream_name)
            .with_detail("The programme has no local date")];
    };
    let unknown = |detail: String| {
        vec![MatchOutcome::failed(FailedReason::TennisMatchupUnknown)
            .with_stream_name(stream_name)
            .with_detail(&detail)]
    };

    let mut pool: Vec<&Event> = Vec::new();
    for league in leagues {
        let Some(events) = events_by_league.get(league) else { continue };
        pool.extend(events_for_local_date(events, program_date, user_tz, settings));
    }
    if pool.is_empty() {
        return unknown(format!("No tennis matches on {program_date}"));
    }
    let named = named_tournaments(&text, &pool, false);
    if named.is_empty() {
        return unknown("Programme names no tournament playing that day".to_string());
    }
    let pool: Vec<&Event> = pool.into_iter().filter(|event| named.contains(&tournament_key(event))).collect();

    let duration = (settings.match_duration_hours * 3600.0) as i64;
    let in_window = |event: &&Event| {
        event.start_unix < program_end_unix && event.start_unix.saturating_add(duration) > program_start_unix
    };

    let mut matched: Vec<Event> = Vec::new();
    if classified.team1.is_some() && classified.team2.is_some() {
        let ctx = TennisContext { stream_name, target_date: program_date, user_tz, classified };
        let outcome = match_to_event(&ctx, &pool, "tennis", false, settings);
        if outcome.is_matched() {
            if let Some(event) = outcome.event {
                matched.push(event);
            }
        }
    }
    if matched.is_empty() {
        let tokens: BTreeSet<&str> = text.split_whitespace().collect();
        for event in &pool {
            let both = [&event.home, &event.away].iter().all(|player| {
                let surnames = surname_tokens(player);
                !surnames.is_empty() && surnames.iter().all(|token| tokens.contains(token.as_str()))
            });
            if both {
                matched.push((*event).clone());
            }
        }
    }
    if matched.is_empty() {
        let courts = extract_courts(&text);
        if !courts.is_empty() {
            matched = pool
                .iter()
                .filter(|event| event.court.as_deref().and_then(court_key).is_some_and(|court| courts.contains(&court)))
                .map(|event| (*event).clone())
                .collect();
            if matched.is_empty() {
                return unknown(format!("No matches on courts {courts:?} for the named tournament"));
            }
        }
    }
    if matched.is_empty() {
        return unknown("Programme names a tournament but no player pair or court".to_string());
    }
    let mut windowed: Vec<Event> = matched.into_iter().filter(|event| in_window(&event)).collect();
    if windowed.is_empty() {
        return unknown("Matchup found but outside the programme window".to_string());
    }

    windowed.sort_by_key(|event| event.start_unix);
    windowed
        .into_iter()
        .map(|event| {
            MatchOutcome::matched(MatchMethod::Direct, event.clone())
                .with_detected_league(&event.league)
                .with_confidence(0.9)
                .with_stream_name(stream_name)
        })
        .collect()
}

/// Whether `text` names a tournament playing on `at_unix`'s local day.
#[must_use]
pub fn names_tournament(
    text: &str,
    leagues: &[String],
    at_unix: i64,
    user_tz: Tz,
    events_by_league: &BTreeMap<String, Vec<Event>>,
    settings: &TennisSettings,
) -> bool {
    let Some(day) = crate::time::local_date(&user_tz, at_unix) else { return false };
    let mut pool: Vec<&Event> = Vec::new();
    for league in leagues {
        let Some(events) = events_by_league.get(league) else { continue };
        pool.extend(events_for_local_date(events, day, user_tz, settings));
    }
    !named_tournaments(&normalize_text(text), &pool, false).is_empty()
}
