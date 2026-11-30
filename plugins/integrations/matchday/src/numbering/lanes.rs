//! Numbering lanes: the pinned block a channel belongs to.
//!
//! A channel numbers either inside a *pinned block* — a team, a league or a
//! sport given a fixed start — or inside the *default lane*, the global
//! channel range. Resolution is most specific first: home-team pin, away-team
//! pin, league pin, sport pin, default. A pin may additionally require a
//! season type, session/segment codes, a keyword kind and a channel kind; a
//! channel that does not satisfy a condition cannot use that block, and
//! unknown input (no season, no segment, no kind) satisfies no condition.
//!
//! Rows sharing a start form one lane (a named group), so a "Big events"
//! block can hold two leagues in one numbering range.

use crate::lifecycle::timing::DEFAULT_TIMEZONE;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The first number of the default lane.
pub const DEFAULT_RANGE_START: i64 = 101;

/// The highest number a channel may take.
pub const MAX_CHANNEL: i64 = 999_999;

/// Default spacing between events in `gap` mode.
pub const DEFAULT_GAP_SIZE: i64 = 3;

/// The priority of a sport or league with no configured sort order.
pub const DEFAULT_SORT_PRIORITY: i64 = 9999;

/// The season types a pin may require.
pub const SEASON_TYPES: &[&str] = &["preseason", "regular", "postseason", "offseason"];

/// How existing channel numbers behave across runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StabilityMode {
    /// Re-sort every channel into contiguous priority order each run.
    #[default]
    Compact,
    /// Sticky: new channels slot into a free number near their neighbours,
    /// spaced by the gap size; existing channels never move.
    Gap,
    /// Sticky: new channels append after the used range; nothing is displaced.
    Strict,
}

impl StabilityMode {
    /// Whether existing numbers are kept between runs.
    #[must_use]
    pub fn is_sticky(self) -> bool { matches!(self, StabilityMode::Gap | StabilityMode::Strict) }
}

/// The order channels are sorted in before numbering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelOrderMode {
    /// Priority team, sport, league, then start time.
    #[default]
    SportLeague,
    /// Priority team, start time, then sport and league.
    StartTime,
}

/// What a pin is scoped to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinScope {
    Team,
    League,
    Sport,
}

/// Which kind of managed channel a pin may require.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Team,
    Event,
}

/// Where a priority team floats to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityScope {
    /// Above every sport.
    All,
    /// Above the other leagues of its sport.
    Sport,
    /// Above the other games of its league.
    #[default]
    League,
}

/// A followed team, whose channels float ahead of their scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorityTeam {
    pub sport: String,
    pub team_name: String,
    #[serde(default)]
    pub scope: PriorityScope,
}

/// One pinned block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NumberingPin {
    /// The caller's row id; separates rows whose conditions are identical.
    #[serde(default)]
    pub id: i64,
    pub scope: PinScope,
    pub sport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub league_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_name: Option<String>,
    pub start: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyword: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_kind: Option<ChannelKind>,
    /// The channel group the block's channels go to: a group name, a pattern,
    /// or `static`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_group_mode: Option<String>,
    /// The static group name the block's channels fall back to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_group_static: Option<String>,
}

const fn default_enabled() -> bool { true }

impl Default for NumberingPin {
    fn default() -> Self {
        Self {
            id: 0,
            scope: PinScope::League,
            sport: String::new(),
            league_code: None,
            team_name: None,
            start: DEFAULT_RANGE_START,
            end: None,
            label: None,
            sort_order: 0,
            enabled: true,
            season_type: None,
            segments: Vec::new(),
            keyword: None,
            channel_kind: None,
            channel_group_mode: None,
            channel_group_static: None,
        }
    }
}

impl NumberingPin {
    /// The lane this row places channels in.
    #[must_use]
    pub fn lane(&self) -> Lane {
        Lane { id: Some(self.id), start: self.start, end: self.end, label: self.label.clone() }
    }
}

/// Channel numbering configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberingSettings {
    pub range_start: i64,
    pub range_end: Option<i64>,
    pub stability: StabilityMode,
    pub gap_size: i64,
    pub order: ChannelOrderMode,
    /// Sport code to its sort priority.
    pub sport_order: BTreeMap<String, i64>,
    /// (sport code, league code) to its sort priority.
    pub league_order: BTreeMap<(String, String), i64>,
    pub priority_teams: Vec<PriorityTeam>,
    pub pins: Vec<NumberingPin>,
    /// (league code, exception keyword) to the race-feed key it names
    /// (`driver:charles-leclerc`).
    pub race_feed_keys: BTreeMap<(String, String), String>,
    pub reset_enabled: bool,
    /// Minutes after the local midnight at which the daily re-layout may run.
    pub reset_time_minutes: u32,
    /// IANA timezone name the reset clock reads.
    pub timezone: String,
}

impl Default for NumberingSettings {
    fn default() -> Self {
        Self {
            range_start: DEFAULT_RANGE_START,
            range_end: None,
            stability: StabilityMode::Compact,
            gap_size: DEFAULT_GAP_SIZE,
            order: ChannelOrderMode::SportLeague,
            sport_order: BTreeMap::new(),
            league_order: BTreeMap::new(),
            priority_teams: Vec::new(),
            pins: Vec::new(),
            race_feed_keys: BTreeMap::new(),
            reset_enabled: true,
            reset_time_minutes: 4 * 60,
            timezone: DEFAULT_TIMEZONE.to_string(),
        }
    }
}

impl NumberingSettings {
    /// The gap size actually used: at least one.
    #[must_use]
    pub fn effective_gap_size(&self) -> i64 { self.gap_size.max(1) }

    /// Sets a sport's sort priority; the sport code is compared ignoring case.
    pub fn set_sport_priority(&mut self, sport: &str, priority: i64) {
        let sport = sport.trim().to_ascii_lowercase();
        if !sport.is_empty() {
            self.sport_order.insert(sport, priority);
        }
    }

    /// Sets a league's sort priority; sport and league are compared ignoring case.
    pub fn set_league_priority(&mut self, sport: &str, league: &str, priority: i64) {
        let sport = sport.trim().to_ascii_lowercase();
        let league = league.trim().to_ascii_lowercase();
        if !sport.is_empty() && !league.is_empty() {
            self.league_order.insert((sport, league), priority);
        }
    }

    /// Priority-team match keys: `(sport, team)` to its float scope.
    #[must_use]
    pub fn priority_team_scopes(&self) -> BTreeMap<(String, String), PriorityScope> {
        let mut scopes = BTreeMap::new();
        for team in &self.priority_teams {
            scopes.insert(
                (team.sport.trim().to_ascii_lowercase(), team.team_name.trim().to_ascii_lowercase()),
                team.scope,
            );
        }
        scopes
    }

    /// The default lane: the global channel range.
    #[must_use]
    pub fn default_lane(&self) -> Lane { Lane { id: None, start: self.range_start, end: self.range_end, label: None } }
}

/// A numbering lane: the range a channel is placed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    /// The row id of the lowest-ordered pin in the lane; `None` for the
    /// default lane.
    pub id: Option<i64>,
    pub start: i64,
    /// `None` means the lane runs to the range end (default lane) or without
    /// limit (a pinned block).
    pub end: Option<i64>,
    pub label: Option<String>,
}

impl Lane {
    /// Whether this is the global range.
    #[must_use]
    pub fn is_default(&self) -> bool { self.id.is_none() }
}

/// What a channel being numbered is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelKey<'a> {
    pub sport: &'a str,
    pub league: &'a str,
    pub home_team: &'a str,
    pub away_team: &'a str,
    pub season_type: Option<&'a str>,
    pub segment: Option<&'a str>,
    pub keyword: Option<&'a str>,
    pub kind: Option<ChannelKind>,
}

impl<'a> ChannelKey<'a> {
    /// A key for an event channel.
    #[must_use]
    pub fn event(sport: &'a str, league: &'a str, home_team: &'a str, away_team: &'a str) -> Self {
        Self {
            sport,
            league,
            home_team,
            away_team,
            season_type: None,
            segment: None,
            keyword: None,
            kind: Some(ChannelKind::Event),
        }
    }
}

/// A pin row that cannot be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinError {
    /// The start is not a positive channel number.
    StartNotPositive,
    /// The explicit end is below the start.
    EndBeforeStart,
    /// The scope is missing the value it matches on.
    MissingScopeValue,
    /// The season type is not one of the four.
    UnknownSeasonType,
    /// The keyword condition is not a recognised form.
    InvalidKeyword,
    /// A team pin was requested for a racing team.
    RacingTeamPin,
}

impl std::fmt::Display for PinError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            PinError::StartNotPositive => "start must be a positive channel number",
            PinError::EndBeforeStart => "end must not be below start",
            PinError::MissingScopeValue => "the scope needs a team, league or sport",
            PinError::UnknownSeasonType => "unknown season type",
            PinError::InvalidKeyword => "invalid keyword condition",
            PinError::RacingTeamPin => {
                "a racing team cannot be pinned; its events carry a placeholder team — use a league block"
            }
        })
    }
}

impl std::error::Error for PinError {}

/// Segment codes as stored: trimmed, lowercase, deduplicated in first-seen
/// order.
#[must_use]
pub fn normalize_segments<I, S>(segments: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen: Vec<String> = Vec::new();
    for segment in segments {
        for part in segment.as_ref().split(',') {
            let code = part.trim().to_ascii_lowercase();
            if !code.is_empty() && !seen.contains(&code) {
                seen.push(code);
            }
        }
    }
    seen
}

/// A keyword condition as stored: the kind and any prefix lowercased, a
/// `label:` value keeping its case. Empty becomes `None`.
#[must_use]
pub fn normalize_keyword(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    let Some((head, rest)) = value.split_once(':') else {
        return Some(value.to_ascii_lowercase());
    };
    let head = head.trim().to_ascii_lowercase();
    let rest = rest.trim();
    if head == "feed" {
        return Some(format!("{head}:{}", rest.to_ascii_lowercase()));
    }
    Some(format!("{head}:{rest}"))
}

fn is_feed_slug(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && value.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
}

/// Whether a keyword condition is one of the accepted forms.
#[must_use]
pub fn keyword_is_valid(value: &str) -> bool {
    match normalize_keyword(value) {
        None => false,
        Some(normalized) => match normalized.as_str() {
            "main" | "any" | "driver" | "variant" => true,
            other => {
                if let Some(feed) = other.strip_prefix("feed:") {
                    feed.split_once(':')
                        .is_some_and(|(kind, slug)| matches!(kind, "driver" | "variant") && is_feed_slug(slug))
                } else if let Some(label) = other.strip_prefix("label:") {
                    !label.trim().is_empty()
                } else {
                    false
                }
            }
        },
    }
}

/// Whether a racing team label names a racing team.
#[must_use]
pub fn is_racing_sport_label(label: &str) -> bool {
    matches!(label.trim().to_ascii_lowercase().as_str(), "racing" | "motor sports")
}

/// Whether a team pin is meaningful for this team. A racing event carries a
/// placeholder team named after the event, so a constructor pin never matches.
#[must_use]
pub fn team_pin_allowed(cache_sport: Option<&str>, league_sport: Option<&str>) -> bool {
    let racing = cache_sport.is_some_and(is_racing_sport_label)
        || league_sport.is_some_and(|sport| sport.trim().eq_ignore_ascii_case("racing"));
    !racing
}

/// Checks a pin before it is stored.
pub fn validate_pin(pin: &NumberingPin) -> Result<(), PinError> {
    if pin.start < 1 {
        return Err(PinError::StartNotPositive);
    }
    if pin.end.is_some_and(|end| end < pin.start) {
        return Err(PinError::EndBeforeStart);
    }
    match pin.scope {
        PinScope::Team => {
            if pin.team_name.as_deref().is_none_or(|team| team.trim().is_empty()) || pin.sport.trim().is_empty() {
                return Err(PinError::MissingScopeValue);
            }
        }
        PinScope::League => {
            if pin.league_code.as_deref().is_none_or(|league| league.trim().is_empty()) || pin.sport.trim().is_empty() {
                return Err(PinError::MissingScopeValue);
            }
        }
        PinScope::Sport => {
            if pin.sport.trim().is_empty() {
                return Err(PinError::MissingScopeValue);
            }
        }
    }
    if let Some(season) = pin.season_type.as_deref() {
        if !SEASON_TYPES.iter().any(|known| known.eq_ignore_ascii_case(season.trim())) {
            return Err(PinError::UnknownSeasonType);
        }
    }
    if pin.keyword.as_deref().is_some_and(|keyword| !keyword_is_valid(keyword)) {
        return Err(PinError::InvalidKeyword);
    }
    Ok(())
}

fn keyword_condition_matches(condition: &str, keyword: &str, feed_key: Option<&str>) -> bool {
    let keyword = keyword.trim();
    match condition {
        "main" => keyword.is_empty(),
        "any" => !keyword.is_empty(),
        "driver" | "variant" => feed_key.is_some_and(|key| key.starts_with(&format!("{condition}:"))),
        other => {
            if let Some(feed) = other.strip_prefix("feed:") {
                feed_key.is_some_and(|key| key == feed)
            } else if let Some(label) = other.strip_prefix("label:") {
                !keyword.is_empty() && keyword.eq_ignore_ascii_case(label)
            } else {
                false
            }
        }
    }
}

/// Precedence of a keyword condition: a named feed, then a named label, then
/// `driver`/`variant`, then `any`, then `main`, then no condition.
fn keyword_specificity(condition: Option<&str>) -> i64 {
    match condition {
        None => 0,
        Some("main") => 1,
        Some("any") => 2,
        Some("driver" | "variant") => 3,
        Some(condition) if condition.starts_with("label:") => 4,
        Some(_) => 5,
    }
}

type PinRank = (u8, i64, i64, i64, i64, i64, i64);

const RANK_TEAM_HOME: u8 = 0;
const RANK_TEAM_AWAY: u8 = 1;
const RANK_LEAGUE: u8 = 2;
const RANK_SPORT: u8 = 3;

/// The pins, resolved to lanes once per run.
#[derive(Debug, Clone)]
pub struct LaneResolver {
    default: Lane,
    pins: Vec<NumberingPin>,
    lane_by_start: BTreeMap<i64, Lane>,
    lanes: Vec<Lane>,
    race_feed_keys: BTreeMap<(String, String), String>,
}

impl LaneResolver {
    /// Builds the resolver from the enabled pins.
    #[must_use]
    pub fn new(settings: &NumberingSettings) -> Self {
        let mut pins: Vec<NumberingPin> = settings.pins.iter().filter(|pin| pin.enabled).cloned().collect();
        pins.sort_by_key(|pin| (pin.start, pin.sort_order, pin.id));
        let mut lane_by_start: BTreeMap<i64, Lane> = BTreeMap::new();
        for pin in &pins {
            lane_by_start.entry(pin.start).or_insert_with(|| pin.lane());
        }
        let mut lanes: Vec<Lane> = lane_by_start.values().cloned().collect();
        let default = settings.default_lane();
        lanes.push(default.clone());
        let race_feed_keys = settings
            .race_feed_keys
            .iter()
            .map(|((league, label), key)| {
                ((league.trim().to_ascii_lowercase(), label.trim().to_ascii_lowercase()), key.clone())
            })
            .collect();
        Self { default, pins, lane_by_start, lanes, race_feed_keys }
    }

    /// The global range lane.
    #[must_use]
    pub fn default_lane(&self) -> &Lane { &self.default }

    /// Every lane in placement order: pinned blocks by ascending start, then
    /// the default lane.
    #[must_use]
    pub fn lanes(&self) -> &[Lane] { &self.lanes }

    /// Whether any pin is configured.
    #[must_use]
    pub fn has_pins(&self) -> bool { !self.pins.is_empty() }

    /// The most specific pin a channel resolves to, if any.
    #[must_use]
    pub fn match_pin(&self, key: &ChannelKey) -> Option<&NumberingPin> {
        if self.pins.is_empty() {
            return None;
        }
        let sport = key.sport.trim().to_ascii_lowercase();
        let season = key.season_type.map(|season| season.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let segment = key.segment.map(|segment| segment.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let keyword = key.keyword.unwrap_or("").trim();
        let feed_key = (!keyword.is_empty())
            .then(|| self.race_feed_keys.get(&(key.league.trim().to_ascii_lowercase(), keyword.to_ascii_lowercase())))
            .flatten()
            .map(String::as_str);
        let mut best: Option<(PinRank, &NumberingPin)> = None;
        for pin in &self.pins {
            let rank = match pin.scope {
                PinScope::Team => {
                    let team = pin.team_name.as_deref().unwrap_or("").trim().to_ascii_lowercase();
                    if team.is_empty() || !pin.sport.trim().eq_ignore_ascii_case(&sport) {
                        continue;
                    }
                    if key.home_team.trim().to_ascii_lowercase() == team {
                        RANK_TEAM_HOME
                    } else if key.away_team.trim().to_ascii_lowercase() == team {
                        RANK_TEAM_AWAY
                    } else {
                        continue;
                    }
                }
                PinScope::League => {
                    if !pin.sport.trim().eq_ignore_ascii_case(&sport)
                        || !pin
                            .league_code
                            .as_deref()
                            .is_some_and(|league| league.trim().eq_ignore_ascii_case(key.league.trim()))
                    {
                        continue;
                    }
                    RANK_LEAGUE
                }
                PinScope::Sport => {
                    if !pin.sport.trim().eq_ignore_ascii_case(&sport) {
                        continue;
                    }
                    RANK_SPORT
                }
            };
            if let Some(required) = pin.season_type.as_deref() {
                if season.as_deref() != Some(required.trim().to_ascii_lowercase().as_str()) {
                    continue;
                }
            }
            if !pin.segments.is_empty()
                && segment
                    .as_deref()
                    .is_none_or(|segment| !pin.segments.iter().any(|code| code.trim().eq_ignore_ascii_case(segment)))
            {
                continue;
            }
            if let Some(condition) = pin.keyword.as_deref() {
                if !keyword_condition_matches(condition, keyword, feed_key) {
                    continue;
                }
            }
            if let Some(required) = pin.channel_kind {
                if key.kind != Some(required) {
                    continue;
                }
            }
            let specificity = -keyword_specificity(pin.keyword.as_deref());
            let rank_key = (
                rank,
                specificity,
                -i64::from(!pin.segments.is_empty()),
                -i64::from(pin.season_type.is_some()),
                -i64::from(pin.channel_kind.is_some()),
                pin.sort_order,
                pin.id,
            );
            if best.as_ref().is_none_or(|(current, _)| rank_key < *current) {
                best = Some((rank_key, pin));
            }
        }
        best.map(|(_, pin)| pin)
    }

    /// The lane a channel numbers in.
    #[must_use]
    pub fn resolve(&self, key: &ChannelKey) -> &Lane {
        self.match_pin(key).and_then(|pin| self.lane_for(pin)).unwrap_or(&self.default)
    }

    /// The lane a pin row belongs to (possibly shared with rows of its group).
    #[must_use]
    pub fn lane_for(&self, pin: &NumberingPin) -> Option<&Lane> { self.lane_by_start.get(&pin.start) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(pins: Vec<NumberingPin>) -> NumberingSettings {
        NumberingSettings { pins, ..NumberingSettings::default() }
    }

    fn league_pin(league: &str, sport: &str, start: i64) -> NumberingPin {
        NumberingPin {
            scope: PinScope::League,
            sport: sport.to_string(),
            league_code: Some(league.to_string()),
            start,
            ..NumberingPin::default()
        }
    }

    fn team_pin(sport: &str, team: &str, start: i64) -> NumberingPin {
        NumberingPin {
            scope: PinScope::Team,
            sport: sport.to_string(),
            team_name: Some(team.to_string()),
            start,
            ..NumberingPin::default()
        }
    }

    fn key<'a>(sport: &'a str, league: &'a str) -> ChannelKey<'a> { ChannelKey::event(sport, league, "Home", "Away") }

    fn resolver(pins: Vec<NumberingPin>) -> LaneResolver { LaneResolver::new(&settings(pins)) }

    #[test]
    fn a_season_condition_takes_only_its_season() {
        let mut post = league_pin("nba", "basketball", 900);
        post.season_type = Some("postseason".to_string());
        let resolver = resolver(vec![post]);
        let mut playoff = key("basketball", "nba");
        playoff.season_type = Some("postseason");
        assert_eq!(resolver.resolve(&playoff).start, 900);
        let regular = key("basketball", "nba");
        assert!(resolver.resolve(&regular).is_default());
        let mut unknown_season = key("basketball", "nba");
        unknown_season.season_type = None;
        assert!(resolver.resolve(&unknown_season).is_default());
        assert_eq!(resolver.default_lane().start, DEFAULT_RANGE_START);
    }

    #[test]
    fn a_conditioned_pin_outranks_an_unconditioned_pin_of_the_same_scope() {
        let mut post = league_pin("nba", "basketball", 900);
        post.season_type = Some("postseason".to_string());
        let resolver = resolver(vec![league_pin("nba", "basketball", 1700), post]);
        let mut playoff = key("basketball", "nba");
        playoff.season_type = Some("postseason");
        assert_eq!(resolver.resolve(&playoff).start, 900);
        assert_eq!(resolver.resolve(&key("basketball", "nba")).start, 1700);
    }

    #[test]
    fn a_mismatch_falls_through_to_the_next_scope() {
        let mut post = league_pin("nba", "basketball", 900);
        post.season_type = Some("postseason".to_string());
        let sport = NumberingPin {
            scope: PinScope::Sport,
            sport: "basketball".to_string(),
            start: 1800,
            ..NumberingPin::default()
        };
        let resolver = resolver(vec![post, sport]);
        assert_eq!(resolver.resolve(&key("basketball", "nba")).start, 1800);
        let mut playoff = key("basketball", "nba");
        playoff.season_type = Some("postseason");
        assert_eq!(resolver.resolve(&playoff).start, 900);
    }

    #[test]
    fn a_more_specific_scope_still_wins_over_a_conditioned_broader_one() {
        let mut post = NumberingPin {
            scope: PinScope::Sport,
            sport: "basketball".to_string(),
            start: 900,
            ..NumberingPin::default()
        };
        post.season_type = Some("postseason".to_string());
        let resolver = resolver(vec![league_pin("nba", "basketball", 1700), post]);
        let mut playoff = key("basketball", "nba");
        playoff.season_type = Some("postseason");
        assert_eq!(resolver.resolve(&playoff).start, 1700);
    }

    #[test]
    fn segment_conditions_match_and_miss() {
        let mut race = league_pin("f1", "racing", 1200);
        race.segments = normalize_segments([" Race, qualifying ,race,,"]);
        assert_eq!(race.segments, vec!["race", "qualifying"]);
        let resolver = resolver(vec![race]);
        let mut race_key = key("racing", "f1");
        race_key.segment = Some("race");
        assert_eq!(resolver.resolve(&race_key).start, 1200);
        let mut qualifying = key("racing", "f1");
        qualifying.segment = Some("Qualifying");
        assert_eq!(resolver.resolve(&qualifying).start, 1200);
        let mut practice = key("racing", "f1");
        practice.segment = Some("practice");
        assert!(resolver.resolve(&practice).is_default());
        assert!(resolver.resolve(&key("racing", "f1")).is_default());
    }

    fn keyword_resolver(condition: &str, race_feed_keys: &[(&str, &str, &str)]) -> LaneResolver {
        let mut pin = league_pin("f1", "racing", 1300);
        pin.keyword = Some(condition.to_string());
        let mut settings = settings(vec![pin]);
        for (league, label, feed_key) in race_feed_keys {
            settings.race_feed_keys.insert(((*league).to_string(), (*label).to_string()), (*feed_key).to_string());
        }
        LaneResolver::new(&settings)
    }

    fn keyword_start(resolver: &LaneResolver, keyword: Option<&str>) -> i64 {
        let mut key = key("racing", "f1");
        key.keyword = keyword;
        resolver.resolve(&key).start
    }

    #[test]
    fn keyword_conditions_cover_every_kind() {
        let leclerc = "driver:charles-leclerc";
        let feeds = [("f1", "Charles Leclerc", leclerc), ("f1", "Pit Lane", "variant:pit-lane")];
        let main = keyword_resolver("main", &feeds);
        assert_eq!(keyword_start(&main, None), 1300);
        assert_eq!(keyword_start(&main, Some("Pit Lane")), DEFAULT_RANGE_START);
        let any = keyword_resolver("any", &feeds);
        assert_eq!(keyword_start(&any, None), DEFAULT_RANGE_START);
        assert_eq!(keyword_start(&any, Some("Spanish")), 1300);
        let driver = keyword_resolver("driver", &feeds);
        assert_eq!(keyword_start(&driver, Some("Charles Leclerc")), 1300);
        assert_eq!(keyword_start(&driver, Some("Pit Lane")), DEFAULT_RANGE_START);
        let variant = keyword_resolver("variant", &feeds);
        assert_eq!(keyword_start(&variant, Some("Pit Lane")), 1300);
        assert_eq!(keyword_start(&variant, Some("Charles Leclerc")), DEFAULT_RANGE_START);
        let named = keyword_resolver("feed:driver:charles-leclerc", &feeds);
        assert_eq!(keyword_start(&named, Some("Charles Leclerc")), 1300);
        assert_eq!(keyword_start(&named, Some("Leclerc")), DEFAULT_RANGE_START);
        let label = keyword_resolver("label:Spanish", &feeds);
        assert_eq!(keyword_start(&label, Some("Spanish")), 1300);
        assert_eq!(keyword_start(&label, Some("spanish")), 1300);
        assert_eq!(keyword_start(&label, Some("French")), DEFAULT_RANGE_START);
    }

    #[test]
    fn a_feed_condition_needs_the_league_it_belongs_to() {
        let feeds = [("f1", "Charles Leclerc", "driver:charles-leclerc")];
        let resolver = keyword_resolver("driver", &feeds);
        let mut indycar = key("racing", "indycar");
        indycar.keyword = Some("Charles Leclerc");
        assert!(resolver.resolve(&indycar).is_default());
    }

    #[test]
    fn keyword_specificity_precedence_is_fixed() {
        // A named feed beats a named label, which beats driver, any and main.
        let mut label = league_pin("f1", "racing", 1200);
        label.keyword = Some("label:Charles Leclerc".to_string());
        let mut feed = league_pin("f1", "racing", 1300);
        feed.keyword = Some("feed:driver:charles-leclerc".to_string());
        let mut main = league_pin("f1", "racing", 1100);
        main.keyword = Some("main".to_string());
        let mut any = league_pin("f1", "racing", 1400);
        any.keyword = Some("any".to_string());
        let mut driver = league_pin("f1", "racing", 1500);
        driver.keyword = Some("driver".to_string());
        let mut settings = settings(vec![main, any, driver, label, feed]);
        settings
            .race_feed_keys
            .insert(("f1".to_string(), "Charles Leclerc".to_string()), "driver:charles-leclerc".to_string());
        let resolver = LaneResolver::new(&settings);
        assert_eq!(keyword_start(&resolver, Some("Charles Leclerc")), 1300);
        assert_eq!(keyword_start(&resolver, Some("Spanish")), 1400);
        assert_eq!(keyword_start(&resolver, None), 1100);
    }

    #[test]
    fn segments_beat_season_but_keyword_specificity_beats_segments() {
        let mut season = league_pin("f1", "racing", 1100);
        season.season_type = Some("postseason".to_string());
        let mut race = league_pin("f1", "racing", 1200);
        race.segments = vec!["race".to_string()];
        let mut main = league_pin("f1", "racing", 1300);
        main.keyword = Some("main".to_string());
        let resolver = resolver(vec![season, race, main]);
        let mut key = key("racing", "f1");
        key.season_type = Some("postseason");
        key.segment = Some("race");
        assert_eq!(resolver.resolve(&key).start, 1300, "keyword beats segments and season");
    }

    #[test]
    fn ties_fall_to_sort_order_then_id() {
        let mut first = league_pin("f1", "racing", 1200);
        first.segments = vec!["race".to_string()];
        let mut second = league_pin("f1", "racing", 1300);
        second.segments = vec!["race".to_string()];
        let resolver = resolver(vec![second, first]);
        let mut key = key("racing", "f1");
        key.segment = Some("race");
        assert_eq!(resolver.resolve(&key).start, 1200);
    }

    #[test]
    fn a_team_pin_covers_both_sides() {
        let resolver = resolver(vec![team_pin("football", "Detroit Lions", 800)]);
        let home = ChannelKey::event("football", "nfl", "Detroit Lions", "Packers");
        let away = ChannelKey::event("football", "nfl", "Packers", "Detroit Lions");
        assert_eq!(resolver.resolve(&home).start, 800);
        assert_eq!(resolver.resolve(&away).start, 800);
        assert!(resolver.resolve(&ChannelKey::event("football", "nfl", "Bears", "Vikings")).is_default());
    }

    #[test]
    fn a_home_team_pin_beats_an_away_team_pin() {
        let resolver =
            resolver(vec![team_pin("football", "Detroit Lions", 800), team_pin("football", "Green Bay Packers", 900)]);
        let key = ChannelKey::event("football", "nfl", "Green Bay Packers", "Detroit Lions");
        assert_eq!(resolver.resolve(&key).start, 900);
    }

    #[test]
    fn team_beats_league_beats_sport() {
        let sport = NumberingPin {
            scope: PinScope::Sport,
            sport: "football".to_string(),
            start: 300,
            ..NumberingPin::default()
        };
        let resolver =
            resolver(vec![sport, league_pin("nfl", "football", 500), team_pin("football", "Detroit Lions", 800)]);
        assert_eq!(resolver.resolve(&ChannelKey::event("football", "nfl", "Detroit Lions", "X")).start, 800);
        assert_eq!(resolver.resolve(&ChannelKey::event("football", "nfl", "A", "B")).start, 500);
        assert_eq!(resolver.resolve(&ChannelKey::event("football", "ncaaf", "A", "B")).start, 300);
    }

    #[test]
    fn rows_sharing_a_start_form_one_lane() {
        let mut grouped = league_pin("fifa.world", "soccer", 850);
        grouped.label = Some("Big events".to_string());
        let mut other = league_pin("nhl", "hockey", 850);
        other.label = Some("Big events".to_string());
        other.id = 2;
        let resolver = resolver(vec![grouped, other]);
        assert_eq!(resolver.lanes().len(), 2, "one grouped lane plus the default");
        assert_eq!(resolver.lanes().first().map(|lane| lane.start), Some(850));
        assert_eq!(resolver.lanes().last().map(|lane| lane.start), Some(DEFAULT_RANGE_START));
    }

    #[test]
    fn a_disabled_pin_is_ignored() {
        let mut pin = team_pin("football", "Detroit Lions", 800);
        pin.enabled = false;
        let resolver = resolver(vec![pin]);
        assert!(resolver.resolve(&ChannelKey::event("football", "nfl", "Detroit Lions", "X")).is_default());
    }

    #[test]
    fn pin_validation_rejects_bad_rows() {
        let mut pin = league_pin("nfl", "football", 500);
        assert!(validate_pin(&pin).is_ok());
        pin.start = 0;
        assert_eq!(validate_pin(&pin), Err(PinError::StartNotPositive));
        pin.start = 500;
        pin.end = Some(400);
        assert_eq!(validate_pin(&pin), Err(PinError::EndBeforeStart));
        pin.end = None;
        pin.league_code = None;
        assert_eq!(validate_pin(&pin), Err(PinError::MissingScopeValue));
        pin.league_code = Some("nfl".to_string());
        pin.season_type = Some("playoffs".to_string());
        assert_eq!(validate_pin(&pin), Err(PinError::UnknownSeasonType));
        pin.season_type = None;
        pin.keyword = Some("keyword:Spanish".to_string());
        assert_eq!(validate_pin(&pin), Err(PinError::InvalidKeyword));
    }

    #[test]
    fn keyword_normalization_and_validation() {
        assert_eq!(normalize_keyword(" MAIN "), Some("main".to_string()));
        assert_eq!(normalize_keyword("Feed:Driver:Max-Verstappen"), Some("feed:driver:max-verstappen".to_string()));
        assert_eq!(normalize_keyword("LABEL:Spanish"), Some("label:Spanish".to_string()));
        assert_eq!(normalize_keyword("  "), None);
        for valid in ["main", "any", "driver", "variant", "feed:driver:charles-leclerc", "label:Spanish"] {
            assert!(keyword_is_valid(valid), "{valid}");
        }
        for invalid in ["bogus", "feed:nope", "feed:driver:", "label:", "keyword:Spanish", "feed:Driver x"] {
            assert!(!keyword_is_valid(invalid), "{invalid}");
        }
    }

    #[test]
    fn a_racing_team_cannot_be_pinned() {
        assert!(!team_pin_allowed(Some("Motor Sports"), None));
        assert!(!team_pin_allowed(Some("racing"), None));
        assert!(!team_pin_allowed(None, Some("racing")));
        assert!(team_pin_allowed(Some("football"), None));
        assert_eq!(validate_pin(&team_pin("football", "Detroit Lions", 800)), Ok(()));
    }

    #[test]
    fn the_default_lane_reads_the_configured_range() {
        let settings = NumberingSettings { range_start: 500, range_end: Some(600), ..NumberingSettings::default() };
        let lane = settings.default_lane();
        assert_eq!((lane.start, lane.end, lane.is_default()), (500, Some(600), true));
    }
}
