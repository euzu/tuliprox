//! The detection keyword tables: what identifies a league, a sport, an event
//! type, a card segment, a placeholder and a combat-sports exclusion.
//!
//! The built-in tables are compiled from `data/matching/detection_keywords.json`.
//! User keywords are passed in separately and take precedence: their patterns
//! run first, and a user keyword replaces the identical built-in one.

use crate::matching::Hint;
use fancy_regex::{Regex, RegexBuilder};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

const KEYWORDS_JSON: &str = include_str!("../../data/matching/detection_keywords.json");

/// A detection target: one value, or several for an umbrella brand or an
/// ambiguous word.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Target {
    One(String),
    Many(Vec<String>),
}

impl Target {
    fn to_hint(&self) -> Hint {
        match self {
            Target::One(value) => Hint::One(value.clone()),
            Target::Many(values) => Hint::Many(values.clone()),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct KeywordData {
    /// `[event type, keywords]`, in detection order.
    event_type_keywords: Vec<(String, Vec<String>)>,
    /// `[pattern, league code(s)]`.
    league_hints: Vec<(String, Target)>,
    /// `[pattern, sport(s)]`.
    sport_hints: Vec<(String, Target)>,
    placeholder_patterns: Vec<String>,
    /// `[pattern, segment name]`.
    card_segment_patterns: Vec<(String, String)>,
    exclusion_patterns: Vec<String>,
    separators: Vec<String>,
}

fn keyword_data() -> &'static KeywordData {
    static DATA: OnceLock<KeywordData> = OnceLock::new();
    DATA.get_or_init(|| serde_json::from_str(KEYWORDS_JSON).unwrap_or_default())
}

fn compile(pattern: &str) -> Option<Regex> { RegexBuilder::new(pattern).case_insensitive(true).build().ok() }

fn literal_pattern(keyword: &str) -> String { fancy_regex::escape(keyword).into_owned() }

/// One user-defined keyword row, in the shape the settings store keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserKeyword {
    /// The plain text or the regex source.
    pub keyword: String,
    /// Whether `keyword` is a regex rather than literal text.
    pub is_regex: bool,
    /// What the keyword resolves to; the meaning depends on the category.
    pub target_value: Option<String>,
    /// Higher priorities run first.
    pub priority: i32,
    /// Disabled rows are skipped.
    pub enabled: bool,
}

impl Default for UserKeyword {
    fn default() -> Self {
        Self { keyword: String::new(), is_regex: false, target_value: None, priority: 0, enabled: true }
    }
}

impl UserKeyword {
    /// A literal keyword that resolves to `target`.
    #[must_use]
    pub fn text(keyword: &str, target: &str) -> Self {
        Self { keyword: keyword.to_string(), target_value: Some(target.to_string()), ..Self::default() }
    }

    /// A regex keyword that resolves to `target`.
    #[must_use]
    pub fn regex(keyword: &str, target: &str) -> Self { Self { is_regex: true, ..Self::text(keyword, target) } }

    fn source(&self) -> String {
        if self.is_regex {
            self.keyword.clone()
        } else {
            literal_pattern(&self.keyword)
        }
    }
}

/// Every category of user keyword. Storage is the caller's concern; this is the
/// override set the detector merges over its built-ins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserKeywords {
    pub event_type_keywords: Vec<UserKeyword>,
    pub league_hints: Vec<UserKeyword>,
    pub sport_hints: Vec<UserKeyword>,
    pub placeholders: Vec<UserKeyword>,
    pub card_segments: Vec<UserKeyword>,
    pub exclusions: Vec<UserKeyword>,
    pub separators: Vec<UserKeyword>,
}

impl UserKeywords {
    /// Whether no category holds a keyword at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.event_type_keywords.is_empty()
            && self.league_hints.is_empty()
            && self.sport_hints.is_empty()
            && self.placeholders.is_empty()
            && self.card_segments.is_empty()
            && self.exclusions.is_empty()
            && self.separators.is_empty()
    }

    fn ordered(keywords: &[UserKeyword]) -> Vec<&UserKeyword> {
        let mut rows: Vec<&UserKeyword> = keywords.iter().filter(|row| row.enabled).collect();
        rows.sort_by(|left, right| right.priority.cmp(&left.priority).then_with(|| left.keyword.cmp(&right.keyword)));
        rows
    }

    fn ordered_keywords(keywords: &[UserKeyword]) -> Vec<String> {
        Self::ordered(keywords).into_iter().map(|row| row.keyword.clone()).collect()
    }
}

/// The compiled detection tables.
#[derive(Debug)]
pub struct DetectionKeywords {
    event_type_patterns: Vec<(String, Vec<Regex>)>,
    league_hints: Vec<(Regex, Hint)>,
    sport_hints: Vec<(Regex, Hint)>,
    placeholder_patterns: Vec<Regex>,
    card_segment_patterns: Vec<(Regex, String)>,
    exclusion_patterns: Vec<Regex>,
    separators: Vec<String>,
}

impl DetectionKeywords {
    /// The built-in tables only, compiled once.
    #[must_use]
    pub fn builtin() -> &'static Self {
        static BUILTIN: OnceLock<DetectionKeywords> = OnceLock::new();
        BUILTIN.get_or_init(|| Self::build(&UserKeywords::default()))
    }

    /// The built-ins with `user` merged on top. The tables are compiled again
    /// for the caller, since compiled patterns are not shareable.
    #[must_use]
    pub fn with_user(user: &UserKeywords) -> Self { Self::build(user) }

    fn build(user: &UserKeywords) -> Self {
        let data = keyword_data();
        Self {
            event_type_patterns: Self::event_type_patterns(data, user),
            league_hints: Self::build_league_hints(data, user),
            sport_hints: Self::build_sport_hints(data, user),
            placeholder_patterns: Self::patterns_first(
                UserKeywords::ordered(&user.placeholders),
                &data.placeholder_patterns,
            ),
            card_segment_patterns: Self::build_card_segment_patterns(data, user),
            exclusion_patterns: Self::patterns_first(UserKeywords::ordered(&user.exclusions), &data.exclusion_patterns),
            separators: {
                let user_separators = UserKeywords::ordered_keywords(&user.separators);
                let lowered: HashSet<String> = user_separators.iter().map(|value| value.to_lowercase()).collect();
                let mut merged = user_separators;
                merged.extend(data.separators.iter().filter(|value| !lowered.contains(&value.to_lowercase())).cloned());
                merged
            },
        }
    }

    fn patterns_first(rows: Vec<&UserKeyword>, builtin: &[String]) -> Vec<Regex> {
        rows.iter()
            .filter_map(|row| compile(&row.source()))
            .chain(builtin.iter().filter_map(|pattern| compile(pattern)))
            .collect()
    }

    fn event_type_patterns(data: &KeywordData, user: &UserKeywords) -> Vec<(String, Vec<Regex>)> {
        let mut types: Vec<(String, Vec<String>)> = data.event_type_keywords.clone();
        let mut user_by_type: Vec<(String, Vec<String>)> = Vec::new();
        for row in UserKeywords::ordered(&user.event_type_keywords) {
            let target =
                row.target_value.as_deref().filter(|value| !value.is_empty()).unwrap_or("EVENT_CARD").to_string();
            let keyword = row.keyword.to_lowercase();
            match user_by_type.iter_mut().find(|(name, _)| *name == target) {
                Some((_, keywords)) => keywords.push(keyword),
                None => user_by_type.push((target, vec![keyword])),
            }
        }
        for (name, user_keywords) in user_by_type {
            let user_set: HashSet<String> = user_keywords.iter().map(|keyword| keyword.to_lowercase()).collect();
            match types.iter_mut().find(|(event_type, _)| *event_type == name) {
                Some((_, keywords)) => {
                    let mut merged = user_keywords;
                    merged
                        .extend(keywords.iter().filter(|keyword| !user_set.contains(&keyword.to_lowercase())).cloned());
                    *keywords = merged;
                }
                None => types.push((name, user_keywords)),
            }
        }
        types
            .into_iter()
            .map(|(event_type, keywords)| {
                let patterns = if keywords.is_empty() {
                    Vec::new()
                } else {
                    let alternation =
                        keywords.iter().map(|keyword| literal_pattern(keyword)).collect::<Vec<_>>().join("|");
                    compile(&format!(r"\b(?:{alternation})\b")).into_iter().collect()
                };
                (event_type, patterns)
            })
            .collect()
    }

    fn build_league_hints(data: &KeywordData, user: &UserKeywords) -> Vec<(Regex, Hint)> {
        let mut hints: Vec<(Regex, Hint)> = UserKeywords::ordered(&user.league_hints)
            .into_iter()
            .filter_map(|row| {
                let target = row.target_value.as_deref().unwrap_or_default();
                let hint = parse_league_target(target);
                Some((compile(&row.source())?, hint))
            })
            .collect();
        for (pattern, target) in &data.league_hints {
            if let Some(regex) = compile(pattern) {
                hints.push((regex, target.to_hint()));
            }
        }
        hints
    }

    fn build_sport_hints(data: &KeywordData, user: &UserKeywords) -> Vec<(Regex, Hint)> {
        let mut hints: Vec<(Regex, Hint)> = UserKeywords::ordered(&user.sport_hints)
            .into_iter()
            .filter_map(|row| {
                let target = row.target_value.as_deref().unwrap_or_default();
                Some((compile(&row.source())?, parse_sport_target(target).to_hint()))
            })
            .collect();
        for (pattern, target) in &data.sport_hints {
            if let Some(regex) = compile(pattern) {
                hints.push((regex, target.to_hint()));
            }
        }
        hints
    }

    fn build_card_segment_patterns(data: &KeywordData, user: &UserKeywords) -> Vec<(Regex, String)> {
        let mut patterns: Vec<(Regex, String)> = UserKeywords::ordered(&user.card_segments)
            .into_iter()
            .filter_map(|row| {
                let segment =
                    row.target_value.as_deref().filter(|value| !value.is_empty()).unwrap_or("combined").to_string();
                Some((compile(&row.source())?, segment))
            })
            .collect();
        for (pattern, segment) in &data.card_segment_patterns {
            if let Some(regex) = compile(pattern) {
                patterns.push((regex, segment.clone()));
            }
        }
        patterns
    }

    /// The event type whose keywords `text` carries, skipping `TEAM_VS_TEAM`
    /// (that type is detected by separators, not keywords).
    #[must_use]
    pub fn detect_event_type(&self, text: &str) -> Option<&str> {
        self.event_type_patterns
            .iter()
            .find(|(event_type, patterns)| {
                event_type != "TEAM_VS_TEAM" && patterns.iter().any(|pattern| pattern.is_match(text).unwrap_or(false))
            })
            .map(|(event_type, _)| event_type.as_str())
    }

    /// The canonical league code(s) the first matching hint names.
    #[must_use]
    pub fn detect_league(&self, text: &str) -> Option<Hint> {
        let (_, hint) = self.league_hints.iter().find(|(pattern, _)| pattern.is_match(text).unwrap_or(false))?;
        let codes: Vec<String> = hint.iter().map(resolve_league_code).collect();
        Some(match hint {
            Hint::One(_) => Hint::One(codes.first().cloned().unwrap_or_default()),
            Hint::Many(_) => Hint::Many(codes),
        })
    }

    /// The sport name(s) the first matching hint names.
    #[must_use]
    pub fn detect_sport(&self, text: &str) -> Option<Hint> {
        self.sport_hints
            .iter()
            .find(|(pattern, _)| pattern.is_match(text).unwrap_or(false))
            .map(|(_, hint)| hint.clone())
    }

    /// Whether `text` is filler with no event information.
    #[must_use]
    pub fn is_placeholder(&self, text: &str) -> bool {
        self.placeholder_patterns.iter().any(|pattern| pattern.is_match(text).unwrap_or(false))
    }

    /// The card segment the stream names (`early_prelims`, `prelims`,
    /// `main_card`, `combined`), when it names one.
    #[must_use]
    pub fn detect_card_segment(&self, text: &str) -> Option<&str> {
        self.card_segment_patterns
            .iter()
            .find(|(pattern, _)| pattern.is_match(text).unwrap_or(false))
            .map(|(_, segment)| segment.as_str())
    }

    /// Whether `text` is related combat-sports content, not a fight card.
    #[must_use]
    pub fn is_excluded(&self, text: &str) -> bool {
        self.exclusion_patterns.iter().any(|pattern| pattern.is_match(text).unwrap_or(false))
    }

    /// The game separators, user separators first.
    #[must_use]
    pub fn separators(&self) -> &[String] { &self.separators }

    /// The card-segment patterns and their segments, user patterns first.
    #[must_use]
    pub fn card_segment_patterns(&self) -> &[(Regex, String)] { &self.card_segment_patterns }

    /// The league hint patterns, user patterns first.
    #[must_use]
    pub fn league_hints(&self) -> &[(Regex, Hint)] { &self.league_hints }

    /// The sport hint patterns, user patterns first.
    #[must_use]
    pub fn sport_hints(&self) -> &[(Regex, Hint)] { &self.sport_hints }

    /// Placeholder pattern count, for the data-integrity test.
    #[cfg(test)]
    pub(crate) fn pattern_counts(&self) -> [usize; 7] {
        [
            self.event_type_patterns.len(),
            self.league_hints.len(),
            self.sport_hints.len(),
            self.placeholder_patterns.len(),
            self.card_segment_patterns.len(),
            self.exclusion_patterns.len(),
            self.separators.len(),
        ]
    }
}

/// Parses a league target: a plain code, or a JSON array of codes.
#[must_use]
pub fn parse_league_target(value: &str) -> Hint {
    if value.starts_with('[') {
        if let Ok(values) = serde_json::from_str::<Vec<String>>(value) {
            if let Some(hint) = Hint::from_codes(values) {
                return hint;
            }
        }
    }
    Hint::One(value.to_string())
}

/// Parses a sport target: a plain name, or a JSON array of names. A
/// single-element array collapses to the plain name.
#[must_use]
pub fn parse_sport_target(value: &str) -> Target {
    if value.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(value) {
            return match parsed.len() {
                1 => parsed.into_iter().next().map_or(Target::One(String::new()), Target::One),
                _ => Target::Many(parsed),
            };
        }
    }
    Target::One(value.to_string())
}

struct LeagueMaps {
    codes: HashMap<String, String>,
    aliases: HashMap<String, String>,
    displays: HashMap<String, String>,
}

fn league_maps() -> &'static LeagueMaps {
    static MAPS: OnceLock<LeagueMaps> = OnceLock::new();
    MAPS.get_or_init(|| {
        let mut maps = LeagueMaps { codes: HashMap::new(), aliases: HashMap::new(), displays: HashMap::new() };
        for league in crate::leagues::all() {
            let canonical = league.league_code.clone();
            maps.codes.insert(canonical.to_lowercase(), canonical.clone());
            for alias in [&league.league_id, &league.league_alias].into_iter().flatten() {
                if !alias.is_empty() {
                    maps.aliases.entry(alias.to_lowercase()).or_insert_with(|| canonical.clone());
                }
            }
            if !league.display_name.is_empty() {
                maps.displays
                    .entry(league.display_name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase())
                    .or_insert(canonical);
            }
        }
        maps
    })
}

/// Resolves a league alias or short code to its canonical code.
#[must_use]
pub fn resolve_league_code(code: &str) -> String {
    let key = code.to_lowercase();
    let maps = league_maps();
    maps.codes.get(&key).or_else(|| maps.aliases.get(&key)).cloned().unwrap_or_else(|| code.to_string())
}

/// Resolves free text naming a league to its canonical code(s).
///
/// A custom league regex captures what the provider writes, usually a display
/// name (`Serie A`) rather than the code a group subscribes to (`ita.1`).
/// Looked up most-exact first: a code, then an id/alias, then a display name,
/// then the hint patterns (with a `:` appended, since they need a delimiter).
#[must_use]
pub fn resolve_league_name(name: &str, keywords: &DetectionKeywords) -> Option<Hint> {
    let key = name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    if key.is_empty() {
        return None;
    }
    let maps = league_maps();
    if let Some(code) = maps.codes.get(&key).or_else(|| maps.aliases.get(&key)).or_else(|| maps.displays.get(&key)) {
        return Some(Hint::One(code.clone()));
    }
    keywords.detect_league(&format!("{key}:"))
}
