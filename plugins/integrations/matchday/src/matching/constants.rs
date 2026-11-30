//! The built-in matching constants: city translations, team aliases, provider
//! prefixes, broadcast networks, live-status words and timezone abbreviations.
//!
//! `data/matching/constants.json` is compiled into the plugin. Every table is a
//! list of pairs so its order survives: a translation whose English name
//! contains another entry's variant would otherwise be rewritten twice.

use fancy_regex::{Regex, RegexBuilder};
use serde::Deserialize;
use std::{collections::HashMap, sync::OnceLock};

const CONSTANTS_JSON: &str = include_str!("../../data/matching/constants.json");

#[derive(Debug, Default, Deserialize)]
struct ConstantsData {
    /// `[native spelling, English spelling]`, in application order.
    city_translations: Vec<(String, String)>,
    /// `[alias, canonical name]`.
    team_aliases: Vec<(String, String)>,
    provider_prefixes: Vec<String>,
    live_status_prefixes: Vec<String>,
    broadcast_networks: Vec<String>,
    /// `[abbreviation, IANA timezone name]`.
    timezone_abbreviations: Vec<(String, String)>,
    /// `[broken text, repaired text]`.
    mojibake_patterns: Vec<(String, String)>,
}

/// The parsed tables. Unreadable data reads as empty, so the plugin keeps
/// loading and only its matching lookups go inert.
fn data() -> &'static ConstantsData {
    static DATA: OnceLock<ConstantsData> = OnceLock::new();
    DATA.get_or_init(|| serde_json::from_str(CONSTANTS_JSON).unwrap_or_default())
}

/// City spellings as providers write them and their English form, in the order
/// they are applied.
#[must_use]
pub fn city_translations() -> &'static [(String, String)] { &data().city_translations }

/// Provider prefixes to strip from the start of a stream name, longest first.
#[must_use]
pub fn provider_prefixes() -> &'static [String] { &data().provider_prefixes }

/// Live-broadcast status words some feeds prepend (`DIRECTO`, `EN VIVO`).
#[must_use]
pub fn live_status_prefixes() -> &'static [String] { &data().live_status_prefixes }

/// Network names that are noise inside a team name.
#[must_use]
pub fn broadcast_networks() -> &'static [String] { &data().broadcast_networks }

/// The broken/repaired pairs of the hard-coded mojibake table.
#[must_use]
pub fn mojibake_patterns() -> &'static [(String, String)] { &data().mojibake_patterns }

/// The canonical team name for a built-in alias, compared case-insensitively.
#[must_use]
pub fn team_alias(alias: &str) -> Option<&'static str> {
    static ALIASES: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    let map = ALIASES.get_or_init(|| {
        data().team_aliases.iter().map(|(alias, canonical)| (alias.as_str(), canonical.as_str())).collect()
    });
    map.get(alias.to_lowercase().as_str()).copied()
}

/// Every built-in alias, in table order.
#[must_use]
pub fn team_aliases() -> &'static [(String, String)] { &data().team_aliases }

/// The canonical team name for `alias`, with a user-defined alias winning over
/// the built-in table. Both sides are compared case-insensitively.
#[must_use]
pub fn resolve_team_alias<'a>(alias: &str, user_aliases: &'a [(String, String)]) -> Option<&'a str> {
    let lowered = alias.to_lowercase();
    if let Some((_, canonical)) = user_aliases.iter().find(|(key, _)| key.to_lowercase() == lowered) {
        return Some(canonical.as_str());
    }
    team_alias(&lowered)
}

/// The IANA timezone an abbreviation names (`ET` -> `America/New_York`).
#[must_use]
pub fn timezone_name(abbreviation: &str) -> Option<&'static str> {
    static ZONES: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    let map = ZONES.get_or_init(|| {
        data()
            .timezone_abbreviations
            .iter()
            .map(|(abbreviation, zone)| (abbreviation.as_str(), zone.as_str()))
            .collect()
    });
    map.get(abbreviation).copied()
}

/// The city translations compiled to word-bounded, case-insensitive patterns,
/// each with the lowered variant it was built from.
///
/// A translation only runs when the lowered text contains its variant at all,
/// so the common case costs one scan, not twenty regex runs.
pub(crate) fn city_patterns() -> &'static [(String, Regex, String)] {
    static PATTERNS: OnceLock<Vec<(String, Regex, String)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        data()
            .city_translations
            .iter()
            .filter_map(|(variant, english)| {
                let pattern = format!(r"\b{}\b", fancy_regex::escape(variant));
                RegexBuilder::new(&pattern)
                    .case_insensitive(true)
                    .build()
                    .ok()
                    .map(|regex| (variant.clone(), regex, english.clone()))
            })
            .collect()
    })
}

// =============================================================================
// MATCHING TUNING
// =============================================================================

/// How far back before the target day events are still searched for. The
/// lifecycle layer filters out past events after matching, so a stream for a
/// recently finished game still matches (and shows up as excluded, not failed).
pub const MATCH_WINDOW_DAYS: i64 = 30;

/// Longest near-miss explanation kept on a failed match.
pub const NEAR_MISS_DETAIL_MAX: usize = 400;

/// A team name fuzzy match accepts without a matching date or clock.
pub const HIGH_CONFIDENCE_THRESHOLD: f64 = 85.0;

/// A team name fuzzy match accepts when the stream's own date validates it.
pub const ACCEPT_WITH_DATE_THRESHOLD: f64 = 75.0;

/// The floor for a two-sided match, where the score is the weaker of the two
/// sides, so it is naturally lower than either single-name threshold.
pub const BOTH_TEAMS_THRESHOLD: f64 = 60.0;

/// A stream side this short is an abbreviation, not a name: it matches only by
/// abbreviation equality, never fuzzily.
pub const SHORT_CODE_MAX_LEN: usize = 3;

/// Official rebrand and reference-site codes that stand for the provider's code.
pub const ALTERNATE_TEAM_CODES: [(&str, &str); 7] =
    [("az", "ari"), ("cws", "chw"), ("sfg", "sf"), ("sdp", "sd"), ("tbr", "tb"), ("kcr", "kc"), ("wsn", "wsh")];

/// Everyday English words that some provider abbreviation also spells. A code
/// only counts when the stream writes it as a code, and even then these never
/// match: "Day 1" in a show title is not Dayton.
pub const ABBREVIATION_STOPWORDS: [&str; 26] = [
    "the", "and", "for", "with", "all", "not", "out", "but", "are", "was", "one", "two", "our", "its", "who", "how",
    "any", "day", "sun", "red", "old", "may", "big", "top", "pay", "run",
];

/// The provider code a stream code stands for, if it is an alternate.
#[must_use]
pub fn canonical_team_code(code: &str) -> &str {
    ALTERNATE_TEAM_CODES.iter().find(|(alternate, _)| *alternate == code).map_or(code, |(_, canonical)| *canonical)
}

/// Whether `code` is one of the frozen abbreviation stop words.
#[must_use]
pub fn is_abbreviation_stopword(code: &str) -> bool { ABBREVIATION_STOPWORDS.contains(&code) }

/// One word-bounded alternation over every broadcast network name.
pub(crate) fn broadcast_network_pattern() -> Option<&'static Regex> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            let alternation = data()
                .broadcast_networks
                .iter()
                .map(|network| fancy_regex::escape(network).into_owned())
                .collect::<Vec<_>>()
                .join("|");
            if alternation.is_empty() {
                return None;
            }
            RegexBuilder::new(&format!(r"\b(?:{alternation})\b")).case_insensitive(true).build().ok()
        })
        .as_ref()
}
