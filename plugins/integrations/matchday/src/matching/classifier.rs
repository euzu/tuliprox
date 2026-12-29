//! Stream classification: which matching strategy a stream needs, and the two
//! sides of its matchup.
//!
//! A stream is normalized first, then routed through an ordered cascade. The
//! first step that recognises it wins:
//!
//! | Step | Category |
//! | --- | --- |
//! | combat-sports keywords, or a card league | `EVENT_CARD` |
//! | a racing league | `RACING_EVENT` |
//! | a tennis league | `TENNIS_MATCH` |
//! | a custom teams regex | `TEAM_VS_TEAM` |
//! | an All-Star token plus a league hint | `ALL_STAR` |
//! | a matchup separator | `TEAM_VS_TEAM` |
//! | a single substantial team, no date | `TEAM_ONLY` |
//! | anything else | `PLACEHOLDER` |
//!
//! The reference day for dates without a year is a parameter; the module never
//! reads a system clock.

use crate::{
    matching::{
        detection::{self, DetectionKeywords, UserKeywords},
        normalizer::{self, is_datetime_tail, NormalizedStream, QUALITY_TOKEN},
        Hint,
    },
    model::EventType,
};
use chrono::{Datelike, NaiveDate, NaiveTime};
use fancy_regex::{Captures, Regex, RegexBuilder};
use std::{cell::OnceCell, collections::HashSet, sync::OnceLock};

/// What kind of stream a name describes, which picks the matching strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCategory {
    /// A standard matchup (`vs`/`@`/`at`).
    TeamVsTeam,
    /// A combat-sports card; the two sides are fighters.
    EventCard,
    /// A race weekend; the whole name is the event hint.
    RacingEvent,
    /// A tennis match; the two sides are players.
    TennisMatch,
    /// A single team's branded stream.
    TeamOnly,
    /// A league All-Star exhibition.
    AllStar,
    /// Filler with no event information.
    Placeholder,
}

impl StreamCategory {
    /// The category's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            StreamCategory::TeamVsTeam => "team_vs_team",
            StreamCategory::EventCard => "event_card",
            StreamCategory::RacingEvent => "racing_event",
            StreamCategory::TennisMatch => "tennis_match",
            StreamCategory::TeamOnly => "team_only",
            StreamCategory::AllStar => "all_star",
            StreamCategory::Placeholder => "placeholder",
        }
    }
}

/// Which side of the matchup a feed badge names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedSide {
    Home,
    Away,
}

/// How the matchup span sits in the classified text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchupSplit {
    Separator { position: usize, length: usize },
    CustomSpan { start: usize, end: usize },
}

impl FeedSide {
    /// The side's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            FeedSide::Home => "home",
            FeedSide::Away => "away",
        }
    }
}

/// A classified stream: its category, its cleaned text, and the components the
/// matcher works from.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassifiedStream {
    pub category: StreamCategory,
    pub normalized: NormalizedStream,
    /// For a matchup: the first side. For a card: the first fighter. For a
    /// team-only stream: the team.
    pub team1: Option<String>,
    /// The second side, when there is one.
    pub team2: Option<String>,
    /// The separator that split the matchup, or `custom_regex`.
    pub separator_found: Option<String>,
    /// For an event card or a racing weekend: the event's own name.
    pub event_hint: Option<String>,
    /// For a card: `early_prelims`, `prelims`, `main_card` or `combined`.
    pub card_segment: Option<String>,
    /// The league the name points at, if any.
    pub league_hint: Option<Hint>,
    /// The sport the name points at, if any.
    pub sport_hint: Option<Hint>,
    /// Whether a user custom regex produced the extraction.
    pub custom_regex_used: bool,
    /// The home/away feed badge that was stripped.
    pub feed_hint: Option<FeedSide>,
    /// The feed team name captured by the custom `feed_team` pattern.
    pub feed_team_hint: Option<String>,
    /// The text after feed-badge stripping, for feed detection.
    pub(crate) feed_text: String,
    /// Where the matchup sits in `feed_text` or the original name.
    pub(crate) matchup_split: Option<MatchupSplit>,
}

/// The inputs classification needs besides the stream name itself.
#[derive(Debug, Clone)]
pub struct ClassifyOptions<'a> {
    /// The reference day for dates that omit a year.
    pub today: NaiveDate,
    /// The league's configured event type, when the caller knows it.
    pub league_event_type: Option<EventType>,
    /// The dominant sport of the group's `event`-typed leagues, which tells
    /// racing and tennis apart.
    pub event_league_sport: Option<&'a str>,
    /// Per-source custom extraction patterns.
    pub custom_regex: Option<&'a CustomRegexConfig>,
    /// Terms that name the home feed.
    pub feed_home_terms: &'a [String],
    /// Terms that name the away feed.
    pub feed_away_terms: &'a [String],
    /// The keyword tables, built-ins plus any user overrides.
    pub keywords: &'a DetectionKeywords,
}

impl<'a> ClassifyOptions<'a> {
    /// Options with the built-in keyword tables and no custom extraction.
    #[must_use]
    pub fn new(today: NaiveDate) -> Self {
        Self {
            today,
            league_event_type: None,
            event_league_sport: None,
            custom_regex: None,
            feed_home_terms: &[],
            feed_away_terms: &[],
            keywords: DetectionKeywords::builtin(),
        }
    }

    /// Uses `keywords` instead of the built-in tables.
    #[must_use]
    pub fn with_keywords(mut self, keywords: &'a DetectionKeywords) -> Self {
        self.keywords = keywords;
        self
    }

    /// Sets the league's event type.
    #[must_use]
    pub fn with_event_type(mut self, event_type: EventType) -> Self {
        self.league_event_type = Some(event_type);
        self
    }

    /// Sets the dominant sport of the group's `event`-typed leagues.
    #[must_use]
    pub fn with_event_league_sport(mut self, sport: &'a str) -> Self {
        self.event_league_sport = Some(sport);
        self
    }

    /// Uses `custom_regex` for extraction.
    #[must_use]
    pub fn with_custom_regex(mut self, custom_regex: &'a CustomRegexConfig) -> Self {
        self.custom_regex = Some(custom_regex);
        self
    }

    /// Sets the feed badge terms.
    #[must_use]
    pub fn with_feed_terms(mut self, home: &'a [String], away: &'a [String]) -> Self {
        self.feed_home_terms = home;
        self.feed_away_terms = away;
        self
    }
}

fn compile_ci(pattern: &str) -> Option<Regex> { RegexBuilder::new(pattern).case_insensitive(true).build().ok() }

fn cached(cell: &'static OnceLock<Option<Regex>>, pattern: &str) -> Option<&'static Regex> {
    cell.get_or_init(|| compile_ci(pattern)).as_ref()
}

fn sub(cell: &'static OnceLock<Option<Regex>>, pattern: &str, text: &str, replacement: &str) -> String {
    match cached(cell, pattern) {
        Some(regex) => regex.replace_all(text, replacement).into_owned(),
        None => text.to_string(),
    }
}

fn is_match(cell: &'static OnceLock<Option<Regex>>, pattern: &str, text: &str) -> bool {
    cached(cell, pattern).is_some_and(|regex| regex.is_match(text).unwrap_or(false))
}

fn captures<'a>(regex: &'a Regex, text: &'a str) -> Option<Captures<'a>> { regex.captures(text).unwrap_or_default() }

// =============================================================================
// CUSTOM REGEX CONFIGURATION
// =============================================================================

/// Accepts JavaScript/.NET-style named groups in custom patterns.
///
/// The edit form shows patterns in JS syntax, so users write `(?<team1>` and
/// `\k<team1>`. Both are translated to the `(?P<...>)` / `(?P=...)` spelling.
#[must_use]
pub fn normalize_regex_syntax(pattern: &str) -> String {
    static NAMED: OnceLock<Option<Regex>> = OnceLock::new();
    static BACKREF: OnceLock<Option<Regex>> = OnceLock::new();
    let named = sub(&NAMED, r"\(\?<([A-Za-z_]\w*)>", pattern, "(?P<$1>");
    sub(&BACKREF, r"\\k<([A-Za-z_]\w*)>", &named, "(?P=$1)")
}

/// Per-source extraction patterns, each compiled on first use.
///
/// A pattern that does not compile reads as absent, exactly like a pattern the
/// user never filled in.
#[derive(Debug, Clone, Default)]
pub struct CustomRegexConfig {
    teams_pattern: Option<String>,
    teams_enabled: bool,
    date_pattern: Option<String>,
    date_enabled: bool,
    month_pattern: Option<String>,
    month_enabled: bool,
    day_pattern: Option<String>,
    day_enabled: bool,
    time_pattern: Option<String>,
    time_enabled: bool,
    league_pattern: Option<String>,
    league_enabled: bool,
    fighters_pattern: Option<String>,
    fighters_enabled: bool,
    event_name_pattern: Option<String>,
    event_name_enabled: bool,
    feed_team_pattern: Option<String>,
    feed_team_enabled: bool,
    learned_date_formats: Option<Vec<String>>,
    teams: OnceCell<Option<Regex>>,
    date: OnceCell<Option<Regex>>,
    month: OnceCell<Option<Regex>>,
    day: OnceCell<Option<Regex>>,
    time: OnceCell<Option<Regex>>,
    league: OnceCell<Option<Regex>>,
    fighters: OnceCell<Option<Regex>>,
    event_name: OnceCell<Option<Regex>>,
    feed_team: OnceCell<Option<Regex>>,
}

fn compiled<'a>(cell: &'a OnceCell<Option<Regex>>, pattern: Option<&str>, enabled: bool) -> Option<&'a Regex> {
    if !enabled {
        return None;
    }
    cell.get_or_init(|| pattern.and_then(|pattern| compile_ci(&normalize_regex_syntax(pattern)))).as_ref()
}

impl CustomRegexConfig {
    /// Enables the teams pattern.
    #[must_use]
    pub fn with_teams(mut self, pattern: &str) -> Self {
        self.teams_pattern = Some(pattern.to_string());
        self.teams_enabled = true;
        self.teams = OnceCell::new();
        self
    }

    /// Enables the date pattern.
    #[must_use]
    pub fn with_date(mut self, pattern: &str) -> Self {
        self.date_pattern = Some(pattern.to_string());
        self.date_enabled = true;
        self.date = OnceCell::new();
        self
    }

    /// Enables the month pattern.
    #[must_use]
    pub fn with_month(mut self, pattern: &str) -> Self {
        self.month_pattern = Some(pattern.to_string());
        self.month_enabled = true;
        self.month = OnceCell::new();
        self
    }

    /// Enables the day pattern.
    #[must_use]
    pub fn with_day(mut self, pattern: &str) -> Self {
        self.day_pattern = Some(pattern.to_string());
        self.day_enabled = true;
        self.day = OnceCell::new();
        self
    }

    /// Enables the time pattern.
    #[must_use]
    pub fn with_time(mut self, pattern: &str) -> Self {
        self.time_pattern = Some(pattern.to_string());
        self.time_enabled = true;
        self.time = OnceCell::new();
        self
    }

    /// Enables the league pattern.
    #[must_use]
    pub fn with_league(mut self, pattern: &str) -> Self {
        self.league_pattern = Some(pattern.to_string());
        self.league_enabled = true;
        self.league = OnceCell::new();
        self
    }

    /// Enables the fighters pattern (event cards).
    #[must_use]
    pub fn with_fighters(mut self, pattern: &str) -> Self {
        self.fighters_pattern = Some(pattern.to_string());
        self.fighters_enabled = true;
        self.fighters = OnceCell::new();
        self
    }

    /// Enables the event-name pattern (event cards).
    #[must_use]
    pub fn with_event_name(mut self, pattern: &str) -> Self {
        self.event_name_pattern = Some(pattern.to_string());
        self.event_name_enabled = true;
        self.event_name = OnceCell::new();
        self
    }

    /// Enables the feed-team pattern.
    #[must_use]
    pub fn with_feed_team(mut self, pattern: &str) -> Self {
        self.feed_team_pattern = Some(pattern.to_string());
        self.feed_team_enabled = true;
        self.feed_team = OnceCell::new();
        self
    }

    /// Whether the teams pattern is on.
    #[must_use]
    pub fn teams_enabled(&self) -> bool { self.teams_enabled }

    /// Whether the date pattern is on.
    #[must_use]
    pub fn date_enabled(&self) -> bool { self.date_enabled }

    /// Whether the month pattern is on.
    #[must_use]
    pub fn month_enabled(&self) -> bool { self.month_enabled }

    /// Whether the day pattern is on.
    #[must_use]
    pub fn day_enabled(&self) -> bool { self.day_enabled }

    /// Whether the time pattern is on.
    #[must_use]
    pub fn time_enabled(&self) -> bool { self.time_enabled }

    /// Whether the league pattern is on.
    #[must_use]
    pub fn league_enabled(&self) -> bool { self.league_enabled }

    /// Whether the fighters pattern is on.
    #[must_use]
    pub fn fighters_enabled(&self) -> bool { self.fighters_enabled }

    /// Whether the event-name pattern is on.
    #[must_use]
    pub fn event_name_enabled(&self) -> bool { self.event_name_enabled }

    /// Whether the feed-team pattern is on.
    #[must_use]
    pub fn feed_team_enabled(&self) -> bool { self.feed_team_enabled }

    /// The compiled teams pattern.
    #[must_use]
    pub fn teams_pattern(&self) -> Option<&Regex> {
        compiled(&self.teams, self.teams_pattern.as_deref(), self.teams_enabled)
    }

    /// The compiled date pattern.
    #[must_use]
    pub fn date_pattern(&self) -> Option<&Regex> {
        compiled(&self.date, self.date_pattern.as_deref(), self.date_enabled)
    }

    /// The compiled month pattern.
    #[must_use]
    pub fn month_pattern(&self) -> Option<&Regex> {
        compiled(&self.month, self.month_pattern.as_deref(), self.month_enabled)
    }

    /// The compiled day pattern.
    #[must_use]
    pub fn day_pattern(&self) -> Option<&Regex> { compiled(&self.day, self.day_pattern.as_deref(), self.day_enabled) }

    /// The compiled time pattern.
    #[must_use]
    pub fn time_pattern(&self) -> Option<&Regex> {
        compiled(&self.time, self.time_pattern.as_deref(), self.time_enabled)
    }

    /// The compiled league pattern.
    #[must_use]
    pub fn league_pattern(&self) -> Option<&Regex> {
        compiled(&self.league, self.league_pattern.as_deref(), self.league_enabled)
    }

    /// The compiled fighters pattern.
    #[must_use]
    pub fn fighters_pattern(&self) -> Option<&Regex> {
        compiled(&self.fighters, self.fighters_pattern.as_deref(), self.fighters_enabled)
    }

    /// The compiled event-name pattern.
    #[must_use]
    pub fn event_name_pattern(&self) -> Option<&Regex> {
        compiled(&self.event_name, self.event_name_pattern.as_deref(), self.event_name_enabled)
    }

    /// The compiled feed-team pattern.
    #[must_use]
    pub fn feed_team_pattern(&self) -> Option<&Regex> {
        compiled(&self.feed_team, self.feed_team_pattern.as_deref(), self.feed_team_enabled)
    }

    /// The raw feed-team pattern, for cache fingerprints.
    #[must_use]
    pub fn feed_team_source(&self) -> Option<&str> {
        if self.feed_team_enabled {
            self.feed_team_pattern.as_deref()
        } else {
            None
        }
    }

    /// The date format learned for this source, if any.
    #[must_use]
    pub fn learned_date_formats(&self) -> Option<&[String]> { self.learned_date_formats.as_deref() }

    /// Infers this source's date format from every one of its stream names.
    ///
    /// No-op when the date pattern is off, when the pattern declares month/day
    /// component groups (the format is then explicit), or when no candidate
    /// format explains every sample.
    pub fn learn_date_format(&mut self, stream_names: &[String], today: NaiveDate) {
        let Some(pattern) = self.date_pattern() else { return };
        if has_group(pattern, "month") || has_group(pattern, "day") {
            return;
        }
        let mut samples = Vec::new();
        for name in stream_names {
            let Some(found) = captures(pattern, name) else { continue };
            let captured =
                found.name("date").map(|value| value.as_str()).or_else(|| found.get(1).map(|value| value.as_str()));
            if let Some(value) = captured {
                if !value.is_empty() {
                    samples.push(value.to_string());
                }
            }
        }
        self.learned_date_formats = infer_date_formats(&samples, 60, today);
    }
}

fn has_group(pattern: &Regex, name: &str) -> bool { pattern.capture_names().flatten().any(|group| group == name) }

// =============================================================================
// CUSTOM REGEX EXTRACTION
// =============================================================================

fn extract_pair(
    caps: &Captures<'_>,
    pattern: &Regex,
    name1: &str,
    name2: &str,
) -> (Option<String>, Option<String>, bool) {
    if has_group(pattern, name1) || has_group(pattern, name2) {
        let first = caps.name(name1).map(|value| value.as_str().trim().to_string());
        let second = caps.name(name2).map(|value| value.as_str().trim().to_string());
        return match (first, second) {
            (Some(first), Some(second)) if !first.is_empty() && !second.is_empty() => (Some(first), Some(second), true),
            _ => (None, None, false),
        };
    }
    let first = caps.get(1).map(|value| value.as_str().trim().to_string()).filter(|value| !value.is_empty());
    let second = caps.get(2).map(|value| value.as_str().trim().to_string()).filter(|value| !value.is_empty());
    match (first, second) {
        (Some(first), Some(second)) => (Some(first), Some(second), true),
        _ => (None, None, false),
    }
}

fn extract_pair_with(
    text: &str,
    pattern: Option<&Regex>,
    name1: &str,
    name2: &str,
) -> (Option<String>, Option<String>, bool) {
    let Some(pattern) = pattern else { return (None, None, false) };
    let Some(found) = captures(pattern, text) else { return (None, None, false) };
    extract_pair(&found, pattern, name1, name2)
}

/// Extracts a team pair with the custom teams pattern.
#[must_use]
pub fn extract_teams_with_custom_regex(
    text: &str,
    config: &CustomRegexConfig,
) -> (Option<String>, Option<String>, bool) {
    extract_pair_with(text, config.teams_pattern(), "team1", "team2")
}

/// Extracts a fighter pair with the custom fighters pattern.
#[must_use]
pub fn extract_fighters_with_custom_regex(
    text: &str,
    config: &CustomRegexConfig,
) -> (Option<String>, Option<String>, bool) {
    extract_pair_with(text, config.fighters_pattern(), "fighter1", "fighter2")
}

/// Extracts an event name with the custom event-name pattern.
#[must_use]
pub fn extract_event_name_with_custom_regex(text: &str, config: &CustomRegexConfig) -> Option<String> {
    let pattern = config.event_name_pattern()?;
    let found = captures(pattern, text)?;
    if let Some(name) = found.name("event_name") {
        let name = name.as_str().trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    found.get(1).map(|value| value.as_str().trim().to_string()).filter(|value| !value.is_empty())
}

fn extract_feed_team_from_caps(found: &Captures<'_>) -> Option<String> {
    if let Some(value) = found.name("feed_team") {
        let value = value.as_str().trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    found.get(1).map(|value| value.as_str().trim().to_string()).filter(|value| !value.is_empty())
}

/// Extracts the feed team with the custom feed-team pattern.
#[must_use]
pub fn extract_feed_team_with_custom_regex(text: &str, config: &CustomRegexConfig) -> Option<String> {
    let pattern = config.feed_team_pattern()?;
    let found = captures(pattern, text)?;
    extract_feed_team_from_caps(&found)
}

fn same_or_trimmed_side(before: Option<&str>, after: Option<&str>) -> bool {
    match (before, after) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(before), Some(after)) => {
            let before_norm = normalizer::normalize_for_matching(before);
            let after_norm = normalizer::normalize_for_matching(after);
            let before_tokens: Vec<&str> = before_norm.split_whitespace().collect();
            let after_tokens: Vec<&str> = after_norm.split_whitespace().collect();
            !after_tokens.is_empty() && after_tokens.iter().all(|token| before_tokens.contains(token))
        }
    }
}

fn matchup_preserved(before: &str, after: &str, keywords: &DetectionKeywords) -> bool {
    if after.trim().is_empty() {
        return false;
    }
    if let Some((sep_b, pos_b)) = find_game_separator(before, keywords) {
        let Some((sep_a, pos_a)) = find_game_separator(after, keywords) else { return false };
        let (b1, b2) = extract_teams_from_separator(before, &sep_b, pos_b, keywords);
        let (a1, a2) = extract_teams_from_separator(after, &sep_a, pos_a, keywords);
        return same_or_trimmed_side(b1.as_deref(), a1.as_deref())
            && same_or_trimmed_side(b2.as_deref(), a2.as_deref());
    }
    true
}

fn detect_and_strip_custom_feed_team(
    text: &str,
    stream_name: &str,
    config: &CustomRegexConfig,
    keywords: &DetectionKeywords,
) -> (String, Option<String>) {
    if let Some(pattern) = config.feed_team_pattern() {
        if let Some(found) = captures(pattern, text) {
            if let Some(captured) = extract_feed_team_from_caps(&found) {
                if let Some(whole) = found.get(0) {
                    let cleaned = format!(
                        "{}{}",
                        text.get(..whole.start()).unwrap_or_default(),
                        text.get(whole.end()..).unwrap_or_default()
                    );
                    let cleaned = feed_badge_cleanup(&cleaned);
                    if matchup_preserved(text, &cleaned, keywords) {
                        return (cleaned, Some(captured));
                    }
                    return (text.to_string(), Some(captured));
                }
                return (text.to_string(), Some(captured));
            }
        }
    }
    if let Some(captured) = extract_feed_team_with_custom_regex(stream_name, config) {
        return (text.to_string(), Some(captured));
    }
    (text.to_string(), None)
}

fn capture_text(caps: &Captures<'_>, name: &str) -> Option<String> {
    caps.name(name).map(|value| value.as_str().trim().to_string()).filter(|value| !value.is_empty())
}

/// Parses a month name or number.
fn parse_month(value: &str) -> Option<u32> {
    const MONTHS: [(&str, u32); 24] = [
        ("jan", 1),
        ("january", 1),
        ("feb", 2),
        ("february", 2),
        ("mar", 3),
        ("march", 3),
        ("apr", 4),
        ("april", 4),
        ("may", 5),
        ("jun", 6),
        ("june", 6),
        ("jul", 7),
        ("july", 7),
        ("aug", 8),
        ("august", 8),
        ("sep", 9),
        ("sept", 9),
        ("september", 9),
        ("oct", 10),
        ("october", 10),
        ("nov", 11),
        ("november", 11),
        ("dec", 12),
        ("december", 12),
    ];
    let lowered = value.to_lowercase();
    MONTHS.iter().find(|(name, _)| *name == lowered).map(|(_, month)| *month).or_else(|| lowered.parse().ok())
}

/// Every date format the parser can guess, in default (US-first) order.
const DATE_FORMAT_CANDIDATES: [&str; 21] = [
    "%d %b",
    "%d %B",
    "%b %d",
    "%B %d",
    "%d %b %Y",
    "%d %B %Y",
    "%b %d %Y",
    "%B %d %Y",
    "%b %d, %Y",
    "%B %d, %Y",
    "%m/%d/%Y",
    "%m/%d/%y",
    "%d/%m/%Y",
    "%d/%m/%y",
    "%m/%d",
    "%d/%m",
    "%Y-%m-%d",
    "%d-%m-%Y",
    "%m-%d",
    "%d.%m.%Y",
    "%d.%m",
];

fn is_yearless(format: &str) -> bool { !format.contains("%Y") && !format.contains("%y") }

/// The separator and full format used to parse a yearless format with the
/// reference year appended.
fn yearless_suffix(format: &str) -> Option<(&'static str, &'static str)> {
    match format {
        "%d %b" => Some((" ", "%d %b %Y")),
        "%d %B" => Some((" ", "%d %B %Y")),
        "%b %d" => Some((" ", "%b %d %Y")),
        "%B %d" => Some((" ", "%B %d %Y")),
        "%m/%d" => Some(("/", "%m/%d/%Y")),
        "%d/%m" => Some(("/", "%d/%m/%Y")),
        "%m-%d" => Some(("-", "%m-%d-%Y")),
        "%d.%m" => Some((".", "%d.%m.%Y")),
        _ => None,
    }
}

fn strip_ordinals(value: &str) -> String {
    static ORDINAL: OnceLock<Option<Regex>> = OnceLock::new();
    sub(&ORDINAL, r"(\d{1,2})(st|nd|rd|th)", value, "$1")
}

/// Parses `value` with one format, anchoring yearless formats to `today`.
fn parse_with_format(value: &str, format: &str, today: NaiveDate) -> Option<NaiveDate> {
    if is_yearless(format) {
        let (separator, full) = yearless_suffix(format)?;
        let combined = format!("{value}{separator}{}", today.year());
        NaiveDate::parse_from_str(&combined, full).ok()
    } else {
        NaiveDate::parse_from_str(value, format).ok()
    }
}

/// Parses the date shapes a provider writes. `formats` pins the source's own
/// format; without it the candidates are tried US-first.
#[must_use]
pub fn parse_date_string(value: &str, formats: Option<&[String]>, today: NaiveDate) -> Option<NaiveDate> {
    let cleaned = strip_ordinals(value.trim());
    match formats {
        Some(formats) => formats.iter().find_map(|format| parse_with_format(&cleaned, format, today)),
        None => DATE_FORMAT_CANDIDATES.iter().find_map(|format| parse_with_format(&cleaned, format, today)),
    }
}

/// Learns the date format a stream source uses from all of its samples.
///
/// Only formats that parse *every* sample qualify. Among those, the winner
/// lands the most dates inside a window around `today` and, on a tie, has the
/// smallest total distance from it — sports stream dates cluster around now,
/// which tells a day-first source from a month-first one.
#[must_use]
pub fn infer_date_formats(samples: &[String], window_days: i64, today: NaiveDate) -> Option<Vec<String>> {
    let mut seen = HashSet::new();
    let mut cleaned: Vec<String> = Vec::new();
    for sample in samples {
        let value = strip_ordinals(sample.trim());
        if !value.is_empty() && seen.insert(value.clone()) {
            cleaned.push(value);
            if cleaned.len() >= 500 {
                break;
            }
        }
    }
    if cleaned.is_empty() {
        return None;
    }
    let window = chrono::Days::new(u64::try_from(window_days).unwrap_or(0));
    let low = today.checked_sub_days(window)?;
    let high = today.checked_add_days(window)?;

    let mut best: Option<(&str, i64, i64)> = None;
    for format in DATE_FORMAT_CANDIDATES {
        let mut parsed = Vec::with_capacity(cleaned.len());
        let mut explained = true;
        for sample in &cleaned {
            match parse_with_format(sample, format, today) {
                Some(date) => parsed.push(date),
                None => {
                    explained = false;
                    break;
                }
            }
        }
        if !explained {
            continue;
        }
        let in_window = parsed.iter().filter(|date| **date >= low && **date <= high).count();
        let spread: i64 = parsed.iter().map(|date| date.signed_duration_since(today).num_days().abs()).sum();
        let in_window = i64::try_from(in_window).unwrap_or(0);
        let score = (-in_window, spread);
        if best.is_none_or(|(_, best_window, best_spread)| score < (best_window, best_spread)) {
            best = Some((format, score.0, score.1));
        }
    }
    best.map(|(format, _, _)| vec![format.to_string()])
}

fn parse_time_with_format(value: &str, format: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(value, format).ok()
}

/// The hour of a clock written without minutes (`6pm`, `6 pm`), as 24-hour.
fn parse_hour_clock(value: &str) -> Option<NaiveTime> {
    static HOUR_CLOCK: OnceLock<Option<Regex>> = OnceLock::new();
    let regex = cached(&HOUR_CLOCK, r"^(\d{1,2})\s*(am|pm)$")?;
    let found = captures(regex, value)?;
    let hour: u32 = found.get(1)?.as_str().parse().ok()?;
    let pm = found.get(2)?.as_str().eq_ignore_ascii_case("pm");
    let hour = match (pm, hour) {
        (true, hour) if hour < 12 => hour + 12,
        (false, 12) => 0,
        (_, hour) => hour,
    };
    NaiveTime::from_hms_opt(hour, 0, 0)
}

/// Parses the clock shapes a provider writes (`6:45pm`, `6 pm`, `18:45`).
#[must_use]
pub fn parse_time_string(value: &str) -> Option<NaiveTime> {
    const FORMATS: [&str; 4] = ["%I:%M%p", "%I:%M %p", "%H:%M", "%H%M"];
    if let Some(time) = FORMATS.iter().find_map(|format| parse_time_with_format(value, format)) {
        return Some(time);
    }
    parse_hour_clock(value.trim())
}

/// Extracts a date with the custom date pattern (or separate month/day
/// patterns). The flag says whether the format was declared or learned.
#[must_use]
pub fn extract_date_with_custom_regex(
    text: &str,
    config: &CustomRegexConfig,
    today: NaiveDate,
) -> (Option<NaiveDate>, bool) {
    let format_known = config.learned_date_formats().is_some();
    if let Some(pattern) = config.date_pattern() {
        if let Some(found) = captures(pattern, text) {
            if let Some(value) = capture_text(&found, "date") {
                return (parse_date_string(&value, config.learned_date_formats(), today), format_known);
            }
            if let (Some(month), Some(day)) = (capture_text(&found, "month"), capture_text(&found, "day")) {
                if let (Some(month), Ok(day)) = (parse_month(&month), day.parse::<u32>()) {
                    let year = capture_text(&found, "year")
                        .and_then(|value| value.parse::<i32>().ok())
                        .map(|year| if year < 100 { year + if year < 50 { 2000 } else { 1900 } } else { year })
                        .unwrap_or_else(|| today.year());
                    if let Some(date) = NaiveDate::from_ymd_opt(year, month, day) {
                        return (Some(date), true);
                    }
                }
            }
            if let Some(value) =
                found.get(1).map(|value| value.as_str().trim().to_string()).filter(|value| !value.is_empty())
            {
                return (parse_date_string(&value, config.learned_date_formats(), today), format_known);
            }
        }
    }
    if let (Some(month_pattern), Some(day_pattern)) = (config.month_pattern(), config.day_pattern()) {
        let month_found = captures(month_pattern, text);
        let day_found = captures(day_pattern, text);
        if let (Some(month_found), Some(day_found)) = (month_found, day_found) {
            let month_value = capture_text(&month_found, "month")
                .or_else(|| month_found.get(1).map(|value| value.as_str().to_string()))
                .or_else(|| month_found.get(0).map(|value| value.as_str().to_string()));
            let day_value = capture_text(&day_found, "day")
                .or_else(|| day_found.get(1).map(|value| value.as_str().to_string()))
                .or_else(|| day_found.get(0).map(|value| value.as_str().to_string()));
            if let (Some(month_value), Some(day_value)) = (month_value, day_value) {
                if let (Some(month), Ok(day)) = (parse_month(month_value.trim()), day_value.trim().parse::<u32>()) {
                    if let Some(date) = NaiveDate::from_ymd_opt(today.year(), month, day) {
                        return (Some(date), true);
                    }
                }
            }
        }
    }
    (None, false)
}

/// Extracts a clock with the custom time pattern.
#[must_use]
pub fn extract_time_with_custom_regex(text: &str, config: &CustomRegexConfig) -> Option<NaiveTime> {
    let pattern = config.time_pattern()?;
    let found = captures(pattern, text)?;
    if let Some(value) = capture_text(&found, "time") {
        if let Some(time) = parse_time_string(&value) {
            return Some(time);
        }
    }
    if let Some(hour) = capture_text(&found, "hour").and_then(|value| value.parse::<u32>().ok()) {
        let minute = capture_text(&found, "minute").and_then(|value| value.parse::<u32>().ok()).unwrap_or(0);
        let hour = match capture_text(&found, "ampm").map(|value| value.to_uppercase()).as_deref() {
            Some("PM") if hour < 12 => hour + 12,
            Some("AM") if hour == 12 => 0,
            _ => hour,
        };
        return NaiveTime::from_hms_opt(hour, minute, 0);
    }
    found.get(1).map(|value| value.as_str().trim()).and_then(parse_time_string)
}

/// Extracts a league code with the custom league pattern.
#[must_use]
pub fn extract_league_with_custom_regex(text: &str, config: &CustomRegexConfig) -> Option<String> {
    let pattern = config.league_pattern()?;
    let found = captures(pattern, text)?;
    if let Some(league) = capture_text(&found, "league") {
        return Some(league.to_lowercase());
    }
    found.get(1).map(|value| value.as_str().trim().to_lowercase()).filter(|value| !value.is_empty())
}

// =============================================================================
// PLACEHOLDERS AND SEPARATORS
// =============================================================================

/// Whether the stream name is filler with no event information.
#[must_use]
pub fn is_placeholder(text: &str, keywords: &DetectionKeywords) -> bool {
    if text.is_empty() {
        return true;
    }
    let lowered = text.trim().to_lowercase();
    if keywords.is_placeholder(&lowered) {
        return true;
    }
    static DIGITS: OnceLock<Option<Regex>> = OnceLock::new();
    is_match(&DIGITS, r"^[\d\s\-:]+$", &lowered)
}

/// ASCII-lowercases `text` without changing any byte length, so a position
/// found in the folded copy slices the original correctly even when the name
/// carries non-ASCII characters (`to_lowercase` can change byte lengths).
fn ascii_fold(text: &str) -> String { text.chars().map(|character| character.to_ascii_lowercase()).collect() }

/// The next character boundary at or after `index`, so a scan that advanced
/// into the middle of a multi-byte character resumes cleanly.
fn advance_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Finds the matchup separator: the first configured one whose right side is
/// not only date/time material.
///
/// A datetime-only right side is skipped and the scan continues, so
/// `<title> @ Sep 11 12:00 PM ET` finds no separator, while
/// `Ohio State at Wisconsin Fri @ Sep 11` still splits at ` at `.
#[must_use]
pub fn find_game_separator(text: &str, keywords: &DetectionKeywords) -> Option<(String, usize)> {
    if text.is_empty() {
        return None;
    }
    let lowered = ascii_fold(text);
    for separator in keywords.separators() {
        let needle = separator.to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        let mut start = 0;
        while let Some(offset) = lowered.get(start..).and_then(|rest| rest.find(&needle)) {
            let position = start + offset;
            let after = position + separator.len();
            if text.is_char_boundary(after) && !is_datetime_tail(text.get(after..).unwrap_or_default()) {
                return Some((separator.clone(), position));
            }
            start = advance_boundary(text, position + 1);
        }
    }
    None
}

fn is_substantial(side: Option<&str>) -> bool {
    let Some(side) = side else { return false };
    let count = side.chars().count();
    if count >= 3 {
        return true;
    }
    count == 2 && side.is_ascii() && side.chars().all(|character| character.is_ascii_alphabetic())
}

/// Splits the text at `separator` and cleans both sides.
#[must_use]
pub fn extract_teams_from_separator(
    text: &str,
    separator: &str,
    position: usize,
    keywords: &DetectionKeywords,
) -> (Option<String>, Option<String>) {
    let Some(left) = text.get(..position) else { return (None, None) };
    let Some(right) = text.get(position + separator.len()..) else { return (None, None) };
    let mut team1 = Some(clean_team_name(left, false, keywords)).filter(|value| !value.is_empty());
    let mut team2 = Some(clean_team_name(right, true, keywords)).filter(|value| !value.is_empty());

    // A show label before the matchup is not the first team; the segment right
    // before the separator is. A pipe on the second side may carry useful feed
    // or venue metadata, so it is kept there.
    if let Some(value) = &team1 {
        if value.contains('|') {
            if let Some((_, last)) = value.rsplit_once('|') {
                let last = last.trim();
                if is_substantial(Some(last)) {
                    team1 = Some(last.to_string());
                }
            }
        }
    }
    if !is_substantial(team1.as_deref()) {
        team1 = None;
    }
    if !is_substantial(team2.as_deref()) {
        team2 = None;
    }
    (team1, team2)
}

// =============================================================================
// TEAM NAME CLEANING
// =============================================================================

const ROUND_PATTERN: &str = r"(?x)
    \s*\(
    (?:
        (?:Round|Rd|Rnd|R)\s*\d+\w*  |
        \d+(?:st|nd|rd|th)?\s*(?:Round|Rd|Leg)  |
        (?:First|Second|Third|Fourth|Fifth)\s*(?:Round|Leg)  |
        (?:Group|Grp|Gr)\s*\w*  |
        (?:Matchday|MD|Week|Wk)\s*\d*  |
        (?:Leg|Game)\s*(?:One|Two|\d+)  |
        (?:Quarter|Semi|Half)?-?(?:Final|Finals)  |
        (?:QF|SF|F)  |
        (?:Play-?off|Play-?offs)  |
        (?:Qualifying|Qual|Q)\d*  |
        (?:Prelim|Preliminary)  |
        (?:1H|2H|OT|ET)  |
        (?:Live|LIVE|Replay|Encore)
    )
    \s*\)
";

/// Cleans one side of a matchup: metadata, channel labels, league tags, round
/// markers, quality tags and broadcast indicators are removed.
#[must_use]
pub fn clean_team_name(name: &str, is_team2: bool, keywords: &DetectionKeywords) -> String {
    if name.is_empty() {
        return String::new();
    }
    static NEWLINES: OnceLock<Option<Regex>> = OnceLock::new();
    static MASKS: OnceLock<Option<Regex>> = OnceLock::new();
    static EMPTY_PARENS: OnceLock<Option<Regex>> = OnceLock::new();
    static TZ_TAIL: OnceLock<Option<Regex>> = OnceLock::new();
    static LONE_TZ: OnceLock<Option<Regex>> = OnceLock::new();
    static TRAILING_PUNCT: OnceLock<Option<Regex>> = OnceLock::new();
    static CHANNEL_SUFFIX: OnceLock<Option<Regex>> = OnceLock::new();
    static GENDER: OnceLock<Option<Regex>> = OnceLock::new();
    static LEADING_QUALITY: OnceLock<Option<Regex>> = OnceLock::new();
    static TRAILING_QUALITY: OnceLock<Option<Regex>> = OnceLock::new();
    static CAM_TAIL: OnceLock<Option<Regex>> = OnceLock::new();
    static NETWORK_TAIL: OnceLock<Option<Regex>> = OnceLock::new();
    static ROUNDS: OnceLock<Option<Regex>> = OnceLock::new();
    static CHANNEL_DASH: OnceLock<Option<Regex>> = OnceLock::new();
    static CHANNEL_COLON: OnceLock<Option<Regex>> = OnceLock::new();
    static CHANNEL_NUMBER: OnceLock<Option<Regex>> = OnceLock::new();
    static TOUR_TITLE: OnceLock<Option<Regex>> = OnceLock::new();
    static SHOW_PREFIX: OnceLock<Option<Regex>> = OnceLock::new();
    static SHOW_PREFIX_BARE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEAGUE_PREFIX: OnceLock<Option<Regex>> = OnceLock::new();
    static WINDOW_PREFIX: OnceLock<Option<Regex>> = OnceLock::new();
    static WINDOW_LABEL: OnceLock<Option<Regex>> = OnceLock::new();
    static LEADING_PUNCT: OnceLock<Option<Regex>> = OnceLock::new();
    static CLOCK_PREFIX: OnceLock<Option<Regex>> = OnceLock::new();
    static TEAM2_CHANNEL: OnceLock<Option<Regex>> = OnceLock::new();

    let mut value = sub(&NEWLINES, r"[\r\n]+", name, " ");
    if let Some((head, _)) = value.split_once(" // ") {
        value = head.to_string();
    }
    value = sub(&MASKS, r"\b(?:DATE|TIME)_MASK\b", &value, "");
    value = sub(&EMPTY_PARENS, r"\(\s*[\s:\-]*\d{0,2}\s*\)", &value, "");

    if is_team2 && value.contains(':') {
        let stripped = sub(
            &TEAM2_CHANNEL,
            r"^(?:(?:\d+|(?:NFL\s+(?:Game\s+Pass|Red\s*Zone)|MNF\s+Playbook|ESPN\+?|DAZN|Peacock|Paramount\+?|Sky\s+Sports|TSN)(?:\s*\d+)?)\s*:\s*)+",
            value.trim_start(),
            "",
        );
        value = stripped;
        if let Some((head, _)) = value.split_once(':') {
            let head = head.trim();
            if is_substantial(Some(head)) {
                value = head.to_string();
            }
        }
    }

    value = sub(&TZ_TAIL, r"\s*@\s*[A-Z]{2,4}T?\s*$", &value, "");
    value = sub(&LONE_TZ, r"^(E|P|C|M)(S|D)?T$", &value, "");
    value = sub(&TRAILING_PUNCT, r"[\s\-:.,@]+$", &value, "");
    value = sub(&CHANNEL_SUFFIX, r"\s*[\(\[]\d+[\)\]]\s*$", &value, "");
    value = sub(&GENDER, r"\s*\((?:W|M|F|Women|Men|Fem[ei]nin[oa]|Masculin[oa])\)", &value, "");
    value = sub(&LEADING_QUALITY, &format!(r"^\s*(?:[\(\[]?\s*{QUALITY_TOKEN}\s*[\)\]]?\s*)+(?=\S)"), &value, "");
    value = sub(&TRAILING_QUALITY, &format!(r"(?:\s*\|)?(?:\s*[\(\[]?\s*{QUALITY_TOKEN}\s*[\)\]]?)+\s*$"), &value, "");
    value = sub(&CAM_TAIL, r"\s+\bCAM\s*\d+\b\s*$", &value, "");
    value =
        sub(&NETWORK_TAIL, r"\s*\((CBS|FOX|ABC|NBC|ESPN|ESPN2|TNT|TBS|FS1|FS2|NBCSN|USA|PEACOCK)\)\s*$", &value, "");
    value = sub(&ROUNDS, ROUND_PATTERN, &value, "");

    if value.contains('|') {
        let mut parts = value.split('|');
        let first = parts.next().unwrap_or_default().trim().to_string();
        let rest = parts.collect::<Vec<_>>().join("|").trim().to_string();
        let first_is_league = detect_league_hint(&format!("{first}:"), keywords).is_some();
        let first_is_sport = detect_sport_hint(&first, keywords).is_some();
        static PROVIDER: OnceLock<Option<Regex>> = OnceLock::new();
        let first_is_provider = is_match(&PROVIDER, r"^[A-Z]{2,3}\s*\(.*\d+\)$", &first);
        static MASK_WORD: OnceLock<Option<Regex>> = OnceLock::new();
        static TZ_WORD: OnceLock<Option<Regex>> = OnceLock::new();
        static PUNCT: OnceLock<Option<Regex>> = OnceLock::new();
        let mut first_stripped = sub(&MASK_WORD, r"\b(?:DATE|TIME)_MASK\b", &first, "");
        first_stripped = sub(&TZ_WORD, r"\b[ECPM][SD]?T\b", &first_stripped, "");
        first_stripped = sub(&PUNCT, r"[\s\-:.,]+", &first_stripped, " ").trim().to_string();
        let first_is_datetime_noise = first_stripped.chars().count() < 3;

        if first_is_league || first_is_sport || first_is_datetime_noise || first_is_provider {
            value = match rest.rsplit(':').next() {
                Some(after) if rest.contains(':') => {
                    let after = after.trim();
                    if after.chars().count() >= 3 {
                        after.to_string()
                    } else {
                        rest
                    }
                }
                _ => rest,
            };
        }
    }

    value = sub(&CHANNEL_DASH, r"^\d+\s*-\s*", &value, "");
    value = sub(&CHANNEL_COLON, r"^\d+\s*:\s*", &value, "");
    value = sub(&CHANNEL_NUMBER, r"^\d{1,2}\s+(?!-\s*)", &value, "");

    if !is_team2 {
        // "New Zealand tour of Australia 2026-27 - 3rd Test - Australia": the tour
        // title names both teams, so it must not stay in front of the first one.
        value = sub(&TOUR_TITLE, r"^.*\btour of\b.*\s-\s+", &value, "");
        value = sub(&SHOW_PREFIX, r"^[A-Za-z][A-Za-z\s+]*\d*:\s*", &value, "");
        let mut previous = String::new();
        while previous != value {
            previous = value.clone();
            value = sub(&SHOW_PREFIX_BARE, r"^[A-Z][A-Za-z\s]+:\s*", &value, "");
        }
    }

    value = sub(&LEAGUE_PREFIX, r"^(NFL|NBA|MLB|NHL|MLS|NCAAF|NCAAB|NCAAW|WNBA|EPL|UCL|UFC|MMA)\s+", &value, "");
    value = sub(&CHANNEL_NUMBER, r"^\d{1,2}\s+(?!-\s*)", &value, "");
    value = sub(&WINDOW_PREFIX, r"^(?:LIVE\s+)?\d{1,2}\s*-\s*", &value, "");
    value =
        sub(&WINDOW_LABEL, r"^(?:TNF|SNF|MNF)\b(?:\s+(?:TIME_MASK|\d{1,2}(?::\d{2})?\s*(?:AM|PM)))?\s+", &value, "");
    value = sub(&LEADING_PUNCT, r"^[\s\-:.,]+", &value, "");
    value = sub(&CLOCK_PREFIX, r"^\s*\d{1,2}(?::\d{2})?\s*(?:AM|PM)\s*", &value, "");
    value.trim().to_string()
}

// =============================================================================
// LEAGUE AND SPORT HINTS
// =============================================================================

/// Detects the league a stream name points at, retrying once on a de-bracketed
/// copy because providers wrap the league tag (`US (MLB) Mariners`).
#[must_use]
pub fn detect_league_hint(text: &str, keywords: &DetectionKeywords) -> Option<Hint> {
    if text.is_empty() {
        return None;
    }
    if let Some(hint) = keywords.detect_league(text) {
        return Some(hint);
    }
    static BRACKETS: OnceLock<Option<Regex>> = OnceLock::new();
    let brackets = cached(&BRACKETS, r"[()\[\]{}]")?;
    let debracketed = brackets.replace_all(text, " ");
    if debracketed.as_ref() == text {
        return None;
    }
    keywords.detect_league(&debracketed)
}

fn hint_from(values: Vec<String>) -> Hint {
    match values.len() {
        1 => Hint::One(values.into_iter().next().unwrap_or_default()),
        _ => Hint::Many(values),
    }
}

/// Narrows an umbrella hint with the gender markers in the stream name.
#[must_use]
pub fn narrow_by_gender(leagues: &Hint, stream_name: &str) -> Hint {
    static WOMEN: OnceLock<Option<Regex>> = OnceLock::new();
    static MEN: OnceLock<Option<Regex>> = OnceLock::new();
    static WOMEN_LEAGUE: OnceLock<Option<Regex>> = OnceLock::new();
    static MEN_LEAGUE: OnceLock<Option<Regex>> = OnceLock::new();
    let has_women = is_match(&WOMEN, r"\(W\)|\(F\)|\bWomen|\bfem[ei]nin[oa]\b", stream_name);
    let has_men = !has_women && is_match(&MEN, r"\(M\)|\bMen(?:'s|s)?\b|\bmasculin[oa]\b", stream_name);
    if !has_women && !has_men {
        return leagues.clone();
    }
    let values: Vec<String> = leagues.iter().map(str::to_string).collect();
    if has_women {
        let women: Vec<String> =
            values.into_iter().filter(|league| is_match(&WOMEN_LEAGUE, r"\bwomens?\b", league)).collect();
        if !women.is_empty() {
            return hint_from(women);
        }
    } else {
        let men: Vec<String> =
            values.into_iter().filter(|league| is_match(&MEN_LEAGUE, r"\bmens?\b", league)).collect();
        if !men.is_empty() {
            return hint_from(men);
        }
    }
    leagues.clone()
}

/// Detects the sport a stream name points at.
#[must_use]
pub fn detect_sport_hint(text: &str, keywords: &DetectionKeywords) -> Option<Hint> {
    if text.is_empty() {
        return None;
    }
    keywords.detect_sport(text)
}

// =============================================================================
// EVENT CARDS, RACING, TENNIS
// =============================================================================

/// Whether the stream is a combat-sports card.
#[must_use]
pub fn is_event_card(text: &str, league_event_type: Option<EventType>, keywords: &DetectionKeywords) -> bool {
    if text.is_empty() {
        return false;
    }
    if league_event_type == Some(EventType::EventCard) {
        return true;
    }
    keywords.detect_event_type(text) == Some("EVENT_CARD")
}

const RACING_LEAGUE_HINTS: [&str; 9] =
    ["f1", "f1-jolpica", "nascar-cup", "nascar-xfinity", "nascar-truck", "indycar", "motogp", "imsa", "wec"];

/// The league codes that read as racing by name alone.
#[must_use]
pub fn racing_league_hints() -> &'static [&'static str] { &RACING_LEAGUE_HINTS }

/// Whether the stream belongs to a racing league.
#[must_use]
pub fn is_racing(
    league_event_type: Option<EventType>,
    league_hint: Option<&Hint>,
    sport_hint: Option<&Hint>,
    event_league_sport: Option<&str>,
) -> bool {
    if league_event_type == Some(EventType::Event) && matches!(event_league_sport, None | Some("racing")) {
        return true;
    }
    if let Some(single) = league_hint.and_then(Hint::as_single) {
        if RACING_LEAGUE_HINTS.contains(&single) {
            return true;
        }
    }
    sport_hint.is_some_and(|hint| hint.eq_ignore_case("racing"))
}

/// Whether the text names a motorsports series (or a Grand Prix).
#[must_use]
pub fn has_racing_text_evidence(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    static EVIDENCE: OnceLock<Option<Regex>> = OnceLock::new();
    is_match(
        &EVIDENCE,
        r"\b(?:formula\s*[123e]|f1|nascar|indycar|indy\s*(?:500|nxt)|motogp|moto\s*[23]|grand\s+prix|imsa|supercross|motocross|wec|world\s+endurance)\b",
        text,
    )
}

struct RacingSignature {
    regex: Regex,
    leagues: &'static [&'static str],
}

fn racing_signatures() -> &'static [RacingSignature] {
    static SIGNATURES: OnceLock<Vec<RacingSignature>> = OnceLock::new();
    SIGNATURES.get_or_init(|| {
        let specs: [(&str, &'static [&'static str]); 9] = [
            (r"\b(?:formula\s*1|f1)\b", &["f1", "f1-jolpica"]),
            (r"\b(?:formula\s*[23e]|f[23]|f1\s*academy|f1a)\b", &["formula-feeder"]),
            (r"\bnascar\b", &["nascar-cup", "nascar-xfinity", "nascar-truck"]),
            (r"\b(?:indycar|indy\s*(?:500|nxt))\b", &["indycar"]),
            (r"\bmotogp\b", &["motogp"]),
            (r"\bmoto\s*[23]\b", &["moto-feeder"]),
            (r"\bimsa\b", &["imsa"]),
            (r"\b(?:wec|world\s+endurance)\b", &["wec"]),
            (r"\b(?:supercross|motocross)\b", &["supercross"]),
        ];
        specs
            .into_iter()
            .filter_map(|(pattern, leagues)| Some(RacingSignature { regex: compile_ci(pattern)?, leagues }))
            .collect()
    })
}

const FEEDER_PARENTS: [(&str, &[&str]); 2] = [("formula-feeder", &["f1", "f1-jolpica"]), ("moto-feeder", &["motogp"])];

/// The NASCAR series league codes the text names by their own words.
#[must_use]
pub fn detect_nascar_series(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    static PATTERNS: [OnceLock<Option<Regex>>; 3] = [const { OnceLock::new() }; 3];
    let specs: [(&str, &str); 3] = [
        ("nascar-cup", r"\b(?:cup\s+series|nascar\s+cup)\b"),
        ("nascar-xfinity", r"\b(?:o\W?reilly(?!\s+auto\s+parts\s+\d)|xfinity(?!\s+\d)|orap)\b"),
        ("nascar-truck", r"\b(?:trucks?|craftsman(?!\s+\d))\b"),
    ];
    specs
        .iter()
        .zip(PATTERNS.iter())
        .filter(|((_, pattern), cell)| is_match(cell, pattern, text))
        .map(|((league, _), _)| (*league).to_string())
        .collect()
}

/// The league codes of the racing series the text explicitly names.
///
/// `None` means no specific series is named and the stream stays unscoped, not
/// that it is not racing.
#[must_use]
pub fn detect_racing_series_leagues(text: &str) -> Option<Vec<String>> {
    if text.is_empty() {
        return None;
    }
    let mut hits: Vec<String> = Vec::new();
    for signature in racing_signatures() {
        if signature.regex.is_match(text).unwrap_or(false) {
            hits.extend(signature.leagues.iter().map(|league| (*league).to_string()));
        }
    }
    for (feeder, parents) in FEEDER_PARENTS {
        if hits.iter().any(|hit| hit == feeder) {
            hits.retain(|hit| !parents.contains(&hit.as_str()));
        }
    }
    if hits.is_empty() {
        None
    } else {
        Some(hits)
    }
}

const TENNIS_LEAGUE_HINTS: [&str; 2] = ["atp", "wta"];

/// Whether the stream belongs to a tennis league.
#[must_use]
pub fn is_tennis(
    league_event_type: Option<EventType>,
    league_hint: Option<&Hint>,
    sport_hint: Option<&Hint>,
    event_league_sport: Option<&str>,
) -> bool {
    if league_event_type == Some(EventType::Event) && event_league_sport == Some("tennis") {
        return true;
    }
    if let Some(single) = league_hint.and_then(Hint::as_single) {
        if TENNIS_LEAGUE_HINTS.contains(&single) {
            return true;
        }
    }
    sport_hint.is_some_and(|hint| hint.eq_ignore_case("tennis"))
}

/// Extracts the card identifier (`UFC 315`, `PFL 5`, `BOXING_EVENT`).
#[must_use]
pub fn extract_event_card_hint(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    static UFC: OnceLock<Option<Regex>> = OnceLock::new();
    static ORG: OnceLock<Option<Regex>> = OnceLock::new();
    if let Some(regex) = cached(&UFC, r"\b(ufc\s*(?:fn|fight\s*night)?\s*\d+)\b") {
        if let Some(found) = captures(regex, text) {
            if let Some(value) = found.get(1) {
                return Some(value.as_str().to_uppercase().replace("  ", " "));
            }
        }
    }
    if let Some(regex) = cached(&ORG, r"\b((?:pfl|lfa|bellator|one\s*fc)\s*\d+)\b") {
        if let Some(found) = captures(regex, text) {
            if let Some(value) = found.get(1) {
                return Some(value.as_str().to_uppercase());
            }
        }
    }
    let lowered = text.to_lowercase();
    const BOXING: [&str; 8] =
        ["boxing", "pbc", "premier boxing", "top rank", "matchroom", "golden boy", "showtime boxing", "dazn boxing"];
    if BOXING.iter().any(|keyword| lowered.contains(keyword)) {
        return Some("BOXING_EVENT".to_string());
    }
    None
}

/// Detects the card segment the stream names.
#[must_use]
pub fn detect_card_segment(text: &str, keywords: &DetectionKeywords) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    keywords.detect_card_segment(text).map(str::to_string)
}

/// Whether the stream is combat-sports content that is not a fight card.
#[must_use]
pub fn is_combat_sports_excluded(text: &str, keywords: &DetectionKeywords) -> bool {
    if text.is_empty() {
        return false;
    }
    keywords.is_excluded(text)
}

/// Extracts the two fighters from a card stream.
#[must_use]
pub fn extract_fighters_from_event_card(text: &str, keywords: &DetectionKeywords) -> (Option<String>, Option<String>) {
    if text.is_empty() {
        return (None, None);
    }
    if let Some((separator, position)) = find_game_separator(text, keywords) {
        let (team1, team2) = extract_teams_from_separator(text, &separator, position, keywords);
        let fighter1 = team1.and_then(|name| clean_fighter_name(&name, keywords));
        let fighter2 = team2.and_then(|name| clean_fighter_name(&name, keywords));
        if fighter1.is_some() || fighter2.is_some() {
            return (fighter1, fighter2);
        }
    }
    (None, None)
}

/// Cleans one fighter name: segment suffixes and promotion prefixes go.
#[must_use]
pub fn clean_fighter_name(name: &str, keywords: &DetectionKeywords) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let mut value = name.to_string();
    for (pattern, _) in keywords.card_segment_patterns() {
        value = pattern.replace_all(&value, "").into_owned();
    }
    static EMPTY_PARENS: OnceLock<Option<Regex>> = OnceLock::new();
    static NUMBERED: OnceLock<Option<Regex>> = OnceLock::new();
    static PROMOTION: OnceLock<Option<Regex>> = OnceLock::new();
    static CHANNEL: OnceLock<Option<Regex>> = OnceLock::new();
    static CLOCK: OnceLock<Option<Regex>> = OnceLock::new();
    static NOISE: OnceLock<Option<Regex>> = OnceLock::new();
    static TRAILING: OnceLock<Option<Regex>> = OnceLock::new();
    static LEADING: OnceLock<Option<Regex>> = OnceLock::new();
    value = sub(&EMPTY_PARENS, r"\(\s*\)", &value, "");
    value = sub(&NUMBERED, r"^(?:(?:ufc|pfl|lfa|bellator)\s+)?\d+\s*[-:]?\s*", &value, "");
    value = sub(&PROMOTION, r"^(?:ufc|pfl|lfa|bellator)\s+", &value, "");
    value = sub(&CHANNEL, r"^live\s+event\s+\d+\s*[-:]\s*", &value, "");
    value = sub(&CLOCK, r"^\d{1,2}\s*(?:AM|PM)\s*", &value, "");
    value = sub(&NOISE, r"^(?:main\s+english|english|prelims?)\s*:?\s*", &value, "");
    value = sub(&TRAILING, r"[\s\-:]+$", &value, "");
    value = sub(&LEADING, r"^[\s\-:]+", &value, "");
    let value = value.trim();
    if value.chars().count() < 2 {
        None
    } else {
        Some(value.to_string())
    }
}

/// Removes the holes a stripped badge leaves behind: empty brackets,
/// separator runs, and separators at the ends. A run of slashes collapses to
/// ` // `, the channel delimiter the team cleaning cuts at; collapsing it to a
/// single `/` would keep the channel in the team name. Other runs keep their
/// first separator.
fn feed_badge_cleanup(text: &str) -> String {
    static EMPTY_BRACKETS: OnceLock<Option<Regex>> = OnceLock::new();
    static SLASH_RUN: OnceLock<Option<Regex>> = OnceLock::new();
    static DEBRIS: OnceLock<Option<Regex>> = OnceLock::new();
    let text = sub(&EMPTY_BRACKETS, r"[\(\[]\s*[\)\]]", text, " ");
    let text = sub(&SLASH_RUN, r"\s*(?:/\s*){2,}", &text, " // ");
    let text = sub(&DEBRIS, r"(\s*[-|:;•·–—])(?:\s*[-|:;/•·–—])+\s*", &text, "$1 ");
    let text = text.trim().trim_matches(|c: char| c.is_whitespace() || "-|:;/_•·–—".contains(c));
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strips a built-in badge: a side word with a feed noun, a side word alone
/// in brackets, or a side word alone at either end behind a separator.
/// A plain side word inside the name is not a badge.
fn strip_builtin_feed_badge(text: &str) -> Option<(String, FeedSide)> {
    static HOME_COMBO: OnceLock<Option<Regex>> = OnceLock::new();
    static AWAY_COMBO: OnceLock<Option<Regex>> = OnceLock::new();
    static HOME_BRACKET: OnceLock<Option<Regex>> = OnceLock::new();
    static AWAY_BRACKET: OnceLock<Option<Regex>> = OnceLock::new();
    static HOME_START: OnceLock<Option<Regex>> = OnceLock::new();
    static HOME_END: OnceLock<Option<Regex>> = OnceLock::new();
    static AWAY_START: OnceLock<Option<Regex>> = OnceLock::new();
    static AWAY_END: OnceLock<Option<Regex>> = OnceLock::new();
    let feed_noun = r"(?:feed|broadcast|call|commentary|stream)";
    let patterns: [(&OnceLock<Option<Regex>>, String, FeedSide); 8] = [
        (&HOME_COMBO, format!(r"\bhome[\s\-_/]+(?:team[\s\-_/]+)?{feed_noun}\b"), FeedSide::Home),
        (
            &AWAY_COMBO,
            format!(r"\b(?:away|visitors?|visiting|road)[\s\-_/]+(?:team[\s\-_/]+)?{feed_noun}\b"),
            FeedSide::Away,
        ),
        (&HOME_BRACKET, r"[\(\[]\s*home\s*[\)\]]".to_string(), FeedSide::Home),
        (&AWAY_BRACKET, r"[\(\[]\s*away\s*[\)\]]".to_string(), FeedSide::Away),
        (&HOME_START, r"^\s*home(?:\s*[-|:;/•·–—])+\s*".to_string(), FeedSide::Home),
        (&HOME_END, r"(?:\s*[-|:;/•·–—])+\s*home\s*$".to_string(), FeedSide::Home),
        (&AWAY_START, r"^\s*away(?:\s*[-|:;/•·–—])+\s*".to_string(), FeedSide::Away),
        (&AWAY_END, r"(?:\s*[-|:;/•·–—])+\s*away\s*$".to_string(), FeedSide::Away),
    ];
    for (cell, pattern, side) in &patterns {
        let Some(regex) = cached(cell, pattern) else { continue };
        if regex.is_match(text).unwrap_or(false) {
            let cleaned = regex.replace_all(text, "").into_owned();
            return Some((feed_badge_cleanup(&cleaned), *side));
        }
    }
    None
}

/// Detects a home/away feed badge, removes it, and reports which side it names.
///
/// Custom terms match as whole terms first. The built-in patterns run next,
/// also without custom terms, so the side is known for ordering rules too.
#[must_use]
pub fn detect_and_strip_feed_hint(
    text: &str,
    home_terms: &[String],
    away_terms: &[String],
) -> (String, Option<FeedSide>) {
    for (terms, side) in [(home_terms, FeedSide::Home), (away_terms, FeedSide::Away)] {
        for term in terms {
            // The text is normalized before this runs, accents included, so the
            // configured term goes through the same normalization as the names.
            let term = normalizer::translate_cities(term.trim());
            let term = term.trim();
            if term.is_empty() {
                continue;
            }
            let pattern = format!(r"\b{}\b", fancy_regex::escape(term));
            let Some(regex) = compile_ci(&pattern) else { continue };
            if regex.is_match(text).unwrap_or(false) {
                let cleaned = regex.replace_all(text, "").into_owned();
                return (feed_badge_cleanup(&cleaned), Some(side));
            }
        }
    }
    match strip_builtin_feed_badge(text) {
        Some((cleaned, side)) => (cleaned, Some(side)),
        None => (text.to_string(), None),
    }
}

// =============================================================================
// CLASSIFICATION CASCADE
// =============================================================================

struct Context<'a> {
    stream_name: &'a str,
    text: String,
    normalized: NormalizedStream,
    league_event_type: Option<EventType>,
    event_league_sport: Option<&'a str>,
    custom_regex: Option<&'a CustomRegexConfig>,
    league_hint: Option<Hint>,
    sport_hint: Option<Hint>,
    feed_hint: Option<FeedSide>,
    feed_team_hint: Option<String>,
    keywords: &'a DetectionKeywords,
}

impl Context<'_> {
    fn result(&self, category: StreamCategory) -> ClassifiedStream {
        ClassifiedStream {
            category,
            normalized: self.normalized.clone(),
            team1: None,
            team2: None,
            separator_found: None,
            event_hint: None,
            card_segment: None,
            league_hint: self.league_hint.clone(),
            sport_hint: self.sport_hint.clone(),
            custom_regex_used: false,
            feed_hint: self.feed_hint,
            feed_team_hint: self.feed_team_hint.clone(),
            feed_text: self.text.clone(),
            matchup_split: None,
        }
    }
}

fn is_combat_sport_hint(sport: &str) -> bool {
    sport.eq_ignore_ascii_case("mma") || sport.eq_ignore_ascii_case("boxing")
}

fn classify_event_card(ctx: &Context<'_>) -> Option<ClassifiedStream> {
    let sport_blocks = match &ctx.sport_hint {
        Some(hint) if ctx.league_event_type != Some(EventType::EventCard) => match hint {
            Hint::One(sport) => !is_combat_sport_hint(sport),
            Hint::Many(sports) => !sports.iter().any(|sport| is_combat_sport_hint(sport)),
        },
        _ => false,
    };
    if sport_blocks || !is_event_card(&ctx.text, ctx.league_event_type, ctx.keywords) {
        return None;
    }

    let mut event_hint = extract_event_card_hint(&ctx.text);
    let card_segment = detect_card_segment(ctx.stream_name, ctx.keywords);
    let mut custom_regex_used = false;

    let (mut fighter1, mut fighter2) = (None, None);
    if let Some(config) = ctx.custom_regex {
        if config.fighters_enabled() {
            let (first, second, success) = extract_fighters_with_custom_regex(ctx.stream_name, config);
            if success {
                custom_regex_used = true;
                fighter1 = first;
                fighter2 = second;
            }
        }
    }
    if fighter1.is_none() && fighter2.is_none() {
        (fighter1, fighter2) = extract_fighters_from_event_card(&ctx.text, ctx.keywords);
    }
    if let Some(config) = ctx.custom_regex {
        if config.event_name_enabled() {
            if let Some(name) = extract_event_name_with_custom_regex(ctx.stream_name, config) {
                event_hint = Some(name);
                custom_regex_used = true;
            }
        }
    }

    let mut result = ctx.result(StreamCategory::EventCard);
    result.team1 = fighter1;
    result.team2 = fighter2;
    result.event_hint = event_hint;
    result.card_segment = card_segment;
    result.custom_regex_used = custom_regex_used;
    Some(result)
}

fn classify_racing_event(ctx: &Context<'_>) -> Option<ClassifiedStream> {
    if !is_racing(ctx.league_event_type, ctx.league_hint.as_ref(), ctx.sport_hint.as_ref(), ctx.event_league_sport) {
        return None;
    }

    let mut has_team_pattern = false;
    if let Some((separator, position)) = find_game_separator(&ctx.text, ctx.keywords) {
        let (team1, team2) = extract_teams_from_separator(&ctx.text, &separator, position, ctx.keywords);
        if team1.is_some() || team2.is_some() {
            let left = ctx.text.get(..position).unwrap_or_default().trim();
            let at_separator = separator.trim() == "at" || separator.trim() == "@";
            let multi_word_left = team1.as_ref().is_some_and(|team| team.split_whitespace().count() > 1);
            has_team_pattern = !(at_separator && (multi_word_left || has_racing_text_evidence(left)));
        }
    }
    let hint_disagrees = ctx.sport_hint.as_ref().is_some_and(|hint| !hint.eq_ignore_case("racing"));
    if has_team_pattern || hint_disagrees {
        return None;
    }

    let mut result = ctx.result(StreamCategory::RacingEvent);
    result.event_hint = Some(ctx.text.clone());
    Some(result)
}

fn comma_form_pattern() -> Option<&'static Regex> {
    static COMMA: OnceLock<Option<Regex>> = OnceLock::new();
    cached(&COMMA, r"[^\W\d_][\w'.-]*\s*,\s*[^\W\d_]")
}

fn extract_comma_form_players(text: &str, keywords: &DetectionKeywords) -> Option<(String, String)> {
    let (left, right) = text.split_once(" - ")?;
    let left = left.rsplit(':').next().unwrap_or_default();
    let comma = comma_form_pattern()?;
    if !comma.is_match(left).unwrap_or(false) || !comma.is_match(right).unwrap_or(false) {
        return None;
    }
    let team1 = clean_team_name(left, false, keywords);
    let team2 = clean_team_name(right, false, keywords);
    if team1.is_empty() || team2.is_empty() {
        return None;
    }
    Some((team1, team2))
}

fn classify_tennis_match(ctx: &Context<'_>) -> Option<ClassifiedStream> {
    if !is_tennis(ctx.league_event_type, ctx.league_hint.as_ref(), ctx.sport_hint.as_ref(), ctx.event_league_sport) {
        return None;
    }

    if let Some(config) = ctx.custom_regex {
        if config.teams_enabled() {
            let (team1, team2, success) = extract_teams_with_custom_regex(ctx.stream_name, config);
            if success {
                let mut result = ctx.result(StreamCategory::TennisMatch);
                result.team1 = team1;
                result.team2 = team2;
                result.separator_found = Some("custom_regex".to_string());
                result.custom_regex_used = true;
                return Some(result);
            }
        }
    }

    if let Some((separator, position)) = find_game_separator(&ctx.text, ctx.keywords) {
        let (team1, team2) = extract_teams_from_separator(&ctx.text, &separator, position, ctx.keywords);
        let at_separator = separator.trim() == "at" || separator.trim() == "@";
        let tournament_label = team1.as_ref().is_some_and(|team| team.split_whitespace().count() > 1);
        if team1.is_some() && team2.is_some() && !(at_separator && tournament_label) {
            let mut result = ctx.result(StreamCategory::TennisMatch);
            result.team1 = team1;
            result.team2 = team2;
            result.separator_found = Some(separator);
            return Some(result);
        }
    }

    if let Some((team1, team2)) = extract_comma_form_players(&ctx.text, ctx.keywords) {
        let mut result = ctx.result(StreamCategory::TennisMatch);
        result.team1 = Some(team1);
        result.team2 = Some(team2);
        result.separator_found = Some(" - ".to_string());
        return Some(result);
    }

    let mut result = ctx.result(StreamCategory::TennisMatch);
    result.event_hint = Some(ctx.text.clone());
    Some(result)
}

fn classify_teams_custom_regex(ctx: &Context<'_>) -> Option<ClassifiedStream> {
    let config = ctx.custom_regex?;
    if !config.teams_enabled() {
        return None;
    }
    let (team1, team2, success) = extract_teams_with_custom_regex(ctx.stream_name, config);
    if !success {
        return None;
    }
    let mut result = ctx.result(StreamCategory::TeamVsTeam);
    result.team1 = team1;
    result.team2 = team2;
    result.separator_found = Some("custom_regex".to_string());
    result.custom_regex_used = true;
    if let Some(pattern) = config.teams_pattern() {
        if let Some(found) = captures(pattern, ctx.stream_name) {
            let first = if has_group(pattern, "team1") { found.name("team1") } else { found.get(1) };
            let second = if has_group(pattern, "team2") { found.name("team2") } else { found.get(2) };
            if let (Some(first), Some(second)) = (first, second) {
                result.matchup_split = Some(MatchupSplit::CustomSpan {
                    start: first.start().min(second.start()),
                    end: first.end().max(second.end()),
                });
            }
        }
    }
    Some(result)
}

fn classify_all_star(ctx: &Context<'_>) -> Option<ClassifiedStream> {
    static ALL_STAR: OnceLock<Option<Regex>> = OnceLock::new();
    ctx.league_hint.as_ref()?;
    if !is_match(&ALL_STAR, r"\ball[\s\-]?stars?\b", &ctx.text) {
        return None;
    }
    Some(ctx.result(StreamCategory::AllStar))
}

fn classify_team_vs_team(ctx: &Context<'_>) -> Option<ClassifiedStream> {
    let (separator, position) = find_game_separator(&ctx.text, ctx.keywords)?;
    let (team1, team2) = extract_teams_from_separator(&ctx.text, &separator, position, ctx.keywords);
    if team1.is_none() && team2.is_none() {
        return None;
    }
    let mut result = ctx.result(StreamCategory::TeamVsTeam);
    result.team1 = team1;
    result.team2 = team2;
    result.matchup_split = Some(MatchupSplit::Separator { position, length: separator.len() });
    result.separator_found = Some(separator);
    Some(result)
}

fn classify_team_only(ctx: &Context<'_>) -> Option<ClassifiedStream> {
    if ctx.normalized.extracted_date.is_some() || ctx.normalized.extracted_time.is_some() {
        return None;
    }
    let candidate = clean_team_name(&ctx.text, false, ctx.keywords);
    if candidate.chars().count() < 3 {
        return None;
    }
    let mut result = ctx.result(StreamCategory::TeamOnly);
    result.team1 = Some(candidate);
    Some(result)
}

type Step = for<'a> fn(&Context<'a>) -> Option<ClassifiedStream>;

const STEPS: [Step; 7] = [
    classify_event_card,
    classify_racing_event,
    classify_tennis_match,
    classify_teams_custom_regex,
    classify_all_star,
    classify_team_vs_team,
    classify_team_only,
];

fn apply_custom_datetime_regex(
    stream_name: &str,
    custom_regex: &CustomRegexConfig,
    normalized: &mut NormalizedStream,
    today: NaiveDate,
) {
    if custom_regex.date_enabled() || custom_regex.month_enabled() || custom_regex.day_enabled() {
        let (date, trusted) = extract_date_with_custom_regex(stream_name, custom_regex, today);
        if let Some(date) = date {
            normalized.extracted_date = Some(date);
            normalized.extracted_date_trusted = trusted;
        }
    }
    if custom_regex.time_enabled() {
        if let Some(time) = extract_time_with_custom_regex(stream_name, custom_regex) {
            normalized.extracted_time = Some(time);
        }
    }
}

/// The sport a tour title with a match format states ("England tour of South
/// Africa - 2nd Test"). Rugby tours play Tests too. The format may also open the
/// matchup after a pipe ("... | 2nd Test - South Africa vs England"); a format in a
/// channel label is not read.
fn detect_tour_sport_hint(text: &str) -> Option<Hint> {
    static TITLE: OnceLock<Option<Regex>> = OnceLock::new();
    static LIMITED_OVERS: OnceLock<Option<Regex>> = OnceLock::new();
    static TEST: OnceLock<Option<Regex>> = OnceLock::new();
    let title = captures(cached(&TITLE, r"\btour of\b([^|]*)(?:\|([^|]*)\s-\s)?")?, text)?;
    for part in [title.get(1), title.get(2)].into_iter().flatten() {
        if is_match(&LIMITED_OVERS, r"\b(?:ODI|T20I?)s?\b", part.as_str()) {
            return Some(Hint::One("cricket".to_string()));
        }
        if is_match(&TEST, r"\bTest\b", part.as_str()) {
            return Some(Hint::Many(vec!["cricket".to_string(), "rugby".to_string()]));
        }
    }
    None
}

fn resolve_hints(text: &str, stream_name: &str, options: &ClassifyOptions<'_>) -> (Option<Hint>, Option<Hint>) {
    let mut league_hint = detect_league_hint(text, options.keywords);
    // A tour title speaks for the match, a sport word elsewhere may only name the
    // channel ("... | US: SOCCER PPV 28").
    let sport_hint = detect_tour_sport_hint(text).or_else(|| detect_sport_hint(text, options.keywords));
    if let Some(hint) = &league_hint {
        if hint.len() > 1 {
            league_hint = Some(narrow_by_gender(hint, stream_name));
        }
    }
    if let Some(config) = options.custom_regex {
        if config.league_enabled() {
            if let Some(custom) = extract_league_with_custom_regex(stream_name, config) {
                let resolved = detection::resolve_league_name(&custom, options.keywords);
                league_hint = Some(resolved.unwrap_or(Hint::One(custom)));
                if let Some(hint) = &league_hint {
                    if hint.len() > 1 {
                        league_hint = Some(narrow_by_gender(hint, stream_name));
                    }
                }
            }
        }
    }
    (league_hint, sport_hint)
}

/// Classifies one stream name.
#[must_use]
pub fn classify_stream(stream_name: &str, options: &ClassifyOptions<'_>) -> ClassifiedStream {
    let mut normalized = normalizer::normalize_stream(stream_name, options.today);
    if let Some(config) = options.custom_regex {
        apply_custom_datetime_regex(stream_name, config, &mut normalized, options.today);
    }
    if normalized.normalized.is_empty() {
        return ClassifiedStream {
            category: StreamCategory::Placeholder,
            normalized,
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
        };
    }

    // The badge comes out before any team is parsed from the text. Built-in
    // patterns run without custom terms as well, so ordering rules can
    // still tell the feeds apart when separation itself is off.
    let (text, feed_hint) =
        detect_and_strip_feed_hint(&normalized.normalized, options.feed_home_terms, options.feed_away_terms);
    let (text, feed_team_hint) = if feed_hint.is_none() {
        match options.custom_regex {
            Some(config) if config.feed_team_enabled() => {
                detect_and_strip_custom_feed_team(&text, stream_name, config, options.keywords)
            }
            _ => (text, None),
        }
    } else {
        (text, None)
    };
    let (league_hint, sport_hint) = resolve_hints(&text, stream_name, options);

    let ctx = Context {
        stream_name,
        text,
        normalized,
        league_event_type: options.league_event_type,
        event_league_sport: options.event_league_sport,
        custom_regex: options.custom_regex,
        league_hint,
        sport_hint,
        feed_hint,
        feed_team_hint,
        keywords: options.keywords,
    };
    for step in STEPS {
        if let Some(result) = step(&ctx) {
            return result;
        }
    }
    ctx.result(StreamCategory::Placeholder)
}

/// Classifies several stream names.
#[must_use]
pub fn classify_streams(stream_names: &[String], options: &ClassifyOptions<'_>) -> Vec<ClassifiedStream> {
    stream_names.iter().map(|name| classify_stream(name, options)).collect()
}

/// The built-in keyword tables with `user` merged on top.
#[must_use]
pub fn keywords_with_user(user: &UserKeywords) -> DetectionKeywords { DetectionKeywords::with_user(user) }
