//! Stream ordering inside a channel.
//!
//! Rules come in two classes. A *priority* rule is a first-match-wins band:
//! the first (lowest `priority`) matching rule sets the stream's hard band. A
//! *score* rule adds its signed points; when any score rule exists the summed
//! score ranks streams inside their band. `catch_all` is only the baseline —
//! it never claims the band and never scores.
//!
//! Only rules that need nothing but the stream itself are evaluated here: the
//! M3U input, the source group, a name regex, the stream type, team and side
//! feeds, and the catch-all. Stored priorities are what the host's own stream
//! list needs, so they travel with the ordered members.

use crate::{lifecycle::identity::FeedSide, model::Event};
use serde::{Deserialize, Deserializer, Serialize};
use std::cmp::Ordering;

/// The band of a stream no rule matched.
pub const NO_MATCH_PRIORITY: i64 = 999;

/// Keeps bands strictly separated while additive scores rank inside them.
pub const BAND_STRIDE: i64 = 1_000_000;

const SCORE_CLAMP: i64 = BAND_STRIDE / 2 - 1;

/// Whether an event lists a home- or away-market broadcaster.
///
/// A listing with no home/away market is one neither team's own broadcast is
/// showing — the exclusive national game where a team-branded stream is dark.
/// A listing without any market tags at all is unknown, never "no".
#[must_use]
pub fn has_local_broadcast(event: &Event) -> Option<bool> {
    let markets: Vec<&str> = event
        .broadcasts
        .iter()
        .filter_map(|broadcast| broadcast.market.as_deref())
        .map(str::trim)
        .filter(|market| !market.is_empty())
        .collect();
    if markets.is_empty() {
        return None;
    }
    Some(markets.iter().any(|market| market.eq_ignore_ascii_case("home") || market.eq_ignore_ascii_case("away")))
}

/// What kind of stream a match produced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamMatchType {
    /// The stream names a fixture, so it belongs to an event channel.
    #[default]
    Event,
    /// The stream names one team, so it belongs to a team channel.
    Team,
}

impl StreamMatchType {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            StreamMatchType::Event => "event",
            StreamMatchType::Team => "team",
        }
    }
}

/// The kind of evidence a rule matches on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleType {
    /// The M3U account (input) name.
    M3u,
    /// The source group name.
    Group,
    /// A regex over the stream name.
    Regex,
    /// The stream type (`event` or `team`), optionally filtered by team.
    StreamType,
    /// A named team's feed.
    TeamFeed,
    /// Streams whose feed side is home.
    HomeFeed,
    /// Streams whose feed side is away.
    AwayFeed,
    /// The baseline every unmatched stream falls to.
    #[default]
    CatchAll,
    /// A rule type this build does not evaluate.
    #[serde(other)]
    Unsupported,
}

/// Whether a rule sets a band or contributes points.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleMode {
    /// First match wins the stream's band.
    #[default]
    Priority,
    /// Every match adds its points.
    Score,
}

/// One ordering rule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OrderingRule {
    #[serde(rename = "type")]
    pub rule_type: RuleType,
    pub value: String,
    pub priority: i64,
    pub mode: RuleMode,
    pub points: i64,
    /// `no_local_broadcast` or `season:<type>`; empty means always.
    pub condition: String,
}

impl<'de> Deserialize<'de> for OrderingRule {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Repr {
            #[serde(rename = "type", default)]
            rule_type: String,
            #[serde(default)]
            value: String,
            #[serde(default)]
            priority: i64,
            #[serde(default)]
            mode: Option<String>,
            #[serde(default)]
            points: Option<serde_json::Value>,
            #[serde(default)]
            condition: String,
        }
        let repr = Repr::deserialize(deserializer)?;
        let rule_type = match repr.rule_type.trim().to_ascii_lowercase().as_str() {
            "m3u" => RuleType::M3u,
            "group" => RuleType::Group,
            "regex" => RuleType::Regex,
            "stream_type" => RuleType::StreamType,
            "team_feed" => RuleType::TeamFeed,
            "home_feed" => RuleType::HomeFeed,
            "away_feed" => RuleType::AwayFeed,
            "catch_all" => RuleType::CatchAll,
            _ => RuleType::Unsupported,
        };
        let mode = match repr.mode.as_deref().map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("score") => RuleMode::Score,
            _ => RuleMode::Priority,
        };
        let points = repr.points.and_then(|value| value.as_i64()).unwrap_or(0);
        Ok(Self { rule_type, value: repr.value, priority: repr.priority, mode, points, condition: repr.condition })
    }
}

/// What a rule may ask about the game behind a stream.
///
/// `None` is unknown, and unknown never satisfies a condition: a rule gated on
/// a fact the stream does not carry neither promotes nor demotes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameFacts {
    pub season_type: Option<String>,
    pub has_local_broadcast: Option<bool>,
}

/// One stream, as ordering rules see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFacts<'a> {
    pub stream_key: &'a str,
    pub stream_name: &'a str,
    pub input_name: &'a str,
    pub group: &'a str,
    pub match_type: StreamMatchType,
    /// The match method (`epg`, `fuzzy`, ...), when known.
    pub match_method: Option<&'a str>,
    pub provider: &'a str,
    pub sport: &'a str,
    pub league: &'a str,
    pub feed_team_id: Option<&'a str>,
    pub feed_side: Option<FeedSide>,
    pub game: GameFacts,
}

impl<'a> Default for StreamFacts<'a> {
    fn default() -> Self {
        Self {
            stream_key: "",
            stream_name: "",
            input_name: "",
            group: "",
            match_type: StreamMatchType::Event,
            match_method: None,
            provider: "",
            sport: "",
            league: "",
            feed_team_id: None,
            feed_side: None,
            game: GameFacts::default(),
        }
    }
}

/// Stream ordering configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderingSettings {
    #[serde(default)]
    pub rules: Vec<OrderingRule>,
    /// Keep the stream a viewer is watching in slot one while the event airs.
    #[serde(default = "default_pin")]
    pub pin_top_stream_while_live: bool,
}

const fn default_pin() -> bool { true }

impl Default for OrderingSettings {
    fn default() -> Self { Self { rules: Vec::new(), pin_top_stream_while_live: true } }
}

fn condition_met(condition: &str, game: &GameFacts) -> bool {
    let condition = condition.trim();
    if condition.is_empty() {
        return true;
    }
    if condition == "no_local_broadcast" {
        return game.has_local_broadcast == Some(false);
    }
    if let Some(season) = condition.strip_prefix("season:") {
        return game.season_type.as_deref() == Some(season);
    }
    false
}

/// One parsed team-feed selection key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TeamFeedKey {
    provider: Option<String>,
    league: Option<String>,
    team_id: String,
}

fn parse_team_feed_keys(value: &str) -> Vec<TeamFeedKey> {
    value
        .split(',')
        .filter_map(|key| {
            let parts: Vec<&str> = key.trim().split(':').map(str::trim).filter(|p| !p.is_empty()).collect();
            match parts.as_slice() {
                [provider, league, team_id] => Some(TeamFeedKey {
                    provider: Some(provider.to_ascii_lowercase()),
                    league: Some(league.to_ascii_lowercase()),
                    team_id: (*team_id).to_string(),
                }),
                [provider, team_id] => Some(TeamFeedKey {
                    provider: Some(provider.to_ascii_lowercase()),
                    league: None,
                    team_id: (*team_id).to_string(),
                }),
                _ => None,
            }
        })
        .collect()
}

struct CompiledRule {
    rule: OrderingRule,
    regex: Option<fancy_regex::Regex>,
}

impl CompiledRule {
    fn new(rule: OrderingRule) -> Self {
        let regex = match rule.rule_type {
            RuleType::Regex if !rule.value.trim().is_empty() => {
                fancy_regex::Regex::new(&format!("(?i:{})", rule.value)).ok()
            }
            _ => None,
        };
        Self { rule, regex }
    }

    fn matches(&self, facts: &StreamFacts) -> bool {
        if !condition_met(&self.rule.condition, &facts.game) {
            return false;
        }
        let value = self.rule.value.trim();
        match self.rule.rule_type {
            RuleType::M3u => !value.is_empty() && facts.input_name.trim().eq_ignore_ascii_case(value),
            RuleType::Group => !value.is_empty() && facts.group.trim().eq_ignore_ascii_case(value),
            RuleType::Regex => {
                self.regex.as_ref().is_some_and(|regex| regex.is_match(facts.stream_name).unwrap_or(false))
            }
            RuleType::StreamType => {
                if facts.match_method == Some("epg") {
                    return false;
                }
                let (stream_type, raw_keys) = value.split_once('|').map_or((value, ""), |(kind, keys)| (kind, keys));
                if !facts.match_type.as_str().eq_ignore_ascii_case(stream_type.trim()) {
                    return false;
                }
                let keys: Vec<&str> = raw_keys
                    .split(',')
                    .filter_map(|key| key.trim().split(':').next_back())
                    .filter(|id| !id.is_empty())
                    .collect();
                keys.is_empty() || facts.feed_team_id.is_some_and(|feed| keys.contains(&feed))
            }
            RuleType::TeamFeed => team_feed_matches(value, facts),
            RuleType::HomeFeed => facts.feed_side == Some(FeedSide::Home),
            RuleType::AwayFeed => facts.feed_side == Some(FeedSide::Away),
            RuleType::CatchAll | RuleType::Unsupported => false,
        }
    }
}

fn team_feed_matches(value: &str, facts: &StreamFacts) -> bool {
    let Some(feed_team_id) = facts.feed_team_id else {
        return false;
    };
    parse_team_feed_keys(value).iter().any(|key| {
        key.team_id == feed_team_id
            && key.league.as_deref().is_none_or(|league| league.eq_ignore_ascii_case(facts.league))
            && key.provider.as_deref().is_none_or(|provider| provider.eq_ignore_ascii_case(facts.provider))
    })
}

/// The ordering rules, compiled once per run.
pub struct OrderingEngine {
    rules: Vec<CompiledRule>,
    has_score_rules: bool,
}

impl OrderingEngine {
    /// Compiles the rules, ordered by priority (stable, so equal priorities
    /// keep their configured order).
    #[must_use]
    pub fn new(settings: &OrderingSettings) -> Self {
        let mut rules: Vec<CompiledRule> = settings.rules.iter().cloned().map(CompiledRule::new).collect();
        rules.sort_by_key(|compiled| compiled.rule.priority);
        let has_score_rules = rules
            .iter()
            .any(|compiled| compiled.rule.mode == RuleMode::Score && compiled.rule.rule_type != RuleType::CatchAll);
        Self { rules, has_score_rules }
    }

    /// Whether any rule is configured at all.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.rules.is_empty() }

    /// A stream's sortable priority: lower sorts first.
    #[must_use]
    pub fn priority(&self, facts: &StreamFacts) -> i64 {
        let mut catch_all = NO_MATCH_PRIORITY;
        let mut band: Option<i64> = None;
        let mut score: i64 = 0;
        for compiled in &self.rules {
            if compiled.rule.rule_type == RuleType::CatchAll {
                catch_all = compiled.rule.priority;
                continue;
            }
            if !compiled.matches(facts) {
                continue;
            }
            match compiled.rule.mode {
                RuleMode::Score => score = score.saturating_add(compiled.rule.points),
                RuleMode::Priority => {
                    if band.is_none() {
                        band = Some(compiled.rule.priority);
                    }
                }
            }
        }
        let band = band.unwrap_or(catch_all);
        if self.has_score_rules {
            band.saturating_mul(BAND_STRIDE).saturating_sub(score.clamp(-SCORE_CLAMP, SCORE_CLAMP))
        } else {
            band
        }
    }

    /// Members ordered by computed priority, then input name and stream key.
    ///
    /// The tie-break is deterministic: two streams of one event that score
    /// alike must not swap places between runs.
    #[must_use]
    pub fn order(&self, streams: &[StreamFacts]) -> Vec<usize> {
        let mut indices: Vec<usize> = (0..streams.len()).collect();
        indices.sort_by(|left, right| {
            let (Some(left_facts), Some(right_facts)) = (streams.get(*left), streams.get(*right)) else {
                return Ordering::Equal;
            };
            self.priority(left_facts)
                .cmp(&self.priority(right_facts))
                // A stream that names the game beats a normal channel that only shows it.
                .then_with(|| (left_facts.match_method == Some("epg")).cmp(&(right_facts.match_method == Some("epg"))))
                .then_with(|| left_facts.input_name.to_lowercase().cmp(&right_facts.input_name.to_lowercase()))
                .then_with(|| left_facts.stream_key.cmp(right_facts.stream_key))
        });
        indices
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_guide_match_follows_the_streams_that_name_the_game() {
        let guide = StreamFacts { input_name: "a", stream_key: "1", match_method: Some("epg"), ..facts("ESPN 2") };
        let named = StreamFacts { input_name: "b", stream_key: "2", match_method: Some("fuzzy"), ..facts("Lions") };
        let baseline = engine(Vec::new());
        assert_eq!(baseline.order(&[guide, named]), [1, 0]);
    }

    fn rule(rule_type: RuleType, value: &str, priority: i64) -> OrderingRule {
        OrderingRule { rule_type, value: value.to_string(), priority, ..OrderingRule::default() }
    }

    fn score(rule_type: RuleType, value: &str, points: i64) -> OrderingRule {
        OrderingRule {
            rule_type,
            value: value.to_string(),
            priority: 99,
            mode: RuleMode::Score,
            points,
            ..OrderingRule::default()
        }
    }

    fn facts<'a>(name: &'a str) -> StreamFacts<'a> {
        StreamFacts { stream_name: name, stream_key: name, ..StreamFacts::default() }
    }

    fn engine(rules: Vec<OrderingRule>) -> OrderingEngine {
        OrderingEngine::new(&OrderingSettings { rules, ..OrderingSettings::default() })
    }

    #[test]
    fn unmatched_streams_fall_to_the_catch_all_band() {
        let ordering = engine(vec![rule(RuleType::CatchAll, "", 500)]);
        assert_eq!(ordering.priority(&facts("anything")), 500);
        let no_catch_all = engine(vec![]);
        assert_eq!(no_catch_all.priority(&facts("anything")), NO_MATCH_PRIORITY);
    }

    #[test]
    fn the_first_priority_match_sets_the_band() {
        let ordering = engine(vec![rule(RuleType::Regex, "4K", 10), rule(RuleType::Regex, "feed", 20)]);
        assert_eq!(ordering.priority(&facts("4K feed")), 10);
        assert_eq!(ordering.priority(&facts("plain feed")), 20);
        assert_eq!(ordering.priority(&facts("plain")), NO_MATCH_PRIORITY);
    }

    #[test]
    fn m3u_and_group_rules_match_case_insensitively() {
        let ordering = engine(vec![rule(RuleType::M3u, "Acme", 1), rule(RuleType::Group, "US| Sports", 2)]);
        let mut stream = facts("x");
        stream.input_name = "ACME";
        assert_eq!(ordering.priority(&stream), 1);
        stream.input_name = "Other";
        stream.group = "us| sports";
        assert_eq!(ordering.priority(&stream), 2);
    }

    #[test]
    fn stream_type_rules_skip_epg_matches() {
        let ordering = engine(vec![rule(RuleType::StreamType, "team", 5)]);
        let mut stream = facts("MLB | Brewers");
        stream.match_type = StreamMatchType::Team;
        assert_eq!(ordering.priority(&stream), 5);
        stream.match_method = Some("epg");
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY);
    }

    #[test]
    fn feed_side_rules_never_guess_an_unknown_side() {
        let ordering = engine(vec![rule(RuleType::HomeFeed, "", 1), rule(RuleType::AwayFeed, "", 2)]);
        let mut stream = facts("feed");
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY);
        stream.feed_side = Some(FeedSide::Home);
        assert_eq!(ordering.priority(&stream), 1);
        stream.feed_side = Some(FeedSide::Away);
        assert_eq!(ordering.priority(&stream), 2);
    }

    #[test]
    fn team_feed_rules_use_the_persisted_feed_team() {
        let ordering = engine(vec![rule(RuleType::TeamFeed, "espn:mlb:158,espn:nfl:8", 1)]);
        let mut stream = facts("feed");
        stream.provider = "espn";
        stream.league = "mlb";
        stream.feed_team_id = Some("158");
        assert_eq!(ordering.priority(&stream), 1);
        stream.league = "nfl";
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY);
        stream.league = "mlb";
        stream.feed_team_id = None;
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY);
    }

    #[test]
    fn score_rules_rank_inside_the_band() {
        let ordering = engine(vec![
            rule(RuleType::Regex, ".*", 500),
            score(RuleType::Regex, "4K", 25),
            score(RuleType::Regex, "SD", -50),
        ]);
        let baseline = 500 * BAND_STRIDE;
        assert_eq!(ordering.priority(&facts("HD feed")), baseline);
        assert_eq!(ordering.priority(&facts("4K feed")), baseline - 25);
        assert_eq!(ordering.priority(&facts("SD feed")), baseline + 50);
        assert!(ordering.priority(&facts("4K feed")) < ordering.priority(&facts("HD feed")));
    }

    #[test]
    fn score_points_cannot_bleed_across_bands() {
        let ordering = engine(vec![rule(RuleType::Regex, "top", 1), score(RuleType::Regex, "huge", SCORE_CLAMP)]);
        assert_eq!(ordering.priority(&facts("top huge")), BAND_STRIDE - SCORE_CLAMP);
        assert!(ordering.priority(&facts("top huge")) < ordering.priority(&facts("other")));
    }

    #[test]
    fn a_condition_only_fires_when_the_fact_is_known() {
        let mut demote = score(RuleType::StreamType, "team", -20_000);
        demote.condition = "no_local_broadcast".to_string();
        let ordering = engine(vec![demote]);
        let mut stream = facts("MLB | Brewers");
        stream.match_type = StreamMatchType::Team;
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY * BAND_STRIDE);
        stream.game.has_local_broadcast = Some(true);
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY * BAND_STRIDE);
        stream.game.has_local_broadcast = Some(false);
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY * BAND_STRIDE + 20_000);
    }

    #[test]
    fn an_unrecognised_condition_matches_nothing() {
        let mut demote = score(RuleType::StreamType, "team", -500);
        demote.condition = "full_moon".to_string();
        let ordering = engine(vec![demote]);
        let mut stream = facts("x");
        stream.match_type = StreamMatchType::Team;
        stream.game.has_local_broadcast = Some(false);
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY * BAND_STRIDE);
    }

    #[test]
    fn season_conditions_match_their_own_season_only() {
        let mut demote = score(RuleType::StreamType, "team", -500);
        demote.condition = "season:postseason".to_string();
        let ordering = engine(vec![demote]);
        let mut stream = facts("x");
        stream.match_type = StreamMatchType::Team;
        stream.game.season_type = Some("regular".to_string());
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY * BAND_STRIDE);
        stream.game.season_type = Some("postseason".to_string());
        assert_eq!(ordering.priority(&stream), NO_MATCH_PRIORITY * BAND_STRIDE + 500);
    }

    #[test]
    fn a_broadcast_market_tells_a_local_game_from_a_dark_one() {
        use crate::model::Broadcast;
        let mut event = crate::templates::testing::event(
            crate::templates::testing::team("1", "Home", "HOM", "HOM", "mlb", "baseball"),
            crate::templates::testing::team("2", "Away", "AWY", "AWY", "mlb", "baseball"),
            "mlb",
            "baseball",
            0,
        );
        assert_eq!(has_local_broadcast(&event), None);
        event.broadcasts = vec![Broadcast { name: "Peacock".to_string(), market: Some("national".to_string()) }];
        assert_eq!(has_local_broadcast(&event), Some(false));
        event.broadcasts.push(Broadcast { name: "Brewers.TV".to_string(), market: Some("away".to_string()) });
        assert_eq!(has_local_broadcast(&event), Some(true));
        event.broadcasts = vec![Broadcast { name: "MLB.TV".to_string(), market: Some(" ".to_string()) }];
        assert_eq!(has_local_broadcast(&event), None);
    }

    #[test]
    fn members_order_by_priority_then_input_and_key() {
        let ordering = engine(vec![rule(RuleType::M3u, "Good", 1)]);
        let mut first = facts("b");
        first.input_name = "Other";
        let mut second = facts("z");
        second.input_name = "Good";
        let mut third = facts("a");
        third.input_name = "Good";
        let streams = [first, second, third];
        assert_eq!(ordering.order(&streams), vec![2, 1, 0]);
    }

    #[test]
    fn rules_parse_legacy_and_new_shapes() {
        let legacy: OrderingRule =
            serde_json::from_value(json!({"type": "m3u", "value": "Acme", "priority": 5})).unwrap();
        assert_eq!(legacy.mode, RuleMode::Priority);
        assert_eq!(legacy.points, 0);
        let scored: OrderingRule = serde_json::from_value(
            json!({"type": "regex", "value": ".*4K.*", "priority": 99, "mode": "score", "points": 25}),
        )
        .unwrap();
        assert_eq!(scored.mode, RuleMode::Score);
        assert_eq!(scored.points, 25);
        let negative: OrderingRule = serde_json::from_value(
            json!({"type": "regex", "value": ".*SD.*", "priority": 99, "mode": "score", "points": -50}),
        )
        .unwrap();
        assert_eq!(negative.points, -50);
        let bodged: OrderingRule =
            serde_json::from_value(json!({"type": "m3u", "value": "Acme", "priority": 5, "mode": "bogus"})).unwrap();
        assert_eq!(bodged.mode, RuleMode::Priority);
        let bad_points: OrderingRule = serde_json::from_value(
            json!({"type": "m3u", "value": "Acme", "priority": 5, "mode": "score", "points": "abc"}),
        )
        .unwrap();
        assert_eq!(bad_points.points, 0);
        let bool_points: OrderingRule = serde_json::from_value(
            json!({"type": "regex", "value": ".*x.*", "priority": 99, "mode": "score", "points": true}),
        )
        .unwrap();
        assert_eq!(bool_points.points, 0);
        let unknown: OrderingRule =
            serde_json::from_value(json!({"type": "stats_metric", "value": "x", "priority": 1})).unwrap();
        assert_eq!(unknown.rule_type, RuleType::Unsupported);
    }
}
