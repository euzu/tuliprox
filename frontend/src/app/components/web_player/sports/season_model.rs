use super::model::status_kind;
use crate::services::{SportsEvent, SportsTeam};

/// Whether the shown team played at home in one game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeasonSide {
    Home,
    Away,
}

/// The opponent side of a game and whether the shown team was home in it.
pub type Opponent<'a> = (&'a SportsTeam, SeasonSide);

fn same_team(team: Option<&SportsTeam>, team_id: &str, team_name: &str) -> bool {
    let Some(team) = team else {
        return false;
    };
    if team.id.as_deref().is_some_and(|id| !id.is_empty() && id == team_id) {
        return true;
    }
    let name = team.name.trim();
    !team_id.is_empty() && !name.is_empty() && name == team_name.trim() && !team_name.trim().is_empty()
}

/// The side of the shown team in one game, by team key first and by name second;
/// none when neither side matches it.
fn own_side(game: &SportsEvent, team_id: &str, team_name: &str) -> Option<SeasonSide> {
    if same_team(game.home.as_ref(), team_id, team_name) {
        Some(SeasonSide::Home)
    } else if same_team(game.away.as_ref(), team_id, team_name) {
        Some(SeasonSide::Away)
    } else {
        None
    }
}

/// The opponent of the shown team in one game, by team key first and by name second.
/// A game without a matching side and with both sides present has no opponent here;
/// the caller shows the game name instead.
pub fn opponent_of<'a>(game: &'a SportsEvent, team_id: &str, team_name: &str) -> Option<Opponent<'a>> {
    match own_side(game, team_id, team_name) {
        Some(SeasonSide::Home) => game.away.as_ref().map(|team| (team, SeasonSide::Home)),
        Some(SeasonSide::Away) => game.home.as_ref().map(|team| (team, SeasonSide::Away)),
        None => match (&game.home, &game.away) {
            (Some(home), None) => Some((home, SeasonSide::Home)),
            (None, Some(away)) => Some((away, SeasonSide::Away)),
            _ => None,
        },
    }
}

/// The scores of one game as (own, other) for the shown team; an unknown side reads home first.
fn own_and_other_scores(game: &SportsEvent, team_id: &str, team_name: &str) -> (Option<i64>, Option<i64>) {
    let home = game.home.as_ref().and_then(|team| team.score);
    let away = game.away.as_ref().and_then(|team| team.score);
    match own_side(game, team_id, team_name) {
        Some(SeasonSide::Away) => (away, home),
        _ => (home, away),
    }
}

fn format_pair(first: Option<i64>, second: Option<i64>) -> String {
    match (first, second) {
        (Some(first), Some(second)) => format!("{first} - {second}"),
        (Some(score), None) | (None, Some(score)) => score.to_string(),
        (None, None) => String::new(),
    }
}

/// The score line of a game with the shown team's score first; an unknown side keeps the home score first.
pub fn own_score_text(game: &SportsEvent, team_id: &str, team_name: &str) -> String {
    let (own, other) = own_and_other_scores(game, team_id, team_name);
    format_pair(own, other)
}

/// The result of one game for the shown team, from its own point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamResult {
    Win,
    Loss,
    Draw,
}

/// The result of a final game for the shown team. None for a game that has not
/// ended, when its side is unknown or a score is missing.
pub fn team_result(game: &SportsEvent, team_id: &str, team_name: &str) -> Option<TeamResult> {
    if status_kind(&game.status) != super::model::StatusKind::Final {
        return None;
    }
    own_side(game, team_id, team_name)?;
    let (own, other) = own_and_other_scores(game, team_id, team_name);
    match (own, other) {
        (Some(own), Some(other)) if own > other => Some(TeamResult::Win),
        (Some(own), Some(other)) if own < other => Some(TeamResult::Loss),
        (Some(_), Some(_)) => Some(TeamResult::Draw),
        _ => None,
    }
}

/// One month of a season, earliest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonMonth {
    pub year: i32,
    pub month: u32,
    pub games: Vec<SportsEvent>,
}

/// The games in display order: by start, then event id and name.
pub fn sorted_season_games(games: &[SportsEvent]) -> Vec<SportsEvent> {
    let mut sorted = games.to_vec();
    sorted.sort_by(|left, right| {
        left.start.cmp(&right.start).then_with(|| left.id.cmp(&right.id)).then_with(|| left.name.cmp(&right.name))
    });
    sorted
}

/// Groups the games by the month their start falls into, in the caller's time zone conversion.
/// Months and their games are earliest first; an unsorted answer still reads in order.
pub fn group_season_games(games: &[SportsEvent], month_of: impl Fn(i64) -> (i32, u32)) -> Vec<SeasonMonth> {
    let mut months: Vec<SeasonMonth> = Vec::new();
    for game in sorted_season_games(games) {
        let (year, month) = month_of(game.start);
        match months.last_mut().filter(|slot| slot.year == year && slot.month == month) {
            Some(slot) => slot.games.push(game),
            None => months.push(SeasonMonth { year, month, games: vec![game] }),
        }
    }
    months
}

/// Whether a game has not ended at `now`: a final, cancelled or postponed game always
/// has, whatever its planned times say; a live game never has; any other game follows
/// its end, or its start while it has none.
pub fn game_not_ended(game: &SportsEvent, now: i64) -> bool {
    match status_kind(&game.status) {
        super::model::StatusKind::Final | super::model::StatusKind::Cancelled | super::model::StatusKind::Postponed => {
            false
        }
        super::model::StatusKind::Live => true,
        super::model::StatusKind::Scheduled | super::model::StatusKind::Unknown => {
            if game.end > 0 {
                game.end > now
            } else {
                game.start >= now
            }
        }
    }
}

/// Whether a retry may ask again: only once its wait has passed.
pub fn retry_allowed(now_ms: i64, until_ms: i64) -> bool { now_ms >= until_ms }

/// The index of the next game that has not ended, in display order.
pub fn next_game_index(games: &[SportsEvent], now: i64) -> Option<usize> {
    games.iter().position(|game| game_not_ended(game, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::SportsTeam;
    use chrono::{DateTime, TimeZone};

    fn team(id: Option<&str>, name: &str, score: Option<i64>) -> SportsTeam {
        SportsTeam {
            id: id.map(str::to_string),
            name: name.to_string(),
            abbreviation: String::new(),
            logo: None,
            score,
        }
    }

    fn game(id: &str, start: i64, end: i64, status: &str) -> SportsEvent {
        SportsEvent {
            id: id.to_string(),
            name: format!("Game {id}"),
            start,
            end,
            status: status.to_string(),
            home: Some(team(Some("espn:football:8"), "Detroit Lions", Some(31))),
            away: Some(team(Some("espn:football:18"), "New Orleans Saints", Some(17))),
            ..SportsEvent::default()
        }
    }

    fn utc_month(start: i64) -> (i32, u32) {
        let time: DateTime<chrono::Utc> = chrono::Utc.timestamp_opt(start, 0).single().expect("a time");
        (chrono::Datelike::year(&time), chrono::Datelike::month(&time))
    }

    fn at(year: i32, month: u32, day: u32, hour: u32) -> i64 {
        chrono::Utc.with_ymd_and_hms(year, month, day, hour, 0, 0).single().expect("a date").timestamp()
    }

    #[test]
    fn games_group_by_month_earliest_first_even_when_unsorted() {
        let games = vec![
            game("mar", at(2027, 3, 2, 18), 0, "scheduled"),
            game("nov-late", at(2026, 11, 30, 18), 0, "scheduled"),
            game("jan", at(2027, 1, 10, 18), 0, "scheduled"),
            game("nov-early", at(2026, 11, 1, 18), 0, "scheduled"),
            game("dec", at(2026, 12, 25, 18), 0, "scheduled"),
        ];
        let months = group_season_games(&games, utc_month);
        assert_eq!(
            months
                .iter()
                .map(|slot| (
                    (slot.year, slot.month),
                    slot.games.iter().map(|game| game.id.as_str()).collect::<Vec<_>>()
                ))
                .collect::<Vec<_>>(),
            vec![
                ((2026, 11), vec!["nov-early", "nov-late"]),
                ((2026, 12), vec!["dec"]),
                ((2027, 1), vec!["jan"]),
                ((2027, 3), vec!["mar"]),
            ]
        );
        assert_eq!(group_season_games(&[], utc_month), Vec::new());
        let sorted = sorted_season_games(&games);
        assert_eq!(
            sorted.iter().map(|game| game.id.as_str()).collect::<Vec<_>>(),
            vec!["nov-early", "nov-late", "dec", "jan", "mar"]
        );
    }

    #[test]
    fn the_next_game_is_the_first_that_has_not_ended() {
        let now = at(2026, 11, 15, 12);
        let games = vec![
            game("done", at(2026, 11, 1, 18), at(2026, 11, 1, 21), "final"),
            game("ends-now", at(2026, 11, 15, 9), now, "final"),
            game("next", at(2026, 11, 16, 18), at(2026, 11, 16, 21), "scheduled"),
            game("later", at(2026, 11, 23, 18), at(2026, 11, 23, 21), "scheduled"),
        ];
        assert_eq!(next_game_index(&games, now), Some(2), "a game ending now has ended");
        assert_eq!(next_game_index(&games[..2], now), None, "all ended");
        assert_eq!(next_game_index(&[], now), None);

        let live = vec![
            game("done", at(2026, 11, 1, 18), at(2026, 11, 1, 21), "final"),
            game("live", at(2026, 11, 15, 9), at(2026, 11, 15, 11), "live"),
            game("next", at(2026, 11, 16, 18), 0, "scheduled"),
        ];
        assert_eq!(next_game_index(&live, now), Some(1), "a live game has not ended past its guessed end");

        let no_end = vec![game("past", at(2026, 11, 1, 18), 0, "scheduled"), game("at-now", now, 0, "scheduled")];
        assert_eq!(next_game_index(&no_end, now), Some(1), "without an end the start decides");
        assert!(!game_not_ended(&games[0], now));
        assert!(game_not_ended(&games[2], now));
    }

    #[test]
    fn final_cancelled_and_postponed_games_have_ended_whatever_the_clock_says() {
        let now = at(2026, 11, 15, 12);
        let future_end = at(2026, 11, 20, 21);
        let games = vec![
            game("final-future-end", at(2026, 11, 20, 18), future_end, "final"),
            game("cancelled-future-end", at(2026, 11, 20, 18), future_end, "cancelled"),
            game("postponed-future", at(2026, 11, 21, 18), at(2026, 11, 21, 21), "postponed"),
            game("next", at(2026, 11, 22, 18), at(2026, 11, 22, 21), "scheduled"),
        ];
        assert_eq!(next_game_index(&games, now), Some(3), "the scheduled game after the dead ones is next");
        assert_eq!(next_game_index(&games[..3], now), None, "no live or scheduled game in the prefix");
        for game in &games[..3] {
            assert!(!game_not_ended(game, now), "{} has ended", game.id);
        }
        assert!(game_not_ended(&games[3], now));
    }

    #[test]
    fn a_limited_retry_waits_until_its_delay_is_over() {
        assert!(!retry_allowed(99, 100));
        assert!(retry_allowed(100, 100), "the delay is over at its end");
        assert!(retry_allowed(101, 100));
    }

    #[test]
    fn the_opponent_is_the_other_side_by_key_then_by_name() {
        let fixture = game("1", 100, 200, "final");
        let (opponent, side) =
            opponent_of(&fixture, "espn:football:8", "Detroit Lions").expect("the home team matches");
        assert_eq!(opponent.name, "New Orleans Saints");
        assert_eq!(side, SeasonSide::Home);
        let (opponent, side) =
            opponent_of(&fixture, "espn:football:18", "New Orleans Saints").expect("the away team matches");
        assert_eq!(opponent.name, "Detroit Lions");
        assert_eq!(side, SeasonSide::Away);
        let (opponent, side) = opponent_of(&fixture, "no-key", "Detroit Lions").expect("the name matches");
        assert_eq!(opponent.name, "New Orleans Saints");
        assert_eq!(side, SeasonSide::Home);
        assert_eq!(
            opponent_of(&fixture, "no-key", "Other FC"),
            None,
            "both sides present without a match reads as none"
        );

        let mut single = game("2", 100, 200, "scheduled");
        single.away = None;
        let (opponent, side) = opponent_of(&single, "no-key", "Other FC").expect("the one side is the opponent");
        assert_eq!(opponent.name, "Detroit Lions");
        assert_eq!(side, SeasonSide::Home);
    }

    #[test]
    fn the_own_score_comes_first_and_unknown_sides_keep_the_home_score_first() {
        let fixture = game("1", 0, 0, "final"); // Detroit (home) 31, New Orleans (away) 17.
        assert_eq!(own_score_text(&fixture, "espn:football:8", "Detroit Lions"), "31 - 17", "own score first at home");
        assert_eq!(
            own_score_text(&fixture, "espn:football:18", "New Orleans Saints"),
            "17 - 31",
            "own score first away"
        );
        assert_eq!(own_score_text(&fixture, "no-key", "Other FC"), "31 - 17", "unknown side keeps home first");
        assert_eq!(own_score_text(&fixture, "no-key", "New Orleans Saints"), "17 - 31", "the name finds the side");
    }

    #[test]
    fn the_result_reads_from_the_shown_teams_side() {
        let fixture = game("1", 0, 0, "final"); // 31 - 17.
        assert_eq!(team_result(&fixture, "espn:football:8", "Detroit Lions"), Some(TeamResult::Win));
        assert_eq!(team_result(&fixture, "espn:football:18", "New Orleans Saints"), Some(TeamResult::Loss));
        assert_eq!(team_result(&fixture, "no-key", "Other FC"), None, "an unknown side has no result");

        let mut level = game("2", 0, 0, "final");
        level.away.as_mut().expect("a side").score = Some(31);
        assert_eq!(team_result(&level, "espn:football:8", "Detroit Lions"), Some(TeamResult::Draw));
        assert_eq!(team_result(&level, "espn:football:18", "New Orleans Saints"), Some(TeamResult::Draw));
        assert_eq!(own_score_text(&level, "espn:football:18", "New Orleans Saints"), "31 - 31");

        let mut one = game("3", 0, 0, "scheduled");
        one.away.as_mut().expect("a side").score = None;
        assert_eq!(team_result(&one, "espn:football:8", "Detroit Lions"), None, "a missing score has no result");
        assert_eq!(own_score_text(&one, "espn:football:18", "New Orleans Saints"), "31", "the one known score shows");

        let mut none = game("4", 0, 0, "scheduled");
        none.home.as_mut().expect("a side").score = None;
        none.away.as_mut().expect("a side").score = None;
        assert_eq!(team_result(&none, "espn:football:8", "Detroit Lions"), None);
        assert_eq!(own_score_text(&none, "espn:football:8", "Detroit Lions"), "");
    }

    #[test]
    fn a_live_or_scheduled_game_has_no_result_but_keeps_its_score() {
        let mut live = game("5", 0, 0, "live"); // Detroit (home) 31, New Orleans (away) 17.
        assert_eq!(team_result(&live, "espn:football:8", "Detroit Lions"), None, "a live game is not decided");
        assert_eq!(team_result(&live, "espn:football:18", "New Orleans Saints"), None);
        assert_eq!(own_score_text(&live, "espn:football:8", "Detroit Lions"), "31 - 17", "the live score shows");
        live.away.as_mut().expect("a side").score = Some(31);
        assert_eq!(team_result(&live, "espn:football:8", "Detroit Lions"), None, "a live draw is not a draw result");

        let scheduled = game("6", 0, 0, "scheduled");
        assert_eq!(team_result(&scheduled, "espn:football:8", "Detroit Lions"), None, "a scheduled game has no result");
        assert_eq!(own_score_text(&scheduled, "espn:football:8", "Detroit Lions"), "31 - 17");
    }

    #[test]
    fn the_score_line_shows_what_is_known() {
        assert_eq!(own_score_text(&game("1", 0, 0, "final"), "no-key", "Other FC"), "31 - 17");
        let mut one = game("2", 0, 0, "scheduled");
        one.away.as_mut().expect("a side").score = None;
        assert_eq!(own_score_text(&one, "no-key", "Other FC"), "31");
        let mut none = game("3", 0, 0, "scheduled");
        none.home.as_mut().expect("a side").score = None;
        none.away.as_mut().expect("a side").score = None;
        assert_eq!(own_score_text(&none, "no-key", "Other FC"), "");
    }
}
