//! Duplicate handling, exception keywords and feed separation.
//!
//! Every matched stream ends up either folded into an event's channel
//! (`consolidate`), given a channel of its own (`separate`), or dropped
//! (`ignore`). An exception keyword can override the global mode per stream —
//! a "Spanish" keyword in separate mode puts the Spanish feed on its own
//! channel, and one in ignore mode drops the stream before any channel is
//! looked at. An `Ignore` keyword outranks every other keyword a stream
//! matches, so a stream the user did not want is not kept because it is also
//! 4K.
//!
//! Feed separation puts home and away feeds of one event on separate
//! channels, keyed by the provider's feed team.

use serde::{Deserialize, Serialize};

/// How duplicate streams of one event are handled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateMode {
    /// All streams of an event share one channel.
    #[default]
    Consolidate,
    /// Every stream gets a channel of its own.
    Separate,
    /// The first stream wins; the rest are skipped.
    Ignore,
}

impl DuplicateMode {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            DuplicateMode::Consolidate => "consolidate",
            DuplicateMode::Separate => "separate",
            DuplicateMode::Ignore => "ignore",
        }
    }

    /// Parses `consolidate`/`separate`/`ignore`, ignoring case.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "consolidate" => Some(DuplicateMode::Consolidate),
            "separate" => Some(DuplicateMode::Separate),
            "ignore" => Some(DuplicateMode::Ignore),
            _ => None,
        }
    }
}

/// One exception keyword.
///
/// `terms` are matched as whole words or phrases in the stream name (and in an
/// EPG programme title); `stream_pattern` and `group_pattern` are user regexes
/// over the stream name and the source group name; `stream_keys` pin a stream
/// to this keyword regardless of its name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExceptionKeyword {
    /// The label used for channel naming and the `{exception_keyword}` field.
    pub label: String,
    #[serde(default)]
    pub terms: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_pattern: Option<String>,
    /// Source groups the user picked for this keyword.
    #[serde(default)]
    pub group_names: Vec<String>,
    /// Stream keys the user pinned to this keyword.
    #[serde(default)]
    pub stream_keys: Vec<String>,
    #[serde(default)]
    pub behavior: DuplicateMode,
    /// Precedence among keywords matching one stream; lower wins on ties.
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

const fn default_enabled() -> bool { true }

/// A keyword that matched, with the behavior it overrides the mode with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeywordMatch {
    pub label: String,
    pub behavior: DuplicateMode,
}

/// The configured keywords, compiled once per run.
#[derive(Debug, Default)]
pub struct KeywordSet {
    keywords: Vec<CompiledKeyword>,
}

#[derive(Debug)]
struct CompiledKeyword {
    label: String,
    terms: Vec<String>,
    stream_pattern: Option<fancy_regex::Regex>,
    group_pattern: Option<fancy_regex::Regex>,
    group_names: Vec<String>,
    stream_keys: Vec<String>,
    behavior: DuplicateMode,
}

fn compile_case_insensitive(pattern: &str) -> Option<fancy_regex::Regex> {
    if pattern.trim().is_empty() {
        return None;
    }
    fancy_regex::Regex::new(&format!("(?i:{pattern})")).ok()
}

fn is_word_char(ch: char) -> bool { ch.is_alphanumeric() || ch == '_' }

/// Whole-word (or whole-phrase) occurrence of `term` in `haystack`, both
/// lowercased. A term starting or ending with a non-word character needs no
/// boundary on that side, so `(ESP)` still matches.
fn contains_term(haystack: &str, term: &str) -> bool {
    if term.is_empty() {
        return false;
    }
    let boundary_start = term.chars().next().is_some_and(is_word_char);
    let boundary_end = term.chars().last().is_some_and(is_word_char);
    let mut from = 0;
    while let Some(offset) = haystack.get(from..).and_then(|rest| rest.find(term)) {
        let start = from + offset;
        let end = start + term.len();
        let before_ok = !boundary_start
            || haystack.get(..start).and_then(|prefix| prefix.chars().next_back()).is_none_or(|ch| !is_word_char(ch));
        let after_ok = !boundary_end
            || haystack.get(end..).and_then(|suffix| suffix.chars().next()).is_none_or(|ch| !is_word_char(ch));
        if before_ok && after_ok {
            return true;
        }
        from = start + term.chars().next().map_or(1, char::len_utf8);
    }
    false
}

impl CompiledKeyword {
    fn new(keyword: &ExceptionKeyword) -> Self {
        Self {
            label: keyword.label.clone(),
            terms: keyword
                .terms
                .iter()
                .map(|term| term.trim().to_lowercase())
                .filter(|term| !term.is_empty())
                .collect(),
            stream_pattern: keyword.stream_pattern.as_deref().and_then(compile_case_insensitive),
            group_pattern: keyword.group_pattern.as_deref().and_then(compile_case_insensitive),
            group_names: keyword
                .group_names
                .iter()
                .map(|name| name.trim().to_lowercase())
                .filter(|name| !name.is_empty())
                .collect(),
            stream_keys: keyword.stream_keys.clone(),
            behavior: keyword.behavior,
        }
    }

    fn matched(&self) -> KeywordMatch { KeywordMatch { label: self.label.clone(), behavior: self.behavior } }

    fn matches_pinned(&self, stream_key: Option<&str>) -> bool {
        stream_key.is_some_and(|key| self.stream_keys.iter().any(|pinned| pinned == key))
    }

    /// A term match that respects the event's own name as a guard: a term the
    /// event is named with never fires.
    fn matches_terms(&self, text: &str, event_text: &str) -> bool {
        let lowered = text.to_lowercase();
        let event_lowered = event_text.to_lowercase();
        self.terms.iter().any(|term| {
            contains_term(&lowered, term) && !(contains_term(&event_lowered, term) && !event_lowered.is_empty())
        })
    }

    fn matches_stream(&self, stream_name: &str, event_text: &str) -> bool {
        if self.matches_terms(stream_name, event_text) {
            return true;
        }
        self.stream_pattern.as_ref().is_some_and(|pattern| pattern.is_match(stream_name).unwrap_or(false))
    }

    fn matches_programme(&self, program_title: &str, event_text: &str) -> bool {
        self.matches_terms(program_title, event_text)
    }

    fn matches_group(&self, group_name: &str) -> bool {
        let lowered = group_name.trim().to_lowercase();
        if self.group_names.iter().any(|name| name == &lowered) {
            return true;
        }
        self.group_pattern.as_ref().is_some_and(|pattern| pattern.is_match(group_name).unwrap_or(false))
    }
}

impl KeywordSet {
    /// Compiles the enabled keywords, keeping the caller's precedence order.
    #[must_use]
    pub fn new(keywords: &[ExceptionKeyword]) -> Self {
        let mut enabled: Vec<&ExceptionKeyword> = keywords.iter().filter(|keyword| keyword.enabled).collect();
        enabled.sort_by_key(|keyword| keyword.sort_order);
        Self { keywords: enabled.into_iter().map(CompiledKeyword::new).collect() }
    }

    /// Whether no keyword is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.keywords.is_empty() }

    /// The first keyword matching this stream, if any.
    ///
    /// Evidence runs from the most specific to the least: a pinned stream,
    /// the stream name (terms, then regex), an EPG programme title, then the
    /// source group. Within one kind the earlier keyword wins. An `Ignore`
    /// match found by any kind outranks a non-ignore winner.
    #[must_use]
    pub fn match_stream(
        &self,
        stream_key: Option<&str>,
        stream_name: &str,
        event_text: &str,
        program_title: Option<&str>,
        group_name: Option<&str>,
    ) -> Option<KeywordMatch> {
        if let Some(pinned) = self.keywords.iter().find(|keyword| keyword.matches_pinned(stream_key)) {
            return Some(pinned.matched());
        }
        let winner = self.first_match(stream_name, event_text, program_title, group_name)?;
        if winner.behavior == DuplicateMode::Ignore {
            return Some(winner);
        }
        let ignored = self
            .keywords
            .iter()
            .filter(|keyword| keyword.behavior == DuplicateMode::Ignore)
            .find(|keyword| {
                keyword.matches_stream(stream_name, event_text)
                    || program_title.is_some_and(|title| keyword.matches_programme(title, event_text))
                    || group_name.is_some_and(|group| keyword.matches_group(group))
            })
            .map(CompiledKeyword::matched);
        ignored.or(Some(winner))
    }

    fn first_match(
        &self,
        stream_name: &str,
        event_text: &str,
        program_title: Option<&str>,
        group_name: Option<&str>,
    ) -> Option<KeywordMatch> {
        if let Some(keyword) = self.keywords.iter().find(|keyword| keyword.matches_stream(stream_name, event_text)) {
            return Some(keyword.matched());
        }
        if let Some(title) = program_title.filter(|title| !title.is_empty()) {
            if let Some(keyword) = self.keywords.iter().find(|keyword| keyword.matches_programme(title, event_text)) {
                return Some(keyword.matched());
            }
        }
        if let Some(group) = group_name.filter(|group| !group.is_empty()) {
            if let Some(keyword) = self.keywords.iter().find(|keyword| keyword.matches_group(group)) {
                return Some(keyword.matched());
            }
        }
        None
    }
}

/// The label `{exception_keyword}` renders: the keyword, else the configured
/// label for channels no keyword matched, else empty.
#[must_use]
pub fn keyword_display_value(keyword: Option<&str>, untagged_label: Option<&str>) -> String {
    keyword
        .map(str::trim)
        .filter(|keyword| !keyword.is_empty())
        .or_else(|| untagged_label.map(str::trim).filter(|label| !label.is_empty()))
        .unwrap_or("")
        .to_string()
}

/// How a feed-separated channel is labelled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedLabelStyle {
    #[default]
    TeamName,
    ShortName,
    HomeAway,
}

/// What happens to a stream of unknown side on a game that has separated feeds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnlabeledStreams {
    /// Give it the event's base channel.
    #[default]
    Separate,
    /// Skip it: the user only wants the labelled feeds.
    Ignore,
}

/// Feed separation settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedSeparationSettings {
    /// Master toggle.
    pub enabled: bool,
    /// Sport codes the split applies to; empty means every sport.
    pub sports: Vec<String>,
    pub label_style: FeedLabelStyle,
    pub unlabeled: UnlabeledStreams,
    /// Extra whole terms that name the home feed, ahead of the built-in patterns.
    #[serde(default)]
    pub home_terms: Vec<String>,
    /// Extra whole terms that name the away feed, ahead of the built-in patterns.
    #[serde(default)]
    pub away_terms: Vec<String>,
}

impl Default for FeedSeparationSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            sports: Vec::new(),
            label_style: FeedLabelStyle::TeamName,
            unlabeled: UnlabeledStreams::Separate,
            home_terms: Vec::new(),
            away_terms: Vec::new(),
        }
    }
}

impl FeedSeparationSettings {
    /// Whether feeds of `sport` are split into their own channels.
    #[must_use]
    pub fn applies_to(&self, sport: &str) -> bool {
        if !self.enabled {
            return false;
        }
        self.sports.is_empty() || self.sports.iter().any(|code| code.trim().eq_ignore_ascii_case(sport.trim()))
    }
}

/// The identity of one event channel: what makes two streams share a channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChannelIdentity {
    /// The event id with its segment (`401547679-prelims`).
    pub event_id: String,
    /// The exception keyword label.
    pub keyword: Option<String>,
    /// The separated feed's provider team id.
    pub feed_team_id: Option<String>,
    /// Set only in separate mode, where each stream is its own channel.
    pub stream_key: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyword(label: &str, terms: &[&str], behavior: DuplicateMode) -> ExceptionKeyword {
        ExceptionKeyword {
            label: label.to_string(),
            terms: terms.iter().map(|term| (*term).to_string()).collect(),
            behavior,
            enabled: true,
            ..ExceptionKeyword::default()
        }
    }

    fn set(keywords: &[ExceptionKeyword]) -> KeywordSet { KeywordSet::new(keywords) }

    #[test]
    fn whole_words_only_match_whole_words() {
        let keywords = set(&[keyword("Eli", &["Eli"], DuplicateMode::Separate)]);
        assert!(keywords.match_stream(None, "Peyton and Eli Show", "", None, None).is_some());
        assert!(keywords.match_stream(None, "Eli's Show", "", None, None).is_some());
        assert!(keywords.match_stream(None, "Pelicans feed", "", None, None).is_none());
    }

    #[test]
    fn special_characters_and_phrases_match() {
        let keywords = set(&[
            keyword("Spanish", &["(ESP)"], DuplicateMode::Separate),
            keyword("Duo", &["Peyton and Eli"], DuplicateMode::Separate),
        ]);
        assert!(keywords.match_stream(None, "Game (ESP)", "", None, None).is_some());
        assert!(keywords.match_stream(None, "Monday Night: Peyton and Eli", "", None, None).is_some());
        assert!(keywords.match_stream(None, "Game ESP", "", None, None).is_none());
    }

    #[test]
    fn a_term_never_fires_on_the_events_own_name() {
        let keywords = set(&[keyword("Spanish", &["Spanish"], DuplicateMode::Ignore)]);
        let event_text = "Tag Heuer Spanish Grand Prix | Spanish GP | Spain";
        assert!(keywords.match_stream(None, "F1: Spanish Grand Prix", event_text, None, None).is_none());
        assert_eq!(
            keywords
                .match_stream(None, "F1: Spanish Grand Prix (ESP)", event_text, None, None)
                .map(|matched| matched.label),
            None,
            "a different term would fire, but this keyword's term is the event's name"
        );
        let other = set(&[keyword("ESP", &["(ESP)"], DuplicateMode::Ignore)]);
        assert!(other.match_stream(None, "F1: Spanish Grand Prix (ESP)", event_text, None, None).is_some());
    }

    #[test]
    fn the_stream_name_wins_over_the_programme_title() {
        let keywords = set(&[
            keyword("Spanish", &["Spanish"], DuplicateMode::Separate),
            keyword("Duo", &["Peyton and Eli"], DuplicateMode::Separate),
        ]);
        let matched = keywords.match_stream(None, "NFL Spanish", "", Some("Peyton and Eli | DEN at KC"), None);
        assert_eq!(matched.map(|matched| matched.label).as_deref(), Some("Spanish"));
        let matched = keywords.match_stream(None, "ESPN 2", "", Some("Peyton and Eli | DEN at KC"), None);
        assert_eq!(matched.map(|matched| matched.label).as_deref(), Some("Duo"));
    }

    #[test]
    fn a_source_group_matches_by_pattern_or_picked_name() {
        let mut by_pattern = keyword("ES", &[], DuplicateMode::Separate);
        by_pattern.group_pattern = Some("^ES\\| DAZN$".to_string());
        let keywords = set(&[by_pattern]);
        assert!(keywords.match_stream(None, "NHL 1", "", None, Some("ES| DAZN")).is_some());
        assert!(keywords.match_stream(None, "NHL 1", "", None, Some("US| ESPN")).is_none());

        let mut picked = keyword("ES", &[], DuplicateMode::Separate);
        picked.group_names = vec!["ES| DAZN".to_string()];
        let keywords = set(&[picked]);
        assert!(keywords.match_stream(None, "NHL 1", "", None, Some("es| dazn")).is_some());
    }

    #[test]
    fn a_pinned_stream_wins_over_its_name() {
        let mut pinned = keyword("4K", &[], DuplicateMode::Separate);
        pinned.stream_keys = vec!["m3u:1".to_string()];
        let keywords = set(&[pinned]);
        assert!(keywords.match_stream(Some("m3u:1"), "Plain feed", "", None, None).is_some());
        assert!(keywords.match_stream(Some("m3u:2"), "Plain feed", "", None, None).is_none());
    }

    #[test]
    fn an_ignore_keyword_outranks_the_first_match() {
        let keywords = set(&[
            keyword("4K", &["4K"], DuplicateMode::Separate),
            keyword("Spanish", &["Spanish"], DuplicateMode::Ignore),
        ]);
        let matched = keywords.match_stream(None, "Spanish 4K feed", "", None, None);
        assert_eq!(matched, Some(KeywordMatch { label: "Spanish".to_string(), behavior: DuplicateMode::Ignore }));
    }

    #[test]
    fn the_first_keyword_of_a_kind_wins() {
        let keywords = set(&[
            keyword("4K", &["4K"], DuplicateMode::Separate),
            keyword("Spanish", &["Spanish"], DuplicateMode::Separate),
        ]);
        let matched = keywords.match_stream(None, "Spanish 4K feed", "", None, None);
        assert_eq!(matched.map(|matched| matched.label).as_deref(), Some("4K"));
    }

    #[test]
    fn a_disabled_keyword_is_ignored() {
        let mut disabled = keyword("Spanish", &["Spanish"], DuplicateMode::Ignore);
        disabled.enabled = false;
        assert!(set(&[disabled]).match_stream(None, "Spanish feed", "", None, None).is_none());
    }

    #[test]
    fn a_broken_user_regex_matches_nothing() {
        let mut broken = keyword("X", &[], DuplicateMode::Separate);
        broken.stream_pattern = Some("([".to_string());
        assert!(set(&[broken]).match_stream(None, "anything", "", None, None).is_none());
    }

    #[test]
    fn the_display_value_prefers_the_keyword_then_the_untagged_label() {
        assert_eq!(keyword_display_value(Some("ES"), Some("EN")), "ES");
        assert_eq!(keyword_display_value(None, Some("EN")), "EN");
        assert_eq!(keyword_display_value(None, None), "");
        assert_eq!(keyword_display_value(Some(""), None), "");
    }

    #[test]
    fn feed_separation_covers_the_configured_sports() {
        let mut settings = FeedSeparationSettings::default();
        assert!(!settings.applies_to("baseball"));
        settings.enabled = true;
        assert!(settings.applies_to("hockey"), "an empty list means every sport");
        settings.sports = vec!["baseball".to_string(), "basketball".to_string()];
        assert!(settings.applies_to("Baseball"));
        assert!(!settings.applies_to("hockey"));
    }

    #[test]
    fn duplicate_modes_round_trip_their_names() {
        assert_eq!(DuplicateMode::parse("Separate"), Some(DuplicateMode::Separate));
        assert_eq!(DuplicateMode::parse("nope"), None);
        assert_eq!(DuplicateMode::Ignore.as_str(), "ignore");
    }
}
