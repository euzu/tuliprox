//! League and sport display helpers for the identity variables.
//!
//! The built-in league table answers display names, aliases and EPG genres;
//! unknown codes fall back to their uppercase form, exactly as the guide did
//! before a league was curated.

use crate::{leagues, model::EventType};

/// Sport display names that differ from plain title case.
const SPORT_NAMES: &[(&str, &str)] = &[
    ("mma", "MMA"),
    ("australian-football", "Australian Football"),
    ("golf", "Golf"),
    ("racing", "Racing"),
    ("cricket", "Cricket"),
];

/// League codes whose events are soccer even when the table has no row.
const SOCCER_COUNTRY_CODES: &[&str] =
    &["ger", "eng", "esp", "ita", "fra", "usa", "aus", "ned", "por", "sco", "bel", "mex", "bra", "arg"];

fn non_empty(value: &str) -> Option<&str> { (!value.is_empty()).then_some(value) }

fn title_case(code: &str) -> String {
    code.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `{league}`: the curated alias, else the display name, else the code.
#[must_use]
pub fn league_alias(code: &str) -> String {
    if let Some(league) = leagues::get(code) {
        if let Some(alias) = league.league_alias.as_deref().and_then(non_empty) {
            return alias.to_string();
        }
        if let Some(name) = non_empty(&league.display_name) {
            return name.to_string();
        }
    }
    code.to_uppercase()
}

/// `{league_name}`: the full display name, else the code.
#[must_use]
pub fn league_display_name(code: &str) -> String {
    leagues::get(code)
        .and_then(|league| non_empty(&league.display_name))
        .map_or_else(|| code.to_uppercase(), str::to_string)
}

/// `{league_id}`: the URL-safe id, else the raw code.
#[must_use]
pub fn league_id(code: &str) -> String {
    leagues::get(code)
        .and_then(|league| league.league_id.as_deref().and_then(non_empty))
        .map_or_else(|| code.to_string(), str::to_string)
}

/// `{soccer_match_league_logo}`: the curated league logo, else empty.
#[must_use]
pub fn league_logo(code: &str) -> String {
    leagues::get(code).and_then(|league| league.logo_url.as_deref().and_then(non_empty)).unwrap_or("").to_string()
}

/// `{sport}`: the display name of a sport code.
#[must_use]
pub fn sport_display_name(code: &str) -> String {
    let key = code.to_ascii_lowercase();
    if key.is_empty() {
        return String::new();
    }
    SPORT_NAMES
        .iter()
        .find_map(|(name, display)| (*name == key).then_some(*display))
        .map_or_else(|| title_case(&key), str::to_string)
}

/// `{gracenote_category}`: a curated genre, or one derived from the league's
/// display name and event type.
#[must_use]
pub fn gracenote_category(code: &str) -> String {
    let Some(league) = leagues::get(code) else {
        return code.to_uppercase();
    };
    if let Some(category) = league.gracenote_category.as_deref().and_then(non_empty) {
        return category.to_string();
    }
    let name = league.display();
    if league.event_type == EventType::TeamVsTeam {
        let sport = sport_display_name(&league.sport);
        return if sport.is_empty() { name.to_string() } else { format!("{name} {sport}") };
    }
    name.to_string()
}

/// All-caps abbreviation built from a league name: existing capitals plus the
/// first letter of every word.
#[must_use]
pub fn construct_league_abbrev(name: &str) -> String {
    let mut out = String::new();
    let mut at_word_start = true;
    for ch in name.chars() {
        if ch.is_alphanumeric() {
            if at_word_start || ch.is_uppercase() || ch.is_numeric() {
                out.extend(ch.to_uppercase());
            }
            at_word_start = false;
        } else {
            at_word_start = ch.is_whitespace();
        }
    }
    out
}

/// Sport display name derived from a league code; only used when no event is
/// available to say what the sport is.
#[must_use]
pub fn sport_from_league(league: &str) -> String {
    let lower = league.to_ascii_lowercase();
    if let Some((country, _rest)) = lower.split_once('.') {
        return if SOCCER_COUNTRY_CODES.contains(&country) { "Soccer" } else { "Sports" }.to_string();
    }
    match lower.as_str() {
        "nfl" | "college-football" => "Football",
        "nba" | "wnba" | "mens-college-basketball" | "womens-college-basketball" => "Basketball",
        "nhl" => "Hockey",
        "mlb" => "Baseball",
        "mls" => "Soccer",
        "ufc" => "MMA",
        _ => "Sports",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn league_fields_come_from_the_table() {
        assert_eq!(league_alias("eng.1"), "EPL");
        assert_eq!(league_alias("nfl"), "NFL");
        assert_eq!(league_alias("ger.1"), "Bundesliga");
        assert_eq!(league_alias("nope"), "NOPE");
        assert_eq!(league_display_name("eng.1"), "English Premier League");
        assert_eq!(league_display_name("nope"), "NOPE");
        assert_eq!(league_id("eng.1"), "epl");
        assert_eq!(league_id("nope"), "nope");
        assert!(league_logo("eng.1").contains("espncdn"));
        assert_eq!(league_logo("nope"), "");
    }

    #[test]
    fn sports_read_as_display_names() {
        assert_eq!(sport_display_name("basketball"), "Basketball");
        assert_eq!(sport_display_name("mma"), "MMA");
        assert_eq!(sport_display_name("australian-football"), "Australian Football");
        assert_eq!(sport_display_name(""), "");
    }

    #[test]
    fn gracenote_categories_are_curated_or_derived() {
        assert_eq!(gracenote_category("nfl"), "NFL Football");
        assert_eq!(gracenote_category("eng.1"), "Premier League Soccer");
        assert_eq!(gracenote_category("fifa.world"), "FIFA World Cup");
        assert_eq!(gracenote_category("ufc"), "Ultimate Fighting Championship");
    }

    #[test]
    fn league_abbreviations_keep_capitals_and_initials() {
        assert_eq!(construct_league_abbrev("NBA"), "NBA");
        assert_eq!(construct_league_abbrev("World Cup"), "WC");
        assert_eq!(construct_league_abbrev("Premier League"), "PL");
        assert_eq!(construct_league_abbrev("La Liga"), "LL");
        assert_eq!(construct_league_abbrev("Serie A"), "SA");
        assert_eq!(construct_league_abbrev("UEFA Champions League"), "UEFACL");
        assert_eq!(construct_league_abbrev("F1"), "F1");
    }

    #[test]
    fn a_sport_falls_back_from_the_league_code() {
        assert_eq!(sport_from_league("nfl"), "Football");
        assert_eq!(sport_from_league("eng.1"), "Soccer");
        assert_eq!(sport_from_league("unknown"), "Sports");
    }
}
