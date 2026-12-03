//! Combat-sports event-card matching: which fight card a stream names.
//!
//! A card stream is resolved in three passes, most specific first:
//!
//! | Pass | Evidence | Method |
//! | --- | --- | --- |
//! | 1 | the card number the stream states (`UFC 315`, `PFL 5`) | [`MatchMethod::Keyword`] |
//! | 2 | a fighter on the card, by fuzzy name | [`MatchMethod::Fuzzy`] |
//! | 3 | the card's own distinctive name | [`MatchMethod::Fuzzy`] |
//!
//! Pass 1 compares the stated number against the event name on word
//! boundaries, so `UFC 32` never selects `UFC 325`. Pass 3 strips the
//! promotion and segment noise before scoring: every card in the pool carries
//! that vocabulary, so leaving it in would score 100 against an arbitrary
//! event. Scores use the token-set score and the same 75 threshold as the
//! team matcher.
//!
//! Everything here is pure: the candidate events and the target day arrive as
//! parameters.

use crate::{
    matching::{
        classifier::ClassifiedStream,
        fuzz::token_set_ratio,
        normalizer::normalize_text,
        result::{FailedReason, MatchMethod, MatchOutcome},
    },
    model::Event,
};
use chrono::NaiveDate;
use chrono_tz::Tz;

/// Minimum token-set score for a fighter or card-name match, `0..=100`.
pub const FIGHTER_MATCH_THRESHOLD: f64 = 75.0;

/// What a card stream states about the event it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventCardQuery<'a> {
    /// The raw stream name, used for the distinctive-name pass.
    pub stream_name: &'a str,
    /// The card identifier classification extracted (`UFC 315`), if any.
    pub event_hint: Option<&'a str>,
    /// The first extracted fighter, if any.
    pub fighter1: Option<&'a str>,
    /// The second extracted fighter, if any.
    pub fighter2: Option<&'a str>,
}

impl<'a> EventCardQuery<'a> {
    /// The query a classified stream describes.
    #[must_use]
    pub fn from_classified(classified: &'a ClassifiedStream) -> Self {
        Self {
            stream_name: &classified.normalized.original,
            event_hint: classified.event_hint.as_deref(),
            fighter1: classified.team1.as_deref(),
            fighter2: classified.team2.as_deref(),
        }
    }
}

/// The event number a card identifier states (`UFC 315`, `UFC FN 45`, `PFL 5`).
#[must_use]
pub fn extract_event_number(hint: &str) -> Option<String> {
    let hint = hint.trim();
    if hint.is_empty() {
        return None;
    }
    static UFC: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    static ORG: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    let ufc = UFC.get_or_init(|| {
        fancy_regex::RegexBuilder::new(r"\b(ufc\s*(?:fn|fight\s*night)?\s*\d+)\b").case_insensitive(true).build().ok()
    });
    if let Some(regex) = ufc {
        if let Ok(Some(found)) = regex.captures(hint) {
            if let Some(value) = found.get(1) {
                let cleaned = value.as_str().split_whitespace().collect::<Vec<_>>().join(" ");
                return Some(cleaned.to_uppercase());
            }
        }
    }
    let org = ORG.get_or_init(|| {
        fancy_regex::RegexBuilder::new(r"\b((?:pfl|lfa|bellator|one\s*fc)\s*\d+)\b").case_insensitive(true).build().ok()
    });
    if let Some(regex) = org {
        if let Ok(Some(found)) = regex.captures(hint) {
            if let Some(value) = found.get(1) {
                return Some(value.as_str().split_whitespace().collect::<Vec<_>>().join(" ").to_uppercase());
            }
        }
    }
    None
}

fn event_number_pattern(event_number: &str) -> Option<fancy_regex::Regex> {
    fancy_regex::RegexBuilder::new(&format!(r"\b{}\b", fancy_regex::escape(event_number)))
        .case_insensitive(true)
        .build()
        .ok()
}

fn card_name_noise_pattern() -> Option<&'static fancy_regex::Regex> {
    static PATTERN: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            fancy_regex::RegexBuilder::new(
                r"\b(ufc|pfl|lfa|bellator|mma|boxing|prelims|main card|early prelims|live|event|ppv|pm|am|et|pt|ct|mt)\b",
            )
            .case_insensitive(true)
            .build()
            .ok()
        })
        .as_ref()
}

/// The distinctive part of a card stream name: promotion, segment and clock
/// vocabulary removed, so only the event's own words remain.
#[must_use]
pub fn distinctive_card_name(stream_name: &str) -> String {
    let normalized = normalize_text(stream_name);
    match card_name_noise_pattern() {
        Some(pattern) => pattern.replace_all(&normalized, " ").split_whitespace().collect::<Vec<_>>().join(" "),
        None => normalized,
    }
}

fn best_fighter_score(query: &EventCardQuery<'_>, event: &Event) -> f64 {
    let sides = [normalize_text(&event.home.name), normalize_text(&event.away.name)];
    let mut best = 0.0_f64;
    for fighter in [query.fighter1, query.fighter2].into_iter().flatten() {
        if fighter.trim().is_empty() {
            continue;
        }
        let fighter_normalized = normalize_text(fighter);
        for event_normalized in &sides {
            if event_normalized.is_empty() {
                continue;
            }
            best = best.max(token_set_ratio(&fighter_normalized, event_normalized));
        }
    }
    best
}

/// Matches one card against events already known to be on the target day.
#[must_use]
pub fn match_to_event_card(query: &EventCardQuery<'_>, events: &[&Event], league: &str) -> MatchOutcome {
    let event_number = query.event_hint.and_then(extract_event_number);
    if let Some(event_number) = &event_number {
        if let Some(pattern) = event_number_pattern(event_number) {
            for event in events {
                if pattern.is_match(&event.name).unwrap_or(false) {
                    return MatchOutcome::matched(MatchMethod::Keyword, (*event).clone()).with_detected_league(league);
                }
            }
        }
    }

    if query.fighter1.is_some() || query.fighter2.is_some() {
        for event in events {
            if event.home.name.trim().is_empty() && event.away.name.trim().is_empty() {
                continue;
            }
            let score = best_fighter_score(query, event);
            if score >= FIGHTER_MATCH_THRESHOLD {
                return MatchOutcome::matched(MatchMethod::Fuzzy, (*event).clone())
                    .with_detected_league(league)
                    .with_confidence(score / 100.0);
            }
        }
    }

    let distinctive = distinctive_card_name(query.stream_name);
    if event_number.is_none() && distinctive.chars().count() > 3 {
        let mut best_score = 0.0_f64;
        let mut best_event: Option<&Event> = None;
        for event in events {
            let score = token_set_ratio(&distinctive, &normalize_text(&event.name));
            if score > best_score {
                best_score = score;
                best_event = Some(event);
            }
        }
        if best_score >= FIGHTER_MATCH_THRESHOLD {
            if let Some(event) = best_event {
                return MatchOutcome::matched(MatchMethod::Fuzzy, event.clone())
                    .with_detected_league(league)
                    .with_confidence(best_score / 100.0);
            }
        }
    }

    MatchOutcome::failed(FailedReason::NoEventCardMatch).with_detail(&format!("Could not match to any {league} event"))
}

/// Matches a classified card stream against the league's event pool.
///
/// Only events on the stream's target day are candidates.
#[must_use]
pub fn match_event_card(
    classified: &ClassifiedStream,
    league: &str,
    target_date: NaiveDate,
    events: &[&Event],
    user_tz: Tz,
) -> MatchOutcome {
    let stream_name = &classified.normalized.original;
    if events.is_empty() {
        let outcome = MatchOutcome::failed(FailedReason::NoEventCardMatch)
            .with_stream_name(stream_name)
            .with_detail(&format!("No {league} events for {target_date}"));
        return outcome;
    }
    let date_events: Vec<&Event> = events
        .iter()
        .copied()
        .filter(|event| crate::time::local_date(&user_tz, event.start_unix) == Some(target_date))
        .collect();
    if date_events.is_empty() {
        return MatchOutcome::failed(FailedReason::NoEventCardMatch)
            .with_stream_name(stream_name)
            .with_detail(&format!("No {league} events on {target_date}"));
    }
    let query = EventCardQuery::from_classified(classified);
    match_to_event_card(&query, &date_events, league).with_stream_name(stream_name)
}
