//! Stream eligibility filtering and team extraction before matching.
//!
//! A filter run answers three questions per stream, in order: is it stale, does
//! it pass the built-in eligibility rules (placeholder, unsupported sport, and
//! optionally an event-shaped name), and does it pass the user's own include and
//! exclude patterns. Streams that pass every step are handed to the matcher.
//!
//! `skip_builtin` turns the built-in rules off and keeps only the stale check
//! and the user patterns, which is what a source that wants every stream
//! attempted asks for.

use crate::matching::{detection::DetectionKeywords, Hint};
use fancy_regex::{Captures, Regex, RegexBuilder};
use std::collections::BTreeMap;

/// Sports that can be detected but have no team schedule to match against.
pub const UNSUPPORTED_SPORTS: [&str; 6] = ["swimming", "diving", "gymnastics", "wrestling", "track and field", "golf"];

/// One stream as the filter sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamDescriptor {
    /// The stream's id in the source.
    pub id: i64,
    pub name: String,
    /// The source marked the stream as no longer listed.
    pub is_stale: bool,
}

/// Why a stream did not pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RejectedKind {
    Stale,
    Placeholder,
    UnsupportedSport,
    NotEvent,
    Include,
    Exclude,
}

impl RejectedKind {
    /// The kind's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            RejectedKind::Stale => "stale",
            RejectedKind::Placeholder => "placeholder",
            RejectedKind::UnsupportedSport => "unsupported_sport",
            RejectedKind::NotEvent => "not_event",
            RejectedKind::Include => "include",
            RejectedKind::Exclude => "exclude",
        }
    }
}

/// The filter's configuration for one source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamFilterConfig {
    pub include_regex: Option<String>,
    pub include_enabled: bool,
    pub exclude_regex: Option<String>,
    pub exclude_enabled: bool,
    pub custom_teams_regex: Option<String>,
    pub custom_teams_enabled: bool,
    pub skip_builtin: bool,
    /// Only pass streams that look like an event (`vs`, `@`, a date, a clock).
    pub require_event_pattern: bool,
    /// Pass team-branded streams that carry a league hint so they can be
    /// classified as a single-team stream.
    pub team_streams_enabled: bool,
}

/// The streams that passed, the ones that did not, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterResult {
    /// Indices into the input, in input order.
    pub passed: Vec<usize>,
    /// Stream id -> why it was refused.
    pub rejected: BTreeMap<i64, RejectedKind>,
    pub total_input: usize,
    pub filtered_include: usize,
    pub filtered_exclude: usize,
    pub filtered_not_event: usize,
    pub filtered_stale: usize,
    pub filtered_placeholder: usize,
    pub filtered_unsupported_sport: usize,
}

impl FilterResult {
    /// The number of streams that passed.
    #[must_use]
    pub fn passed_count(&self) -> usize { self.passed.len() }

    fn reject(&mut self, stream: &StreamDescriptor, kind: RejectedKind) { self.rejected.insert(stream.id, kind); }
}

/// Team names as extracted from a stream name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamExtraction {
    pub team1: Option<String>,
    pub team2: Option<String>,
    /// `custom`, `builtin` or `none`.
    pub method: &'static str,
}

impl TeamExtraction {
    /// Whether both sides were found.
    #[must_use]
    pub fn matched(&self) -> bool { self.team1.is_some() && self.team2.is_some() }
}

/// `vs`, `@`, `at`, a date, a clock, or an event-style title.
const BUILTIN_EVENT_PATTERNS: [&str; 26] = [
    r"\s+(?:vs\.?|versus)\s+",
    r"\s+@\s+",
    r"\s+at\s+",
    r"\s+v\s+",
    r"\b(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+\d{1,2}\b",
    r"\b\d{1,2}/\d{1,2}(?:/\d{2,4})?\b",
    r"\b\d{4}-\d{2}-\d{2}\b",
    r"\d{1,2}:\d{2}\s*(?:AM|PM|ET|PT|CT|MT)\b",
    r"\bWeek\s+\d+\b",
    r"\bDay\s+\d+\b",
    r"\bRound\s+\d+\b",
    r"\bRace\s+\d+\b",
    r"\bGame\s+\d+\b",
    r"\bMatch\s+\d+\b",
    r"\bUFC\s+\d+\b",
    r"\bUFC\s+(?:Fight\s*Night|FN)\b",
    r"\bPPV\b",
    r"\bRedZone\b",
    r"\b(?:UFC|Boxing|MMA)\s*:",
    r"\b(?:Main\s*Card|Prelims|Early\s*Prelims|Undercard)\b",
    r"\bContender\s*Series\b",
    r"\bPBC\b",
    r"\bTop\s*Rank\b",
    r"\bMatchroom\b",
    r"\bBellator\b",
    r"\bONE\s*(?:Championship|FC)\b",
];

/// The built-in separators used when no custom pattern produced two sides.
const BUILTIN_TEAM_PATTERNS: [&str; 5] = [
    r"(.+?)\s+(?:vs\.?|versus)\s+(.+?)(?:\s*[\|\-\[]|$)",
    r"(.+?)\s+@\s+(.+?)(?:\s*[\|\-\[]|$)",
    r"(.+?)\s+(?:at)\s+(.+?)(?:\s*[\|\-\[]|$)",
    r"(.+?)\s+v\s+(.+?)(?:\s*[\|\-\[]|$)",
    r"(.+?)\s+-\s+(.+?)(?:\s*[\|\-\[]|$)",
];

fn compile(pattern: &str) -> Option<Regex> { RegexBuilder::new(pattern).case_insensitive(true).build().ok() }

fn none_if_blank(pattern: &Option<String>) -> Option<&str> {
    pattern.as_deref().map(str::trim).filter(|pattern| !pattern.is_empty())
}

/// Whether the name is filler with no event information ("ESPN+ 45", numbers
/// only, "Coming Soon").
#[must_use]
pub fn is_placeholder(text: &str, keywords: &DetectionKeywords) -> bool {
    if text.is_empty() {
        return true;
    }
    let lowered = text.trim().to_lowercase();
    if keywords.is_placeholder(&lowered) {
        return true;
    }
    static NUMBERS_ONLY: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
    NUMBERS_ONLY
        .get_or_init(|| compile(r"^[\d\s\-:]+$"))
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(&lowered).unwrap_or(false))
}

/// The sports a stream name points at, if any.
#[must_use]
pub fn detect_sport_hint(text: &str, keywords: &DetectionKeywords) -> Option<Hint> {
    if text.is_empty() {
        return None;
    }
    keywords.detect_sport(text)
}

/// Whether the name carries a recognisable league hint.
#[must_use]
pub fn has_league_hint(text: &str, keywords: &DetectionKeywords) -> bool { keywords.detect_league(text).is_some() }

/// Whether the name looks like a sports event: a team separator, a date, or a
/// clock.
#[must_use]
pub fn is_event_stream(name: &str) -> bool {
    if name.trim().is_empty() {
        return false;
    }
    static PATTERN: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        let combined =
            BUILTIN_EVENT_PATTERNS.iter().map(|pattern| format!("({pattern})")).collect::<Vec<_>>().join("|");
        compile(&combined)
    });
    pattern.as_ref().is_some_and(|pattern| pattern.is_match(name).unwrap_or(false))
}

/// The streams that pass every enabled filter.
#[derive(Debug, Clone)]
pub struct StreamFilter<'a> {
    config: StreamFilterConfig,
    keywords: &'a DetectionKeywords,
    include: Option<Regex>,
    exclude: Option<Regex>,
    event_pattern: Option<Regex>,
}

impl<'a> StreamFilter<'a> {
    /// Compiles the configured patterns. A pattern that does not compile is
    /// treated as absent, so one bad user pattern cannot disable filtering.
    #[must_use]
    pub fn new(config: StreamFilterConfig, keywords: &'a DetectionKeywords) -> Self {
        let include =
            if config.include_enabled { none_if_blank(&config.include_regex).and_then(compile) } else { None };
        let exclude =
            if config.exclude_enabled { none_if_blank(&config.exclude_regex).and_then(compile) } else { None };
        let event_pattern = if config.require_event_pattern {
            let combined =
                BUILTIN_EVENT_PATTERNS.iter().map(|pattern| format!("({pattern})")).collect::<Vec<_>>().join("|");
            compile(&combined)
        } else {
            None
        };
        Self { config, keywords, include, exclude, event_pattern }
    }

    /// Applies the filters in order: stale, built-in eligibility, include, exclude.
    #[must_use]
    pub fn filter(&self, streams: &[StreamDescriptor]) -> FilterResult {
        let mut result = FilterResult { total_input: streams.len(), ..FilterResult::default() };
        for (position, stream) in streams.iter().enumerate() {
            if stream.is_stale {
                result.filtered_stale += 1;
                result.reject(stream, RejectedKind::Stale);
                continue;
            }
            if !self.config.skip_builtin {
                if is_placeholder(&stream.name, self.keywords) {
                    result.filtered_placeholder += 1;
                    result.reject(stream, RejectedKind::Placeholder);
                    continue;
                }
                if let Some(hint) = detect_sport_hint(&stream.name, self.keywords) {
                    let sports: Vec<String> = hint.iter().map(|sport| sport.to_lowercase()).collect();
                    if !sports.is_empty() && sports.iter().all(|sport| UNSUPPORTED_SPORTS.contains(&sport.as_str())) {
                        result.filtered_unsupported_sport += 1;
                        result.reject(stream, RejectedKind::UnsupportedSport);
                        continue;
                    }
                }
                if let Some(pattern) = &self.event_pattern {
                    let event_shaped = pattern.is_match(&stream.name).unwrap_or(false);
                    let team_only_candidate =
                        self.config.team_streams_enabled && has_league_hint(&stream.name, self.keywords);
                    if !event_shaped && !team_only_candidate {
                        result.filtered_not_event += 1;
                        result.reject(stream, RejectedKind::NotEvent);
                        continue;
                    }
                }
            }
            if let Some(pattern) = &self.include {
                if !pattern.is_match(&stream.name).unwrap_or(false) {
                    result.filtered_include += 1;
                    result.reject(stream, RejectedKind::Include);
                    continue;
                }
            }
            if let Some(pattern) = &self.exclude {
                if pattern.is_match(&stream.name).unwrap_or(false) {
                    result.filtered_exclude += 1;
                    result.reject(stream, RejectedKind::Exclude);
                    continue;
                }
            }
            result.passed.push(position);
        }
        result
    }

    /// The two sides of a matchup, from the custom pattern when it matches and
    /// from the built-in separators otherwise.
    #[must_use]
    pub fn extract_teams(&self, stream_name: &str) -> TeamExtraction {
        if self.config.custom_teams_enabled {
            if let Some(custom) = none_if_blank(&self.config.custom_teams_regex).and_then(compile) {
                if let Some(captures) = custom.captures(stream_name).ok().flatten() {
                    if let Some(extracted) = named_or_numbered(&captures) {
                        return TeamExtraction { team1: Some(extracted.0), team2: Some(extracted.1), method: "custom" };
                    }
                }
            }
        }
        if self.config.skip_builtin {
            return TeamExtraction::default();
        }
        extract_teams_builtin(stream_name)
    }
}

fn named_or_numbered(captures: &Captures<'_>) -> Option<(String, String)> {
    if captures.len() > 2 {
        let first = captures.get(1)?.as_str().trim();
        let second = captures.get(2)?.as_str().trim();
        if !first.is_empty() && !second.is_empty() {
            return Some((first.to_string(), second.to_string()));
        }
    }
    let first = captures.name("team1")?.as_str().trim();
    let second = captures.name("team2")?.as_str().trim();
    (!first.is_empty() && !second.is_empty()).then(|| (first.to_string(), second.to_string()))
}

fn extract_teams_builtin(stream_name: &str) -> TeamExtraction {
    static PATTERNS: std::sync::OnceLock<Vec<Option<Regex>>> = std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| BUILTIN_TEAM_PATTERNS.iter().map(|pattern| compile(pattern)).collect());
    for pattern in patterns.iter().flatten() {
        if let Some(captures) = pattern.captures(stream_name).ok().flatten() {
            let team1 = captures.get(1).map(|group| group.as_str().trim().to_string()).unwrap_or_default();
            let team2 = captures.get(2).map(|group| group.as_str().trim().to_string()).unwrap_or_default();
            if !team1.is_empty() && !team2.is_empty() {
                return TeamExtraction { team1: Some(team1), team2: Some(team2), method: "builtin" };
            }
        }
    }
    TeamExtraction::default()
}

#[cfg(test)]
mod tests {
    use super::{
        detect_sport_hint, extract_teams_builtin, is_event_stream, is_placeholder, RejectedKind, StreamDescriptor,
        StreamFilter, StreamFilterConfig,
    };
    use crate::matching::detection::DetectionKeywords;

    fn keywords() -> &'static DetectionKeywords { DetectionKeywords::builtin() }

    fn stream(id: i64, name: &str) -> StreamDescriptor {
        StreamDescriptor { id, name: name.to_string(), is_stale: false }
    }

    #[test]
    fn placeholders_are_refused() {
        for name in ["", "ESPN+ 45", "DAZN 3", "Coming Soon", "TBA", "12:30"] {
            assert!(is_placeholder(name, keywords()), "{name}");
        }
        assert!(!is_placeholder("NBA: Celtics vs Knicks", keywords()));
    }

    #[test]
    fn event_shaped_names_are_recognised() {
        for name in [
            "NFL: Bills vs Chiefs",
            "NBA: Knicks @ Celtics",
            "MLB 06: Rays at Phillies 7:05 PM ET",
            "UFC 310: Main Card",
            "F1: Race 1",
        ] {
            assert!(is_event_stream(name), "{name}");
        }
        assert!(!is_event_stream("NHL | Toronto Maple Leafs"));
        assert!(!is_event_stream("   "));
    }

    #[test]
    fn unsupported_sports_are_detected() {
        let hint = detect_sport_hint("Swimming: 100m Freestyle", keywords()).expect("swimming");
        assert_eq!(hint.iter().collect::<Vec<_>>(), ["Swimming"]);
        assert!(detect_sport_hint("NBA: Celtics vs Knicks", keywords()).is_some());
        assert_eq!(detect_sport_hint("", keywords()), None);
    }

    fn run(config: StreamFilterConfig, streams: &[StreamDescriptor]) -> super::FilterResult {
        StreamFilter::new(config, keywords()).filter(streams)
    }

    #[test]
    fn stale_and_placeholder_streams_are_refused_with_their_reason() {
        let streams = vec![
            StreamDescriptor { id: 1, name: "ESPN+ 45".to_string(), is_stale: false },
            StreamDescriptor { id: 2, name: "NFL: Bills vs Chiefs".to_string(), is_stale: true },
            stream(3, "NFL: Bills vs Chiefs"),
        ];
        let result = run(StreamFilterConfig::default(), &streams);
        assert_eq!(result.passed, vec![2]);
        assert_eq!(result.filtered_placeholder, 1);
        assert_eq!(result.filtered_stale, 1);
        assert_eq!(result.rejected.get(&1), Some(&RejectedKind::Placeholder));
        assert_eq!(result.rejected.get(&2), Some(&RejectedKind::Stale));
        assert_eq!(result.passed_count(), 1);
        assert_eq!(result.total_input, 3);
    }

    #[test]
    fn unsupported_sports_are_refused_but_supported_ones_pass() {
        let streams = vec![stream(1, "Swimming: 100m Freestyle"), stream(2, "NHL: Rangers vs Bruins")];
        let result = run(StreamFilterConfig::default(), &streams);
        assert_eq!(result.passed, vec![1]);
        assert_eq!(result.rejected.get(&1), Some(&RejectedKind::UnsupportedSport));
    }

    #[test]
    fn the_event_pattern_is_only_required_when_configured() {
        let streams = vec![stream(1, "NHL | Toronto Maple Leafs")];
        let permissive = run(StreamFilterConfig::default(), &streams);
        assert_eq!(permissive.passed, vec![0]);
        let strict = run(StreamFilterConfig { require_event_pattern: true, ..StreamFilterConfig::default() }, &streams);
        assert_eq!(strict.passed, Vec::<usize>::new());
        assert_eq!(strict.rejected.get(&1), Some(&RejectedKind::NotEvent));
        // A team-branded stream with a league hint passes when team streams are on.
        let team_streams = run(
            StreamFilterConfig {
                require_event_pattern: true,
                team_streams_enabled: true,
                ..StreamFilterConfig::default()
            },
            &streams,
        );
        assert_eq!(team_streams.passed, vec![0]);
    }

    #[test]
    fn skip_builtin_keeps_only_user_patterns() {
        let streams = vec![stream(1, "Swimming: 100m Freestyle")];
        let result = run(StreamFilterConfig { skip_builtin: true, ..StreamFilterConfig::default() }, &streams);
        assert_eq!(result.passed, vec![0]);
    }

    #[test]
    fn include_and_exclude_patterns_apply_after_the_builtin_rules() {
        let streams = vec![
            stream(1, "NFL: Bills vs Chiefs"),
            stream(2, "NFL: Eagles vs Cowboys"),
            stream(3, "NBA: Knicks vs Celtics"),
        ];
        let result = run(
            StreamFilterConfig {
                include_enabled: true,
                include_regex: Some("NFL".to_string()),
                exclude_enabled: true,
                exclude_regex: Some("Cowboys".to_string()),
                ..StreamFilterConfig::default()
            },
            &streams,
        );
        assert_eq!(result.passed, vec![0]);
        assert_eq!(result.filtered_include, 1);
        assert_eq!(result.filtered_exclude, 1);
        assert_eq!(result.rejected.get(&3), Some(&RejectedKind::Include));
        assert_eq!(result.rejected.get(&2), Some(&RejectedKind::Exclude));
    }

    #[test]
    fn a_bad_user_pattern_is_ignored_rather_than_fatal() {
        let streams = vec![stream(1, "NFL: Bills vs Chiefs")];
        let result = run(
            StreamFilterConfig {
                include_enabled: true,
                include_regex: Some("(unclosed".to_string()),
                ..StreamFilterConfig::default()
            },
            &streams,
        );
        assert_eq!(result.passed, vec![0]);
    }

    #[test]
    fn builtin_extraction_finds_both_sides() {
        for name in [
            "NFL: Bills vs Chiefs",
            "NFL: Bills vs. Chiefs",
            "NBA: Knicks @ Celtics",
            "MLB 06: Rays at Phillies",
            "NHL: Rangers v Bruins",
            "NCAAB: Duke - UNC",
        ] {
            let extraction = extract_teams_builtin(name);
            assert!(extraction.matched(), "{name}: {extraction:?}");
            assert_eq!(extraction.method, "builtin");
        }
        assert!(!extract_teams_builtin("Coming Soon").matched());
    }

    #[test]
    fn custom_extraction_wins_and_named_groups_work() {
        let filter = StreamFilter::new(
            StreamFilterConfig {
                custom_teams_enabled: true,
                custom_teams_regex: Some(r"\b(?P<team1>\w+)\s+AT\s+(?P<team2>\w+)".to_string()),
                ..StreamFilterConfig::default()
            },
            keywords(),
        );
        let extraction = filter.extract_teams("CCSU AT TOLEDO | 9.12 3:30 PM");
        assert_eq!(extraction.team1.as_deref(), Some("CCSU"));
        assert_eq!(extraction.team2.as_deref(), Some("TOLEDO"));
        assert_eq!(extraction.method, "custom");
    }

    #[test]
    fn custom_extraction_falls_back_to_positional_groups() {
        let filter = StreamFilter::new(
            StreamFilterConfig {
                custom_teams_enabled: true,
                custom_teams_regex: Some(r"(\w+)\s+versus\s+(\w+)".to_string()),
                ..StreamFilterConfig::default()
            },
            keywords(),
        );
        let extraction = filter.extract_teams("Knicks versus Celtics");
        assert_eq!(extraction.team1.as_deref(), Some("Knicks"));
        assert_eq!(extraction.team2.as_deref(), Some("Celtics"));
    }
}
