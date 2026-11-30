//! The `refresh-schedules` task: fill the day cache for every configured league.
//!
//! One run walks `yesterday ..= today + days_ahead` for each league of the union
//! of the global list and the per-source overrides. A day that is
//! already cached and still inside its TTL is skipped, so the default half-hour
//! schedule only costs the requests for days that moved (today's live scores, a
//! kickoff time that changed). The run stops starting new requests after
//! [`FETCH_BUDGET_SECS`], so a slow or unreachable provider cannot push it past
//! the task deadline; what it did not reach is reported.
//!
//! After a refresh, the task asks the host for a playlist update when a
//! lifecycle window opened or closed since the last run; a busy host is
//! expected and never fails the run.

use crate::{
    cache, leagues, logos,
    model::Team,
    pipeline::update,
    providers::espn,
    state::registry,
    stats::{self, StatsConfig, TeamRef},
    team::{self, TeamCatalog},
    time, Settings,
};
use std::collections::BTreeMap;
use tuliprox_plugin_sdk::prelude::*;

/// The task id of `manifest.yml`.
pub const TASK_ID: &str = "refresh-schedules";

/// The longest a run spends fetching. The manifest allows 600 s; the remainder is
/// the time for requests already running, the report and the host round trip.
const FETCH_BUDGET_SECS: i64 = 9 * 60;
/// The last seconds of a run kept free for the sweep, the logo pass and the
/// playlist-update trigger, so a slow fetch cannot starve them.
const RUN_RESERVE_SECS: i64 = 30;

/// How many failed days the report names before it counts the rest.
const FAILURES_LISTED: usize = 3;

/// How many loaded generations a plan, inventory or report key may stay unseen
/// before the sweep drops it.
const MAX_UNSEEN_GENERATIONS: u64 = 3;

/// The last instant a run starts fetching: the run start plus the fetch budget,
/// less the reserve.
fn run_deadline(run_start: i64) -> i64 { run_start.saturating_add(FETCH_BUDGET_SECS).saturating_sub(RUN_RESERVE_SECS) }

/// The deadline of one step: its own budget counted from the run start, never
/// past the run's deadline — a slow earlier step shrinks every later one.
fn step_deadline(run_start: i64, own_budget_secs: i64) -> i64 {
    run_start.saturating_add(own_budget_secs.max(0)).min(run_deadline(run_start))
}

/// `tasks.run`: dispatch by task id.
pub fn run(ctx: &TaskContext) -> Result<String, String> {
    tasks::Router::new().task(TASK_ID, refresh_task).dispatch(ctx)
}

fn refresh_task(_ctx: &TaskContext) -> Result<String, String> {
    let settings = Settings::current()?;
    let started = clock::now_unix();
    let mut report = refresh_run(&settings, started)?;
    match sweep(&settings) {
        Ok(0) => {}
        Ok(removed) => info!("dropped {removed} stale key(s)"),
        Err(err) => warn!("the stale-key sweep could not run: {err}"),
    }
    match logos::refresh(&settings, step_deadline(started, logos::FETCH_BUDGET_SECS)) {
        Ok(line) if !line.is_empty() => {
            report.push_str(", ");
            report.push_str(&line);
        }
        Ok(_) => {}
        Err(err) => warn!("the logo cache could not be updated: {err}"),
    }
    let now = clock::now_unix();
    let team_rows = team_window_rows(&settings, now);
    match update::trigger_with(&settings, now, &team_rows) {
        Ok(Some(_)) => report.push_str(", playlist update requested"),
        Ok(None) => {}
        Err(err) => warn!("the lifecycle-window check could not run: {err}"),
    }
    Ok(report)
}

/// Drops the cache entries the read window no longer covers and the
/// `inv:`/`match:`/`plan:`/`numbering:` keys of inputs and bindings no run has
/// used for [`MAX_UNSEEN_GENERATIONS`] runs.
fn sweep(settings: &Settings) -> Result<usize, String> {
    let tz = settings.timezone_or_utc();
    let now = clock::now_unix();
    let codes = settings.all_league_codes();
    // The same day window the pipeline reads and this task fetches: a border day
    // is kept like any other.
    let days = crate::pipeline::window_days(settings, &tz, now);
    let (Some(from_day), Some(to_day)) = (days.first().copied(), days.last().copied()) else {
        return Ok(0);
    };
    let mut teams: Vec<(String, String)> = Vec::new();
    for config in settings.teams() {
        let list = cache::load_teams(&config.league).unwrap_or_default();
        let id = crate::team::config::resolve_team(&config.team, &list)
            .map(|team| team.id.clone())
            .unwrap_or_else(|| config.team.trim().to_string());
        teams.push((config.league.clone(), id));
    }
    let mut removed = cache::sweep(from_day, to_day, &codes, &teams)?;
    let inputs: Vec<String> = settings.sources().iter().map(|source| source.input.clone()).collect();
    removed += registry::sweep(&inputs, MAX_UNSEEN_GENERATIONS)?;
    match crate::state::match_cache::sweep_inputs(&inputs) {
        Ok(0) => {}
        Ok(dropped) => debug!("dropped {dropped} unconfigured match-cache row(s)"),
        Err(err) => warn!("the match-cache registry could not be swept: {err}"),
    }
    crate::state::chunk::drop_legacy_counter();
    Ok(removed)
}

/// The team game windows of the cached schedules, for the update fingerprint.
fn team_window_rows(settings: &Settings, now: i64) -> Vec<String> {
    let (entries, _omitted) = team_catalog(settings).entries();
    if entries.is_empty() {
        return Vec::new();
    }
    let schedules = team::load_schedules(&entries);
    team::window_rows(settings, now, &entries, &schedules)
}

/// The configured teams resolved against the cached team lists.
fn team_catalog(settings: &Settings) -> TeamCatalog<'_> {
    let mut teams: BTreeMap<String, Vec<Team>> = BTreeMap::new();
    for config in settings.teams() {
        teams.entry(config.league.clone()).or_insert_with(|| cache::load_teams(&config.league).unwrap_or_default());
    }
    TeamCatalog::new(settings, teams)
}

/// The day offsets a run fetches: one day beyond each end of the read window,
/// because ESPN buckets a scoreboard day in US Eastern. A game just after local
/// midnight in Tokyo or Los Angeles is listed under the neighbouring Eastern
/// day, and it must be in the pool before a failure is remembered.
fn fetch_offsets(days_ahead: i64) -> std::ops::RangeInclusive<i64> { -2..=days_ahead.saturating_add(1) }

/// What one team refresh did.
struct TeamRefresh {
    schedules: u32,
    lists: u32,
    stopped: bool,
}

/// Fetches and caches every missing league day and every configured team's
/// schedule. `Ok` carries what the run did; it is an error only when the run had
/// work and every fetch failed.
pub fn refresh(settings: &Settings) -> Result<String, String> { refresh_run(settings, clock::now_unix()) }

/// [`refresh`] with the instant the run started: every step counts its budget
/// from there, so the run as a whole stays inside the task deadline.
pub fn refresh_run(settings: &Settings, started: i64) -> Result<String, String> {
    let codes = settings.all_league_codes();
    let team_configs = settings.teams();
    if codes.is_empty() && team_configs.is_empty() {
        return Ok("no league is configured, nothing to refresh".to_string());
    }
    let tz = settings.timezone_or_utc();
    let now = clock::now_unix();
    let today =
        time::local_date(&tz, now).ok_or_else(|| format!("the host clock reading {now} is outside the calendar"))?;
    let provider = espn::Provider::new(settings.base_url());
    let days_ahead = i64::from(settings.days_ahead());
    let deadline = run_deadline(started);

    let mut refreshed = 0u32;
    let mut skipped = 0u32;
    let mut stored_events = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut stopped_early = false;

    'leagues: for code in &codes {
        if leagues::route(code).is_none() {
            warn!("league `{code}` has no ESPN path in the built-in league table, skipping it");
            failures.push(format!("{code}: unknown league"));
            continue;
        }
        for offset in fetch_offsets(days_ahead) {
            let Some(day) = cache::day_key_offset(today, offset) else {
                continue;
            };
            if cache::is_fresh(code, day) {
                skipped += 1;
                continue;
            }
            if clock::now_unix() >= deadline {
                stopped_early = true;
                break 'leagues;
            }
            match provider.scoreboard(code, day, &tz) {
                Ok(events) => {
                    let ttl = cache::ttl_for(offset, cache::all_final(&events));
                    match cache::store(code, day, &events, ttl) {
                        Ok(()) => {
                            refreshed += 1;
                            stored_events += events.len();
                        }
                        Err(err) => {
                            warn!("could not cache {code} {day}: {err}");
                            failures.push(format!("{code} {day}"));
                        }
                    }
                }
                Err(err) => {
                    warn!("could not fetch {code} {day}: {err}");
                    failures.push(format!("{code} {day}"));
                }
            }
        }
    }

    let teams = if team_configs.is_empty() {
        TeamRefresh { schedules: 0, lists: 0, stopped: false }
    } else {
        refresh_teams(&provider, &tz, &team_configs, deadline, &mut failures)
    };
    stopped_early |= teams.stopped;

    let records = refresh_stats(&provider, &codes, &team_configs, today, days_ahead, started, &StatsConfig::default());

    let mut report = if codes.is_empty() {
        "no league is configured".to_string()
    } else {
        format!("refreshed {refreshed} day(s) of {} league(s), {stored_events} events", codes.len())
    };
    if !team_configs.is_empty() {
        report.push_str(&format!(", {} team schedule(s), {} team list(s) refreshed", teams.schedules, teams.lists));
    }
    if records.teams > 0 || records.rankings > 0 {
        report.push_str(&format!(", {} team record(s), {} ranking list(s)", records.teams, records.rankings));
    }
    if records.missing > 0 {
        report.push_str(&format!(", {} team(s) without a record", records.missing));
    }
    if skipped > 0 {
        report.push_str(&format!(", {skipped} already fresh"));
    }
    if !failures.is_empty() {
        let mut listed: Vec<String> = failures.iter().take(FAILURES_LISTED).cloned().collect();
        if failures.len() > FAILURES_LISTED {
            listed.push(format!("+{} more", failures.len() - FAILURES_LISTED));
        }
        report.push_str(&format!(", failed: {}", listed.join(", ")));
    }
    if stopped_early {
        report.push_str(", stopped at the run budget");
    }

    if refreshed == 0 && teams.schedules == 0 && teams.lists == 0 && !failures.is_empty() {
        return Err(report);
    }
    Ok(report)
}

/// What one team-statistics refresh did.
struct StatsRefresh {
    teams: u32,
    /// Teams the provider had no record for, cached as missing.
    missing: u32,
    rankings: u32,
}

/// Fetches the record and poll rank of every team that plays in the cached
/// events or the configured team channels, bounded per run. Rankings are one
/// request per league, and only for a league that publishes a poll; a team's
/// rank is filled from them when the provider payload carried none.
fn refresh_stats(
    provider: &espn::Provider,
    leagues: &[String],
    team_configs: &[crate::team::TeamSettings],
    today: chrono::NaiveDate,
    days_ahead: i64,
    run_start: i64,
    config: &StatsConfig,
) -> StatsRefresh {
    let now = clock::now_unix();
    let deadline = step_deadline(run_start, config.budget_secs);
    let mut out = StatsRefresh { teams: 0, missing: 0, rankings: 0 };
    let configured = configured_team_ids(team_configs);
    let from_day = cache::day_key_offset(today, -2).unwrap_or(i64::MIN);
    let to_day = cache::day_key_offset(today, days_ahead.saturating_add(1)).unwrap_or(i64::MAX);
    // The same team set the sweep keeps relevant; an unknown league code has no
    // provider path, so it has nothing to fetch.
    let candidates: Vec<TeamRef> = cache::stats_teams(leagues, from_day, to_day, &configured)
        .into_iter()
        .filter(|reference| leagues::route(&reference.league).is_some())
        .collect();
    if candidates.is_empty() {
        return out;
    }

    let mut rankings: std::collections::BTreeMap<String, std::collections::BTreeMap<String, i64>> =
        std::collections::BTreeMap::new();
    for reference in &candidates {
        let league = reference.league.clone();
        if rankings.contains_key(&league) {
            continue;
        }
        if cache::is_rankings_fresh(&league) {
            rankings.insert(league.clone(), cache::load_rankings(&league).unwrap_or_default());
            continue;
        }
        if !leagues::route(&league).is_some_and(|route| stats::publishes_rankings(&route.league)) {
            continue;
        }
        if clock::now_unix() >= deadline {
            debug!("team statistics refresh stopped at the run budget");
            return out;
        }
        match provider.rankings(&league, now) {
            Ok(map) => {
                if let Err(err) = cache::store_rankings(&league, &map, cache::TTL_RANKINGS_SECS) {
                    warn!("could not cache the rankings of `{league}`: {err}");
                } else {
                    out.rankings += 1;
                }
                rankings.insert(league, map);
            }
            Err(err) => warn!("could not fetch the rankings of `{league}`: {err}"),
        }
    }

    let pending = stats::select(&candidates, config.max_teams_per_run, |reference| {
        cache::is_team_stats_fresh(&reference.league, &reference.team_id)
    });
    if pending.len() == config.max_teams_per_run {
        debug!("team statistics refresh stopped at {} teams this run", config.max_teams_per_run);
    }
    for reference in &pending {
        if clock::now_unix() >= deadline {
            debug!("team statistics refresh stopped at the run budget");
            break;
        }
        match provider.team_stats(&reference.league, &reference.team_id) {
            Ok(fetched) => {
                let ranks = rankings.get(&reference.league).cloned().unwrap_or_default();
                let team_stats = fetched.map(|team_stats| stats::with_rank(team_stats, &ranks, &reference.team_id));
                // A team with no record is cached as missing for the same window:
                // re-asking a team the provider has nothing for would spend the
                // run's budget on the same ids every time.
                let found = team_stats.is_some();
                match cache::store_team_stats(
                    &reference.league,
                    &reference.team_id,
                    team_stats.as_ref(),
                    cache::TTL_TEAM_STATS_SECS,
                ) {
                    Ok(()) if found => out.teams += 1,
                    Ok(()) => out.missing += 1,
                    Err(err) => warn!(
                        "could not cache the record of `{}` team `{}`: {err}",
                        reference.league, reference.team_id
                    ),
                }
            }
            Err(err) => {
                warn!("could not fetch the record of `{}` team `{}`: {err}", reference.league, reference.team_id)
            }
        }
    }
    out
}

/// The provider id of every configured team channel, resolved against the
/// cached team list when the setting names a team rather than an id.
fn configured_team_ids(configs: &[crate::team::TeamSettings]) -> Vec<(String, String)> {
    configs
        .iter()
        .filter_map(|config| {
            let list = cache::load_teams(&config.league).unwrap_or_default();
            let id = crate::team::config::resolve_team(&config.team, &list)
                .map(|team| team.id.clone())
                .unwrap_or_else(|| config.team.trim().to_string());
            is_provider_id(&id).then(|| (config.league.clone(), id))
        })
        .collect()
}

/// Fetches the team lists of every configured league and the schedule of every
/// configured team. A team named by something other than its provider id is
/// resolved against the league's team list.
fn refresh_teams(
    provider: &espn::Provider,
    tz: &chrono_tz::Tz,
    configs: &[crate::team::TeamSettings],
    deadline: i64,
    failures: &mut Vec<String>,
) -> TeamRefresh {
    let mut out = TeamRefresh { schedules: 0, lists: 0, stopped: false };
    let mut lists: BTreeMap<String, Vec<Team>> = BTreeMap::new();
    for config in configs {
        let league = config.league.clone();
        if lists.contains_key(&league) {
            continue;
        }
        if cache::is_teams_fresh(&league) {
            if let Some(cached) = cache::load_teams(&league) {
                lists.insert(league, cached);
                continue;
            }
        }
        if clock::now_unix() >= deadline {
            out.stopped = true;
            return out;
        }
        match provider.teams(&league) {
            Ok(teams) => {
                match cache::store_teams(&league, &teams, cache::TTL_TEAM_INFO_SECS) {
                    Ok(()) => out.lists += 1,
                    Err(err) => {
                        warn!("could not cache the team list of `{league}`: {err}");
                        failures.push(format!("{league} teams"));
                    }
                }
                lists.insert(league, teams);
            }
            Err(err) => {
                warn!("could not fetch the team list of `{league}`: {err}");
                failures.push(format!("{league} teams"));
                // A stale list still resolves the configured team names.
                if let Some(stale) = cache::load_teams(&league) {
                    lists.insert(league, stale);
                }
            }
        }
    }

    for config in configs {
        let league = config.league.as_str();
        let list = lists.get(league).map_or(&[][..], Vec::as_slice);
        let provider_id = match crate::team::config::resolve_team(&config.team, list) {
            Some(team) => team.id.clone(),
            None if is_provider_id(&config.team) => config.team.clone(),
            None => {
                warn!("team `{}` of `{league}` is not in the cached team list", config.team);
                failures.push(format!("{league} {}: unknown team", config.team));
                continue;
            }
        };
        if cache::is_team_schedule_fresh(league, &provider_id) {
            continue;
        }
        if clock::now_unix() >= deadline {
            out.stopped = true;
            return out;
        }
        match provider.team_schedule(league, &provider_id, tz) {
            Ok(events) => match cache::store_team_schedule(league, &provider_id, &events, cache::TTL_SCHEDULE_SECS) {
                Ok(()) => out.schedules += 1,
                Err(err) => {
                    warn!("could not cache the schedule of `{league}` team `{provider_id}`: {err}");
                    failures.push(format!("{league} {provider_id}"));
                }
            },
            Err(err) => {
                warn!("could not fetch the schedule of `{league}` team `{provider_id}`: {err}");
                failures.push(format!("{league} {provider_id}"));
            }
        }
    }
    out
}

/// Whether a team setting could be a provider id, so a missing team list does not
/// stop the schedule fetch.
fn is_provider_id(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && value.chars().all(|character| character.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::StatusState;
    use tuliprox_plugin_sdk::{mock, prelude::PluginSettings};

    const BASE: &str = "http://127.0.0.1:18980";
    const SCOREBOARD_NFL: &str = include_str!("../tests/fixtures/espn_scoreboard_nfl.json");
    const TEAMS_NFL: &str = include_str!("../tests/fixtures/espn_teams_nfl.json");
    const TEAM_SCHEDULE_NFL: &str = include_str!("../tests/fixtures/espn_team_schedule_nfl.json");
    const TEAM_STATS: &str = include_str!("../tests/fixtures/espn_team_stats_ncaaf.json");
    /// 2026-11-29T12:00Z, a Sunday.
    const NOW: i64 = 1_795_953_600;
    /// The days a run with `days_ahead: 1` fetches: the read window plus one day
    /// beyond each end.
    const FETCHED_DAYS: [i64; 5] = [20261127, 20261128, 20261129, 20261130, 20261201];

    fn configured(json: &str) -> Settings { Settings::parse(json).expect("the test settings parse") }

    fn url(day: i64) -> String { format!("{BASE}/football/nfl/scoreboard?dates={day:08}") }

    fn nba_url(day: i64) -> String { format!("{BASE}/basketball/nba/scoreboard?dates={day:08}") }

    fn nfl_settings() -> Settings {
        configured(&format!(r#"{{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}"}}"#))
    }

    #[test]
    fn a_run_fills_yesterday_today_and_the_lookahead_once() {
        mock::reset();
        mock::set_now(NOW);
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &url(day), 200, SCOREBOARD_NFL);
        }
        for team_id in ["12", "8"] {
            mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/{team_id}"), 200, TEAM_STATS);
        }
        let settings = nfl_settings();

        let report = refresh(&settings).expect("every fetch succeeded");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 5 events, 2 team record(s), 0 ranking list(s)");
        let urls: Vec<String> = mock::http_requests().iter().map(|request| request.url().to_string()).collect();
        assert_eq!(
            urls,
            [
                url(20261127),
                url(20261128),
                url(20261129),
                url(20261130),
                url(20261201),
                format!("{BASE}/football/nfl/teams/12"),
                format!("{BASE}/football/nfl/teams/8"),
            ]
        );

        for day in FETCHED_DAYS {
            assert!(cache::is_fresh("nfl", day));
            let events = cache::load("nfl", day).expect("the day is cached");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].id, "401671789");
            assert_eq!(events[0].status.state, StatusState::Final);
        }
        // Every fixture event is final, so the past day is settled for 30 days and
        // today only until its live window closes.
        mock::advance(i64::from(cache::TTL_TODAY_SECS));
        assert!(cache::is_fresh("nfl", 20261128), "a settled day lasts");
        assert!(!cache::is_fresh("nfl", 20261129), "today is re-read after half an hour");

        mock::http_respond(http::Method::Get, &url(20261129), 200, SCOREBOARD_NFL);
        let report = refresh(&settings).expect("the refetch succeeded");
        assert_eq!(report, "refreshed 1 day(s) of 1 league(s), 1 events, 4 already fresh");
        assert_eq!(mock::http_requests().len(), 8, "only the expired day is fetched again");
        assert!(cache::is_team_stats_fresh("nfl", "12"), "the records are still inside their ttl");
        assert!(cache::is_team_stats_fresh("nfl", "8"));
    }

    #[test]
    fn a_failing_day_does_not_stop_the_others_and_a_total_failure_is_an_error() {
        mock::reset();
        mock::set_now(NOW);
        let settings = nfl_settings();
        mock::http_respond(http::Method::Get, &url(20261127), 200, "{}");
        mock::http_respond(http::Method::Get, &url(20261128), 500, "");
        mock::http_respond(http::Method::Get, &url(20261128), 500, "");
        mock::http_respond(http::Method::Get, &url(20261128), 500, "");
        mock::http_respond(http::Method::Get, &url(20261129), 200, SCOREBOARD_NFL);
        mock::http_respond(http::Method::Get, &url(20261130), 404, "");
        mock::http_respond(http::Method::Get, &url(20261201), 200, "{}");

        let report = refresh(&settings).expect("one day was cached");
        assert_eq!(report, "refreshed 3 day(s) of 1 league(s), 1 events, failed: nfl 20261128, nfl 20261130");
        assert!(cache::is_fresh("nfl", 20261129));
        assert!(!cache::is_fresh("nfl", 20261128));

        mock::reset();
        mock::set_now(NOW);
        for day in FETCHED_DAYS {
            for _ in 0..3 {
                mock::http_fail(http::Method::Get, &url(day), "timed out");
            }
        }
        let err = refresh(&settings).unwrap_err();
        assert!(
            err.starts_with("refreshed 0 day(s) of 1 league(s), 0 events, failed: nfl 20261127, nfl 20261128, nfl 20261129, +2 more"),
            "{err}"
        );
        assert_eq!(mock::http_requests().len(), 15, "three attempts for each of the five days");
    }

    #[test]
    fn an_unknown_league_is_reported_once_and_costs_no_request() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(r#"{{"leagues":["epl","nfl"],"days_ahead":1,"espn_base_url":"{BASE}"}}"#));
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &url(day), 200, SCOREBOARD_NFL);
        }
        let report = refresh(&settings).expect("the known league was cached");
        assert_eq!(report, "refreshed 5 day(s) of 2 league(s), 5 events, failed: epl: unknown league");
        assert!(mock::http_requests().iter().all(|request| request.url().contains("/football/nfl/")));

        let only_unknown = configured(&format!(r#"{{"leagues":["epl"],"espn_base_url":"{BASE}"}}"#));
        assert_eq!(
            refresh(&only_unknown),
            Err("refreshed 0 day(s) of 1 league(s), 0 events, failed: epl: unknown league".to_string())
        );
    }

    #[test]
    fn nothing_configured_is_reported_and_a_bad_timezone_falls_back_to_utc() {
        mock::reset();
        mock::set_now(NOW);
        assert_eq!(refresh(&configured("{}")), Ok("no league is configured, nothing to refresh".to_string()));

        let bad_tz = configured(r#"{"leagues":["nfl"],"days_ahead":1,"timezone":"Mars/Olympus"}"#);
        for day in FETCHED_DAYS {
            cache::store("nfl", day, &[], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        }
        assert_eq!(refresh(&bad_tz), Ok("refreshed 0 day(s) of 1 league(s), 0 events, 5 already fresh".to_string()));
        assert!(mock::logs().iter().any(|line| line.message.contains("Mars/Olympus")), "the fallback is logged");
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn the_widest_lookahead_fetches_eighteen_days() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(r#"{{"leagues":["nfl"],"days_ahead":14,"espn_base_url":"{BASE}"}}"#));
        for offset in -2..=15 {
            let day = crate::cache::day_key_offset(crate::time::date_of_key(20261129).unwrap(), offset).unwrap();
            mock::http_respond(http::Method::Get, &url(day), 200, "{}");
        }
        assert_eq!(refresh(&settings), Ok("refreshed 18 day(s) of 1 league(s), 0 events".to_string()));
        assert_eq!(mock::http_requests().len(), 18);
        let first = mock::http_requests()[0].url().to_string();
        let last = mock::http_requests()[17].url().to_string();
        assert_eq!(first, url(20261127));
        assert_eq!(last, url(20261214));
    }

    #[test]
    fn a_dotted_league_code_goes_to_the_soccer_path() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(r#"{{"leagues":["eng.1"],"days_ahead":1,"espn_base_url":"{BASE}"}}"#));
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &format!("{BASE}/soccer/eng.1/scoreboard?dates={day:08}"), 200, "{}");
        }
        assert_eq!(refresh(&settings), Ok("refreshed 5 day(s) of 1 league(s), 0 events".to_string()));
        assert_eq!(cache::load("eng.1", 20261129), Some(Vec::new()), "an empty day is cached as empty");
    }

    #[test]
    fn a_changed_window_requests_an_update_and_a_busy_host_is_not_an_error() {
        use crate::{
            model::{Event, Status, Team},
            state::fingerprint,
        };
        use std::sync::PoisonError;

        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        // Every day the run would fetch is fresh, so the refresh costs no request.
        for day in [20261127, 20261128, 20261130, 20261201] {
            cache::store("nfl", day, &[], cache::TTL_ALL_FINAL_SECS).expect("the mock store accepts the day");
        }
        let event = Event {
            id: "evt-1".to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            name: "Detroit Lions at Kansas City Chiefs".to_string(),
            start_unix: NOW + 2 * 3600,
            home: Team {
                id: "12".to_string(),
                provider: "espn".to_string(),
                name: "Kansas City Chiefs".to_string(),
                ..Team::default()
            },
            away: Team {
                id: "8".to_string(),
                provider: "espn".to_string(),
                name: "Detroit Lions".to_string(),
                ..Team::default()
            },
            status: Status::default(),
            ..Event::default()
        };
        cache::store("nfl", 20261129, &[event], cache::TTL_ALL_FINAL_SECS).expect("the mock store accepts the day");
        for team_id in ["12", "8"] {
            mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/{team_id}"), 200, TEAM_STATS);
        }
        Settings::init(&format!(r#"{{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}"}}"#))
            .expect("the test settings load");
        let ctx = TaskContext { task_id: TASK_ID.to_string(), scheduled_at: NOW, last_success_at: None };

        let first = run(&ctx).expect("the task succeeds");
        assert_eq!(
            first,
            "refreshed 0 day(s) of 1 league(s), 0 events, 2 team record(s), 0 ranking list(s), 5 already fresh, \
             1 logo(s) cached, playlist update requested"
        );
        assert_eq!(mock::playlist_update_requests(), vec![Vec::<String>::new()], "the plugin's own bindings");

        let again = run(&ctx).expect("the task succeeds");
        assert!(!again.contains("playlist update"), "an unchanged window set stays quiet: {again}");
        assert_eq!(mock::playlist_update_requests().len(), 1);

        mock::set_playlist_update_result(Err("busy"));
        fingerprint::clear().expect("the signature is cleared");
        let busy = run(&ctx).expect("busy is not an error");
        assert!(!busy.contains("playlist update"), "a busy host is logged and skipped: {busy}");
        assert_eq!(mock::playlist_update_requests().len(), 2);
    }

    #[test]
    fn a_run_fetches_the_team_list_and_the_configured_team_schedule() {
        mock::reset();
        mock::set_now(NOW);
        let settings =
            configured(&format!(r#"{{"teams":[{{"league":"nfl","team":"Detroit Lions"}}],"espn_base_url":"{BASE}"}}"#));
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams?limit=1000"), 200, TEAMS_NFL);
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/8/schedule"), 200, TEAM_SCHEDULE_NFL);
        for team_id in ["9", "12", "8"] {
            mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/{team_id}"), 200, TEAM_STATS);
        }

        let report = refresh(&settings).expect("every fetch succeeded");
        assert_eq!(
            report,
            "no league is configured, 1 team schedule(s), 1 team list(s) refreshed, 3 team record(s), 0 ranking list(s)"
        );
        assert!(cache::is_teams_fresh("nfl"));
        assert_eq!(cache::load_teams("nfl").map(|teams| teams.len()), Some(2));
        assert_eq!(cache::load_team_schedule("nfl", "8").map(|events| events.len()), Some(2));
        let urls: Vec<String> = mock::http_requests().iter().map(|request| request.url().to_string()).collect();
        assert_eq!(
            urls,
            [
                format!("{BASE}/football/nfl/teams?limit=1000"),
                format!("{BASE}/football/nfl/teams/8/schedule"),
                format!("{BASE}/football/nfl/teams/12"),
                format!("{BASE}/football/nfl/teams/8"),
                format!("{BASE}/football/nfl/teams/9"),
            ],
            "the team name resolves to the provider id before the schedule is fetched"
        );

        let again = refresh(&settings).expect("nothing left to fetch");
        assert_eq!(again, "no league is configured, 0 team schedule(s), 0 team list(s) refreshed");
        assert_eq!(mock::http_requests().len(), 5, "a fresh list, schedule and records cost no request");
    }

    #[test]
    fn an_unknown_team_and_an_unreachable_list_are_reported() {
        mock::reset();
        mock::set_now(NOW);
        let unknown =
            configured(&format!(r#"{{"teams":[{{"league":"nfl","team":"Chicago Bears"}}],"espn_base_url":"{BASE}"}}"#));
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams?limit=1000"), 200, TEAMS_NFL);
        let report = refresh(&unknown).expect("the team list was cached");
        assert_eq!(report, "no league is configured, 0 team schedule(s), 1 team list(s) refreshed, failed: nfl Chicago Bears: unknown team");
        assert!(mock::http_requests().iter().all(|request| !request.url().contains("/schedule")));

        mock::reset();
        mock::set_now(NOW);
        for _ in 0..3 {
            mock::http_fail(http::Method::Get, &format!("{BASE}/football/nfl/teams?limit=1000"), "timed out");
        }
        let err = refresh(&unknown).unwrap_err();
        assert!(err.contains("failed: nfl teams"), "{err}");
    }

    #[test]
    fn a_team_game_window_requests_a_playlist_update() {
        use std::sync::PoisonError;

        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"teams":[{{"league":"nfl","team":"Detroit Lions","mode":"managed"}}],"espn_base_url":"{BASE}"}}"#
        ));
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams?limit=1000"), 200, TEAMS_NFL);
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/8/schedule"), 200, TEAM_SCHEDULE_NFL);
        for team_id in ["9", "12", "8"] {
            mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/{team_id}"), 200, TEAM_STATS);
        }
        Settings::init(&format!(
            r#"{{"teams":[{{"league":"nfl","team":"Detroit Lions","mode":"managed"}}],"espn_base_url":"{BASE}"}}"#
        ))
        .expect("the test settings load");
        let ctx = TaskContext { task_id: TASK_ID.to_string(), scheduled_at: NOW, last_success_at: None };

        let first = run(&ctx).expect("the task succeeds");
        assert!(first.contains("1 team schedule(s)"), "{first}");
        assert_eq!(mock::playlist_update_requests(), vec![Vec::<String>::new()], "the team game rows moved");

        let again = run(&ctx).expect("the task succeeds");
        assert!(!again.contains("playlist update"), "unchanged windows stay quiet: {again}");
        assert_eq!(mock::playlist_update_requests().len(), 1);
        let _ = settings;
    }

    #[test]
    fn the_task_sweep_drops_an_expired_day_outside_the_window() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(r#"{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC"}"#);
        for day in [20261128, 20261129, 20261130] {
            cache::store("nfl", day, &[], cache::TTL_ALL_FINAL_SECS).expect("the window day is cached");
        }
        cache::store("nba", 20261120, &[], cache::TTL_PAST_OPEN_SECS).expect("the old day is cached");
        mock::advance(i64::from(cache::TTL_PAST_OPEN_SECS));

        assert_eq!(sweep(&settings).expect("the sweep runs"), 1);
        assert_eq!(cache::load("nba", 20261120), None, "the expired day of an unconfigured league is gone");
        assert!(cache::is_fresh("nfl", 20261129), "the configured window is kept");
    }

    #[test]
    fn the_sweep_drops_the_legacy_chunk_generation_counter() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(r#"{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC"}"#);
        tuliprox_plugin_sdk::kv::set_json("chunk:generation", &7u64).expect("the legacy counter stores");
        assert_eq!(sweep(&settings).expect("the sweep runs"), 0);
        assert!(!mock::kv_snapshot().contains_key("chunk:generation"), "the counter of the old scheme is gone");
    }

    #[test]
    fn a_run_fetches_the_leagues_of_a_source_override_too() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}","sources":[{{"input":"Provider A","leagues":["nba"]}}]}}"#
        ));
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &url(day), 200, "{}");
            mock::http_respond(http::Method::Get, &nba_url(day), 200, "{}");
        }

        let report = refresh(&settings).expect("every fetch succeeded");
        assert_eq!(report, "refreshed 10 day(s) of 2 league(s), 0 events");
        let urls: Vec<String> = mock::http_requests().iter().map(|request| request.url().to_string()).collect();
        assert!(urls.contains(&nba_url(20261129)), "the source override league is fetched: {urls:?}");
        assert!(cache::is_fresh("nba", 20261129));
    }

    #[test]
    fn the_task_sweep_keeps_the_days_of_a_source_override_league_in_the_window() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(
            r#"{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC","sources":[{"input":"Provider A","leagues":["nba"]}]}"#,
        );
        for day in [20261128, 20261129, 20261130] {
            cache::store("nfl", day, &[], cache::TTL_ALL_FINAL_SECS).expect("the window day is cached");
        }
        cache::store("nba", 20261129, &[], cache::TTL_PAST_OPEN_SECS).expect("the override day is cached");
        mock::advance(i64::from(cache::TTL_PAST_OPEN_SECS));

        assert_eq!(sweep(&settings).expect("the sweep runs"), 0);
        assert_eq!(cache::load("nba", 20261129), Some(Vec::new()), "a source override league is in the window");
    }

    #[test]
    fn a_college_run_fetches_its_poll_once_and_merges_the_rank() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"leagues":["college-football"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}"}}"#
        ));
        for day in FETCHED_DAYS {
            cache::store("college-football", day, &[], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        }
        let mut game = crate::model::Event {
            id: "c1".to_string(),
            league: "college-football".to_string(),
            sport: "football".to_string(),
            start_unix: NOW + 3600,
            home: Team { id: "194".to_string(), provider: "espn".to_string(), ..Team::default() },
            away: Team { id: "61".to_string(), provider: "espn".to_string(), ..Team::default() },
            ..crate::model::Event::default()
        };
        game.home.league = "college-football".to_string();
        game.away.league = "college-football".to_string();
        cache::store("college-football", 20261129, &[game], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/college-football/rankings"),
            200,
            include_str!("../tests/fixtures/espn_rankings_ncaaf.json"),
        );
        for team_id in ["194", "61"] {
            mock::http_respond(
                http::Method::Get,
                &format!("{BASE}/football/college-football/teams/{team_id}"),
                200,
                TEAM_STATS,
            );
        }

        let report = refresh(&settings).expect("the refresh succeeds");
        assert!(report.contains("2 team record(s), 1 ranking list(s)"), "{report}");
        assert!(cache::is_rankings_fresh("college-football"));
        assert_eq!(cache::load_team_stats("college-football", "194").and_then(|stats| stats.rank), Some(1));
        assert_eq!(cache::load_team_stats("college-football", "61").and_then(|stats| stats.rank), Some(3));
        let polls = mock::http_requests().iter().filter(|request| request.url().contains("/rankings")).count();
        assert_eq!(polls, 1, "one poll per league");
    }

    #[test]
    fn a_team_without_a_record_is_asked_once_per_window() {
        mock::reset();
        mock::set_now(NOW);
        let settings = nfl_settings();
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &url(day), 200, SCOREBOARD_NFL);
        }
        for team_id in ["12", "8"] {
            mock::http_respond(
                http::Method::Get,
                &format!("{BASE}/football/nfl/teams/{team_id}"),
                200,
                r#"{"team": {}}"#,
            );
        }

        let first = refresh(&settings).expect("the refresh succeeds");
        assert!(first.contains("2 team(s) without a record"), "{first}");
        assert_eq!(mock::http_requests().len(), 7);

        let again = refresh(&settings).expect("the refresh succeeds");
        assert!(!again.contains("without a record"), "the missing records are inside their window: {again}");
        assert_eq!(mock::http_requests().len(), 7, "no team payload is asked twice inside the window");
    }

    #[test]
    fn the_per_run_team_cap_bounds_the_record_fetches() {
        mock::reset();
        mock::set_now(NOW);
        for day in [20261128, 20261129, 20261130] {
            cache::store("nfl", day, &[], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        }
        let mut games = Vec::new();
        for (id, home) in [("1", true), ("2", false), ("3", true)] {
            let mut game = crate::model::Event {
                id: format!("g{id}"),
                league: "nfl".to_string(),
                sport: "football".to_string(),
                start_unix: NOW + 3600,
                ..crate::model::Event::default()
            };
            game.home.id = if home { id.to_string() } else { "99".to_string() };
            game.away.id = if home { "98".to_string() } else { id.to_string() };
            games.push(game);
        }
        cache::store("nfl", 20261129, &games, cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        for team_id in ["1", "2", "3", "98", "99"] {
            mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/{team_id}"), 200, TEAM_STATS);
        }
        let today = time::date_of_key(20261129).expect("the day resolves");
        let provider = espn::Provider::new(BASE);
        let records = refresh_stats(
            &provider,
            &["nfl".to_string()],
            &[],
            today,
            1,
            NOW,
            &StatsConfig { max_teams_per_run: 2, budget_secs: 60 },
        );
        assert_eq!(records.teams, 2, "the cap stops the run after two teams");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [format!("{BASE}/football/nfl/teams/1"), format!("{BASE}/football/nfl/teams/2")]
        );
    }

    #[test]
    fn every_step_budget_starts_at_the_run_start_and_stops_at_the_run_deadline() {
        assert_eq!(run_deadline(NOW), NOW + FETCH_BUDGET_SECS - RUN_RESERVE_SECS);
        assert_eq!(step_deadline(NOW, 120), NOW + 120);
        assert_eq!(step_deadline(NOW, 600), run_deadline(NOW), "no step outlives the run budget");
        assert_eq!(step_deadline(NOW, -5), NOW, "a negative step budget starts nothing");
        assert!(run_deadline(NOW) < NOW + FETCH_BUDGET_SECS, "the reserve stays free");
        assert_eq!(RUN_RESERVE_SECS, 30);
    }

    #[test]
    fn the_fetch_window_is_the_pipeline_window() {
        // One definition of the window: the days the task fetches are the days the
        // pipeline reads, border days included.
        let settings = configured(r#"{"leagues":["nfl"],"days_ahead":3,"timezone":"UTC"}"#);
        let days = crate::pipeline::window_days(&settings, &chrono_tz::Tz::UTC, NOW);
        let offsets: Vec<i64> = fetch_offsets(3).collect();
        assert_eq!(offsets, [-2, -1, 0, 1, 2, 3, 4]);
        assert_eq!(days.len(), offsets.len());
        let today = time::date_of_key(20261129).expect("the day resolves");
        assert_eq!(Some(days[0]), cache::day_key_offset(today, -2), "the window starts two days before today");
        assert_eq!(Some(days[6]), cache::day_key_offset(today, 4), "and ends one day past the lookahead");
    }

    #[test]
    fn a_run_that_already_spent_its_budget_starts_no_day_fetch() {
        mock::reset();
        mock::set_now(NOW);
        let settings = nfl_settings();
        // An earlier step of the same run spent the whole fetch budget.
        let report = refresh_run(&settings, NOW - FETCH_BUDGET_SECS - 1).expect("the run reports");
        assert_eq!(report, "refreshed 0 day(s) of 1 league(s), 0 events, stopped at the run budget");
        assert!(mock::http_requests().is_empty(), "an exhausted run budget starts no request");
    }

    #[test]
    fn a_slow_earlier_step_starves_the_statistics_step_of_its_own_budget() {
        mock::reset();
        mock::set_now(NOW);
        let mut event = crate::model::Event {
            id: "evt-1".to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            start_unix: NOW + 3600,
            ..crate::model::Event::default()
        };
        event.home.id = "12".to_string();
        event.away.id = "8".to_string();
        cache::store("nfl", 20261129, &[event], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        let today = time::date_of_key(20261129).expect("the day resolves");
        let provider = espn::Provider::new(BASE);

        // The statistics step still has its own 120 s, but the run has spent its
        // whole budget already.
        let records = refresh_stats(
            &provider,
            &["nfl".to_string()],
            &[],
            today,
            1,
            NOW - FETCH_BUDGET_SECS - 1,
            &StatsConfig { max_teams_per_run: 40, budget_secs: 120 },
        );
        assert_eq!(records.teams, 0);
        assert!(mock::http_requests().is_empty(), "the statistics step does not restart the run's timer");
    }

    #[test]
    fn the_task_is_dispatched_by_its_manifest_id() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        Settings::init(r#"{"leagues":[]}"#).expect("the test settings load");
        let ctx = TaskContext { task_id: TASK_ID.to_string(), scheduled_at: NOW, last_success_at: None };
        assert_eq!(run(&ctx), Ok("no league is configured, nothing to refresh".to_string()));
        let unknown = TaskContext { task_id: "nope".to_string(), ..ctx };
        let err = run(&unknown).unwrap_err();
        assert!(err.contains("unknown task") && err.contains(TASK_ID), "{err}");
    }
}
