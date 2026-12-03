//! Team records, ranks and streaks: what a refresh run fetches and what the
//! template contexts read.
//!
//! A team's statistics live in the KV cache under `(league, team id)` and are
//! read here, never fetched: the refresh task owns the provider calls. The same
//! function that lists the teams a run may fetch also defines which entries the
//! sweep keeps, so the refresh set and the cache set agree by construction.

use crate::{
    cache,
    model::{Event, Team, TeamStats},
};
use std::collections::{BTreeMap, BTreeSet};

/// Most team fetches one refresh run starts.
pub const DEFAULT_MAX_TEAMS_PER_RUN: usize = 40;
/// Seconds into a refresh run after which it starts no further team fetch.
pub const DEFAULT_BUDGET_SECS: i64 = 120;

/// The bounds of one run's team-statistics refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsConfig {
    /// Most team fetches the run starts.
    pub max_teams_per_run: usize,
    /// Seconds into the run after which no fetch starts.
    pub budget_secs: i64,
}

impl Default for StatsConfig {
    fn default() -> Self { Self { max_teams_per_run: DEFAULT_MAX_TEAMS_PER_RUN, budget_secs: DEFAULT_BUDGET_SECS } }
}

/// One team of one league.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TeamRef {
    pub league: String,
    pub team_id: String,
}

impl TeamRef {
    /// A team reference, `None` for an empty side, a placeholder id (`-1`) or a
    /// team that is not yet decided (`TBD`).
    #[must_use]
    pub fn new(league: &str, team_id: &str) -> Option<Self> {
        let league = league.trim();
        let team_id = team_id.trim();
        if league.is_empty() || team_id.is_empty() || team_id.starts_with('-') || team_id.eq_ignore_ascii_case("tbd") {
            return None;
        }
        Some(Self { league: league.to_string(), team_id: team_id.to_string() })
    }
}

/// The teams named by `events`, each under the league it plays in.
#[must_use]
pub fn teams_in_events<'a>(events: impl IntoIterator<Item = &'a Event>) -> BTreeSet<TeamRef> {
    let mut teams = BTreeSet::new();
    for event in events {
        for team in [&event.home, &event.away] {
            let league = if team.league.trim().is_empty() { event.league.as_str() } else { team.league.as_str() };
            if let Some(reference) = TeamRef::new(league, &team.id) {
                teams.insert(reference);
            }
        }
    }
    teams
}

/// The candidates without fresh cache entries, at most `limit` of them.
#[must_use]
pub fn select(candidates: &[TeamRef], limit: usize, is_fresh: impl Fn(&TeamRef) -> bool) -> Vec<TeamRef> {
    candidates.iter().filter(|candidate| !is_fresh(candidate)).take(limit).cloned().collect()
}

/// A team's cached statistics, stale-but-present.
#[must_use]
pub fn team_stats(league: &str, team_id: &str) -> Option<TeamStats> { cache::load_team_stats(league, team_id) }

/// The cached statistics of `team` as it plays in `event`.
#[must_use]
pub fn event_team_stats(event: &Event, team: &Team) -> Option<TeamStats> {
    let league = if event.league.trim().is_empty() { team.league.as_str() } else { event.league.as_str() };
    if league.trim().is_empty() || team.id.trim().is_empty() {
        return None;
    }
    team_stats(league, &team.id)
}

/// The cached statistics of every team named by `events`, keyed by team id.
#[must_use]
pub fn stats_map(events: &[Event]) -> BTreeMap<String, TeamStats> {
    let mut map = BTreeMap::new();
    for event in events {
        for team in [&event.home, &event.away] {
            if team.id.trim().is_empty() || map.contains_key(&team.id) {
                continue;
            }
            if let Some(stats) = event_team_stats(event, team) {
                map.insert(team.id.clone(), stats);
            }
        }
    }
    map
}

/// `stats` with its rank filled from the league's poll map when the provider
/// payload carried none. A provider-supplied rank always wins.
#[must_use]
pub fn with_rank(mut stats: TeamStats, rankings: &BTreeMap<String, i64>, team_id: &str) -> TeamStats {
    if stats.rank.is_none() {
        stats.rank = rankings.get(team_id).copied().filter(|rank| *rank > 0);
    }
    stats
}

/// The NCAA soccer polls ESPN publishes, whose slugs do not say "college".
const NCAA_SOCCER_RANKED_SLUGS: [&str; 2] = ["usa.ncaa.m.1", "usa.ncaa.w.1"];

/// Whether ESPN serves poll rankings for a league slug. Every professional league
/// answers 404, so the request is not spent on one.
#[must_use]
pub fn publishes_rankings(espn_league: &str) -> bool {
    let slug = espn_league.trim().to_ascii_lowercase();
    slug.contains("college") || NCAA_SOCCER_RANKED_SLUGS.contains(&slug.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{Status, StatusState},
        templates::{
            conditions::{ConditionRow, ConditionSelector},
            context::RenderSettings,
            resolver::TemplateResolver,
        },
    };
    use tuliprox_plugin_sdk::mock;

    fn team(id: &str, name: &str) -> Team {
        Team {
            id: id.to_string(),
            provider: "espn".to_string(),
            name: name.to_string(),
            short_name: name.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            ..Team::default()
        }
    }

    fn event(id: &str, home: Team, away: Team) -> Event {
        Event {
            id: id.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            home,
            away,
            status: Status { state: StatusState::Scheduled, detail: None, period: None, clock: None },
            ..Event::default()
        }
    }

    fn stats(record: &str, rank: Option<i64>) -> TeamStats {
        TeamStats { record: record.to_string(), wins: 10, losses: 7, rank, ..TeamStats::default() }
    }

    #[test]
    fn a_team_reference_skips_placeholders_and_undecided_sides() {
        assert_eq!(TeamRef::new("nfl", "8"), Some(TeamRef { league: "nfl".to_string(), team_id: "8".to_string() }));
        assert_eq!(TeamRef::new(" ", "8"), None);
        assert_eq!(TeamRef::new("nfl", ""), None);
        assert_eq!(TeamRef::new("nfl", "-1"), None);
        assert_eq!(TeamRef::new("nfl", "tbd"), None);
    }

    #[test]
    fn the_event_teams_carry_the_league_they_play_in() {
        let game = event("evt", team("12", "Chiefs"), team("8", "Lions"));
        assert_eq!(
            teams_in_events([&game]).into_iter().collect::<Vec<_>>(),
            [
                TeamRef { league: "nfl".to_string(), team_id: "12".to_string() },
                TeamRef { league: "nfl".to_string(), team_id: "8".to_string() },
            ]
        );
    }

    #[test]
    fn a_team_without_a_league_is_skipped() {
        let mut orphan = event("evt", team("12", "Chiefs"), team("8", "Lions"));
        orphan.league.clear();
        orphan.home.league.clear();
        orphan.away.league.clear();
        assert!(teams_in_events([&orphan]).is_empty());
    }

    #[test]
    fn the_selection_skips_fresh_entries_and_stops_at_the_limit() {
        let game = event("evt", team("12", "Chiefs"), team("8", "Lions"));
        let mut candidates: Vec<TeamRef> = teams_in_events([&game]).into_iter().collect();
        candidates.push(TeamRef { league: "nfl".to_string(), team_id: "9".to_string() });
        let fresh = |candidate: &TeamRef| candidate.team_id == "8";
        assert_eq!(select(&candidates, 10, fresh).iter().map(|c| c.team_id.as_str()).collect::<Vec<_>>(), ["12", "9"]);
        assert_eq!(select(&candidates, 1, fresh).len(), 1);
        assert!(select(&candidates, 0, |_| false).is_empty());
    }

    #[test]
    fn a_poll_rank_fills_an_empty_rank_and_never_replaces_one() {
        let rankings = BTreeMap::from([("8".to_string(), 4)]);
        assert_eq!(with_rank(stats("10-7", None), &rankings, "8").rank, Some(4));
        assert_eq!(with_rank(stats("10-7", None), &rankings, "9").rank, None);
        assert_eq!(with_rank(stats("10-7", Some(2)), &rankings, "8").rank, Some(2));
    }

    #[test]
    fn only_college_leagues_publish_polls() {
        assert!(publishes_rankings("college-football"));
        assert!(publishes_rankings("mens-college-hockey"));
        assert!(publishes_rankings("usa.ncaa.m.1"));
        assert!(!publishes_rankings("nfl"));
        assert!(!publishes_rankings("eng.1"));
    }

    #[test]
    fn a_cached_record_renders_and_the_ranked_row_wins() {
        mock::reset();
        mock::set_now(1_000_000);
        cache::store_team_stats("nfl", "8", Some(&stats("10-7", Some(5))), cache::TTL_TEAM_STATS_SECS)
            .expect("the mock store accepts the stats");
        cache::store_team_stats("nfl", "12", Some(&stats("8-9", None)), cache::TTL_TEAM_STATS_SECS)
            .expect("the mock store accepts the stats");
        let game = event("evt", team("12", "Kansas City Chiefs"), team("8", "Detroit Lions"));

        let (context, game_context) = crate::pipeline::event_context_with_stats(&game, false, None);
        let resolver = TemplateResolver::new(RenderSettings::default());
        assert_eq!(resolver.resolve("{team_record}", &context), "10-7");
        assert_eq!(resolver.resolve("{opponent_record}", &context), "8-9");
        assert_eq!(resolver.resolve("{team_rank_display}", &context), "#5");

        let rows = [
            ConditionRow {
                condition: Some("is_ranked".to_string()),
                priority: 10,
                template: "No. {team_rank} {team_name} ({team_record})".to_string(),
                ..ConditionRow::default()
            },
            ConditionRow { priority: 100, template: "Unranked".to_string(), ..ConditionRow::default() },
        ];
        let selection = ConditionSelector::new().select_fields(&rows, Some(&context), Some(&game_context));
        let description = selection.fields.get("description").cloned().unwrap_or_default();
        assert_eq!(resolver.resolve(&description, &context), "No. 5 Detroit Lions (10-7)");
    }

    #[test]
    fn a_missing_statistics_entry_reads_as_no_statistics() {
        mock::reset();
        mock::set_now(2_000_000);
        let game = event("evt", team("12", "Chiefs"), team("8", "Lions"));
        assert!(stats_map(std::slice::from_ref(&game)).is_empty());
        let (context, game_context) = crate::pipeline::event_context_with_stats(&game, true, None);
        assert_eq!(context.team_stats, None);
        assert_eq!(game_context.opponent_stats, None);
    }
}
