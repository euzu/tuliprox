//! The template variable registry.
//!
//! Every variable carries its category, the suffixes it supports, the template
//! type it belongs to and the extractor that resolves it. Unknown variables
//! stay literal in rendered text; a known variable with missing data renders
//! as an empty string.

pub mod broadcast;
pub mod combat;
pub mod conference;
pub mod datetime;
pub mod generated_preview;
pub mod home_away;
pub mod identity;
pub mod motorsports;
pub mod odds;
pub mod outcome;
pub mod playoffs;
pub mod rankings;
pub mod records;
pub mod scores;
pub mod soccer;
pub mod standings;
pub mod statistics;
pub mod streaks;
pub mod summary;
pub mod tennis;
pub mod util;
pub mod venue;

use crate::templates::context::{GameContext, RenderSettings, TemplateContext};
pub use crate::templates::league_info;

/// An extractor resolves one variable for one game context.
pub type Extractor = fn(&TemplateContext, Option<&GameContext>, &RenderSettings) -> String;

/// Organization of the variable picker and documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Identity,
    DateTime,
    Venue,
    HomeAway,
    Records,
    Streaks,
    Scores,
    Outcome,
    Standings,
    Statistics,
    Playoffs,
    Odds,
    Broadcast,
    Rankings,
    Conference,
    Soccer,
    Combat,
    Motorsports,
    Tennis,
    Summary,
}

impl Category {
    /// The lowercase id used by the API.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::DateTime => "datetime",
            Self::Venue => "venue",
            Self::HomeAway => "home_away",
            Self::Records => "records",
            Self::Streaks => "streaks",
            Self::Scores => "scores",
            Self::Outcome => "outcome",
            Self::Standings => "standings",
            Self::Statistics => "statistics",
            Self::Playoffs => "playoffs",
            Self::Odds => "odds",
            Self::Broadcast => "broadcast",
            Self::Rankings => "rankings",
            Self::Conference => "conference",
            Self::Soccer => "soccer",
            Self::Combat => "combat",
            Self::Motorsports => "motorsports",
            Self::Tennis => "tennis",
            Self::Summary => "summary",
        }
    }
}

/// Which suffixes a variable generates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuffixRules {
    /// Base, `.next` and `.last`.
    All,
    /// Base only (team-level facts).
    BaseOnly,
    /// Base and `.next` (odds before a game only).
    BaseNextOnly,
    /// `.last` only.
    LastOnly,
}

/// Which template types a variable is valid in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TemplateScope {
    /// Both team and event templates.
    #[default]
    All,
    /// Requires the "our team" perspective.
    TeamOnly,
    /// Makes sense only on an event template (feed team, racing, tennis).
    EventOnly,
}

/// One registered variable.
#[derive(Debug, Clone, Copy)]
pub struct VariableDefinition {
    pub name: &'static str,
    pub category: Category,
    pub suffix_rules: SuffixRules,
    pub scope: TemplateScope,
    pub description: &'static str,
    pub extractor: Extractor,
}

macro_rules! var {
    ($name:literal, $category:ident, $suffix:ident, $scope:ident, $description:literal, $extractor:path) => {
        VariableDefinition {
            name: $name,
            category: Category::$category,
            suffix_rules: SuffixRules::$suffix,
            scope: TemplateScope::$scope,
            description: $description,
            extractor: $extractor,
        }
    };
}

static VARIABLES: &[VariableDefinition] = &[
    // --- identity ---
    var!("team_name", Identity, BaseOnly, TeamOnly, "Team display name", identity::team_name),
    var!("team_abbrev", Identity, BaseOnly, TeamOnly, "Team abbreviation uppercase", identity::team_abbrev),
    var!("team_short", Identity, BaseOnly, TeamOnly, "Team short name", identity::team_short),
    var!("opponent", Identity, All, TeamOnly, "Opponent team name", identity::opponent),
    var!("opponent_abbrev", Identity, All, TeamOnly, "Opponent abbreviation uppercase", identity::opponent_abbrev),
    var!("opponent_short", Identity, All, TeamOnly, "Opponent short name", identity::opponent_short),
    var!("team1", Identity, All, All, "First team in matchup order", identity::team1),
    var!("team2", Identity, All, All, "Second team in matchup order", identity::team2),
    var!("team1_short", Identity, All, All, "First team's short name", identity::team1_short),
    var!("team2_short", Identity, All, All, "Second team's short name", identity::team2_short),
    var!("team1_abbrev", Identity, All, All, "First team's abbreviation", identity::team1_abbrev),
    var!("team2_abbrev", Identity, All, All, "Second team's abbreviation", identity::team2_abbrev),
    var!("matchup", Identity, All, All, "Full matchup in the sport's convention", identity::matchup_var),
    var!("matchup_abbrev", Identity, All, All, "Abbreviated matchup", identity::matchup_abbrev),
    var!("matchup_short", Identity, All, All, "Short-name matchup", identity::matchup_short),
    var!("league", Identity, BaseOnly, All, "League short alias", identity::league),
    var!("league_abbrev", Identity, BaseOnly, All, "League abbreviation built from the name", identity::league_abbrev),
    var!("league_name", Identity, BaseOnly, All, "League full display name", identity::league_name),
    var!("sport", Identity, BaseOnly, All, "Sport display name", identity::sport),
    var!("league_id", Identity, BaseOnly, All, "League identifier for URLs", identity::league_id),
    var!("league_code", Identity, BaseOnly, All, "Raw league code", identity::league_code),
    var!("gracenote_category", Identity, BaseOnly, All, "EPG genre category", identity::gracenote_category),
    var!("exception_keyword", Identity, BaseOnly, All, "Exception keyword label", identity::exception_keyword),
    var!("team_name_the", Identity, BaseOnly, TeamOnly, "Team name with article", identity::team_name_the),
    var!("opponent_the", Identity, All, TeamOnly, "Opponent with article", identity::opponent_the),
    var!(
        "team_name_ranked_the",
        Identity,
        BaseOnly,
        TeamOnly,
        "Team with rank and article",
        identity::team_name_ranked_the
    ),
    var!(
        "opponent_ranked_the",
        Identity,
        All,
        TeamOnly,
        "Opponent with rank and article",
        identity::opponent_ranked_the
    ),
    // --- datetime ---
    var!("game_date", DateTime, All, All, "Full game date", datetime::game_date),
    var!("game_date_short", DateTime, All, All, "Short game date", datetime::game_date_short),
    var!("year", DateTime, All, All, "Game year", datetime::year),
    var!("month", DateTime, All, All, "Game month number", datetime::month),
    var!("day", DateTime, All, All, "Game day of month", datetime::day),
    var!("game_day", DateTime, All, All, "Day of week", datetime::game_day),
    var!("game_day_short", DateTime, All, All, "Short day of week", datetime::game_day_short),
    var!("game_time", DateTime, All, All, "Game start time", datetime::game_time),
    var!("match_day", DateTime, All, All, "Day of a match over several days (Day 2)", datetime::match_day),
    var!("today_tonight", DateTime, All, All, "today/tonight or the relative day", datetime::today_tonight),
    var!("today_tonight_title", DateTime, All, All, "Title-case relative day", datetime::today_tonight_title),
    var!("days_until", DateTime, All, All, "Days until the game", datetime::days_until),
    var!("relative_day", DateTime, BaseNextOnly, All, "Relative day", datetime::relative_day),
    var!("relative_day_title", DateTime, BaseNextOnly, All, "Title-case relative day", datetime::relative_day_title),
    // --- venue ---
    var!("venue", Venue, All, All, "Venue name", venue::venue),
    var!("venue_city", Venue, All, All, "Venue city", venue::venue_city),
    var!("venue_state", Venue, All, All, "Venue state", venue::venue_state),
    var!("venue_full", Venue, All, All, "Venue name, city and state", venue::venue_full),
    // --- home/away ---
    var!("is_home", HomeAway, All, TeamOnly, "true when the team is home", home_away::is_home),
    var!("is_away", HomeAway, All, TeamOnly, "true when the team is away", home_away::is_away),
    var!("home_away_text", HomeAway, All, TeamOnly, "at home / on the road", home_away::home_away_text),
    var!("vs_at", HomeAway, All, TeamOnly, "vs when home, at when away", home_away::vs_at),
    var!("vs_@", HomeAway, All, TeamOnly, "vs when home, @ when away", home_away::vs_symbol),
    var!("home_team", HomeAway, All, All, "Home team name", home_away::home_team),
    var!("away_team", HomeAway, All, All, "Away team name", home_away::away_team),
    var!("home_team_short", HomeAway, All, All, "Home team short name", home_away::home_team_short),
    var!("away_team_short", HomeAway, All, All, "Away team short name", home_away::away_team_short),
    var!("home_team_abbrev", HomeAway, All, All, "Home team abbreviation", home_away::home_team_abbrev),
    var!("away_team_abbrev", HomeAway, All, All, "Away team abbreviation", home_away::away_team_abbrev),
    var!("home_team_logo", HomeAway, All, All, "Home team logo URL", home_away::home_team_logo),
    var!("away_team_logo", HomeAway, All, All, "Away team logo URL", home_away::away_team_logo),
    var!("feed_team", HomeAway, BaseOnly, EventOnly, "Feed team full name", home_away::feed_team),
    var!("feed_team_short", HomeAway, BaseOnly, EventOnly, "Feed team short name", home_away::feed_team_short),
    var!("feed_team_abbrev", HomeAway, BaseOnly, EventOnly, "Feed team abbreviation", home_away::feed_team_abbrev),
    var!("feed_team_logo", HomeAway, BaseOnly, EventOnly, "Feed team logo URL", home_away::feed_team_logo),
    var!("is_home_feed", HomeAway, BaseOnly, EventOnly, "true for the home team's feed", home_away::is_home_feed),
    var!("is_away_feed", HomeAway, BaseOnly, EventOnly, "true for the away team's feed", home_away::is_away_feed),
    var!("feed_home_away", HomeAway, BaseOnly, EventOnly, "Home or Away feed", home_away::feed_home_away),
    var!(
        "broadcast_feed",
        HomeAway,
        BaseOnly,
        EventOnly,
        "'Home Team Feed' / 'Away Team Feed'",
        home_away::broadcast_feed
    ),
    var!("broadcast_feed_team", HomeAway, BaseOnly, EventOnly, "'{Team Name} Feed'", home_away::broadcast_feed_team),
    var!(
        "broadcast_feed_team_short",
        HomeAway,
        BaseOnly,
        EventOnly,
        "'{Short Name} Feed'",
        home_away::broadcast_feed_team_short
    ),
    var!(
        "broadcast_feed_team_abbrev",
        HomeAway,
        BaseOnly,
        EventOnly,
        "'{ABBREV} Feed'",
        home_away::broadcast_feed_team_abbrev
    ),
    var!("home_team_the", HomeAway, All, All, "Home team with article", home_away::home_team_the),
    var!("away_team_the", HomeAway, All, All, "Away team with article", home_away::away_team_the),
    var!(
        "home_team_ranked_the",
        HomeAway,
        All,
        All,
        "Home team with rank and article",
        home_away::home_team_ranked_the
    ),
    var!(
        "away_team_ranked_the",
        HomeAway,
        All,
        All,
        "Away team with rank and article",
        home_away::away_team_ranked_the
    ),
    var!("at_vs", HomeAway, All, All, "Perspective-free matchup connector", home_away::at_vs),
    var!("home_away_verb", HomeAway, All, TeamOnly, "host or visit", home_away::home_away_verb),
    // --- records ---
    var!("team_record", Records, BaseOnly, TeamOnly, "Team overall record", records::team_record),
    var!("team_wins", Records, BaseOnly, TeamOnly, "Team wins", records::team_wins),
    var!("team_losses", Records, BaseOnly, TeamOnly, "Team losses", records::team_losses),
    var!("team_ties", Records, BaseOnly, TeamOnly, "Team ties", records::team_ties),
    var!("team_win_pct", Records, BaseOnly, TeamOnly, "Team winning percentage", records::team_win_pct),
    var!("opponent_record", Records, All, TeamOnly, "Opponent record", records::opponent_record),
    var!("opponent_wins", Records, All, TeamOnly, "Opponent wins", records::opponent_wins),
    var!("opponent_losses", Records, All, TeamOnly, "Opponent losses", records::opponent_losses),
    var!("opponent_ties", Records, All, TeamOnly, "Opponent ties", records::opponent_ties),
    var!("opponent_win_pct", Records, All, TeamOnly, "Opponent winning percentage", records::opponent_win_pct),
    var!("home_record", Records, BaseOnly, All, "Team home record", records::home_record),
    var!("away_record", Records, BaseOnly, All, "Team away record", records::away_record),
    var!("home_team_record", Records, All, All, "Home team record this game", records::home_team_record),
    var!("away_team_record", Records, All, All, "Away team record this game", records::away_team_record),
    var!("home_win_pct", Records, BaseOnly, All, "Team home winning percentage", records::home_win_pct),
    var!("away_win_pct", Records, BaseOnly, All, "Team away winning percentage", records::away_win_pct),
    var!("home_team_seed", Records, All, All, "Home team playoff seed", records::home_team_seed),
    var!("away_team_seed", Records, All, All, "Away team playoff seed", records::away_team_seed),
    // --- streaks ---
    var!("streak", Streaks, BaseOnly, TeamOnly, "Team current streak", streaks::streak),
    var!("streak_length", Streaks, BaseOnly, TeamOnly, "Team streak length", streaks::streak_length),
    var!("streak_type", Streaks, BaseOnly, TeamOnly, "Team streak direction", streaks::streak_type),
    var!("win_streak", Streaks, BaseOnly, TeamOnly, "Team winning streak", streaks::win_streak),
    var!("loss_streak", Streaks, BaseOnly, TeamOnly, "Team losing streak", streaks::loss_streak),
    var!("opponent_streak", Streaks, All, TeamOnly, "Opponent current streak", streaks::opponent_streak),
    var!("opponent_streak_length", Streaks, All, TeamOnly, "Opponent streak length", streaks::opponent_streak_length),
    var!("opponent_streak_type", Streaks, All, TeamOnly, "Opponent streak direction", streaks::opponent_streak_type),
    var!("opponent_win_streak", Streaks, All, TeamOnly, "Opponent winning streak", streaks::opponent_win_streak),
    var!("opponent_loss_streak", Streaks, All, TeamOnly, "Opponent losing streak", streaks::opponent_loss_streak),
    var!("home_team_streak", Streaks, All, All, "Home team current streak", streaks::home_team_streak),
    var!("home_team_streak_length", Streaks, All, All, "Home team streak length", streaks::home_team_streak_length),
    var!("home_team_win_streak", Streaks, All, All, "Home team winning streak", streaks::home_team_win_streak),
    var!("home_team_loss_streak", Streaks, All, All, "Home team losing streak", streaks::home_team_loss_streak),
    var!("away_team_streak", Streaks, All, All, "Away team current streak", streaks::away_team_streak),
    var!("away_team_streak_length", Streaks, All, All, "Away team streak length", streaks::away_team_streak_length),
    var!("away_team_win_streak", Streaks, All, All, "Away team winning streak", streaks::away_team_win_streak),
    var!("away_team_loss_streak", Streaks, All, All, "Away team losing streak", streaks::away_team_loss_streak),
    // --- scores ---
    var!("team_score", Scores, All, TeamOnly, "Team score", scores::team_score),
    var!("opponent_score", Scores, All, TeamOnly, "Opponent score", scores::opponent_score),
    var!("score", Scores, All, All, "Score as home-away", scores::score),
    var!("final_score", Scores, All, All, "Score with the team's score first", scores::final_score),
    var!("score_diff", Scores, All, TeamOnly, "Signed score differential", scores::score_diff),
    var!("score_differential", Scores, All, TeamOnly, "Absolute score differential", scores::score_differential),
    var!("score_differential_text", Scores, All, TeamOnly, "Differential as text", scores::score_diff_text),
    var!("home_team_score", Scores, All, All, "Home team score", scores::home_team_score),
    var!("away_team_score", Scores, All, All, "Away team score", scores::away_team_score),
    var!("event_result", Scores, All, All, "Full event result", scores::event_result),
    var!("event_result_abbrev", Scores, All, All, "Abbreviated event result", scores::event_result_abbrev),
    var!("winner", Scores, All, All, "Winning team name", scores::winner),
    var!("winner_abbrev", Scores, All, All, "Winning team abbreviation", scores::winner_abbrev),
    var!("loser", Scores, All, All, "Losing team name", scores::loser),
    var!("loser_abbrev", Scores, All, All, "Losing team abbreviation", scores::loser_abbrev),
    var!("result_score", Scores, All, All, "Final score, winner first", scores::result_score),
    var!("event_result_text", Scores, All, All, "Result as a sentence", scores::event_result_text),
    // --- outcome ---
    var!("result", Outcome, All, TeamOnly, "W, L or T", outcome::result_letter),
    var!("result_text", Outcome, All, TeamOnly, "defeated / lost to / tied", outcome::result_text),
    var!("overtime_text", Outcome, All, All, "in overtime", outcome::overtime_text),
    var!("overtime_short", Outcome, All, All, "OT", outcome::overtime_short),
    // --- standings ---
    var!("playoff_seed", Standings, BaseOnly, TeamOnly, "Team playoff seed", standings::playoff_seed),
    var!("games_back", Standings, BaseOnly, TeamOnly, "Games behind the leader", standings::games_back_var),
    var!("opponent_playoff_seed", Standings, All, TeamOnly, "Opponent playoff seed", standings::opponent_playoff_seed),
    var!("opponent_games_back", Standings, All, TeamOnly, "Opponent games back", standings::opponent_games_back),
    // --- statistics ---
    var!("team_ppg", Statistics, BaseOnly, TeamOnly, "Team points per game", statistics::team_ppg),
    var!("team_papg", Statistics, BaseOnly, TeamOnly, "Team points allowed per game", statistics::team_papg),
    var!("opponent_ppg", Statistics, All, TeamOnly, "Opponent points per game", statistics::opponent_ppg),
    var!("opponent_papg", Statistics, All, TeamOnly, "Opponent points allowed", statistics::opponent_papg),
    var!("home_team_ppg", Statistics, All, All, "Home team points per game", statistics::home_team_ppg),
    var!("away_team_ppg", Statistics, All, All, "Away team points per game", statistics::away_team_ppg),
    // --- playoffs ---
    var!("season_type", Playoffs, All, All, "Season type", playoffs::season_type_var),
    var!("is_playoff", Playoffs, All, All, "true for a postseason game", playoffs::is_playoff),
    var!("is_preseason", Playoffs, All, All, "true for a preseason game", playoffs::is_preseason),
    var!("is_regular_season", Playoffs, All, All, "true for a regular-season game", playoffs::is_regular_season),
    // --- odds ---
    var!("odds_provider", Odds, BaseNextOnly, All, "Odds provider", odds::odds_provider),
    var!("odds_spread", Odds, BaseNextOnly, All, "Point spread", odds::odds_spread),
    var!("odds_over_under", Odds, BaseNextOnly, All, "Over/under total", odds::odds_over_under),
    var!("odds_details", Odds, BaseNextOnly, All, "Full odds description", odds::odds_details),
    var!("odds_moneyline", Odds, BaseNextOnly, TeamOnly, "Team moneyline", odds::odds_moneyline),
    var!("odds_opponent_moneyline", Odds, BaseNextOnly, TeamOnly, "Opponent moneyline", odds::odds_opponent_moneyline),
    var!("has_odds", Odds, BaseNextOnly, All, "true when odds are available", odds::has_odds),
    // --- broadcast ---
    var!("broadcast_simple", Broadcast, All, All, "Comma-separated networks", broadcast::broadcast_simple),
    var!("broadcast_network", Broadcast, All, All, "Primary network", broadcast::broadcast_network),
    var!("broadcast_national_network", Broadcast, All, All, "National networks", broadcast::broadcast_national_network),
    var!("is_national_broadcast", Broadcast, All, All, "true when on national TV", broadcast::is_national_broadcast),
    // --- rankings ---
    var!("team_rank", Rankings, BaseOnly, TeamOnly, "Team rank", rankings::team_rank),
    var!("team_rank_display", Rankings, BaseOnly, TeamOnly, "Team rank with #", rankings::team_rank_display),
    var!("opponent_rank", Rankings, All, TeamOnly, "Opponent rank", rankings::opponent_rank),
    var!("opponent_rank_display", Rankings, All, TeamOnly, "Opponent rank with #", rankings::opponent_rank_display),
    var!("is_ranked", Rankings, BaseOnly, TeamOnly, "true when the team is ranked", rankings::is_ranked),
    var!(
        "opponent_is_ranked",
        Rankings,
        All,
        TeamOnly,
        "true when the opponent is ranked",
        rankings::opponent_is_ranked
    ),
    var!("is_ranked_matchup", Rankings, All, TeamOnly, "true when both teams are ranked", rankings::is_ranked_matchup),
    var!("home_team_rank", Rankings, All, All, "Home team rank", rankings::home_team_rank_var),
    var!("away_team_rank", Rankings, All, All, "Away team rank", rankings::away_team_rank_var),
    var!(
        "home_team_rank_display",
        Rankings,
        All,
        All,
        "Home team rank in prose form",
        rankings::home_team_rank_display
    ),
    var!(
        "away_team_rank_display",
        Rankings,
        All,
        All,
        "Away team rank in prose form",
        rankings::away_team_rank_display
    ),
    // --- conference ---
    var!(
        "college_conference",
        Conference,
        BaseOnly,
        TeamOnly,
        "Team college conference",
        conference::college_conference
    ),
    var!(
        "college_conference_abbrev",
        Conference,
        BaseOnly,
        TeamOnly,
        "Team college conference abbreviation",
        conference::college_conference_abbrev
    ),
    var!("pro_conference", Conference, BaseOnly, TeamOnly, "Team pro conference", conference::pro_conference),
    var!(
        "pro_conference_abbrev",
        Conference,
        BaseOnly,
        TeamOnly,
        "Team pro conference abbreviation",
        conference::pro_conference_abbrev
    ),
    var!("pro_division", Conference, BaseOnly, TeamOnly, "Team pro division", conference::pro_division),
    var!(
        "opponent_college_conference",
        Conference,
        All,
        TeamOnly,
        "Opponent college conference",
        conference::opponent_college_conference
    ),
    var!(
        "opponent_college_conference_abbrev",
        Conference,
        All,
        TeamOnly,
        "Opponent college conference abbreviation",
        conference::opponent_college_conference_abbrev
    ),
    var!(
        "opponent_pro_conference",
        Conference,
        All,
        TeamOnly,
        "Opponent pro conference",
        conference::opponent_pro_conference
    ),
    var!(
        "opponent_pro_conference_abbrev",
        Conference,
        All,
        TeamOnly,
        "Opponent pro conference abbreviation",
        conference::opponent_pro_conference_abbrev
    ),
    var!(
        "opponent_pro_division",
        Conference,
        All,
        TeamOnly,
        "Opponent pro division",
        conference::opponent_pro_division
    ),
    var!(
        "home_team_college_conference",
        Conference,
        All,
        All,
        "Home team college conference",
        conference::home_team_college_conference
    ),
    var!(
        "home_team_college_conference_abbrev",
        Conference,
        All,
        All,
        "Home team college conference abbreviation",
        conference::home_team_college_conference_abbrev
    ),
    var!(
        "home_team_pro_conference",
        Conference,
        All,
        All,
        "Home team pro conference",
        conference::home_team_pro_conference
    ),
    var!(
        "home_team_pro_conference_abbrev",
        Conference,
        All,
        All,
        "Home team pro conference abbreviation",
        conference::home_team_pro_conference_abbrev
    ),
    var!("home_team_pro_division", Conference, All, All, "Home team pro division", conference::home_team_pro_division),
    var!(
        "away_team_college_conference",
        Conference,
        All,
        All,
        "Away team college conference",
        conference::away_team_college_conference
    ),
    var!(
        "away_team_college_conference_abbrev",
        Conference,
        All,
        All,
        "Away team college conference abbreviation",
        conference::away_team_college_conference_abbrev
    ),
    var!(
        "away_team_pro_conference",
        Conference,
        All,
        All,
        "Away team pro conference",
        conference::away_team_pro_conference
    ),
    var!(
        "away_team_pro_conference_abbrev",
        Conference,
        All,
        All,
        "Away team pro conference abbreviation",
        conference::away_team_pro_conference_abbrev
    ),
    var!("away_team_pro_division", Conference, All, All, "Away team pro division", conference::away_team_pro_division),
    // --- soccer ---
    var!("soccer_primary_league", Soccer, BaseOnly, All, "Team home league name", soccer::soccer_primary_league),
    var!("soccer_primary_league_id", Soccer, BaseOnly, All, "Team home league id", soccer::soccer_primary_league_id),
    var!("soccer_match_league", Soccer, All, All, "League of this match", soccer::soccer_match_league),
    var!(
        "soccer_match_league_name",
        Soccer,
        All,
        All,
        "Full league name of this match",
        soccer::soccer_match_league_name
    ),
    var!("soccer_match_league_id", Soccer, All, All, "League id of this match", soccer::soccer_match_league_id),
    var!("soccer_match_league_logo", Soccer, All, All, "League logo of this match", soccer::soccer_match_league_logo),
    var!("soccer_match_note", Soccer, All, All, "Competition note", soccer::soccer_match_note),
    var!("knockout_round", Soccer, All, All, "Cup knockout stage", soccer::knockout_round),
    var!("match_leg", Soccer, All, All, "Leg of a two-legged tie", soccer::match_leg),
    var!("aggregate_score", Soccer, All, All, "Aggregate score of a tie", soccer::aggregate_score),
    // --- summary ---
    var!("game_recap", Summary, All, All, "Postgame recap headline", summary::game_recap),
    var!("game_event_note", Summary, All, All, "Marquee/playoff note", summary::game_event_note),
    var!("game_preview", Summary, All, All, "Pregame preview blurb", summary::game_preview),
    var!("series_summary", Summary, All, All, "Playoff series state", summary::series_summary),
    var!("series_game", Summary, All, All, "Playoff series game designation", summary::series_game),
    var!("series_score", Summary, All, All, "Playoff series score", summary::series_score),
    var!("series_summary_short", Summary, All, All, "Short playoff series standing", summary::series_summary_short),
    var!("home_last_five", Summary, All, All, "Home team recent form", summary::home_last_five),
    var!("away_last_five", Summary, All, All, "Away team recent form", summary::away_last_five),
    var!("last_five_summary", Summary, All, All, "Recent-form prose", summary::last_five_summary),
    var!(
        "generated_preview",
        Summary,
        All,
        All,
        "Deterministic generated preview",
        generated_preview::preview_variable
    ),
    var!("week", Summary, All, All, "Provider week number", generated_preview::week),
    var!(
        "home_total_yards_per_game",
        Summary,
        All,
        All,
        "Home total yards per game",
        generated_preview::home_total_yards_per_game
    ),
    var!(
        "away_total_yards_per_game",
        Summary,
        All,
        All,
        "Away total yards per game",
        generated_preview::away_total_yards_per_game
    ),
    var!(
        "home_rushing_yards_per_game",
        Summary,
        All,
        All,
        "Home rushing yards per game",
        generated_preview::home_rushing_yards_per_game
    ),
    var!(
        "away_rushing_yards_per_game",
        Summary,
        All,
        All,
        "Away rushing yards per game",
        generated_preview::away_rushing_yards_per_game
    ),
    var!(
        "home_points_allowed_per_game",
        Summary,
        All,
        All,
        "Home points allowed per game",
        generated_preview::home_points_allowed_per_game
    ),
    var!(
        "away_points_allowed_per_game",
        Summary,
        All,
        All,
        "Away points allowed per game",
        generated_preview::away_points_allowed_per_game
    ),
    // --- combat ---
    var!("fighter1", Combat, BaseOnly, All, "First fighter", combat::fighter1),
    var!("fighter2", Combat, BaseOnly, All, "Second fighter", combat::fighter2),
    var!("fighter1_last", Combat, BaseOnly, All, "First fighter surname", combat::fighter1_last),
    var!("fighter2_last", Combat, BaseOnly, All, "Second fighter surname", combat::fighter2_last),
    var!("matchup_combat", Combat, BaseOnly, All, "Fight matchup", combat::matchup_combat),
    var!("event_number", Combat, BaseOnly, All, "Event number", combat::event_number),
    var!("event_title", Combat, BaseOnly, All, "Full event title", combat::event_title),
    var!("card_segment", Combat, BaseOnly, All, "Card segment code", combat::card_segment),
    var!("card_segment_display", Combat, BaseOnly, All, "Card segment display name", combat::card_segment_display),
    var!("main_card_time", Combat, BaseOnly, All, "Main card start time", combat::main_card_time),
    var!("prelims_time", Combat, BaseOnly, All, "Prelims start time", combat::prelims_time),
    var!("early_prelims_time", Combat, BaseOnly, All, "Early prelims start time", combat::early_prelims_time),
    var!("bout_count", Combat, BaseOnly, All, "Number of bouts", combat::bout_count),
    var!("fight_card", Combat, BaseOnly, All, "All bouts", combat::fight_card),
    var!("main_card_bouts", Combat, BaseOnly, All, "Main card bouts", combat::main_card_bouts),
    var!("prelims_bouts", Combat, BaseOnly, All, "Prelims bouts", combat::prelims_bouts),
    var!("early_prelims_bouts", Combat, BaseOnly, All, "Early prelims bouts", combat::early_prelims_bouts),
    var!("fight_result", Combat, BaseOnly, All, "Fight result method", combat::fight_result),
    var!("fight_result_short", Combat, BaseOnly, All, "Abbreviated result method", combat::fight_result_short),
    var!("finish_round", Combat, BaseOnly, All, "Round the fight ended", combat::finish_round),
    var!("finish_time", Combat, BaseOnly, All, "Time in round", combat::finish_time),
    var!("finish_info", Combat, BaseOnly, All, "Round and time", combat::finish_info),
    var!("weight_class", Combat, BaseOnly, All, "Weight class", combat::weight_class),
    var!("weight_class_short", Combat, BaseOnly, All, "Weight class abbreviation", combat::weight_class_short),
    var!("fighter1_record", Combat, BaseOnly, All, "First fighter record", combat::fighter1_record),
    var!("fighter2_record", Combat, BaseOnly, All, "Second fighter record", combat::fighter2_record),
    var!("judge_scores", Combat, BaseOnly, All, "Judge scores", combat::judge_scores),
    var!("fight_summary", Combat, BaseOnly, All, "Full result summary", combat::fight_summary),
    // --- motorsports ---
    var!("race_name", Motorsports, BaseOnly, EventOnly, "Race weekend name", motorsports::race_name),
    var!("circuit_name", Motorsports, BaseOnly, EventOnly, "Circuit name", motorsports::circuit_name),
    var!("session_name", Motorsports, BaseOnly, EventOnly, "Session display name", motorsports::session_name),
    var!("session_type", Motorsports, BaseOnly, EventOnly, "Session code", motorsports::session_type),
    var!("next_session_name", Motorsports, BaseOnly, EventOnly, "Next session name", motorsports::next_session_name),
    var!(
        "next_session_time",
        Motorsports,
        BaseOnly,
        EventOnly,
        "Next session start time",
        motorsports::next_session_time
    ),
    var!("race_laps", Motorsports, BaseOnly, EventOnly, "Scheduled lap count", motorsports::race_laps),
    var!("race_distance", Motorsports, BaseOnly, EventOnly, "Scheduled distance", motorsports::race_distance),
    var!("stage_1_laps", Motorsports, BaseOnly, EventOnly, "Stage 1 end lap", motorsports::stage_1_laps),
    var!("stage_2_laps", Motorsports, BaseOnly, EventOnly, "Stage 2 end lap", motorsports::stage_2_laps),
    var!("stage_3_laps", Motorsports, BaseOnly, EventOnly, "Stage 3 end lap", motorsports::stage_3_laps),
    var!("stage_summary", Motorsports, BaseOnly, EventOnly, "Stage endpoints", motorsports::stage_summary),
    var!("pole_position", Motorsports, BaseOnly, EventOnly, "Pole position driver", motorsports::pole_position),
    var!("pole_team", Motorsports, BaseOnly, EventOnly, "Pole position team", motorsports::pole_team),
    var!("grid", Motorsports, BaseOnly, EventOnly, "Starting grid", motorsports::grid),
    var!("race_winner", Motorsports, BaseOnly, EventOnly, "Race winner", motorsports::race_winner),
    var!("podium_2", Motorsports, BaseOnly, EventOnly, "Second place", motorsports::podium_2),
    var!("podium_3", Motorsports, BaseOnly, EventOnly, "Third place", motorsports::podium_3),
    var!("podium", Motorsports, BaseOnly, EventOnly, "Podium summary", motorsports::podium),
    var!("results", Motorsports, BaseOnly, EventOnly, "Finishing order", motorsports::results),
    var!("fastest_lap_driver", Motorsports, BaseOnly, EventOnly, "Fastest lap driver", motorsports::fastest_lap_driver),
    // --- tennis ---
    var!("tournament_name", Tennis, BaseOnly, EventOnly, "Tournament name", tennis::tournament_name),
    var!("tennis_round", Tennis, BaseOnly, EventOnly, "Round within the draw", tennis::tennis_round),
    var!("tennis_court", Tennis, BaseOnly, EventOnly, "Assigned court", tennis::tennis_court),
    var!("player1", Tennis, BaseOnly, EventOnly, "First player", tennis::player1),
    var!("player2", Tennis, BaseOnly, EventOnly, "Second player", tennis::player2),
    var!("player1_last", Tennis, BaseOnly, EventOnly, "First player surname", tennis::player1_last),
    var!("player2_last", Tennis, BaseOnly, EventOnly, "Second player surname", tennis::player2_last),
    var!("tennis_draw", Tennis, BaseOnly, EventOnly, "Draw type", tennis::tennis_draw),
    var!(
        "tournament_name_the",
        Tennis,
        BaseOnly,
        EventOnly,
        "Tournament name with article",
        tennis::tournament_name_the
    ),
    var!("tennis_result", Tennis, BaseOnly, EventOnly, "Prose match result", tennis::tennis_result),
];

/// Every registered variable, in registration order.
#[must_use]
pub fn all() -> &'static [VariableDefinition] { VARIABLES }

/// The definition of `name`.
#[must_use]
pub fn get(name: &str) -> Option<&'static VariableDefinition> {
    VARIABLES.iter().find(|definition| definition.name.eq_ignore_ascii_case(name))
}

/// Number of registered variables.
#[must_use]
pub fn count() -> usize { VARIABLES.len() }

/// Variables of one category.
pub fn by_category(category: Category) -> impl Iterator<Item = &'static VariableDefinition> {
    VARIABLES.iter().filter(move |definition| definition.category == category)
}

/// Variables valid for a template type. Unknown and absent types fail open.
#[must_use]
pub fn filter_by_template_type(template_type: Option<&str>) -> Vec<&'static VariableDefinition> {
    match template_type.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("team") => VARIABLES
            .iter()
            .filter(|definition| matches!(definition.scope, TemplateScope::All | TemplateScope::TeamOnly))
            .collect(),
        Some("event") => VARIABLES
            .iter()
            .filter(|definition| matches!(definition.scope, TemplateScope::All | TemplateScope::EventOnly))
            .collect(),
        _ => VARIABLES.iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_populated() {
        let mut names: Vec<&str> = all().iter().map(|definition| definition.name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "a duplicate variable name shadows another");
        assert!(count >= 170, "registry unexpectedly small: {count}");
        assert!(all().iter().all(|definition| !definition.description.is_empty()));
    }

    #[test]
    fn categories_cover_each_family() {
        for category in [
            Category::Identity,
            Category::DateTime,
            Category::Venue,
            Category::HomeAway,
            Category::Records,
            Category::Streaks,
            Category::Scores,
            Category::Outcome,
            Category::Standings,
            Category::Statistics,
            Category::Playoffs,
            Category::Odds,
            Category::Broadcast,
            Category::Rankings,
            Category::Conference,
            Category::Soccer,
            Category::Combat,
            Category::Motorsports,
            Category::Tennis,
            Category::Summary,
        ] {
            assert!(by_category(category).count() > 0, "{} is empty", category.as_str());
        }
    }

    #[test]
    fn scope_views_partition_the_registry() {
        let total = count();
        let team = filter_by_template_type(Some("team")).len();
        let event = filter_by_template_type(Some("event")).len();
        let all_scope = all().iter().filter(|definition| definition.scope == TemplateScope::All).count();
        assert_eq!(team + event, all_scope + total);
        assert_eq!(filter_by_template_type(None).len(), total);
        assert_eq!(filter_by_template_type(Some("garbage")).len(), total);
    }

    #[test]
    fn event_scope_hides_team_perspective_and_team_scope_hides_feed_family() {
        let team_names: Vec<&str> =
            filter_by_template_type(Some("team")).iter().map(|definition| definition.name).collect();
        let event_names: Vec<&str> =
            filter_by_template_type(Some("event")).iter().map(|definition| definition.name).collect();
        for hidden in ["feed_team", "feed_team_short", "feed_team_abbrev", "is_home_feed", "feed_home_away"] {
            assert!(!team_names.contains(&hidden));
            assert!(event_names.contains(&hidden));
        }
        for hidden in [
            "team_name",
            "team_abbrev",
            "opponent",
            "is_home",
            "is_away",
            "vs_at",
            "vs_@",
            "team_record",
            "opponent_record",
            "win_streak",
            "team_score",
            "opponent_score",
            "result",
            "result_text",
            "team_rank",
            "is_ranked",
            "is_ranked_matchup",
            "playoff_seed",
            "games_back",
            "pro_division",
            "college_conference",
            "odds_moneyline",
            "odds_opponent_moneyline",
        ] {
            assert!(!event_names.contains(&hidden), "{hidden} must not appear in event scope");
        }
        for both in [
            "home_team",
            "away_team",
            "home_team_score",
            "venue",
            "game_date",
            "game_time",
            "matchup",
            "league",
            "sport",
            "season_type",
            "is_playoff",
            "odds_spread",
            "broadcast_simple",
            "final_score",
        ] {
            assert!(team_names.contains(&both), "{both} missing from team scope");
            assert!(event_names.contains(&both), "{both} missing from event scope");
        }
    }

    #[test]
    fn lookup_is_case_insensitive() {
        assert!(get("TEAM_NAME").is_some());
        assert!(get("nope").is_none());
    }
}
