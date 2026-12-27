//! The domain model of one sporting event, in the shape the KV cache stores and
//! the rpc exports serve.
//!
//! Start times are UTC unix seconds. Which *calendar day* an event belongs to is
//! decided in the configured timezone, see [`crate::cache::local_date`].

use serde::{Deserialize, Serialize};

/// Where an event takes place.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Venue {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
}

/// One competitor. A provider-scoped id: the same team has a different id at a
/// different provider, so both parts travel together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Team {
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub short_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub abbreviation: String,
    pub league: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// The provider's bare city or school ("Massachusetts"), when it differs
    /// from both the display and the short name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// A combat-sport competitor's win-loss-draw record ("28-4-0").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_summary: Option<String>,
}

impl Team {
    /// The name to show: the display name, or the short name when it is absent.
    #[must_use]
    pub fn display(&self) -> &str {
        if self.name.is_empty() {
            &self.short_name
        } else {
            &self.name
        }
    }
}

/// The state of an event, normalized over the providers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusState {
    #[default]
    Scheduled,
    Live,
    Final,
    Postponed,
    Cancelled,
}

/// The current state of an event with the provider's own detail text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: StatusState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<String>,
}

impl Status {
    #[must_use]
    pub fn is_final(&self) -> bool { self.state == StatusState::Final }
}

/// A broadcaster of an event, with the market the provider files it under.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Broadcast {
    pub name: String,
    /// `national`, `home` or `away` when the provider says; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
}

/// The part of the season an event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeasonType {
    Preseason,
    Regular,
    Postseason,
    Offseason,
}

/// One sporting event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub league: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sport: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub short_name: String,
    /// UTC unix seconds.
    pub start_unix: i64,
    pub home: Team,
    pub away: Team,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue: Option<Venue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub broadcasts: Vec<Broadcast>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_score: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away_score: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season_type: Option<SeasonType>,
    /// Bowls, tournament rounds and showcase games: the matchup is neutral.
    #[serde(default, skip_serializing_if = "is_false")]
    pub neutral_site: bool,
    /// The provider has a date but no announced start time, so `start_unix` is a
    /// placeholder anchored to the start of that local day.
    #[serde(default, skip_serializing_if = "is_false")]
    pub time_tbd: bool,

    // --- Editorial and context copy (all optional, empty when absent) ---
    /// Postgame recap headline.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub game_recap: String,
    /// Marquee/playoff designation ("NBA Finals - Game 5").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub game_event_note: String,
    /// Soccer competition note ("FIFA World Cup, Group J").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub soccer_match_note: String,
    /// Pregame preview blurb.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub game_preview: String,
    /// Playoff series state ("Series tied 1-1").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub series_summary: String,

    // --- Cup knockout ties (soccer) ---
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub knockout_round: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_leg: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_legs_total: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate_home: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate_away: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tie_winner: String,

    // --- Structured preview (recent form, records, typed pregame facts) ---
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_last_five: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_last_five: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_team_record: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_team_record: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub week: Option<i64>,

    // Baseball
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_probable_starter: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_probable_starter: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_home_runs_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_home_runs_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_batting_average_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_batting_average_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_rbi_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_rbi_leader: String,

    // Football
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_passing_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_passing_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_rushing_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_rushing_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_receiving_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_receiving_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_total_yards_per_game: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_total_yards_per_game: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_rushing_yards_per_game: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_rushing_yards_per_game: String,

    // Basketball
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_points_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_points_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_rebounds_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_rebounds_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_assists_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_assists_leader: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_team_ppg: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_team_ppg: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_points_allowed_per_game: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub away_points_allowed_per_game: String,

    // --- Combat sports (headline bout) ---
    /// Start of the main card, unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_card_start: Option<i64>,
    /// Segment code to start, unix seconds (`early_prelims`, `prelims`, `main_card`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub segment_times: std::collections::BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bouts: Vec<Bout>,
    /// `ko`, `tko`, `submission`, `decision_unanimous`, `decision_split`, `decision_majority`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fight_result_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_round: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight_class: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fighter1_scores: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fighter2_scores: Vec<i64>,

    // --- Motorsports ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub circuit_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<RacingSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub race_laps: Option<i64>,
    /// Scheduled distance in miles; kept as the provider's text so the model
    /// stays `Eq` and the exact decimal is preserved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub race_distance_miles: Option<String>,
    /// Per-stage lap counts; cumulative stage ends are their running sum.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stage_laps: Vec<i64>,

    // --- Tennis (one event per match) ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tournament_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tournament_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub court: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw_type: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_major: bool,
}

/// One bout on a combat-sport card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bout {
    pub fighter1: String,
    pub fighter2: String,
    /// `early_prelims`, `prelims` or `main_card`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub segment: String,
    /// Position on the card (0 = opener).
    #[serde(default)]
    pub order: i64,
}

/// One competitor's slot in a racing session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RacingResult {
    pub driver_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_position: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fastest_lap: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// One session of a racing weekend (practice, qualifying, sprint, race).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RacingSession {
    /// `fp1`, `qualifying`, `sprint`, `race`, ...
    pub code: String,
    /// Display name ("Practice 1").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// UTC unix seconds.
    pub start_unix: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<RacingResult>,
}

/// Betting odds for a game.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Odds {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// Point spread, absolute value.
    #[serde(default)]
    pub spread: f64,
    #[serde(default)]
    pub over_under: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub details: String,
    #[serde(default)]
    pub team_moneyline: i64,
    #[serde(default)]
    pub opponent_moneyline: i64,
}

/// Season statistics and standings of one team, for the record/streak/rank
/// variable families.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TeamStats {
    /// "10-2" or "8-3-1".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub record: String,
    #[serde(default)]
    pub wins: i64,
    #[serde(default)]
    pub losses: i64,
    #[serde(default)]
    pub ties: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_record: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away_record: Option<String>,
    /// "W3" or "L2".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streak: Option<String>,
    /// Positive for wins, negative for losses.
    #[serde(default)]
    pub streak_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playoff_seed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub games_back: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conference_abbrev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub division: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conference_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub division_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ppg: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub papg: Option<f64>,
}

const fn is_false(value: &bool) -> bool { !*value }

/// Default length of an event, in hours, for a sport with no entry of its own.
pub const DEFAULT_DURATION_HOURS: f64 = 3.0;

/// How long an event of `sport` usually runs, in hours.
///
/// The table holds the stored defaults of the "game duration by sport"
/// settings: the usual length of an event, which the guide reads for the end of
/// a programme.
#[must_use]
pub fn sport_duration_hours(sport: &str) -> f64 {
    match sport.trim().to_ascii_lowercase().as_str() {
        "basketball" => 3.0,
        "football" => 3.5,
        "hockey" => 3.0,
        "baseball" => 3.5,
        "soccer" => 2.5,
        "mma" => 5.0,
        "rugby" => 2.5,
        "boxing" => 4.0,
        "tennis" => 3.0,
        "golf" => 6.0,
        "racing" => 3.0,
        "cricket" => 4.0,
        "volleyball" => 2.5,
        _ => DEFAULT_DURATION_HOURS,
    }
}

impl Event {
    /// Unix seconds the event plausibly ends. An estimate from the sport's usual
    /// length: providers give a start, not an end.
    #[must_use]
    pub fn end_unix(&self) -> i64 {
        let seconds = (sport_duration_hours(&self.sport) * 3600.0) as i64;
        self.start_unix.saturating_add(seconds)
    }

    #[must_use]
    pub fn is_final(&self) -> bool { self.status.is_final() }
}

fn default_provider() -> String { "espn".to_string() }

/// One league (or competition) a provider exposes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct League {
    /// The code the user writes in `leagues` (`nfl`, `eng.1`).
    pub league_code: String,
    /// Which provider serves this league (`espn`, `openligadb`, `jolpica`, `thesportsdb`, `mlbstats`,
    /// `hockeytech`, `nascar`, `squiggle`, `bellmedia`).
    #[serde(default = "default_provider")]
    pub provider: String,
    /// The provider's own path below the sport (`football/nfl`, `soccer/eng.1`, `4415`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_league_id: String,
    /// The provider's league name when an endpoint queries by name rather than id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_league_name: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo_url_dark: Option<String>,
    /// Short display form (`EPL`, `UCL`) when the full name is long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub league_alias: Option<String>,
    /// URL-safe id for templates (`nfl`, `epl`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub league_id: Option<String>,
    #[serde(default)]
    pub event_type: EventType,
    /// EPG genre ("NFL Football") for the guide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gracenote_category: Option<String>,
}

/// What a league's schedule events look like.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    /// Two teams meet.
    #[default]
    TeamVsTeam,
    /// A fight card or a similar multi-bout event.
    EventCard,
    /// A single-entry event without two sides (a race, a tournament session).
    Event,
}

/// One league table as the standings parser reduced it: a fixed, small set of
/// display stats per row, ready to cache and to serve to the player answer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StandingsTable {
    /// The season the provider names (`2026`, `2026-27 ...`), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season: Option<String>,
    #[serde(default)]
    pub groups: Vec<StandingsGroup>,
    /// `true` when the parser bounds cut groups or rows from the answer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl StandingsTable {
    /// Whether the table carries at least one row.
    #[must_use]
    pub fn has_rows(&self) -> bool { self.groups.iter().any(|group| !group.rows.is_empty()) }
}

/// One group (conference, or the league itself) of a standings table.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StandingsGroup {
    pub name: String,
    #[serde(default)]
    pub rows: Vec<StandingsRow>,
}

/// One team row of a standings table.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StandingsRow {
    /// The provider's rank of the row, from its note or its `rank` stat, else its playoff seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<i64>,
    pub team: StandingsTeam,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<StandingsNote>,
    #[serde(default)]
    pub stats: Vec<StandingsStat>,
}

/// One team of a standings row. `id` is the provider team id, not a player
/// team key: the answer builds the key from it and the league's sport.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StandingsTeam {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abbreviation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
}

/// The note of a standings row: a playoff or relegation line from the provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StandingsNote {
    pub text: String,
    /// A `#RRGGBB` colour, only when the provider's value has that shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// One display stat of a standings row. `key` is the fixed answer key the
/// player UI translates; `value` is the provider's display text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StandingsStat {
    pub key: String,
    pub value: String,
}

impl League {
    /// Whether ESPN serves this league.
    #[must_use]
    pub fn is_espn(&self) -> bool { self.provider.trim().eq_ignore_ascii_case("espn") }

    /// The league name to show: the display name, or the code when absent.
    #[must_use]
    pub fn display(&self) -> &str {
        if self.display_name.is_empty() {
            &self.league_code
        } else {
            &self.display_name
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn league_provider_defaults_to_espn_and_matches_case_insensitively() {
        let default_row: League = serde_json::from_str(r#"{"league_code":"nfl"}"#).expect("row parses");
        assert_eq!(default_row.provider, "espn");
        assert!(default_row.is_espn());

        let upper_row: League = serde_json::from_str(r#"{"league_code":"nfl","provider":"ESPN"}"#).expect("row parses");
        assert!(upper_row.is_espn());

        let other_row: League =
            serde_json::from_str(r#"{"league_code":"ger.3","provider":"openligadb"}"#).expect("row parses");
        assert!(!other_row.is_espn());
        assert_eq!(other_row.provider_league_name, None);

        let named_row: League = serde_json::from_str(
            r#"{"league_code":"super-league","provider":"thesportsdb","provider_league_id":"4415","provider_league_name":"English Rugby League Super League"}"#,
        )
        .expect("row parses");
        assert!(!named_row.is_espn());
        assert_eq!(named_row.provider_league_name.as_deref(), Some("English Rugby League Super League"));
    }
}
