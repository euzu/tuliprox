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
    model::{Event, Team},
    pipeline::update,
    providers::{
        bellmedia, espn, hockeytech, jolpica, mlbstats, nascar, openligadb, squiggle, thesportsdb, ProviderKind,
    },
    state::registry,
    stats::{self, StatsConfig, TeamRef},
    team::{self, TeamCatalog},
    time, Settings,
};
use std::collections::{BTreeMap, BTreeSet};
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

/// The deadline of one step: its own budget counted from the step's own start,
/// never past the run's deadline. A step that starts late still gets its own
/// seconds while the run has them left, and no step outlives the run's budget.
fn step_deadline(step_start: i64, own_budget_secs: i64, run_start: i64) -> i64 {
    step_start.saturating_add(own_budget_secs.max(0)).min(run_deadline(run_start))
}

/// `tasks.run`: dispatch by task id.
pub fn run(ctx: &TaskContext) -> Result<String, String> {
    tasks::Router::new().task(TASK_ID, refresh_task).dispatch(ctx)
}

fn refresh_task(_ctx: &TaskContext) -> Result<String, String> {
    let settings = Settings::current()?;
    let started = clock::now_unix();
    // A run whose every fetch failed still sweeps, caches logos and asks for the
    // playlist update: the failure describes the fetches, not the rest of the
    // task, and it is reported after them.
    let (mut report, fetch_failed) = match refresh_run(&settings, started) {
        Ok(report) => (report, false),
        Err(report) => (report, true),
    };
    match sweep(&settings) {
        Ok(0) => {}
        Ok(removed) => info!("dropped {removed} stale key(s)"),
        Err(err) => warn!("the stale-key sweep could not run: {err}"),
    }
    let logos_deadline = step_deadline(clock::now_unix(), logos::FETCH_BUDGET_SECS, started);
    match logos::refresh(&settings, logos_deadline) {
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
    if fetch_failed {
        return Err(report);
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

/// Whether a league's events are cards: a whole card's bouts span more than one
/// scoreboard bucket.
fn is_event_card(code: &str) -> bool {
    leagues::get(code).is_some_and(|league| league.event_type == crate::model::EventType::EventCard)
}

/// The scoreboard range around `day`: one bucket on either side, which is where
/// the halves of a card that runs past midnight sit.
fn card_range(day: i64) -> Option<(i64, i64)> {
    let date = time::date_of_key(day)?;
    let from = time::shift(date, -1).map(time::key_of)?;
    let to = time::shift(date, 1).map(time::key_of)?;
    Some((from, to))
}

/// One day of an event-card league. ESPN's card runs past midnight, so the early
/// prelims and the main card land in neighbouring buckets; the day is read as the
/// `day-1 ..= day+1` range the scoreboard accepts, and the answer is stored under
/// `day`. An event listed on both sides of midnight keeps one entry per id.
fn fetch_event_card(
    client: &espn::Client,
    route: &leagues::Route,
    code: &str,
    day: i64,
    tz: &chrono_tz::Tz,
) -> Result<Vec<Event>, espn::Error> {
    let (from, to) = card_range(day).unwrap_or((day, day));
    let payload = client.scoreboard_range(&route.sport, &route.league, from, to)?;
    Ok(espn::parse_scoreboard(&payload, code, &route.sport, day, tz))
}

/// One memoized range fetch of a run, keyed by league and season.
type SeasonMemo = BTreeMap<(String, i32), Option<Vec<Event>>>;

/// One fetched range, split into the two step ends and an ordinary failure.
/// Only the explicit ends stop a step; an ordinary failure stays a failure
/// even when it answers after the deadline.
enum RangeFetchError<E> {
    /// The provider asked for a pause until the named second.
    Backoff(i64),
    /// The fetch itself stopped at the run budget before its next request.
    Deadline,
    /// Any other failure of the fetch.
    Other(E),
}

/// Builds the range error for a provider error with no budget stop of its own.
fn range_error<E>(err: E, backoff_until: Option<i64>) -> RangeFetchError<E> {
    match backoff_until {
        Some(until) => RangeFetchError::Backoff(until),
        None => RangeFetchError::Other(err),
    }
}

/// Builds the range error of a Bell Media failure, keeping its explicit
/// budget stop distinct from its ordinary failures.
fn bellmedia_range_error(err: bellmedia::Error) -> RangeFetchError<bellmedia::Error> {
    if matches!(err, bellmedia::Error::Deadline) {
        return RangeFetchError::Deadline;
    }
    let until = err.backoff_until();
    range_error(err, until)
}

type RangeFetch<E> = Result<Vec<Event>, RangeFetchError<E>>;

/// One fetched team list, with the error split the same way.
type TeamListFetch<E> = Result<Vec<Team>, (Option<i64>, E)>;

/// What one team refresh did.
#[derive(Default)]
struct TeamRefresh {
    schedules: u32,
    lists: u32,
    stopped: bool,
    /// The end of the wait ESPN answered, when the step met one.
    espn_backoff: Option<i64>,
    /// The end of the wait OpenLigaDB answered, when the step met one.
    openligadb_backoff: Option<i64>,
    /// The end of the wait TheSportsDB answered, when the step met one.
    thesportsdb_backoff: Option<i64>,
    /// The end of the wait MLB Stats answered, when the step met one.
    mlbstats_backoff: Option<i64>,
    /// The end of the wait HockeyTech answered, when the step met one.
    hockeytech_backoff: Option<i64>,
    /// The end of the wait Squiggle answered, when the step met one.
    squiggle_backoff: Option<i64>,
    /// The end of the wait Bell Media answered, when the step met one.
    bellmedia_backoff: Option<i64>,
}

/// Fetches and caches every missing league day and every configured team's
/// schedule. `Ok` carries what the run did; it is an error only when the run had
/// work, every fetch failed and no wait cut the run short.
///
/// A wait keeps the cache as it was and leaves the skipped days to a later run,
/// so a run that met one reports `Ok` with the wait named in the report.
///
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
    let client = espn::Client::new(settings.base_url());
    let openligadb = openligadb::Provider::new(settings.openligadb_base_url());
    let jolpica = jolpica::Provider::new(settings.jolpica_base_url());
    let thesportsdb = thesportsdb::Provider::new(settings.thesportsdb_base_url(), settings.thesportsdb_api_key());
    let mlbstats = mlbstats::Provider::new(settings.mlbstats_base_url());
    let hockeytech = hockeytech::Provider::new(settings.hockeytech_base_url());
    let nascar = nascar::Provider::new(settings.nascar_base_url());
    let squiggle = squiggle::Provider::new(settings.squiggle_base_url());
    let bellmedia = bellmedia::Provider::new(settings.bellmedia_base_url());
    let days_ahead = i64::from(settings.days_ahead());
    let deadline = run_deadline(started);

    let mut refreshed = 0u32;
    let mut skipped = 0u32;
    let mut stored_events = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut stopped_early = false;
    let mut espn_backoff_until: Option<i64> = None;
    let mut openligadb_backoff_until: Option<i64> = None;
    let mut jolpica_backoff_until: Option<i64> = None;
    let mut thesportsdb_backoff_until: Option<i64> = None;
    let mut mlbstats_backoff_until: Option<i64> = None;
    let mut hockeytech_backoff_until: Option<i64> = None;
    let mut nascar_backoff_until: Option<i64> = None;
    let mut squiggle_backoff_until: Option<i64> = None;
    let mut bellmedia_backoff_until: Option<i64> = None;
    let mut in_run_seasons: BTreeMap<(String, i32), Option<Vec<Event>>> = BTreeMap::new();
    let window = RefreshWindow {
        today,
        days_ahead,
        team_schedule_days_ahead: i64::from(settings.team_schedule_days_ahead()),
        now,
        tz: &tz,
        deadline,
    };
    let mut tsdb_days = TheSportsDbDays::default();

    'leagues: for code in &codes {
        match ProviderKind::of(code) {
            Some(ProviderKind::Espn) => {}
            Some(
                ProviderKind::OpenLigaDb
                | ProviderKind::Jolpica
                | ProviderKind::TheSportsDb
                | ProviderKind::MlbStats
                | ProviderKind::HockeyTech
                | ProviderKind::Nascar
                | ProviderKind::Squiggle
                | ProviderKind::BellMedia,
            ) => {
                // Leagues of other providers are refreshed by their own path.
                debug!("skipping `{code}` in the ESPN refresh path");
                continue;
            }
            None => {
                if leagues::get(code).is_none() {
                    warn!("league `{code}` has no ESPN path in the built-in league table, skipping it");
                }
                failures.push(format!("{code}: unknown league"));
                continue;
            }
        }
        let Some(route) = leagues::route(code) else {
            warn!("league `{code}` has no ESPN path in the built-in league table, skipping it");
            failures.push(format!("{code}: unknown league"));
            continue;
        };
        let card = is_event_card(code);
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
            let fetched = if card {
                fetch_event_card(&client, &route, code, day, &tz)
            } else {
                provider.scoreboard(code, day, &tz, deadline)
            };
            match fetched {
                Ok(events) => store_day_cached(
                    code,
                    offset,
                    day,
                    &events,
                    cache::all_final(&events),
                    &mut refreshed,
                    &mut stored_events,
                    &mut failures,
                ),
                Err(espn::Error::Deadline) => {
                    stopped_early = true;
                    break 'leagues;
                }
                Err(err) => {
                    if let Some(until) = err.backoff_until() {
                        info!("espn asked to slow down; the run fetches nothing before {until}");
                        espn_backoff_until = Some(until);
                        break 'leagues;
                    }
                    warn!("could not fetch {code} {day}: {err}");
                    failures.push(format!("{code} {day}"));
                }
            }
        }
    }

    'openligadb: for code in &codes {
        if ProviderKind::of(code) != Some(ProviderKind::OpenLigaDb) {
            continue;
        }
        let (stale_days, needed_seasons) =
            collect_stale_season_days(code, today, days_ahead, openligadb::season_for_date, &mut skipped);
        if stale_days.is_empty() {
            continue;
        }
        let mut succeeded_seasons: Vec<i32> = Vec::new();
        let mut buckets: BTreeMap<i64, Vec<Event>> = BTreeMap::new();
        for season in needed_seasons {
            if clock::now_unix() >= deadline {
                stopped_early = true;
                break;
            }
            let events = match openligadb.season(code, season, clock::now_unix()) {
                Ok(events) => events,
                Err(err) => {
                    if let Some(until) = err.backoff_until() {
                        info!("openligadb asked to slow down; the run fetches nothing before {until}");
                        openligadb_backoff_until = Some(until);
                        break;
                    }
                    warn!("could not fetch {code} season {season}: {err}");
                    in_run_seasons.insert((code.clone(), season), None);
                    failures.push(format!("{code} {season}"));
                    continue;
                }
            };
            for event in &events {
                if let Some(local_date) = time::local_date(&tz, event.start_unix) {
                    buckets.entry(time::key_of(local_date)).or_default().push(event.clone());
                }
            }
            in_run_seasons.insert((code.clone(), season), Some(events));
            succeeded_seasons.push(season);
        }
        let unsettled_days = BTreeSet::new();
        store_stale_season_days(
            code,
            &stale_days,
            openligadb::season_for_date,
            &succeeded_seasons,
            &mut buckets,
            &unsettled_days,
            &mut refreshed,
            &mut stored_events,
            &mut failures,
        );
        if stopped_early || openligadb_backoff_until.is_some() {
            break 'openligadb;
        }
    }

    'jolpica: for code in &codes {
        if ProviderKind::of(code) != Some(ProviderKind::Jolpica) {
            continue;
        }
        let league_run = refresh_jolpica_league(
            &jolpica,
            code,
            today,
            days_ahead,
            &tz,
            deadline,
            &mut failures,
            |entry, now, deadline, roster| jolpica.enrich_race(entry, now, deadline, roster),
        );
        refreshed += league_run.refreshed;
        skipped += league_run.skipped;
        stored_events += league_run.stored_events;
        stopped_early |= league_run.stopped;
        jolpica_backoff_until = jolpica_backoff_until.or(league_run.backoff);
        if league_run.stopped || league_run.backoff.is_some() {
            break 'jolpica;
        }
    }

    'thesportsdb: for code in &codes {
        if ProviderKind::of(code) != Some(ProviderKind::TheSportsDb) {
            continue;
        }
        refresh_thesportsdb_league_days(&thesportsdb, code, window, &mut tsdb_days, &mut failures);
        if tsdb_days.stopped || tsdb_days.backoff.is_some() {
            break 'thesportsdb;
        }
    }
    stopped_early |= tsdb_days.stopped;
    thesportsdb_backoff_until = thesportsdb_backoff_until.or(tsdb_days.backoff);

    'mlbstats: for code in &codes {
        if ProviderKind::of(code) != Some(ProviderKind::MlbStats) {
            continue;
        }
        let stale_days = collect_stale_days(code, today, days_ahead, &mut skipped);
        for (offset, day, date) in stale_days {
            if clock::now_unix() >= deadline {
                stopped_early = true;
                break 'mlbstats;
            }
            match mlbstats.day(code, date) {
                Ok(events) => store_day_cached(
                    code,
                    offset,
                    day,
                    &events,
                    cache::all_final(&events),
                    &mut refreshed,
                    &mut stored_events,
                    &mut failures,
                ),
                Err(err) => {
                    if let Some(until) = err.backoff_until() {
                        info!("mlbstats asked to slow down; the run fetches nothing before {until}");
                        mlbstats_backoff_until = Some(until);
                        break 'mlbstats;
                    }
                    warn!("could not fetch {code} {day}: {err}");
                    failures.push(format!("{code} {day}"));
                }
            }
        }
    }

    'hockeytech: for code in &codes {
        if ProviderKind::of(code) != Some(ProviderKind::HockeyTech) {
            continue;
        }
        let step = refresh_range_window_league(
            "hockeytech",
            code,
            today,
            days_ahead,
            &tz,
            deadline,
            &|league| {
                hockeytech.season(league).map_err(|err| {
                    let until = err.backoff_until();
                    range_error(err, until)
                })
            },
            &|league| format!("{league} season"),
            Some(&mut in_run_seasons),
            &mut refreshed,
            &mut stored_events,
            &mut failures,
            &mut skipped,
        );
        match step {
            RangeStep::Next => {}
            RangeStep::Deadline => {
                stopped_early = true;
                break 'hockeytech;
            }
            RangeStep::Backoff(until) => {
                hockeytech_backoff_until = Some(until);
                break 'hockeytech;
            }
        }
    }

    // Bell Media groups by the North American day, which can be a day off the
    // local one, so the range is a day wider than the days that are stored.
    let bellmedia_from = time::shift(today, -3).unwrap_or(today);
    let bellmedia_to = time::shift(today, days_ahead.saturating_add(2)).unwrap_or(today);
    'bellmedia: for code in &codes {
        if ProviderKind::of(code) != Some(ProviderKind::BellMedia) {
            continue;
        }
        let step = refresh_range_window_league(
            "bellmedia",
            code,
            today,
            days_ahead,
            &tz,
            deadline,
            &|league| {
                bellmedia.events_between(league, bellmedia_from, bellmedia_to, deadline).map_err(bellmedia_range_error)
            },
            &|league| format!("{league} {bellmedia_from}..{bellmedia_to}"),
            None,
            &mut refreshed,
            &mut stored_events,
            &mut failures,
            &mut skipped,
        );
        match step {
            RangeStep::Next => {}
            RangeStep::Deadline => {
                stopped_early = true;
                break 'bellmedia;
            }
            RangeStep::Backoff(until) => {
                bellmedia_backoff_until = Some(until);
                break 'bellmedia;
            }
        }
    }

    'squiggle: for code in &codes {
        if ProviderKind::of(code) != Some(ProviderKind::Squiggle) {
            continue;
        }
        let (stale_days, needed_seasons) =
            collect_stale_season_days(code, today, days_ahead, squiggle::season_for_date, &mut skipped);
        if stale_days.is_empty() {
            continue;
        }
        let mut succeeded_seasons: Vec<i32> = Vec::new();
        let mut buckets: BTreeMap<i64, Vec<Event>> = BTreeMap::new();
        for season in needed_seasons {
            if clock::now_unix() >= deadline {
                stopped_early = true;
                break;
            }
            let events = match squiggle.season(code, season) {
                Ok(events) => events,
                Err(err) => {
                    if let Some(until) = err.backoff_until() {
                        info!("squiggle asked to slow down; the run fetches nothing before {until}");
                        squiggle_backoff_until = Some(until);
                        break;
                    }
                    warn!("could not fetch {code} season {season}: {err}");
                    in_run_seasons.insert((code.clone(), season), None);
                    failures.push(format!("{code} {season}"));
                    continue;
                }
            };
            for event in &events {
                if let Some(local_date) = time::local_date(&tz, event.start_unix) {
                    buckets.entry(time::key_of(local_date)).or_default().push(event.clone());
                }
            }
            in_run_seasons.insert((code.clone(), season), Some(events));
            succeeded_seasons.push(season);
        }
        let unsettled_days = BTreeSet::new();
        store_stale_season_days(
            code,
            &stale_days,
            squiggle::season_for_date,
            &succeeded_seasons,
            &mut buckets,
            &unsettled_days,
            &mut refreshed,
            &mut stored_events,
            &mut failures,
        );
        if stopped_early || squiggle_backoff_until.is_some() {
            break 'squiggle;
        }
    }

    'nascar: for code in &codes {
        if ProviderKind::of(code) != Some(ProviderKind::Nascar) {
            continue;
        }
        let (stale_days, needed_seasons) =
            collect_stale_season_days(code, today, days_ahead, nascar::season_for_date, &mut skipped);
        if stale_days.is_empty() {
            continue;
        }
        let mut succeeded_seasons: Vec<i32> = Vec::new();
        let mut buckets: BTreeMap<i64, Vec<Event>> = BTreeMap::new();
        for season in needed_seasons {
            if clock::now_unix() >= deadline {
                stopped_early = true;
                break;
            }
            let events = match nascar.season(code, season, clock::now_unix()) {
                Ok(events) => events,
                Err(err) => {
                    if let Some(until) = err.backoff_until() {
                        info!("nascar asked to slow down; the run fetches nothing before {until}");
                        nascar_backoff_until = Some(until);
                        break;
                    }
                    warn!("could not fetch {code} season {season}: {err}");
                    failures.push(format!("{code} {season}"));
                    continue;
                }
            };
            for event in &events {
                for day in race_covered_days(event, &tz) {
                    buckets.entry(day).or_default().push(event.clone());
                }
            }
            succeeded_seasons.push(season);
        }
        let unsettled_days = BTreeSet::new();
        store_stale_season_days(
            code,
            &stale_days,
            nascar::season_for_date,
            &succeeded_seasons,
            &mut buckets,
            &unsettled_days,
            &mut refreshed,
            &mut stored_events,
            &mut failures,
        );
        if stopped_early || nascar_backoff_until.is_some() {
            break 'nascar;
        }
    }

    // A wait stops only the provider that asked for it: ESPN, OpenLigaDB,
    // Jolpica-F1, TheSportsDB, MLB Stats, HockeyTech, Squiggle and Bell Media
    // keep independent gates, and steps that need no provider still run.
    let mut teams = TeamRefresh::default();
    if !team_configs.is_empty() {
        if espn_backoff_until.is_none() {
            refresh_espn_teams(&provider, &tz, &team_configs, deadline, &mut failures, &mut teams);
        }
        if !teams.stopped && openligadb_backoff_until.is_none() {
            refresh_openligadb_teams(
                &openligadb,
                today,
                &team_configs,
                deadline,
                &mut in_run_seasons,
                &mut failures,
                &mut teams,
            );
        }
        if !teams.stopped && thesportsdb_backoff_until.is_none() {
            refresh_thesportsdb_teams(&thesportsdb, window, &team_configs, &mut tsdb_days, &mut failures, &mut teams);
        }
        if !teams.stopped && mlbstats_backoff_until.is_none() {
            refresh_mlbstats_teams(&mlbstats, window, &team_configs, deadline, &mut failures, &mut teams);
        }
        if !teams.stopped && hockeytech_backoff_until.is_none() {
            refresh_hockeytech_teams(
                &hockeytech,
                &team_configs,
                deadline,
                &mut in_run_seasons,
                &mut failures,
                &mut teams,
            );
        }
        if !teams.stopped && squiggle_backoff_until.is_none() {
            refresh_squiggle_teams(
                &squiggle,
                today,
                &team_configs,
                deadline,
                &mut in_run_seasons,
                &mut failures,
                &mut teams,
            );
        }
        if !teams.stopped && bellmedia_backoff_until.is_none() {
            refresh_bellmedia_teams(&bellmedia, window, &team_configs, deadline, &mut failures, &mut teams);
        }
    }
    refreshed += tsdb_days.refreshed;
    skipped += tsdb_days.skipped;
    stored_events += tsdb_days.stored_events;
    stopped_early |= teams.stopped || tsdb_days.stopped;
    espn_backoff_until = espn_backoff_until.or(teams.espn_backoff);
    openligadb_backoff_until = openligadb_backoff_until.or(teams.openligadb_backoff);
    thesportsdb_backoff_until = thesportsdb_backoff_until.or(teams.thesportsdb_backoff).or(tsdb_days.backoff);
    mlbstats_backoff_until = mlbstats_backoff_until.or(teams.mlbstats_backoff);
    hockeytech_backoff_until = hockeytech_backoff_until.or(teams.hockeytech_backoff);
    squiggle_backoff_until = squiggle_backoff_until.or(teams.squiggle_backoff);
    bellmedia_backoff_until = bellmedia_backoff_until.or(teams.bellmedia_backoff);

    let records = if espn_backoff_until.is_none() {
        refresh_stats(&provider, &codes, &team_configs, today, days_ahead, started, &StatsConfig::default())
    } else {
        StatsRefresh { teams: 0, missing: 0, rankings: 0, backoff: None }
    };
    espn_backoff_until = espn_backoff_until.or(records.backoff);

    // The standings tables the player answer reads. They run after the
    // schedules and the records, inside the same run deadline, and a failed
    // request keeps the cached table it could not replace.
    let standings = if espn_backoff_until.is_none() {
        refresh_standings(&provider, settings, deadline)
    } else {
        StandingsRefresh::default()
    };
    espn_backoff_until = espn_backoff_until.or(standings.backoff);
    stopped_early |= standings.stopped;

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
    if standings.fetched > 0 {
        report.push_str(&format!(", {} standings table(s)", standings.fetched));
    }
    if standings.missing > 0 {
        report.push_str(&format!(", {} league(s) without a standings table", standings.missing));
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
    for (label, until) in [
        ("espn", espn_backoff_until),
        ("openligadb", openligadb_backoff_until),
        ("jolpica", jolpica_backoff_until),
        ("thesportsdb", thesportsdb_backoff_until),
        ("mlbstats", mlbstats_backoff_until),
        // An optional request can ask for a wait although the games arrived, and the wait of an earlier run can
        // still last. Both only go into the report, they do not excuse the failures of this run.
        ("hockeytech", hockeytech_backoff_until.or_else(|| hockeytech.backoff_until())),
        ("nascar", nascar_backoff_until),
        ("squiggle", squiggle_backoff_until.or_else(|| squiggle.backoff_until())),
        ("bellmedia", bellmedia_backoff_until),
    ] {
        if let Some(until) = until {
            let at = time::iso8601(until).unwrap_or_else(|| until.to_string());
            report.push_str(&format!(", {label} backoff until {at}"));
        }
    }

    // A wait is no failure: it keeps the cache as it was, and the days it skipped
    // are fetched by a later run. Only the days that answered count here.
    let any_backoff = espn_backoff_until.is_some()
        || openligadb_backoff_until.is_some()
        || jolpica_backoff_until.is_some()
        || thesportsdb_backoff_until.is_some()
        || mlbstats_backoff_until.is_some()
        || hockeytech_backoff_until.is_some()
        || nascar_backoff_until.is_some()
        || squiggle_backoff_until.is_some()
        || bellmedia_backoff_until.is_some();
    if !any_backoff && refreshed == 0 && teams.schedules == 0 && teams.lists == 0 && !failures.is_empty() {
        return Err(report);
    }
    Ok(report)
}

/// Ends a step at the wait a provider answered, recording its end. Returns
/// whether the error was the wait, so the caller can leave the step.
fn stop_at_backoff(provider: &str, backoff_until: Option<i64>, step: &str, until: &mut Option<i64>) -> bool {
    match backoff_until {
        Some(end) => {
            info!("{provider} asked to slow down; {step} stops before {end}");
            *until = Some(end);
            true
        }
        None => false,
    }
}

/// What one team-statistics refresh did.
struct StatsRefresh {
    teams: u32,
    /// Teams the provider had no record for, cached as missing.
    missing: u32,
    rankings: u32,
    /// The end of the wait ESPN answered, when the step met one.
    backoff: Option<i64>,
}

/// What one standings refresh did.
#[derive(Default)]
struct StandingsRefresh {
    /// Tables with rows stored this run.
    fetched: u32,
    /// Leagues asked that answer with no table, stored empty this run.
    missing: u32,
    /// The end of the wait ESPN answered, when the step met one.
    backoff: Option<i64>,
    /// The step stopped before a league because the run deadline was reached.
    stopped: bool,
}

/// Fetches the standings table of every league the player answer reads whose
/// provider is ESPN and that has team endpoints, unless its cached table is
/// still inside its TTL: at most one request per league per TTL, and an empty
/// answer is stored too, so a league without a table is not asked again
/// before the TTL ends. A failed request keeps the cached table and counts
/// as the attempt for the TTL, so the league is due again after the hour.
fn refresh_standings(provider: &espn::Provider, settings: &Settings, deadline: i64) -> StandingsRefresh {
    let mut out = StandingsRefresh::default();
    for code in crate::rpc::player_league_codes(settings) {
        if !crate::rpc::league_has_team_data(&code)
            || cache::is_standings_fresh(&code)
            || cache::is_standings_attempt_fresh(&code)
        {
            continue;
        }
        if clock::now_unix() >= deadline {
            out.stopped = true;
            break;
        }
        // Under a running wait nothing is sent, so the league is not asked and
        // the wait counts as no attempt of this league.
        if stop_at_backoff(
            "espn",
            crate::providers::backoff::Gate::ESPN.active(clock::now_unix()),
            "the standings step",
            &mut out.backoff,
        ) {
            break;
        }
        match provider.standings(&code) {
            Ok(table) => {
                let found = table.has_rows();
                match cache::store_standings(&code, &table, cache::TTL_STANDINGS_SECS) {
                    Ok(()) if found => out.fetched += 1,
                    Ok(()) => out.missing += 1,
                    Err(err) => warn!("could not cache the standings of `{code}`: {err}"),
                }
            }
            Err(err) => {
                if let Err(store_err) = cache::store_standings_attempt(&code, clock::now_unix()) {
                    warn!("could not remember the failed standings attempt of `{code}`: {store_err}");
                }
                if stop_at_backoff("espn", err.backoff_until(), "the standings step", &mut out.backoff) {
                    break;
                }
                warn!("could not fetch the standings of `{code}`: {err}");
            }
        }
    }
    out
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
    let deadline = step_deadline(now, config.budget_secs, run_start);
    let mut out = StatsRefresh { teams: 0, missing: 0, rankings: 0, backoff: None };
    let configured = configured_team_ids(team_configs);
    let from_day = cache::day_key_offset(today, -2).unwrap_or(i64::MIN);
    let to_day = cache::day_key_offset(today, days_ahead.saturating_add(1)).unwrap_or(i64::MAX);
    // The same team set the sweep keeps relevant; a non-ESPN or unknown league has
    // no ESPN path, and a card, racing or tennis league has no per-team endpoint,
    // so neither has anything to fetch.
    let candidates: Vec<TeamRef> = cache::stats_teams(leagues, from_day, to_day, &configured)
        .into_iter()
        .filter(|reference| has_espn_team_endpoints(&reference.league))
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
            Err(err) => {
                if stop_at_backoff("espn", err.backoff_until(), "the statistics step", &mut out.backoff) {
                    return out;
                }
                warn!("could not fetch the rankings of `{league}`: {err}");
            }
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
                if stop_at_backoff("espn", err.backoff_until(), "the statistics step", &mut out.backoff) {
                    return out;
                }
                warn!("could not fetch the record of `{}` team `{}`: {err}", reference.league, reference.team_id);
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

enum TeamListStep {
    Ready,
    Stopped,
    Backoff(i64),
}

fn ensure_team_list<E: std::fmt::Display>(
    league: &str,
    lists: &mut BTreeMap<String, Vec<Team>>,
    deadline: i64,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
    fetch: impl FnOnce() -> Result<Vec<Team>, (Option<i64>, E)>,
) -> TeamListStep {
    if lists.contains_key(league) {
        return TeamListStep::Ready;
    }
    if cache::is_teams_fresh(league) {
        if let Some(cached) = cache::load_teams(league) {
            lists.insert(league.to_string(), cached);
            return TeamListStep::Ready;
        }
    }
    if clock::now_unix() >= deadline {
        out.stopped = true;
        return TeamListStep::Stopped;
    }
    match fetch() {
        Ok(teams) => {
            match cache::store_teams(league, &teams, cache::TTL_TEAM_INFO_SECS) {
                Ok(()) => out.lists += 1,
                Err(err) => {
                    warn!("could not cache the team list of `{league}`: {err}");
                    failures.push(format!("{league} teams"));
                }
            }
            lists.insert(league.to_string(), teams);
        }
        Err((Some(until), _)) => return TeamListStep::Backoff(until),
        Err((None, err)) => {
            warn!("could not fetch the team list of `{league}`: {err}");
            failures.push(format!("{league} teams"));
            // A stale list still resolves the configured team names; an empty
            // placeholder remembers the failure so the run fetches it once.
            lists.insert(league.to_string(), cache::load_teams(league).unwrap_or_default());
        }
    }
    TeamListStep::Ready
}

fn resolve_configured_team_id(
    config: &crate::team::TeamSettings,
    list: &[Team],
    failures: &mut Vec<String>,
) -> Option<String> {
    let league = config.league.as_str();
    match crate::team::config::resolve_team(&config.team, list) {
        Some(team) => Some(team.id.clone()),
        None if is_provider_id(&config.team) => Some(config.team.clone()),
        None => {
            warn!("team `{}` of `{league}` is not in the cached team list", config.team);
            failures.push(format!("{league} {}: unknown team", config.team));
            None
        }
    }
}

fn store_team_schedule_cached(
    league: &str,
    provider_id: &str,
    events: &[Event],
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    store_team_schedule_with_ttl(league, provider_id, events, cache::TTL_SCHEDULE_SECS, failures, out);
}

fn store_team_schedule_with_ttl(
    league: &str,
    provider_id: &str,
    events: &[Event],
    ttl: u32,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    match cache::store_team_schedule(league, provider_id, events, ttl) {
        Ok(()) => out.schedules += 1,
        Err(err) => {
            warn!("could not cache the schedule of `{league}` team `{provider_id}`: {err}");
            failures.push(format!("{league} {provider_id}"));
        }
    }
}

fn refresh_espn_teams(
    provider: &espn::Provider,
    tz: &chrono_tz::Tz,
    configs: &[crate::team::TeamSettings],
    deadline: i64,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    let mut lists: BTreeMap<String, Vec<Team>> = BTreeMap::new();
    for config in configs {
        let league = config.league.as_str();
        match team_endpoints(league) {
            TeamEndpoints::Present => {}
            TeamEndpoints::Absent => {
                debug!("`{league}` has no per-team endpoints, its team config is skipped");
                continue;
            }
            TeamEndpoints::OtherProvider => {
                debug!("skipping `{league}` in the ESPN team refresh");
                continue;
            }
            TeamEndpoints::Unknown => {
                if leagues::get(league).is_none() {
                    warn!("league `{league}` has no ESPN path in the built-in league table, skipping it");
                }
                failures.push(format!("{league} teams"));
                continue;
            }
        }
        match ensure_team_list(league, &mut lists, deadline, failures, out, || {
            provider.teams(league).map_err(|err| (err.backoff_until(), err))
        }) {
            TeamListStep::Ready => {}
            TeamListStep::Stopped => return,
            TeamListStep::Backoff(until) => {
                stop_at_backoff("espn", Some(until), "the team refresh", &mut out.espn_backoff);
                return;
            }
        }
    }

    for config in configs {
        let league = config.league.as_str();
        if !has_espn_team_endpoints(league) {
            continue;
        }
        let list = lists.get(league).map_or(&[][..], Vec::as_slice);
        let Some(provider_id) = resolve_configured_team_id(config, list, failures) else {
            continue;
        };
        if cache::is_team_schedule_fresh(league, &provider_id) {
            continue;
        }
        if clock::now_unix() >= deadline {
            out.stopped = true;
            return;
        }
        match provider.team_schedule(league, &provider_id, tz) {
            Ok(events) => store_team_schedule_cached(league, &provider_id, &events, failures, out),
            Err(err) => {
                if stop_at_backoff("espn", err.backoff_until(), "the team refresh", &mut out.espn_backoff) {
                    return;
                }
                warn!("could not fetch the schedule of `{league}` team `{provider_id}`: {err}");
                failures.push(format!("{league} {provider_id}"));
            }
        }
    }
}

/// The team refresh of a provider whose team schedules derive from one
/// memoized range fetch per league: the team list resolves the configured
/// team, then the fetch (a season, or a date range keyed with season 0)
/// filters down to its games. `subject` names the fetch in the warning.
/// Returns the end of a wait that stopped the step, when one did.
#[allow(clippy::too_many_arguments)]
fn refresh_season_teams<E: std::fmt::Display>(
    kind: ProviderKind,
    label: &str,
    configs: &[crate::team::TeamSettings],
    deadline: i64,
    in_run_seasons: &mut SeasonMemo,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
    season_of: &dyn Fn(&str) -> i32,
    teams: &dyn Fn(&str) -> TeamListFetch<E>,
    fetch: &dyn Fn(&str, i32) -> RangeFetch<E>,
    subject: &dyn Fn(&str, i32) -> String,
) -> Option<i64> {
    let mut backoff: Option<i64> = None;
    let mut lists: BTreeMap<String, Vec<Team>> = BTreeMap::new();
    for config in configs {
        let league = config.league.as_str();
        if ProviderKind::of(league) != Some(kind) {
            continue;
        }
        match ensure_team_list(league, &mut lists, deadline, failures, out, || teams(league)) {
            TeamListStep::Ready => {}
            TeamListStep::Stopped => return backoff,
            TeamListStep::Backoff(until) => {
                stop_at_backoff(label, Some(until), "the team refresh", &mut backoff);
                return backoff;
            }
        }
    }

    for config in configs {
        let league = config.league.as_str();
        if ProviderKind::of(league) != Some(kind) {
            continue;
        }
        let list = lists.get(league).map_or(&[][..], Vec::as_slice);
        let Some(provider_id) = resolve_configured_team_id(config, list, failures) else {
            continue;
        };
        if cache::is_team_schedule_fresh(league, &provider_id) {
            continue;
        }
        let season = season_of(league);
        let key = (league.to_string(), season);
        if !in_run_seasons.contains_key(&key) {
            if clock::now_unix() >= deadline {
                out.stopped = true;
                return backoff;
            }
            match fetch(league, season) {
                Ok(events) => {
                    in_run_seasons.insert(key.clone(), Some(events));
                }
                Err(RangeFetchError::Backoff(until)) => {
                    stop_at_backoff(label, Some(until), "the team refresh", &mut backoff);
                    return backoff;
                }
                Err(RangeFetchError::Deadline) => {
                    out.stopped = true;
                    return backoff;
                }
                Err(RangeFetchError::Other(err)) => {
                    warn!("could not fetch {} for team `{provider_id}`: {err}", subject(league, season));
                    in_run_seasons.insert(key, None);
                    failures.push(format!("{league} {provider_id}"));
                    continue;
                }
            }
        }
        let Some(Some(season_events)) = in_run_seasons.get(&key) else {
            failures.push(format!("{league} {provider_id}"));
            continue;
        };
        let team_events: Vec<Event> = season_events
            .iter()
            .filter(|event| event.home.id == provider_id || event.away.id == provider_id)
            .cloned()
            .collect();
        store_team_schedule_cached(league, &provider_id, &team_events, failures, out);
    }
    backoff
}

fn refresh_openligadb_teams(
    openligadb: &openligadb::Provider,
    today: chrono::NaiveDate,
    configs: &[crate::team::TeamSettings],
    deadline: i64,
    in_run_seasons: &mut BTreeMap<(String, i32), Option<Vec<Event>>>,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    let season = openligadb::season_for_date(today);
    let backoff = refresh_season_teams(
        ProviderKind::OpenLigaDb,
        "openligadb",
        configs,
        deadline,
        in_run_seasons,
        failures,
        out,
        &|_| season,
        &|league| openligadb.teams(league, season).map_err(|err| (err.backoff_until(), err)),
        &|league, season| {
            openligadb.season(league, season, clock::now_unix()).map_err(|err| {
                let until = err.backoff_until();
                range_error(err, until)
            })
        },
        &|league, season| format!("`{league}` season {season}"),
    );
    if backoff.is_some() {
        out.openligadb_backoff = backoff;
    }
}

fn refresh_mlbstats_teams(
    provider: &mlbstats::Provider,
    window: RefreshWindow<'_>,
    configs: &[crate::team::TeamSettings],
    deadline: i64,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    let mut lists: BTreeMap<String, Vec<Team>> = BTreeMap::new();
    for config in configs {
        let league = config.league.as_str();
        if ProviderKind::of(league) != Some(ProviderKind::MlbStats) {
            continue;
        }
        match ensure_team_list(league, &mut lists, deadline, failures, out, || {
            provider.teams(league).map_err(|err| (err.backoff_until(), err))
        }) {
            TeamListStep::Ready => {}
            TeamListStep::Stopped => return,
            TeamListStep::Backoff(until) => {
                stop_at_backoff("mlbstats", Some(until), "the team refresh", &mut out.mlbstats_backoff);
                return;
            }
        }
    }

    // The guide of a team may look a week back; one more day covers games the
    // provider lists under the date before.
    let start = time::shift(window.today, -8).unwrap_or(window.today);
    let end = time::shift(window.today, window.team_schedule_days_ahead).unwrap_or(window.today);
    for config in configs {
        let league = config.league.as_str();
        if ProviderKind::of(league) != Some(ProviderKind::MlbStats) {
            continue;
        }
        let list = lists.get(league).map_or(&[][..], Vec::as_slice);
        let Some(provider_id) = resolve_configured_team_id(config, list, failures) else {
            continue;
        };
        if cache::is_team_schedule_fresh(league, &provider_id) {
            continue;
        }
        if clock::now_unix() >= deadline {
            out.stopped = true;
            return;
        }
        match provider.team_schedule(league, &provider_id, start, end) {
            Ok(events) => store_team_schedule_cached(league, &provider_id, &events, failures, out),
            Err(err) => {
                if stop_at_backoff("mlbstats", err.backoff_until(), "the team refresh", &mut out.mlbstats_backoff) {
                    return;
                }
                warn!("could not fetch the schedule of `{league}` team `{provider_id}`: {err}");
                failures.push(format!("{league} {provider_id}"));
            }
        }
    }
}

fn refresh_hockeytech_teams(
    provider: &hockeytech::Provider,
    configs: &[crate::team::TeamSettings],
    deadline: i64,
    in_run_seasons: &mut BTreeMap<(String, i32), Option<Vec<Event>>>,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    // The schedule view carries no season, so the run memo keys it with 0.
    let backoff = refresh_season_teams(
        ProviderKind::HockeyTech,
        "hockeytech",
        configs,
        deadline,
        in_run_seasons,
        failures,
        out,
        &|_| 0,
        &|league| provider.teams(league).map_err(|err| (err.backoff_until(), err)),
        &|league, _| {
            provider.season(league).map_err(|err| {
                let until = err.backoff_until();
                range_error(err, until)
            })
        },
        &|league, _| format!("`{league}` season"),
    );
    if backoff.is_some() {
        out.hockeytech_backoff = backoff;
    }
}

fn refresh_squiggle_teams(
    provider: &squiggle::Provider,
    today: chrono::NaiveDate,
    configs: &[crate::team::TeamSettings],
    deadline: i64,
    in_run_seasons: &mut BTreeMap<(String, i32), Option<Vec<Event>>>,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    let season = squiggle::season_for_date(today);
    let backoff = refresh_season_teams(
        ProviderKind::Squiggle,
        "squiggle",
        configs,
        deadline,
        in_run_seasons,
        failures,
        out,
        &|_| season,
        &|league| provider.teams(league).map_err(|err| (err.backoff_until(), err)),
        &|league, season| {
            provider.season(league, season).map_err(|err| {
                let until = err.backoff_until();
                range_error(err, until)
            })
        },
        &|league, season| format!("`{league}` season {season}"),
    );
    if backoff.is_some() {
        out.squiggle_backoff = backoff;
    }
}

fn refresh_bellmedia_teams(
    provider: &bellmedia::Provider,
    window: RefreshWindow<'_>,
    configs: &[crate::team::TeamSettings],
    deadline: i64,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    // A week back and the configured team lookahead, as the Python team
    // schedule reads it. The range differs from the league window fetch, so
    // it memoizes on its own map under season 0.
    let start = time::shift(window.today, -7).unwrap_or(window.today);
    let end = time::shift(window.today, window.team_schedule_days_ahead).unwrap_or(window.today);
    let mut in_run_ranges: BTreeMap<(String, i32), Option<Vec<Event>>> = BTreeMap::new();
    let backoff = refresh_season_teams(
        ProviderKind::BellMedia,
        "bellmedia",
        configs,
        deadline,
        &mut in_run_ranges,
        failures,
        out,
        &|_| 0,
        &|league| provider.teams(league).map_err(|err| (err.backoff_until(), err)),
        &|league, _| provider.events_between(league, start, end, deadline).map_err(bellmedia_range_error),
        &|league, _| format!("`{league}` schedule {start}..{end}"),
    );
    if backoff.is_some() {
        out.bellmedia_backoff = backoff;
    }
}

/// The free TheSportsDB API key caps `eventsday.php` responses at 3 events.
const THESPORTSDB_FREE_DAY_CAP: usize = 3;
/// Most forward round requests spent per TheSportsDB league per run for team schedules.
const THESPORTSDB_MAX_ROUNDS_PER_LEAGUE: i64 = 8;

#[derive(Clone, Copy)]
struct RefreshWindow<'a> {
    today: chrono::NaiveDate,
    days_ahead: i64,
    team_schedule_days_ahead: i64,
    now: i64,
    tz: &'a chrono_tz::Tz,
    deadline: i64,
}

#[derive(Default)]
struct TheSportsDbDays {
    refreshed: u32,
    skipped: u32,
    stored_events: usize,
    stopped: bool,
    backoff: Option<i64>,
    attempted_leagues: BTreeSet<String>,
    failed_leagues: BTreeSet<String>,
    /// Leagues where at least one day was stored or a round was fetched in this run.
    updated_leagues: BTreeSet<String>,
    /// Per-run cache of `eventsround.php` keyed by `(league_lower, season, round)`.
    /// `None` marks a round that already failed in this run so it is not retried.
    rounds: BTreeMap<(String, String, i64), Option<Vec<thesportsdb::parse::ParsedEvent>>>,
    /// Raw `strSeason` seen for each event id parsed in this run.
    event_seasons: BTreeMap<String, String>,
    /// Every event a day or round answer of this run returned, keyed by
    /// `(league_lower, event_id)`.
    observed: BTreeMap<(String, String), Event>,
}

enum RoundFetch {
    Ok(Vec<thesportsdb::parse::ParsedEvent>),
    Failed,
    Stopped,
    Backoff(i64),
}

fn fetch_thesportsdb_round(
    thesportsdb: &thesportsdb::Provider,
    league: &str,
    season: &str,
    round: i64,
    window: RefreshWindow<'_>,
    days: &mut TheSportsDbDays,
) -> RoundFetch {
    let league_key = league.to_ascii_lowercase();
    let cache_key = (league_key.clone(), season.to_string(), round);
    if !days.rounds.contains_key(&cache_key) {
        if clock::now_unix() >= window.deadline {
            days.stopped = true;
            return RoundFetch::Stopped;
        }
        match thesportsdb.round_with_meta(league, season, &round.to_string(), window.tz) {
            Ok(items) => {
                for item in &items {
                    days.observed.insert((league.to_ascii_lowercase(), item.event.id.clone()), item.event.clone());
                    if let Some(item_season) = item.season.as_ref() {
                        days.event_seasons.insert(item.event.id.clone(), item_season.clone());
                    }
                }
                days.updated_leagues.insert(league_key);
                days.rounds.insert(cache_key.clone(), Some(items));
            }
            Err(err) => {
                if let Some(until) = err.backoff_until() {
                    return RoundFetch::Backoff(until);
                }
                warn!("could not fetch {league} season {season} round {round}: {err}");
                days.rounds.insert(cache_key.clone(), None);
            }
        }
    }
    match days.rounds.get(&cache_key) {
        Some(Some(items)) => RoundFetch::Ok(items.clone()),
        _ => RoundFetch::Failed,
    }
}

/// Day and round answers of this run are recorded in fetch order, so the
/// recorded copy is the latest observation of each game of `league_key`.
fn apply_latest_observations(day_events: &mut [Event], days: &TheSportsDbDays, league_key: &str) {
    for event in day_events {
        if let Some(latest) = days.observed.get(&(league_key.to_string(), event.id.clone())) {
            event.clone_from(latest);
        }
    }
}

fn merge_round_day_events(
    day_events: &mut Vec<Event>,
    round_items: &[thesportsdb::parse::ParsedEvent],
    date: chrono::NaiveDate,
) {
    for item in round_items {
        if item.date_event != Some(date) {
            continue;
        }
        // The day answer is at least as new as a round cached earlier in the
        // run, so the round only adds the games the capped day answer left out.
        if !day_events.iter().any(|event| event.id == item.event.id) {
            day_events.push(item.event.clone());
        }
    }
}

/// Fetches and caches every stale window day of one TheSportsDB `league` once
/// per run. A league with a failed, stopped or backed-off day lands in
/// `days.failed_leagues`.
fn refresh_thesportsdb_league_days(
    thesportsdb: &thesportsdb::Provider,
    league: &str,
    window: RefreshWindow<'_>,
    days: &mut TheSportsDbDays,
    failures: &mut Vec<String>,
) {
    let key = league.to_ascii_lowercase();
    if !days.attempted_leagues.insert(key.clone()) {
        return;
    }
    let stale_days = collect_stale_days(league, window.today, window.days_ahead, &mut days.skipped);
    let mut all_ok = true;
    for (offset, day, date) in stale_days {
        if clock::now_unix() >= window.deadline {
            days.stopped = true;
            days.failed_leagues.insert(key);
            return;
        }
        match thesportsdb.day_with_meta(league, date, window.tz) {
            Ok(day_items) => {
                for item in &day_items {
                    days.observed.insert((league.to_ascii_lowercase(), item.event.id.clone()), item.event.clone());
                    if let Some(item_season) = item.season.as_ref() {
                        days.event_seasons.insert(item.event.id.clone(), item_season.clone());
                    }
                }
                let mut day_events: Vec<Event> = day_items.iter().map(|item| item.event.clone()).collect();
                let mut incomplete = false;
                if day_items.len() >= THESPORTSDB_FREE_DAY_CAP {
                    let mut rounds_to_fetch: BTreeSet<(String, i64)> = BTreeSet::new();
                    for item in &day_items {
                        if let (Some(season), Some(round)) = (item.season.as_ref(), item.event.week.filter(|&w| w > 0))
                        {
                            rounds_to_fetch.insert((season.clone(), round));
                        }
                    }
                    // A capped answer without a round to complete it from may miss games.
                    if rounds_to_fetch.is_empty() {
                        incomplete = true;
                    }
                    for (season, round) in rounds_to_fetch {
                        match fetch_thesportsdb_round(thesportsdb, league, &season, round, window, days) {
                            RoundFetch::Ok(round_items) => merge_round_day_events(&mut day_events, &round_items, date),
                            RoundFetch::Failed => incomplete = true,
                            RoundFetch::Stopped => {
                                days.failed_leagues.insert(key.clone());
                                apply_latest_observations(&mut day_events, days, &key);
                                store_day_cached_with_ttl(
                                    league,
                                    day,
                                    &day_events,
                                    cache::TTL_TODAY_SECS,
                                    &mut days.refreshed,
                                    &mut days.stored_events,
                                    failures,
                                );
                                days.updated_leagues.insert(key);
                                return;
                            }
                            RoundFetch::Backoff(until) => {
                                info!("thesportsdb asked to slow down; the run fetches nothing before {until}");
                                days.backoff = Some(until);
                                days.failed_leagues.insert(key);
                                return;
                            }
                        }
                    }
                }
                apply_latest_observations(&mut day_events, days, &key);
                let ttl = if incomplete {
                    cache::TTL_TODAY_SECS
                } else {
                    cache::ttl_for(offset, cache::all_final(&day_events))
                };
                let failures_before = failures.len();
                store_day_cached_with_ttl(
                    league,
                    day,
                    &day_events,
                    ttl,
                    &mut days.refreshed,
                    &mut days.stored_events,
                    failures,
                );
                if failures.len() > failures_before {
                    all_ok = false;
                } else {
                    days.updated_leagues.insert(key.clone());
                }
            }
            Err(err) => {
                if let Some(until) = err.backoff_until() {
                    info!("thesportsdb asked to slow down; the run fetches nothing before {until}");
                    days.backoff = Some(until);
                    days.failed_leagues.insert(key);
                    return;
                }
                warn!("could not fetch {league} {day}: {err}");
                failures.push(format!("{league} {day}"));
                all_ok = false;
            }
        }
    }
    if !all_ok {
        days.failed_leagues.insert(key);
    }
}

fn local_year_season(tz: &chrono_tz::Tz, start_unix: i64) -> Option<String> {
    use chrono::Datelike as _;
    time::local_date(tz, start_unix).map(|date| date.year().to_string())
}

fn collect_thesportsdb_forward_rounds(
    thesportsdb: &thesportsdb::Provider,
    league: &str,
    window_events: &[Event],
    stored_events: &[Event],
    window: RefreshWindow<'_>,
    days: &mut TheSportsDbDays,
    out: &mut TeamRefresh,
) -> Option<(Vec<Event>, bool)> {
    let mut extra_events: Vec<Event> = Vec::new();
    let mut round_failed = false;
    let with_round = |event: &'_ Event| event.week.filter(|&week| week > 0);
    let highest = window_events
        .iter()
        .filter_map(|event| with_round(event).map(|round| (round, event)))
        .max_by(|(r1, e1), (r2, e2)| r1.cmp(r2).then_with(|| e1.start_unix.cmp(&e2.start_unix)))
        .or_else(|| {
            // An empty window (a break week) gives no round; the stored schedule
            // does: its last played round, else its first coming round.
            let rounds = stored_events.iter().filter_map(|event| with_round(event).map(|round| (round, event)));
            rounds
                .clone()
                .filter(|(_, event)| event.start_unix <= window.now)
                .max_by_key(|(_, event)| event.start_unix)
                .or_else(|| rounds.min_by_key(|(_, event)| event.start_unix))
        });
    if let Some((start_round, event)) = highest {
        let season =
            days.event_seasons.get(&event.id).cloned().or_else(|| local_year_season(window.tz, event.start_unix));
        if let Some(season) = season {
            let horizon_unix = window.now.saturating_add(window.team_schedule_days_ahead.saturating_mul(86_400));
            for step in 0..THESPORTSDB_MAX_ROUNDS_PER_LEAGUE {
                let round = start_round + step;
                match fetch_thesportsdb_round(thesportsdb, league, &season, round, window, days) {
                    RoundFetch::Ok(items) => {
                        if items.is_empty() {
                            break;
                        }
                        let latest_start = items.iter().map(|item| item.event.start_unix).max();
                        extra_events.extend(items.into_iter().map(|item| item.event));
                        if latest_start.is_some_and(|ts| ts > horizon_unix) {
                            break;
                        }
                    }
                    RoundFetch::Failed => {
                        round_failed = true;
                        break;
                    }
                    RoundFetch::Stopped => {
                        out.stopped = true;
                        return None;
                    }
                    RoundFetch::Backoff(until) => {
                        stop_at_backoff("thesportsdb", Some(until), "the team refresh", &mut out.thesportsdb_backoff);
                        days.backoff = Some(until);
                        return None;
                    }
                }
            }
        }
    }
    let mut by_id: BTreeMap<String, Event> = BTreeMap::new();
    for event in window_events {
        by_id.insert(event.id.clone(), event.clone());
    }
    for event in extra_events {
        by_id.insert(event.id.clone(), event);
    }
    let mut merged: Vec<Event> = by_id.into_values().collect();
    merged.sort_by(|left, right| (left.start_unix, &left.id).cmp(&(right.start_unix, &right.id)));
    Some((merged, round_failed))
}

fn refresh_thesportsdb_teams(
    thesportsdb: &thesportsdb::Provider,
    window: RefreshWindow<'_>,
    configs: &[crate::team::TeamSettings],
    days: &mut TheSportsDbDays,
    failures: &mut Vec<String>,
    out: &mut TeamRefresh,
) {
    let mut lists: BTreeMap<String, Vec<Team>> = BTreeMap::new();
    let mut league_events: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    for config in configs {
        let league = config.league.as_str();
        if ProviderKind::of(league) != Some(ProviderKind::TheSportsDb) {
            continue;
        }
        refresh_thesportsdb_league_days(thesportsdb, league, window, days, failures);
        if days.stopped {
            out.stopped = true;
            return;
        }
        if days.backoff.is_some() {
            out.thesportsdb_backoff = days.backoff;
            return;
        }
        if lists.contains_key(league) {
            continue;
        }
        let window_events: &[Event] = league_events
            .entry(league.to_string())
            .or_insert_with(|| load_cached_window_events(league, window.today, window.days_ahead));
        let mut merged_on_fetch = false;
        match ensure_team_list(league, &mut lists, window.deadline, failures, out, || {
            thesportsdb
                .teams(league)
                .map(|primary| {
                    merged_on_fetch = true;
                    thesportsdb::parse::merge_teams(primary, window_events)
                })
                .map_err(|err| (err.backoff_until(), err))
        }) {
            TeamListStep::Ready => {}
            TeamListStep::Stopped => return,
            TeamListStep::Backoff(until) => {
                stop_at_backoff("thesportsdb", Some(until), "the team refresh", &mut out.thesportsdb_backoff);
                return;
            }
        }
        if !merged_on_fetch {
            if let Some(existing) = lists.get_mut(league) {
                let before = existing.len();
                let merged = thesportsdb::parse::merge_teams(std::mem::take(existing), window_events);
                if merged.len() > before && cache::is_teams_fresh(league) {
                    let _ = cache::store_teams(league, &merged, cache::TTL_TEAM_INFO_SECS);
                }
                *existing = merged;
            }
        }
    }

    let mut seen_teams: BTreeSet<(String, String)> = BTreeSet::new();
    let mut league_schedules: BTreeMap<String, (Vec<Event>, bool)> = BTreeMap::new();
    for config in configs {
        let league = config.league.as_str();
        if ProviderKind::of(league) != Some(ProviderKind::TheSportsDb) {
            continue;
        }
        let league_key = league.to_ascii_lowercase();
        if days.failed_leagues.contains(&league_key) {
            continue;
        }
        let list = lists.get(league).map_or(&[][..], Vec::as_slice);
        let Some(provider_id) = resolve_configured_team_id(config, list, failures) else {
            continue;
        };
        if !seen_teams.insert((league_key.clone(), provider_id.clone())) {
            continue;
        }
        // A day stored after the schedule (also in a run that stopped before
        // its team pass) may hold a game the schedule lacks.
        let force_rebuild = days.updated_leagues.contains(&league_key)
            || cache::team_schedule_fetched_at(league, &provider_id).is_some_and(|built| {
                latest_window_fetch(league, window.today, window.days_ahead).is_some_and(|day| day > built)
            });
        if !force_rebuild && cache::is_team_schedule_fresh(league, &provider_id) {
            continue;
        }
        let stored = cache::load_team_schedule_present(league, &provider_id).unwrap_or_default();
        if !league_schedules.contains_key(&league_key) {
            let window_events = league_events.get(league).map_or(&[][..], Vec::as_slice);
            let Some(built) =
                collect_thesportsdb_forward_rounds(thesportsdb, league, window_events, &stored, window, days, out)
            else {
                return;
            };
            league_schedules.insert(league_key.clone(), built);
        }
        let Some((events, round_failed)) = league_schedules.get(&league_key) else {
            continue;
        };
        // The answers of this run replace older cached copies before the team
        // filter, and add games outside the collected window (a round fetched
        // to complete a capped day).
        let mut current: BTreeMap<&str, &Event> = events.iter().map(|event| (event.id.as_str(), event)).collect();
        for ((observed_league, id), event) in &days.observed {
            if *observed_league == league_key {
                current.insert(id.as_str(), event);
            }
        }
        let plays = |event: &Event| event.home.id == provider_id || event.away.id == provider_id;
        let mut team_events: Vec<Event> = current.into_values().filter(|event| plays(event)).cloned().collect();
        if *round_failed {
            // An incomplete refresh keeps the stored games that no answer of
            // this run returned. A game a current answer shows, even with other
            // teams, is decided by that answer; an older cached day copy
            // decides nothing. Only a complete refresh drops obsolete games.
            for event in stored {
                let observed = days.observed.contains_key(&(league_key.clone(), event.id.clone()));
                if !observed && !team_events.iter().any(|known| known.id == event.id) {
                    team_events.push(event);
                }
            }
        }
        team_events.sort_by(|left, right| (left.start_unix, &left.id).cmp(&(right.start_unix, &right.id)));
        let ttl = if *round_failed { cache::TTL_TODAY_SECS } else { cache::TTL_SCHEDULE_SECS };
        store_team_schedule_with_ttl(league, &provider_id, &team_events, ttl, failures, out);
    }
}

/// When the newest cached window day of `league` was fetched.
fn latest_window_fetch(league: &str, today: chrono::NaiveDate, days_ahead: i64) -> Option<i64> {
    fetch_offsets(days_ahead)
        .filter_map(|offset| cache::day_key_offset(today, offset))
        .filter_map(|day| cache::meta(league, day)?.fetched_at)
        .max()
}

fn load_cached_window_events(league: &str, today: chrono::NaiveDate, days_ahead: i64) -> Vec<Event> {
    let mut freshest: crate::pipeline::Freshest<Event> = BTreeMap::new();
    for (index, offset) in fetch_offsets(days_ahead).enumerate() {
        let Some(day) = cache::day_key_offset(today, offset) else {
            continue;
        };
        let Some((events, meta)) = cache::load_with_meta(league, day) else {
            continue;
        };
        let rank = (meta.fetched_at.unwrap_or(i64::MIN), index);
        for event in events {
            crate::pipeline::keep_freshest(&mut freshest, event.id.clone(), rank, event);
        }
    }
    let mut out: Vec<Event> = freshest.into_values().map(|(event, _)| event).collect();
    out.sort_by(|left, right| (left.start_unix, &left.id).cmp(&(right.start_unix, &right.id)));
    out
}

/// What a league offers a configured team channel on ESPN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TeamEndpoints {
    /// `/teams` and `/teams/{id}/schedule` answer for it.
    Present,
    /// The league resolves on ESPN but serves no per-team endpoint.
    Absent,
    /// Another provider serves the league.
    OtherProvider,
    /// The league code resolves to no known provider or ESPN path.
    Unknown,
}

/// Whether an ESPN league serves `/teams/{id}` and `/teams/{id}/schedule`.
fn has_espn_team_endpoints(league: &str) -> bool {
    leagues::route(league).is_some_and(|route| !espn::team_endpoints_absent(&route))
}

/// Whether a league has per-team endpoints to spend an ESPN request on. A team
/// config of a card, racing or tennis league has nothing to fetch: its schedule
/// endpoint answers nothing, and caching that as an empty schedule would hide
/// the difference between "no games" and "no such endpoint".
fn team_endpoints(league: &str) -> TeamEndpoints { team_endpoints_in(leagues::all(), league) }

fn collect_stale_days(
    code: &str,
    today: chrono::NaiveDate,
    days_ahead: i64,
    skipped: &mut u32,
) -> Vec<(i64, i64, chrono::NaiveDate)> {
    let mut stale_days = Vec::new();
    for offset in fetch_offsets(days_ahead) {
        let Some(date) = time::shift(today, offset) else {
            continue;
        };
        let day = time::key_of(date);
        if cache::is_fresh(code, day) {
            *skipped += 1;
            continue;
        }
        stale_days.push((offset, day, date));
    }
    stale_days
}

fn collect_stale_season_days(
    code: &str,
    today: chrono::NaiveDate,
    days_ahead: i64,
    season_for_date: fn(chrono::NaiveDate) -> i32,
    skipped: &mut u32,
) -> (Vec<(i64, i64, chrono::NaiveDate)>, Vec<i32>) {
    let stale_days = collect_stale_days(code, today, days_ahead, skipped);
    let mut needed_seasons = Vec::new();
    for &(_, _, date) in &stale_days {
        let season = season_for_date(date);
        if !needed_seasons.contains(&season) {
            needed_seasons.push(season);
        }
    }
    (stale_days, needed_seasons)
}

/// What one range-window league refresh ended with.
enum RangeStep {
    /// The league is done; the run carries on with the next league.
    Next,
    /// The run budget ended before the fetch; the league loop stops.
    Deadline,
    /// The provider asked for a pause until the named second; the loop stops.
    Backoff(i64),
}

/// Refreshes one league whose provider answers a whole date range at once
/// (a season schedule, or the calendar groupings of the window): one fetch,
/// bucketed by local day into the stale window days. `subject` names the
/// fetch in the failure report. A range the league loop already fetched for
/// the team step goes into `in_run_seasons` under season 0 when given.
#[allow(clippy::too_many_arguments)]
fn refresh_range_window_league<E: std::fmt::Display>(
    label: &str,
    code: &str,
    today: chrono::NaiveDate,
    days_ahead: i64,
    tz: &chrono_tz::Tz,
    deadline: i64,
    fetch: &dyn Fn(&str) -> RangeFetch<E>,
    subject: &dyn Fn(&str) -> String,
    mut in_run_seasons: Option<&mut SeasonMemo>,
    refreshed: &mut u32,
    stored_events: &mut usize,
    failures: &mut Vec<String>,
    skipped: &mut u32,
) -> RangeStep {
    let stale_days = collect_stale_days(code, today, days_ahead, skipped);
    if stale_days.is_empty() {
        return RangeStep::Next;
    }
    if clock::now_unix() >= deadline {
        return RangeStep::Deadline;
    }
    let events = match fetch(code) {
        Ok(events) => events,
        Err(RangeFetchError::Backoff(until)) => {
            info!("{label} asked to slow down; the run fetches nothing before {until}");
            return RangeStep::Backoff(until);
        }
        Err(RangeFetchError::Deadline) => {
            return RangeStep::Deadline;
        }
        Err(RangeFetchError::Other(err)) => {
            warn!("could not fetch {}: {err}", subject(code));
            if let Some(seasons) = in_run_seasons.as_mut() {
                seasons.insert((code.to_string(), 0), None);
            }
            failures.push(subject(code));
            return RangeStep::Next;
        }
    };
    let stale_keys: BTreeSet<i64> = stale_days.iter().map(|&(_, day, _)| day).collect();
    let mut buckets: BTreeMap<i64, Vec<Event>> = BTreeMap::new();
    for event in &events {
        if let Some(local_date) = time::local_date(tz, event.start_unix) {
            let day = time::key_of(local_date);
            if stale_keys.contains(&day) {
                buckets.entry(day).or_default().push(event.clone());
            }
        }
    }
    if let Some(seasons) = in_run_seasons.as_mut() {
        seasons.insert((code.to_string(), 0), Some(events));
    }
    for (offset, day, _) in &stale_days {
        let day_events = buckets.remove(day).unwrap_or_default();
        store_day_cached(
            code,
            *offset,
            *day,
            &day_events,
            cache::all_final(&day_events),
            refreshed,
            stored_events,
            failures,
        );
    }
    RangeStep::Next
}

#[derive(Default)]
struct JolpicaRefresh {
    refreshed: u32,
    skipped: u32,
    stored_events: usize,
    stopped: bool,
    backoff: Option<i64>,
}

#[allow(clippy::too_many_arguments)]
fn refresh_jolpica_league(
    jolpica: &jolpica::Provider,
    code: &str,
    today: chrono::NaiveDate,
    days_ahead: i64,
    tz: &chrono_tz::Tz,
    deadline: i64,
    failures: &mut Vec<String>,
    mut enrich: impl FnMut(
        &mut jolpica::RaceEntry,
        i64,
        i64,
        &mut Option<Option<Vec<crate::model::RacingResult>>>,
    ) -> Result<jolpica::EnrichOutcome, jolpica::Error>,
) -> JolpicaRefresh {
    let mut out = JolpicaRefresh::default();
    let (stale_days, needed_seasons) =
        collect_stale_season_days(code, today, days_ahead, jolpica::season_for_date, &mut out.skipped);
    if stale_days.is_empty() {
        return out;
    }
    let mut succeeded_seasons: Vec<i32> = Vec::new();
    let mut buckets: BTreeMap<i64, Vec<Event>> = BTreeMap::new();
    let mut unsettled_days: BTreeSet<i64> = BTreeSet::new();
    for season in needed_seasons {
        if clock::now_unix() >= deadline {
            out.stopped = true;
            break;
        }
        let entries = match jolpica.season(code, season, clock::now_unix()) {
            Ok(entries) => entries,
            Err(err) => {
                if let Some(until) = err.backoff_until() {
                    info!("jolpica asked to slow down; the run fetches nothing before {until}");
                    out.backoff = Some(until);
                    break;
                }
                warn!("could not fetch {code} season {season}: {err}");
                failures.push(format!("{code} {season}"));
                continue;
            }
        };
        let mut roster_cache = None;
        for mut entry in entries {
            let covered_days = race_covered_days(&entry.event, tz);
            let in_stale_window =
                covered_days.iter().any(|day| stale_days.iter().any(|&(_, stale_day, _)| stale_day == *day));
            if in_stale_window {
                if clock::now_unix() >= deadline {
                    out.stopped = true;
                    break;
                }
                match enrich(&mut entry, clock::now_unix(), deadline, &mut roster_cache) {
                    Ok(jolpica::EnrichOutcome::Complete) => {}
                    Ok(jolpica::EnrichOutcome::ResultsFailed) => {
                        preserve_cached_jolpica_classifications(code, &mut entry.event, &covered_days);
                        unsettled_days.extend(covered_days.iter().copied());
                    }
                    Ok(jolpica::EnrichOutcome::StoppedAtBudget(results_failed)) => {
                        if results_failed {
                            warn!("could not enrich {code} {} before the run budget ended", entry.event.id);
                            failures.push(format!("{code} {}", entry.event.id));
                        }
                        out.stopped = true;
                        break;
                    }
                    Err(err) => {
                        if let Some(until) = err.backoff_until() {
                            info!("jolpica asked to slow down; the run fetches nothing before {until}");
                            out.backoff = Some(until);
                            break;
                        }
                        warn!("could not enrich {code} {}: {err}", entry.event.id);
                        preserve_cached_jolpica_classifications(code, &mut entry.event, &covered_days);
                        unsettled_days.extend(covered_days.iter().copied());
                    }
                }
            }
            for day in covered_days {
                buckets.entry(day).or_default().push(entry.event.clone());
            }
        }
        if out.stopped || out.backoff.is_some() {
            break;
        }
        succeeded_seasons.push(season);
    }
    store_stale_season_days(
        code,
        &stale_days,
        jolpica::season_for_date,
        &succeeded_seasons,
        &mut buckets,
        &unsettled_days,
        &mut out.refreshed,
        &mut out.stored_events,
        failures,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn store_day_cached(
    code: &str,
    offset: i64,
    day: i64,
    events: &[Event],
    settled: bool,
    refreshed: &mut u32,
    stored_events: &mut usize,
    failures: &mut Vec<String>,
) {
    let ttl = cache::ttl_for(offset, settled);
    store_day_cached_with_ttl(code, day, events, ttl, refreshed, stored_events, failures);
}

fn store_day_cached_with_ttl(
    code: &str,
    day: i64,
    events: &[Event],
    ttl: u32,
    refreshed: &mut u32,
    stored_events: &mut usize,
    failures: &mut Vec<String>,
) {
    match cache::store(code, day, events, ttl) {
        Ok(()) => {
            *refreshed += 1;
            *stored_events += events.len();
        }
        Err(err) => {
            warn!("could not cache {code} {day}: {err}");
            failures.push(format!("{code} {day}"));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn store_stale_season_days(
    code: &str,
    stale_days: &[(i64, i64, chrono::NaiveDate)],
    season_for_date: fn(chrono::NaiveDate) -> i32,
    succeeded_seasons: &[i32],
    buckets: &mut BTreeMap<i64, Vec<Event>>,
    unsettled_days: &BTreeSet<i64>,
    refreshed: &mut u32,
    stored_events: &mut usize,
    failures: &mut Vec<String>,
) {
    for &(offset, day, date) in stale_days {
        let season = season_for_date(date);
        if !succeeded_seasons.contains(&season) {
            continue;
        }
        let day_events = buckets.remove(&day).unwrap_or_default();
        let settled = cache::all_final(&day_events) && !unsettled_days.contains(&day);
        store_day_cached(code, offset, day, &day_events, settled, refreshed, stored_events, failures);
    }
}

fn has_classified_results(results: &[crate::model::RacingResult]) -> bool {
    results.iter().any(|row| row.position.is_some())
}

fn preserve_cached_jolpica_classifications(code: &str, event: &mut Event, covered_days: &[i64]) {
    for &day in covered_days {
        let Some(cached_events) = cache::load(code, day) else {
            continue;
        };
        let Some(cached) = cached_events.iter().find(|candidate| candidate.id == event.id) else {
            continue;
        };
        for cached_session in &cached.sessions {
            let Some(current_session) = event.sessions.iter_mut().find(|session| session.code == cached_session.code)
            else {
                continue;
            };
            if cached_session.code == "race" {
                if !has_classified_results(&current_session.results) && has_classified_results(&cached_session.results)
                {
                    current_session.results = cached_session.results.clone();
                    if event.race_laps.is_none() {
                        event.race_laps = cached.race_laps;
                    }
                    if cached.status.is_final() {
                        event.status.state = crate::model::StatusState::Final;
                    }
                }
            } else if current_session.results.is_empty() && !cached_session.results.is_empty() {
                current_session.results = cached_session.results.clone();
            }
        }
    }
}

fn race_covered_days(event: &Event, tz: &chrono_tz::Tz) -> Vec<i64> {
    let mut days = Vec::new();
    for unix in std::iter::once(event.start_unix).chain(event.sessions.iter().map(|session| session.start_unix)) {
        if let Some(day) = time::day_key(tz, unix) {
            if !days.contains(&day) {
                days.push(day);
            }
        }
    }
    days
}

fn team_endpoints_in(table: &[crate::model::League], league: &str) -> TeamEndpoints {
    match ProviderKind::of_in(table, league) {
        Some(
            ProviderKind::OpenLigaDb
            | ProviderKind::TheSportsDb
            | ProviderKind::MlbStats
            | ProviderKind::HockeyTech
            | ProviderKind::Squiggle
            | ProviderKind::BellMedia,
        ) => TeamEndpoints::OtherProvider,
        Some(ProviderKind::Jolpica | ProviderKind::Nascar) => TeamEndpoints::Absent,
        Some(ProviderKind::Espn) => match leagues::route_in(table, league) {
            Some(route) if espn::team_endpoints_absent(&route) => TeamEndpoints::Absent,
            Some(_) => TeamEndpoints::Present,
            None => TeamEndpoints::Unknown,
        },
        None => TeamEndpoints::Unknown,
    }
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

    /// A fresh empty standings table, so a run spends no standings request in
    /// tests that count the requests of the steps they mean.
    fn fresh_standings(league: &str) {
        cache::store_standings(league, &crate::model::StandingsTable::default(), cache::TTL_STANDINGS_SECS)
            .expect("the standings are cached");
    }

    fn standings_requests() -> Vec<String> {
        mock::http_requests()
            .iter()
            .map(|request| request.url().to_string())
            .filter(|url| url.contains("/standings"))
            .collect()
    }

    /// An nfl run whose days are all fresh, so the standings step is the only
    /// step that can spend a request.
    fn settled_nfl_run() {
        for day in FETCHED_DAYS {
            cache::store("nfl", day, &[], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        }
    }

    #[test]
    fn the_run_writes_the_standings_once_per_ttl() {
        const TABLE: &str = include_str!("../tests/fixtures/espn_standings_nfl.json");
        mock::reset();
        mock::set_now(NOW);
        settled_nfl_run();
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/standings"), 200, TABLE);
        let settings = nfl_settings();

        let report = refresh(&settings).expect("the run succeeds");
        assert!(report.contains("1 standings table(s)"), "{report}");
        let (table, fetched_at) = cache::load_standings("nfl").expect("the table is cached");
        assert!(table.has_rows());
        assert_eq!(table.groups[0].rows[0].team.name, "Buffalo Bills");
        assert_eq!(fetched_at, Some(NOW));
        assert_eq!(standings_requests().len(), 1);

        let again = refresh(&settings).expect("the run succeeds");
        assert!(!again.contains("standings table"), "{again}");
        assert_eq!(standings_requests().len(), 1, "inside the ttl the table is not asked again");

        mock::advance(i64::from(cache::TTL_STANDINGS_SECS) + 1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/standings"), 200, TABLE);
        let later = refresh(&settings).expect("the run succeeds");
        assert!(later.contains("1 standings table(s)"), "{later}");
        assert_eq!(standings_requests().len(), 2, "past the ttl the table is asked once more");
    }

    #[test]
    fn a_failed_standings_request_keeps_the_cached_table() {
        mock::reset();
        mock::set_now(NOW);
        settled_nfl_run();
        let payload: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/espn_standings_nfl.json"))
                .expect("the fixture is json");
        let old = espn::standings::parse(&payload, "football");
        cache::store_standings("nfl", &old, cache::TTL_STANDINGS_SECS).expect("the old table stores");
        mock::advance(i64::from(cache::TTL_STANDINGS_SECS) + 1);
        for _ in 0..3 {
            mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/standings"), 500, "");
        }
        let settings = nfl_settings();

        let report = refresh(&settings).expect("a failed table keeps the cache and is no run failure");
        assert!(!report.contains("standings table(s)"), "{report}");
        let (table, fetched_at) = cache::load_standings("nfl").expect("the old table is still cached");
        assert_eq!(table, old);
        assert_eq!(fetched_at, Some(NOW), "the failed request wrote nothing");
        assert_eq!(standings_requests().len(), 3, "the request was attempted with its retries");

        // The failed request counts as an attempt: the next run inside the hour
        // does not ask again, and the old table stays.
        let again = refresh(&settings).expect("the run succeeds");
        assert!(!again.contains("standings table"), "{again}");
        assert_eq!(standings_requests().len(), 3, "inside the hour the failed league is not asked again");
        let (table, fetched_at) = cache::load_standings("nfl").expect("the old table is still cached");
        assert_eq!(table, old);
        assert_eq!(fetched_at, Some(NOW));

        // Past the hour since the failed attempt, the league is asked once more.
        mock::advance(i64::from(cache::TTL_STANDINGS_SECS) + 1);
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/nfl/standings"),
            200,
            include_str!("../tests/fixtures/espn_standings_nfl.json"),
        );
        let later = refresh(&settings).expect("the run succeeds");
        assert!(later.contains("1 standings table(s)"), "{later}");
        assert_eq!(standings_requests().len(), 4, "past the hour the table is asked once more");
    }

    #[test]
    fn a_standings_step_under_the_backoff_gate_sends_no_request_and_records_no_attempt() {
        mock::reset();
        mock::set_now(NOW);
        let until = crate::providers::backoff::Gate::ESPN.start(NOW, None);
        let provider = espn::Provider::new(BASE);
        let settings = nfl_settings();

        let out = refresh_standings(&provider, &settings, NOW + 600);
        assert_eq!(out.backoff, Some(until), "the step stops at the running wait");
        assert_eq!(standings_requests().len(), 0, "nothing was sent");
        assert!(!cache::is_standings_attempt_fresh("nfl"), "no request was sent, so no attempt counts");
    }

    #[test]
    fn a_league_without_a_table_stores_empty_once_per_ttl() {
        mock::reset();
        mock::set_now(NOW);
        settled_nfl_run();
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/standings"), 200, "{}");
        let settings = nfl_settings();

        let report = refresh(&settings).expect("the run succeeds");
        assert!(report.contains("1 league(s) without a standings table"), "{report}");
        assert!(cache::is_standings_present("nfl"), "the empty answer is cached");
        let (table, _) = cache::load_standings("nfl").expect("the empty table reads");
        assert!(!table.has_rows());

        let again = refresh(&settings).expect("the run succeeds");
        assert!(!again.contains("without a standings table"), "{again}");
        assert_eq!(standings_requests().len(), 1, "the empty league is not asked again inside the ttl");
    }

    fn url(day: i64) -> String { format!("{BASE}/football/nfl/scoreboard?dates={day:08}") }

    fn nba_url(day: i64) -> String { format!("{BASE}/basketball/nba/scoreboard?dates={day:08}") }

    /// The scoreboard request of one day of an event-card league: the buckets on
    /// either side of the day, as ESPN's `dates=from-to` range.
    fn ufc_range_url(day: i64) -> String {
        let date = time::date_of_key(day).expect("the day resolves");
        let from = crate::cache::day_key_offset(date, -1).expect("the day before resolves");
        let to = crate::cache::day_key_offset(date, 1).expect("the day after resolves");
        format!("{BASE}/mma/ufc/scoreboard?dates={from:08}-{to:08}")
    }

    fn nfl_settings() -> Settings {
        configured(&format!(r#"{{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}"}}"#))
    }

    #[test]
    fn a_budget_stop_after_a_failed_endpoint_is_recorded_as_a_failure() {
        use std::{cell::RefCell, rc::Rc};

        const RACES_2026: &str = include_str!("../tests/fixtures/jolpica_races_2026.json");
        mock::reset();
        let after_r2 = time::rfc3339_unix("2026-03-16T12:00:00Z").expect("fixture instant");
        mock::set_now(after_r2);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        let provider = jolpica::Provider::new(BASE);
        let today = chrono::NaiveDate::from_ymd_opt(2026, 3, 16).expect("fixture date");
        let tz = chrono_tz::Tz::UTC;
        let seen: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let seen_enrich = Rc::clone(&seen);
        let mut failures: Vec<String> = Vec::new();
        let out = refresh_jolpica_league(
            &provider,
            "f1-jolpica",
            today,
            2,
            &tz,
            i64::MAX,
            &mut failures,
            move |entry: &mut jolpica::RaceEntry, _, _, _| {
                *seen_enrich.borrow_mut() = Some(entry.event.id.clone());
                Ok(jolpica::EnrichOutcome::StoppedAtBudget(true))
            },
        );
        let enriched_id = seen.borrow().clone().expect("one race was enriched");
        assert!(out.stopped);
        assert_eq!(
            failures,
            [format!("f1-jolpica {enriched_id}")],
            "the provider failure is not excused by the budget stop"
        );
    }

    #[test]
    fn a_run_fills_yesterday_today_and_the_lookahead_once() {
        mock::reset();
        mock::set_now(NOW);
        fresh_standings("nfl");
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
        fresh_standings("nfl");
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
        fresh_standings("nfl");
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
    fn a_backoff_stops_the_run_and_the_sweep_still_runs() {
        use std::sync::PoisonError;

        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        // A day cached before the run keeps its bytes.
        let mut event = crate::model::Event {
            id: "evt-1".to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            start_unix: NOW + 3600,
            ..crate::model::Event::default()
        };
        event.home.id = "12".to_string();
        event.away.id = "8".to_string();
        cache::store("nfl", 20261129, &[event.clone()], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        let day = cache::key("nfl", 20261129);
        let before: Vec<(String, Vec<u8>)> =
            mock::kv_snapshot().into_iter().filter(|(key, _)| key.starts_with(&day)).collect();
        assert!(!before.is_empty(), "the cached day has its own keys");

        mock::http_respond(http::Method::Get, &url(20261127), 429, "");
        tuliprox_plugin_sdk::kv::set_json("chunk:generation", &7u64).expect("the legacy counter stores");
        Settings::init(&format!(r#"{{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}"}}"#))
            .expect("the test settings load");
        let ctx = TaskContext { task_id: TASK_ID.to_string(), scheduled_at: NOW, last_success_at: None };

        let report = run(&ctx).expect("a wait is no failure");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [url(20261127)],
            "the first 429 ends every later ESPN request of the run"
        );
        assert_eq!(report.matches("espn backoff until").count(), 1, "{report}");
        assert!(report.contains(&format!("espn backoff until {}", time::iso8601(NOW + 300).unwrap())), "{report}");
        let after = mock::kv_snapshot();
        for (key, value) in &before {
            assert_eq!(after.get(key), Some(value), "`{key}` stays byte-identical");
        }
        assert_eq!(cache::load("nfl", 20261129), Some(vec![event]), "the cached day is untouched");
        assert!(!after.contains_key("chunk:generation"), "the sweep ran");

        // The wait outlasts the run: the next run sends nothing and names it again.
        let again = run(&ctx).expect("a wait is no failure");
        assert_eq!(mock::http_requests().len(), 1, "the stored wait stops the next run too");
        assert_eq!(again.matches("espn backoff until").count(), 1, "{again}");
    }

    #[test]
    fn a_backoff_run_is_ok_even_when_an_earlier_day_failed() {
        mock::reset();
        mock::set_now(NOW);
        let settings = nfl_settings();
        for _ in 0..3 {
            mock::http_respond(http::Method::Get, &url(20261127), 500, "");
        }
        mock::http_respond(http::Method::Get, &url(20261128), 429, "");

        let report = refresh(&settings).expect("a wait keeps the cache, so the run is no failure");
        assert_eq!(
            report,
            format!(
                "refreshed 0 day(s) of 1 league(s), 0 events, failed: nfl 20261127, espn backoff until {}",
                time::iso8601(NOW + 300).expect("the wait renders")
            )
        );
        assert_eq!(mock::http_requests().len(), 4, "the 5xx is retried three times, the 429 is asked once");
        assert!(!cache::is_present("nfl", 20261128), "a wait is never cached as an empty day");
    }

    #[test]
    fn the_wait_of_an_earlier_run_does_not_excuse_a_failed_run() {
        mock::reset();
        mock::set_now(NOW);
        let until = crate::providers::backoff::Gate::HOCKEYTECH.start(NOW, None);
        for day in [20261127, 20261128, 20261129] {
            for _ in 0..3 {
                mock::http_respond(http::Method::Get, &url(day), 500, "");
            }
        }

        let report = refresh(&nfl_settings()).expect_err("every day failed and this run was not asked to wait");
        let until = time::iso8601(until).expect("the wait renders");
        assert!(report.ends_with(&format!(", hockeytech backoff until {until}")), "{report}");
    }

    #[test]
    fn a_backoff_in_the_statistics_step_stops_the_remaining_records() {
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
        for team_id in ["12", "8"] {
            mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/{team_id}"), 429, "");
        }
        let today = time::date_of_key(20261129).expect("the day resolves");
        let provider = espn::Provider::new(BASE);

        let records = refresh_stats(&provider, &["nfl".to_string()], &[], today, 1, NOW, &StatsConfig::default());
        assert_eq!(records.teams, 0);
        assert_eq!(records.missing, 0, "a wait caches no team as missing");
        assert_eq!(records.backoff, Some(NOW + 300));
        assert_eq!(mock::http_requests().len(), 1, "the wait stops the second record");
    }

    #[test]
    fn a_forbidden_day_does_not_stop_the_other_league() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"leagues":["uefa.champions","nfl"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}"}}"#
        ));
        fresh_standings("uefa.champions");
        fresh_standings("nfl");
        // One day of the forbidden league is stale and the rest are cached, so the
        // league spends exactly one request per run.
        for day in [20261127, 20261128, 20261130, 20261201] {
            cache::store("uefa.champions", day, &[], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        }
        let forbidden = format!("{BASE}/soccer/uefa.champions/scoreboard?dates=20261129");
        mock::http_respond(http::Method::Get, &forbidden, 403, "");
        mock::http_respond(http::Method::Get, &forbidden, 403, "");
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &url(day), 200, "{}");
        }

        let report = refresh(&settings).expect("the answering league was cached");
        assert_eq!(
            report,
            "refreshed 5 day(s) of 2 league(s), 0 events, 4 already fresh, failed: uefa.champions 20261129"
        );
        let mut expected = vec![forbidden.clone()];
        expected.extend(FETCHED_DAYS.map(url));
        assert_eq!(mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(), expected);
        assert!(cache::is_fresh("nfl", 20261129), "the answering league is cached");
        assert_eq!(cache::load("nfl", 20261129), Some(Vec::new()), "the answering league's day is stored");
        assert!(!cache::is_present("uefa.champions", 20261129), "a 403 is never cached as an empty day");
        let stored: serde_json::Value =
            serde_json::from_slice(mock::kv_snapshot().get("espn:backoff").expect("the forbidden streak is stored"))
                .expect("the stored state is json");
        assert_eq!(stored["until"], 0, "a plain 403 starts no wait");
        assert_eq!(stored["forbidden_routes"], serde_json::json!([]), "the following 2xx clears the run");

        // The next run repeats: the forbidden day fails again, the other league is
        // fetched and cached again, and still no wait exists.
        mock::advance(i64::from(cache::TTL_TODAY_SECS));
        mock::http_respond(http::Method::Get, &url(20261129), 200, "{}");
        let again = refresh(&settings).expect("the answering league was cached");
        assert_eq!(
            again,
            "refreshed 1 day(s) of 2 league(s), 0 events, 8 already fresh, failed: uefa.champions 20261129"
        );
        assert_eq!(mock::http_requests().len(), 8, "one request per league per run");
        assert_eq!(cache::load("nfl", 20261129), Some(Vec::new()), "the answering league's day is stored again");
        let stored: serde_json::Value =
            serde_json::from_slice(mock::kv_snapshot().get("espn:backoff").expect("the forbidden streak is stored"))
                .expect("the stored state is json");
        assert_eq!(stored["until"], 0, "the second run starts no wait either");
    }

    #[test]
    fn a_team_config_of_a_league_without_team_endpoints_spends_no_request() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(r#"{{"teams":[{{"league":"ufc","team":"1"}}],"espn_base_url":"{BASE}"}}"#));

        let report = refresh(&settings).expect("a card league has nothing to fetch");
        assert_eq!(report, "no league is configured, 0 team schedule(s), 0 team list(s) refreshed");
        assert!(mock::http_requests().is_empty(), "neither the team list nor the schedule is asked");
        assert_eq!(cache::load_teams("ufc"), None, "no team list is cached");
        assert!(!cache::is_team_schedule_present("ufc", "1"), "no empty schedule is cached");

        // A league code with no provider path is still reported, without a request.
        mock::reset();
        mock::set_now(NOW);
        let unknown = configured(&format!(r#"{{"teams":[{{"league":"epl","team":"1"}}],"espn_base_url":"{BASE}"}}"#));
        assert_eq!(
            refresh(&unknown),
            Err("no league is configured, 0 team schedule(s), 0 team list(s) refreshed, failed: epl teams".to_string())
        );
        assert!(mock::http_requests().is_empty(), "an unknown league spends no request either");
    }

    #[test]
    fn a_backoff_in_the_team_refresh_stops_the_schedules() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(r#"{{"teams":[{{"league":"nfl","team":"8"}}],"espn_base_url":"{BASE}"}}"#));
        let teams_url = format!("{BASE}/football/nfl/teams?limit=1000");
        mock::http_respond(http::Method::Get, &teams_url, 429, "");

        let report = refresh(&settings).expect("a wait is no failure");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [teams_url],
            "neither the team list nor the schedule is asked again"
        );
        assert_eq!(report.matches("espn backoff until").count(), 1, "{report}");
        assert!(!cache::is_team_schedule_present("nfl", "8"), "a wait is never stored as a schedule");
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

        fresh_standings("nfl");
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
        fresh_standings("nfl");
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
        fresh_standings("nfl");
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
        fresh_standings("nfl");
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
    fn every_step_budget_counts_from_its_own_start_and_stops_at_the_run_deadline() {
        assert_eq!(run_deadline(NOW), NOW + FETCH_BUDGET_SECS - RUN_RESERVE_SECS);
        assert_eq!(step_deadline(NOW, 120, NOW), NOW + 120);
        assert_eq!(step_deadline(NOW + 400, 120, NOW), NOW + 510, "the run deadline wins");
        assert_eq!(step_deadline(NOW + 400, 45, NOW), NOW + 445, "a late step keeps its own seconds");
        assert_eq!(step_deadline(NOW, 600, NOW), run_deadline(NOW), "no step outlives the run budget");
        assert_eq!(step_deadline(NOW, -5, NOW), NOW, "a negative step budget starts nothing");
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
    fn an_ordinary_fetch_failure_after_the_deadline_stays_a_failure() {
        mock::reset();
        mock::set_now(NOW);
        let today = time::date_of_key(20261129).expect("the day resolves");
        let deadline = NOW + 5;
        let fetch = |_code: &str| -> Result<Vec<crate::model::Event>, RangeFetchError<String>> {
            mock::set_now(NOW + 10);
            Err(RangeFetchError::Other("provider answered http 500".to_string()))
        };
        let mut refreshed = 0_u32;
        let mut stored_events = 0_usize;
        let mut failures: Vec<String> = Vec::new();
        let mut skipped = 0_u32;
        let step = refresh_range_window_league(
            "hockeytech",
            "echl",
            today,
            1,
            &chrono_tz::Tz::UTC,
            deadline,
            &fetch,
            &|league| format!("{league} season"),
            None,
            &mut refreshed,
            &mut stored_events,
            &mut failures,
            &mut skipped,
        );
        assert!(matches!(step, RangeStep::Next), "an ordinary failure is no budget stop");
        assert_eq!(failures, ["echl season".to_string()]);
        assert_eq!(refreshed, 0);
    }

    #[test]
    fn a_fetch_that_reports_the_deadline_ends_the_step_without_a_failure() {
        mock::reset();
        mock::set_now(NOW);
        let today = time::date_of_key(20261129).expect("the day resolves");
        let deadline = NOW + 5;
        let fetch = |_code: &str| -> Result<Vec<crate::model::Event>, RangeFetchError<String>> {
            mock::set_now(NOW + 10);
            Err(RangeFetchError::Deadline)
        };
        let mut refreshed = 0_u32;
        let mut stored_events = 0_usize;
        let mut failures: Vec<String> = Vec::new();
        let mut skipped = 0_u32;
        let step = refresh_range_window_league(
            "bellmedia",
            "cfl",
            today,
            1,
            &chrono_tz::Tz::UTC,
            deadline,
            &fetch,
            &|league| format!("{league} range"),
            None,
            &mut refreshed,
            &mut stored_events,
            &mut failures,
            &mut skipped,
        );
        assert!(matches!(step, RangeStep::Deadline), "the budget end is no ordinary failure");
        assert_eq!(failures, Vec::<String>::new());
        assert_eq!(refreshed, 0);
    }

    #[test]
    fn a_team_range_fetch_that_reports_the_deadline_stops_the_team_refresh() {
        mock::reset();
        mock::set_now(NOW);
        let configs = [crate::team::TeamSettings {
            league: "cfl".to_string(),
            team: "123".to_string(),
            ..crate::team::TeamSettings::default()
        }];
        let teams = |_league: &str| -> TeamListFetch<String> { Ok(Vec::new()) };
        let fetch = |_league: &str, _season: i32| -> RangeFetch<String> { Err(RangeFetchError::Deadline) };
        let mut in_run_seasons = SeasonMemo::new();
        let mut failures: Vec<String> = Vec::new();
        let mut out = TeamRefresh::default();
        let backoff = refresh_season_teams(
            ProviderKind::BellMedia,
            "bellmedia",
            &configs,
            NOW + 100,
            &mut in_run_seasons,
            &mut failures,
            &mut out,
            &|_| 0,
            &teams,
            &fetch,
            &|league, _season| format!("{league} schedule"),
        );
        assert_eq!(backoff, None);
        assert!(out.stopped, "the reported deadline stops the team refresh");
        assert_eq!(failures, Vec::<String>::new(), "the budget end is no team failure");
        assert_eq!(out.schedules, 0);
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
    fn a_late_step_still_gets_its_own_budget() {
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
        for team_id in ["12", "8"] {
            mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/{team_id}"), 200, TEAM_STATS);
        }
        let today = time::date_of_key(20261129).expect("the day resolves");
        let provider = espn::Provider::new(BASE);

        // The day fetches spent 300 s of the run; the statistics step starts now
        // and still has its own 120 s inside the run deadline.
        let records = refresh_stats(
            &provider,
            &["nfl".to_string()],
            &[],
            today,
            1,
            NOW - 300,
            &StatsConfig { max_teams_per_run: 40, budget_secs: 120 },
        );
        assert_eq!(records.teams, 2, "a late step counts its budget from its own start");
        assert_eq!(mock::http_requests().len(), 2);
    }

    #[test]
    fn the_task_sweep_keeps_the_keys_of_a_league_a_team_names() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(r#"{{"teams":[{{"league":"nfl","team":"8"}}],"espn_base_url":"{BASE}"}}"#));
        let lions = Team {
            id: "8".to_string(),
            provider: "espn".to_string(),
            name: "Detroit Lions".to_string(),
            league: "nfl".to_string(),
            ..Team::default()
        };
        let stats = crate::model::TeamStats { record: "10-7".to_string(), ..crate::model::TeamStats::default() };
        cache::store_teams("nfl", &[lions], cache::TTL_TEAM_INFO_SECS).expect("the team list is cached");
        cache::store_rankings("nfl", &BTreeMap::new(), cache::TTL_RANKINGS_SECS).expect("the poll is cached");
        cache::store_team_stats("nfl", "8", Some(&stats), cache::TTL_TEAM_STATS_SECS).expect("the record is cached");
        mock::advance(i64::from(cache::TTL_TEAM_INFO_SECS));

        // No league is configured; the team channel is the only reference to nfl.
        assert_eq!(sweep(&settings).expect("the sweep runs"), 0);
        assert!(cache::is_teams_present("nfl"), "the team list of the team's league stays");
        assert!(cache::is_rankings_present("nfl"), "its poll stays");
        assert!(cache::is_team_stats_present("nfl", "8"), "its record stays");
    }

    #[test]
    fn a_run_whose_every_fetch_failed_still_sweeps() {
        use std::sync::PoisonError;

        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        for day in FETCHED_DAYS {
            for _ in 0..3 {
                mock::http_fail(http::Method::Get, &url(day), "timed out");
            }
        }
        tuliprox_plugin_sdk::kv::set_json("chunk:generation", &7u64).expect("the legacy counter stores");
        Settings::init(&format!(r#"{{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}"}}"#))
            .expect("the test settings load");
        let ctx = TaskContext { task_id: TASK_ID.to_string(), scheduled_at: NOW, last_success_at: None };

        let err = run(&ctx).unwrap_err();
        assert!(err.starts_with("refreshed 0 day(s) of 1 league(s), 0 events, failed: nfl 20261127"), "{err}");
        assert!(!mock::kv_snapshot().contains_key("chunk:generation"), "the sweep ran after the failed fetches");
    }

    #[test]
    fn an_event_card_league_is_read_as_a_window_around_each_day() {
        // A card whose early prelims start late on the previous day.
        const CARD: &str = r#"{"events": [
            {"id": "600049178", "name": "UFC 310", "date": "2026-11-28T23:30Z",
             "status": {"type": {"state": "pre"}},
             "competitions": [{"date": "2026-11-28T23:30Z", "status": {"type": {"state": "pre"}},
               "competitors": [
                 {"order": 1, "athlete": {"id": "4350812", "displayName": "Cody Durden"}},
                 {"order": 2, "athlete": {"id": "5089821", "displayName": "Joshua Van"}}]}]},
            {"id": "600049179", "name": "UFC 310: Main Card", "date": "2026-11-29T01:00Z",
             "status": {"type": {"state": "pre"}},
             "competitions": [{"date": "2026-11-29T01:00Z", "status": {"type": {"state": "pre"}},
               "competitors": [
                 {"order": 1, "athlete": {"id": "4077401", "displayName": "Dominick Reyes"}},
                 {"order": 2, "athlete": {"id": "2552907", "displayName": "Anthony Smith"}}]}]}
        ]}"#;

        mock::reset();
        mock::set_now(NOW);
        let settings =
            configured(&format!(r#"{{"leagues":["ufc"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}"}}"#));
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &ufc_range_url(day), 200, CARD);
        }
        let payload: serde_json::Value = serde_json::from_str(CARD).expect("the card parses");
        let expected = espn::parse_scoreboard(&payload, "ufc", "mma", FETCHED_DAYS[0], &chrono_tz::Tz::UTC);
        assert_eq!(expected.len(), 2, "both bouts of the card are read");

        let report = refresh(&settings).expect("the card is cached");
        assert_eq!(
            report,
            format!(
                "refreshed {} day(s) of 1 league(s), {} events",
                FETCHED_DAYS.len(),
                FETCHED_DAYS.len() * expected.len()
            )
        );
        let urls: Vec<String> = mock::http_requests().iter().map(|request| request.url().to_string()).collect();
        assert_eq!(urls, FETCHED_DAYS.iter().map(|day| ufc_range_url(*day)).collect::<Vec<_>>());
        for day in FETCHED_DAYS {
            assert_eq!(cache::load("ufc", day), Some(expected.clone()), "the whole card is on {day}");
        }
    }

    #[test]
    fn a_card_league_spends_no_team_request() {
        mock::reset();
        mock::set_now(NOW);
        let mut bout = crate::model::Event {
            id: "600049178".to_string(),
            league: "ufc".to_string(),
            sport: "mma".to_string(),
            start_unix: NOW + 3600,
            ..crate::model::Event::default()
        };
        bout.home.id = "4350812".to_string();
        bout.away.id = "5089821".to_string();
        cache::store("ufc", 20261129, &[bout], cache::TTL_ALL_FINAL_SECS).expect("the day is cached");
        let today = time::date_of_key(20261129).expect("the day resolves");
        let provider = espn::Provider::new(BASE);

        let records = refresh_stats(&provider, &["ufc".to_string()], &[], today, 1, NOW, &StatsConfig::default());
        assert_eq!(records.teams, 0);
        assert_eq!(records.missing, 0, "a bout's competitor ids are not team ids");
        assert!(mock::http_requests().is_empty(), "a card league has no per-team endpoint");
    }

    #[test]
    fn non_espn_leagues_are_classified_outside_espn_team_endpoints() {
        let rows: Vec<crate::model::League> = serde_json::from_str(
            r#"[
                {"league_code": "ger.3", "provider": "openligadb", "provider_league_id": "bl3"},
                {"league_code": "f1-jolpica", "provider": "jolpica", "provider_league_id": "f1"},
                {"league_code": "super-league", "provider": "thesportsdb", "provider_league_id": "4415"},
                {"league_code": "nfl", "provider_league_id": "football/nfl"},
                {"league_code": "ufc", "provider_league_id": "mma/ufc", "event_type": "event_card"},
                {"league_code": "milb-aaa", "provider": "mlbstats", "provider_league_id": "11"},
                {"league_code": "echl", "provider": "hockeytech", "provider_league_id": "echl"},
                {"league_code": "afl", "provider": "squiggle", "provider_league_id": "afl"},
                {"league_code": "nascar-cup", "provider": "nascar", "provider_league_id": "1"},
                {"league_code": "bad.1", "provider": "nosuchprovider", "provider_league_id": "1"}
            ]"#,
        )
        .expect("rows parse");

        assert_eq!(team_endpoints_in(&rows, "ger.3"), TeamEndpoints::OtherProvider);
        assert_eq!(team_endpoints_in(&rows, "f1-jolpica"), TeamEndpoints::Absent);
        assert_eq!(team_endpoints_in(&rows, "super-league"), TeamEndpoints::OtherProvider);
        assert_eq!(team_endpoints_in(&rows, "milb-aaa"), TeamEndpoints::OtherProvider);
        assert_eq!(team_endpoints_in(&rows, "echl"), TeamEndpoints::OtherProvider);
        assert_eq!(team_endpoints_in(&rows, "afl"), TeamEndpoints::OtherProvider);
        assert_eq!(team_endpoints_in(&rows, "nascar-cup"), TeamEndpoints::Absent);
        assert_eq!(team_endpoints_in(&rows, "nfl"), TeamEndpoints::Present);
        assert_eq!(team_endpoints_in(&rows, "ufc"), TeamEndpoints::Absent);
        assert_eq!(team_endpoints_in(&rows, "bad.1"), TeamEndpoints::Unknown);
        assert_eq!(team_endpoints_in(&rows, "epl"), TeamEndpoints::Unknown);
    }

    #[test]
    fn openligadb_refresh_stores_stale_window_days_and_skips_when_fresh() {
        const OLDB_BASE: &str = "http://127.0.0.1:18981";
        const MATCHDATA_BL3: &str = include_str!("../tests/fixtures/openligadb_matchdata_bl3_2026.json");

        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"leagues":["ger.3"],"days_ahead":1,"timezone":"UTC","openligadb_base_url":"{OLDB_BASE}"}}"#
        ));
        let season_url = format!("{OLDB_BASE}/getmatchdata/bl3/2026");
        mock::http_respond(http::Method::Get, &season_url, 200, MATCHDATA_BL3);

        let report = refresh(&settings).expect("openligadb refresh succeeds");
        // Only match 84892 (2026-11-29T18:30Z) falls inside 20261127..=20261201.
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 1 events");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [season_url]
        );
        for day in FETCHED_DAYS {
            assert!(cache::is_fresh("ger.3", day), "{day} is stored");
        }
        assert_eq!(cache::load("ger.3", 20261129).map(|events| events.len()), Some(1));
        assert_eq!(cache::load("ger.3", 20261129).unwrap()[0].id, "oldb-84892");
        assert_eq!(cache::load("ger.3", 20261128), Some(Vec::new()));

        // A second run with all window days fresh sends 0 requests.
        let again = refresh(&settings).expect("fresh window costs no request");
        assert_eq!(again, "refreshed 0 day(s) of 1 league(s), 0 events, 5 already fresh");
        assert_eq!(mock::http_requests().len(), 1);
    }

    #[test]
    fn openligadb_refresh_fetches_two_seasons_when_window_crosses_july_first() {
        const OLDB_BASE: &str = "http://127.0.0.1:18981";
        // 2026-06-30T12:00Z -> window 20260628..=20260702 crosses July 1.
        const JUNE_30: i64 = 1_782_820_800;

        mock::reset();
        mock::set_now(JUNE_30);
        let settings = configured(&format!(
            r#"{{"leagues":["ger.3"],"days_ahead":1,"timezone":"UTC","openligadb_base_url":"{OLDB_BASE}"}}"#
        ));
        let url_2025 = format!("{OLDB_BASE}/getmatchdata/bl3/2025");
        let url_2026 = format!("{OLDB_BASE}/getmatchdata/bl3/2026");
        mock::http_respond(http::Method::Get, &url_2025, 200, "[]");
        mock::http_respond(http::Method::Get, &url_2026, 200, "[]");

        let report = refresh(&settings).expect("boundary refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 0 events");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [url_2025, url_2026]
        );
        for day in [20260628, 20260629, 20260630, 20260701, 20260702] {
            assert!(cache::is_fresh("ger.3", day), "{day} is stored");
        }
    }

    #[test]
    fn espn_and_openligadb_backoffs_never_stop_each_other() {
        const OLDB_BASE: &str = "http://127.0.0.1:18981";

        // (d) ESPN 429 in the same run -> OpenLigaDB still fetches.
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"leagues":["nfl","ger.3"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}","openligadb_base_url":"{OLDB_BASE}"}}"#
        ));
        mock::http_respond(http::Method::Get, &url(20261127), 429, "");
        let oldb_url = format!("{OLDB_BASE}/getmatchdata/bl3/2026");
        mock::http_respond(http::Method::Get, &oldb_url, 200, "[]");

        let report = refresh(&settings).expect("espn wait does not fail or block openligadb");
        assert_eq!(
            report,
            format!(
                "refreshed 5 day(s) of 2 league(s), 0 events, espn backoff until {}",
                time::iso8601(NOW + 300).unwrap()
            )
        );
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [url(20261127), oldb_url.clone()]
        );
        assert!(cache::is_fresh("ger.3", 20261129));

        // (e) OpenLigaDB 429 -> ESPN leagues of the same run still fetch, OpenLigaDB wait is reported.
        mock::reset();
        mock::set_now(NOW);
        fresh_standings("nfl");
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &url(day), 200, "{}");
        }
        mock::http_respond(http::Method::Get, &oldb_url, 429, "");

        let report = refresh(&settings).expect("openligadb wait is reported without failing espn");
        assert_eq!(
            report,
            format!(
                "refreshed 5 day(s) of 2 league(s), 0 events, openligadb backoff until {}",
                time::iso8601(NOW + 300).unwrap()
            )
        );
        assert_eq!(mock::http_requests().len(), 6);
        assert!(cache::is_fresh("nfl", 20261129));
        assert!(!cache::is_present("ger.3", 20261129));
    }

    #[test]
    fn openligadb_teams_use_getavailableteams_and_reuse_in_run_season() {
        const OLDB_BASE: &str = "http://127.0.0.1:18981";
        const MATCHDATA_BL3: &str = include_str!("../tests/fixtures/openligadb_matchdata_bl3_2026.json");
        const TEAMS_BL3: &str = include_str!("../tests/fixtures/openligadb_teams_bl3_2026.json");

        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{
                "leagues":["ger.3"],
                "days_ahead":1,
                "timezone":"UTC",
                "openligadb_base_url":"{OLDB_BASE}",
                "teams":[{{"league":"ger.3","team":"Fortuna Düsseldorf"}}]
            }}"#
        ));
        let season_url = format!("{OLDB_BASE}/getmatchdata/bl3/2026");
        let teams_url = format!("{OLDB_BASE}/getavailableteams/bl3/2026");
        mock::http_respond(http::Method::Get, &season_url, 200, MATCHDATA_BL3);
        mock::http_respond(http::Method::Get, &teams_url, 200, TEAMS_BL3);

        let report = refresh(&settings).expect("team list and schedule succeed");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 1 events, 1 team schedule(s), 1 team list(s) refreshed");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [season_url.clone(), teams_url.clone()],
            "the schedule reuses the in-run season with no extra request"
        );
        assert_eq!(cache::load_teams("ger.3").map(|teams| teams.len()), Some(7));
        let schedule = cache::load_team_schedule("ger.3", "185").expect("Fortuna schedule cached");
        assert_eq!(schedule.len(), 1);
        assert_eq!(schedule[0].id, "oldb-84745");

        // When only teams are configured (no league in `leagues`), the season is
        // fetched once and shared across all teams of that league.
        mock::reset();
        mock::set_now(NOW);
        let teams_only = configured(&format!(
            r#"{{
                "openligadb_base_url":"{OLDB_BASE}",
                "teams":[
                    {{"league":"ger.3","team":"Fortuna Düsseldorf"}},
                    {{"league":"ger.3","team":"FC Ingolstadt 04"}}
                ]
            }}"#
        ));
        mock::http_respond(http::Method::Get, &teams_url, 200, TEAMS_BL3);
        mock::http_respond(http::Method::Get, &season_url, 200, MATCHDATA_BL3);
        let report = refresh(&teams_only).expect("teams-only refresh succeeds");
        assert_eq!(report, "no league is configured, 2 team schedule(s), 1 team list(s) refreshed");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [teams_url, season_url]
        );
        assert_eq!(cache::load_team_schedule("ger.3", "171").map(|events| events.len()), Some(3));

        // Local-timezone bucketing: 2026-11-29T18:30Z is 2026-11-30 in Asia/Tokyo.
        mock::reset();
        mock::set_now(NOW);
        let tokyo = configured(&format!(
            r#"{{"leagues":["ger.3"],"days_ahead":1,"timezone":"Asia/Tokyo","openligadb_base_url":"{OLDB_BASE}"}}"#
        ));
        mock::http_respond(http::Method::Get, &format!("{OLDB_BASE}/getmatchdata/bl3/2026"), 200, MATCHDATA_BL3);
        refresh(&tokyo).expect("tokyo refresh succeeds");
        assert_eq!(cache::load("ger.3", 20261129), Some(Vec::new()));
        assert_eq!(cache::load("ger.3", 20261130).map(|events| events.len()), Some(1));
    }

    #[test]
    fn openligadb_second_run_with_fresh_days_and_team_schedules_sends_zero_requests() {
        const OLDB_BASE: &str = "http://127.0.0.1:18981";
        const MATCHDATA_BL3: &str = include_str!("../tests/fixtures/openligadb_matchdata_bl3_2026.json");
        const TEAMS_BL3: &str = include_str!("../tests/fixtures/openligadb_teams_bl3_2026.json");

        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{
                "leagues":["ger.3"],
                "days_ahead":1,
                "timezone":"UTC",
                "openligadb_base_url":"{OLDB_BASE}",
                "teams":[{{"league":"ger.3","team":"Fortuna Düsseldorf"}}]
            }}"#
        ));
        let season_url = format!("{OLDB_BASE}/getmatchdata/bl3/2026");
        let teams_url = format!("{OLDB_BASE}/getavailableteams/bl3/2026");
        mock::http_respond(http::Method::Get, &season_url, 200, MATCHDATA_BL3);
        mock::http_respond(http::Method::Get, &teams_url, 200, TEAMS_BL3);

        let first = refresh(&settings).expect("first refresh succeeds");
        assert_eq!(first, "refreshed 5 day(s) of 1 league(s), 1 events, 1 team schedule(s), 1 team list(s) refreshed");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [season_url, teams_url]
        );

        let second = refresh(&settings).expect("fresh second refresh succeeds");
        assert_eq!(
            second,
            "refreshed 0 day(s) of 1 league(s), 0 events, 0 team schedule(s), 0 team list(s) refreshed, 5 already fresh"
        );
        assert_eq!(
            mock::http_requests().iter().skip(2).map(|request| request.url().to_string()).collect::<Vec<_>>(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn openligadb_team_season_failure_is_reported_and_memoized_across_teams() {
        const OLDB_BASE: &str = "http://127.0.0.1:18981";
        const TEAMS_BL3: &str = include_str!("../tests/fixtures/openligadb_teams_bl3_2026.json");

        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{
                "openligadb_base_url":"{OLDB_BASE}",
                "teams":[
                    {{"league":"ger.3","team":"Fortuna Düsseldorf"}},
                    {{"league":"ger.3","team":"FC Ingolstadt 04"}}
                ]
            }}"#
        ));
        let teams_url = format!("{OLDB_BASE}/getavailableteams/bl3/2026");
        let season_url = format!("{OLDB_BASE}/getmatchdata/bl3/2026");
        mock::http_respond(http::Method::Get, &teams_url, 200, TEAMS_BL3);
        for _ in 0..3 {
            mock::http_respond(http::Method::Get, &season_url, 500, "");
        }

        let report = refresh(&settings).expect("team list was cached so run is Ok with failures");
        assert_eq!(
            report,
            "no league is configured, 0 team schedule(s), 1 team list(s) refreshed, failed: ger.3 185, ger.3 171"
        );
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [teams_url, season_url.clone(), season_url.clone(), season_url]
        );
        assert!(!cache::is_team_schedule_present("ger.3", "185"));
        assert!(!cache::is_team_schedule_present("ger.3", "171"));
    }

    #[test]
    fn failed_team_list_is_fetched_and_reported_once_per_league() {
        mock::reset();
        mock::set_now(NOW);
        fresh_standings("nfl");
        let settings = configured(&format!(
            r#"{{
                "espn_base_url":"{BASE}",
                "teams":[
                    {{"league":"nfl","team":"Detroit Lions"}},
                    {{"league":"nfl","team":"Chicago Bears"}}
                ]
            }}"#
        ));
        let teams_url = format!("{BASE}/football/nfl/teams?limit=1000");
        for _ in 0..3 {
            mock::http_respond(http::Method::Get, &teams_url, 500, "");
        }

        let report = refresh(&settings).unwrap_err();
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [teams_url.clone(), teams_url.clone(), teams_url]
        );
        assert_eq!(
            report,
            "no league is configured, 0 team schedule(s), 0 team list(s) refreshed, \
             failed: nfl teams, nfl Detroit Lions: unknown team, nfl Chicago Bears: unknown team"
        );
        assert_eq!(report.matches("nfl teams").count(), 1);
    }

    #[test]
    fn openligadb_403_starts_wait_and_reports_backoff() {
        const OLDB_BASE: &str = "http://127.0.0.1:18981";

        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"leagues":["ger.3"],"days_ahead":1,"timezone":"UTC","openligadb_base_url":"{OLDB_BASE}"}}"#
        ));
        let oldb_url = format!("{OLDB_BASE}/getmatchdata/bl3/2026");
        mock::http_respond(http::Method::Get, &oldb_url, 403, "");

        let report = refresh(&settings).expect("a 403 wait keeps the cache and is no failure");
        assert_eq!(
            report,
            format!(
                "refreshed 0 day(s) of 1 league(s), 0 events, openligadb backoff until {}",
                time::iso8601(NOW + 300).unwrap()
            )
        );
        assert_eq!(mock::http_requests().len(), 1);
    }

    #[test]
    fn mlbstats_refresh_stores_stale_days_and_skips_when_fresh() {
        const MLB_BASE: &str = "http://127.0.0.1:18991";
        const SCHEDULE: &str = include_str!("../tests/fixtures/mlbstats_schedule.json");

        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"leagues":["milb-aaa"],"days_ahead":1,"timezone":"UTC","mlbstats_base_url":"{MLB_BASE}"}}"#
        ));
        for date in ["2026-11-27", "2026-11-28", "2026-11-29", "2026-11-30", "2026-12-01"] {
            mock::http_respond(
                http::Method::Get,
                &format!("{MLB_BASE}/schedule?sportId=11&date={date}&hydrate=teams,venue"),
                200,
                SCHEDULE,
            );
        }

        let report = refresh(&settings).expect("mlbstats refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 15 events");
        let cached = cache::load("milb-aaa", 20261129).expect("today is cached");
        assert_eq!(cached.len(), 3);
        assert_eq!(cached[0].id, "mlbstats-823001");
        assert_eq!(mock::http_requests().len(), 5, "one request per stale day");

        let again = refresh(&settings).expect("fresh days need no fetch");
        assert!(again.contains("5 already fresh"), "{again}");
        assert_eq!(mock::http_requests().len(), 5, "a fresh run sends nothing");
    }

    #[test]
    fn mlbstats_teams_use_the_range_endpoint() {
        const MLB_BASE: &str = "http://127.0.0.1:18991";
        const SCHEDULE: &str = include_str!("../tests/fixtures/mlbstats_schedule.json");
        const TEAMS: &str = include_str!("../tests/fixtures/mlbstats_teams.json");

        mock::reset();
        mock::set_now(NOW);
        let settings = configured(&format!(
            r#"{{"leagues":["milb-aaa"],"days_ahead":1,"timezone":"UTC","mlbstats_base_url":"{MLB_BASE}","teams":[{{"league":"milb-aaa","team":"Toledo Mud Hens"}}]}}"#
        ));
        for date in ["2026-11-27", "2026-11-28", "2026-11-29", "2026-11-30", "2026-12-01"] {
            mock::http_respond(
                http::Method::Get,
                &format!("{MLB_BASE}/schedule?sportId=11&date={date}&hydrate=teams,venue"),
                200,
                SCHEDULE,
            );
        }
        mock::http_respond(http::Method::Get, &format!("{MLB_BASE}/teams?sportId=11"), 200, TEAMS);
        mock::http_respond(
            http::Method::Get,
            &format!(
                "{MLB_BASE}/schedule?sportId=11&startDate=2026-11-21&endDate=2026-12-29&teamId=512&hydrate=teams,venue"
            ),
            200,
            SCHEDULE,
        );

        let report = refresh(&settings).expect("mlbstats team refresh succeeds");
        assert!(report.contains("1 team schedule(s), 1 team list(s) refreshed"), "{report}");
        let schedule = cache::load_team_schedule("milb-aaa", "512").expect("team schedule is cached");
        assert_eq!(schedule.len(), 3);
    }

    #[test]
    fn hockeytech_refresh_buckets_the_season_by_day() {
        const HT_BASE: &str = "http://127.0.0.1:18992";
        const SCHEDULE: &str = include_str!("../tests/fixtures/hockeytech_schedule.json");
        const SEASONS: &str = include_str!("../tests/fixtures/hockeytech_seasons.json");

        mock::reset();
        let now = time::rfc3339_unix("2026-10-16T12:00:00Z").expect("now parses");
        mock::set_now(now);
        let settings = configured(&format!(
            r#"{{"leagues":["echl"],"days_ahead":1,"timezone":"UTC","hockeytech_base_url":"{HT_BASE}"}}"#
        ));
        let key = "2c2b89ea7345cae8";
        mock::http_respond(
            http::Method::Get,
            &format!("{HT_BASE}/?feed=modulekit&key={key}&view=schedule&client_code=echl&fmt=json&lang=en"),
            200,
            SCHEDULE,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{HT_BASE}/?feed=modulekit&key={key}&view=seasons&client_code=echl&fmt=json&lang=en"),
            200,
            SEASONS,
        );

        let report = refresh(&settings).expect("hockeytech refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 3 events");
        assert_eq!(mock::http_requests().len(), 2, "schedule plus seasons, once per run");
        let day16 = cache::load("echl", 20261016).expect("day 16 is cached");
        assert_eq!(day16.len(), 1);
        assert_eq!(day16[0].id, "hockeytech-25493");
        assert_eq!(cache::load("echl", 20261018).expect("day 18 is cached")[0].status.state, StatusState::Postponed);
        assert_eq!(cache::load("echl", 20261014), Some(Vec::new()));
    }

    #[test]
    fn hockeytech_403_starts_the_wait_and_clean_teams_derive_from_the_season() {
        const HT_BASE: &str = "http://127.0.0.1:18992";
        const SCHEDULE: &str = include_str!("../tests/fixtures/hockeytech_schedule.json");
        const TEAMS: &str = include_str!("../tests/fixtures/hockeytech_teams.json");
        const SEASONS: &str = include_str!("../tests/fixtures/hockeytech_seasons.json");

        mock::reset();
        mock::set_now(NOW);
        let key = "2c2b89ea7345cae8";
        let blocked = configured(&format!(
            r#"{{"leagues":["echl"],"days_ahead":1,"timezone":"UTC","hockeytech_base_url":"{HT_BASE}"}}"#
        ));
        mock::http_respond(
            http::Method::Get,
            &format!("{HT_BASE}/?feed=modulekit&key={key}&view=schedule&client_code=echl&fmt=json&lang=en"),
            403,
            "",
        );
        let report = refresh(&blocked).expect("a wait keeps the run ok");
        let until = time::iso8601(NOW + crate::providers::backoff::FIRST_WAIT_SECS).expect("until renders");
        assert_eq!(report, format!("refreshed 0 day(s) of 1 league(s), 0 events, hockeytech backoff until {until}"));
        assert!(!cache::is_present("echl", 20261129), "a refused season caches no day");

        // Team-only config: the season payload builds the team schedule.
        mock::reset();
        let now = time::rfc3339_unix("2026-10-16T12:00:00Z").expect("now parses");
        mock::set_now(now);
        let settings = configured(&format!(
            r#"{{"timezone":"UTC","hockeytech_base_url":"{HT_BASE}","teams":[{{"league":"echl","team":"Trois-Rivieres Lions"}}]}}"#
        ));
        mock::http_respond(
            http::Method::Get,
            &format!("{HT_BASE}/?feed=modulekit&key={key}&view=teamsbyseason&client_code=echl&fmt=json&lang=en"),
            200,
            TEAMS,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{HT_BASE}/?feed=modulekit&key={key}&view=schedule&client_code=echl&fmt=json&lang=en"),
            200,
            SCHEDULE,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{HT_BASE}/?feed=modulekit&key={key}&view=seasons&client_code=echl&fmt=json&lang=en"),
            200,
            SEASONS,
        );

        let report = refresh(&settings).expect("hockeytech team refresh succeeds");
        assert!(report.contains("1 team schedule(s), 1 team list(s) refreshed"), "{report}");
        let schedule = cache::load_team_schedule("echl", "99").expect("team schedule is cached");
        assert_eq!(schedule.len(), 2);
    }

    #[test]
    fn squiggle_refresh_buckets_the_season_by_utc_day_and_skips_when_fresh() {
        const SQ_BASE: &str = "http://127.0.0.1:18994";
        const GAMES: &str = include_str!("../tests/fixtures/squiggle_games.json");
        const TEAMS: &str = include_str!("../tests/fixtures/squiggle_teams.json");

        mock::reset();
        mock::set_now(1_772_699_400);
        let settings = configured(&format!(
            r#"{{"leagues":["afl"],"days_ahead":1,"timezone":"UTC","squiggle_base_url":"{SQ_BASE}"}}"#
        ));
        mock::http_respond(http::Method::Get, &format!("{SQ_BASE}?q=games&year=2026"), 200, GAMES);
        mock::http_respond(http::Method::Get, &format!("{SQ_BASE}?q=teams"), 200, TEAMS);

        let report = refresh(&settings).expect("squiggle refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 1 events");
        assert_eq!(mock::http_requests().len(), 2, "games plus teams, once per run");
        let day5 = cache::load("afl", 20260305).expect("opening day is cached");
        assert_eq!(day5.len(), 1);
        assert_eq!(day5[0].id, "squiggle-38494");
        assert_eq!(cache::load("afl", 20260303), Some(Vec::new()));

        let again = refresh(&settings).expect("fresh days need no fetch");
        assert!(again.contains("5 already fresh"), "{again}");
        assert_eq!(mock::http_requests().len(), 2, "a fresh run sends nothing");
    }

    #[test]
    fn squiggle_team_schedule_derives_from_the_season() {
        const SQ_BASE: &str = "http://127.0.0.1:18994";
        const GAMES: &str = include_str!("../tests/fixtures/squiggle_games.json");
        const TEAMS: &str = include_str!("../tests/fixtures/squiggle_teams.json");

        mock::reset();
        mock::set_now(1_772_699_400);
        let settings = configured(&format!(
            r#"{{"timezone":"UTC","squiggle_base_url":"{SQ_BASE}","teams":[{{"league":"afl","team":"Sydney"}}]}}"#
        ));
        mock::http_respond(http::Method::Get, &format!("{SQ_BASE}?q=teams"), 200, TEAMS);
        mock::http_respond(http::Method::Get, &format!("{SQ_BASE}?q=games&year=2026"), 200, GAMES);
        mock::http_respond(http::Method::Get, &format!("{SQ_BASE}?q=teams"), 200, TEAMS);

        let report = refresh(&settings).expect("squiggle team refresh succeeds");
        assert!(report.contains("1 team schedule(s), 1 team list(s) refreshed"), "{report}");
        let schedule = cache::load_team_schedule("afl", "16").expect("team schedule is cached");
        assert_eq!(schedule.len(), 2);
    }

    #[test]
    fn bellmedia_refresh_buckets_the_range_by_utc_day_and_skips_when_fresh() {
        const BM_BASE: &str = "http://127.0.0.1:18995";
        const COMPETITORS: &str = include_str!("../tests/fixtures/bellmedia_competitors.json");
        const CALENDAR: &str = include_str!("../tests/fixtures/bellmedia_calendar.json");
        const SCHEDULE: &str = include_str!("../tests/fixtures/bellmedia_schedule.json");

        mock::reset();
        let now = time::rfc3339_unix("2026-08-13T12:00:00Z").expect("now parses");
        mock::set_now(now);
        let settings = configured(&format!(
            r#"{{"leagues":["cfl"],"days_ahead":1,"timezone":"UTC","bellmedia_base_url":"{BM_BASE}"}}"#
        ));
        mock::http_respond(
            http::Method::Get,
            &format!("{BM_BASE}/competitor/football/cfl?brand=tsn&lang=en"),
            200,
            COMPETITORS,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{BM_BASE}/leagueCalendar/sports/football/leagues/cfl?brand=tsn&lang=en"),
            200,
            CALENDAR,
        );
        mock::http_respond(
            http::Method::Get,
            &format!(
                "{BM_BASE}/schedule/sports/football/leagues/cfl?brand=tsn&lang=en&grouping=11&nbDaysOrWeeksToShow=1&season=2026"
            ),
            200,
            SCHEDULE,
        );

        let report = refresh(&settings).expect("bellmedia refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 4 events");
        assert_eq!(mock::http_requests().len(), 3, "competitors, calendar and one grouping, once per run");
        let day14 = cache::load("cfl", 20260814).expect("day 14 is cached");
        assert_eq!(day14.len(), 2);
        assert_eq!(day14[0].id, "bellmedia-13419712");
        assert_eq!(cache::load("cfl", 20260815).expect("day 15 is cached")[0].id, "bellmedia-13419714");
        assert_eq!(cache::load("cfl", 20260813), Some(Vec::new()));

        let again = refresh(&settings).expect("fresh days need no fetch");
        assert!(again.contains("5 already fresh"), "{again}");
        assert_eq!(mock::http_requests().len(), 3, "a fresh run sends nothing");
    }

    #[test]
    fn bellmedia_refresh_buckets_by_the_configured_timezone() {
        const BM_BASE: &str = "http://127.0.0.1:18995";
        const COMPETITORS: &str = include_str!("../tests/fixtures/bellmedia_competitors.json");
        const CALENDAR: &str = include_str!("../tests/fixtures/bellmedia_calendar.json");
        const SCHEDULE: &str = include_str!("../tests/fixtures/bellmedia_schedule.json");

        mock::reset();
        let now = time::rfc3339_unix("2026-08-13T12:00:00Z").expect("now parses");
        mock::set_now(now);
        let settings = configured(&format!(
            r#"{{"leagues":["cfl"],"days_ahead":1,"timezone":"Europe/Berlin","bellmedia_base_url":"{BM_BASE}"}}"#
        ));
        mock::http_respond(
            http::Method::Get,
            &format!("{BM_BASE}/competitor/football/cfl?brand=tsn&lang=en"),
            200,
            COMPETITORS,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{BM_BASE}/leagueCalendar/sports/football/leagues/cfl?brand=tsn&lang=en"),
            200,
            CALENDAR,
        );
        mock::http_respond(
            http::Method::Get,
            &format!(
                "{BM_BASE}/schedule/sports/football/leagues/cfl?brand=tsn&lang=en&grouping=11&nbDaysOrWeeksToShow=1&season=2026"
            ),
            200,
            SCHEDULE,
        );

        let report = refresh(&settings).expect("bellmedia refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 3 events");
        // 2026-08-14T23:30Z is already 2026-08-15 in Berlin; the cancelled
        // game at 22:00Z on the 15th falls outside the window there.
        let day15 = cache::load("cfl", 20260815).expect("day 15 is cached");
        assert_eq!(day15.len(), 2);
        assert_eq!(day15[0].id, "bellmedia-13419713");
        assert_eq!(cache::load("cfl", 20260814).expect("day 14 is cached").len(), 1);
    }

    #[test]
    fn bellmedia_team_schedule_derives_from_the_range() {
        const BM_BASE: &str = "http://127.0.0.1:18995";
        const COMPETITORS: &str = include_str!("../tests/fixtures/bellmedia_competitors.json");
        const CALENDAR: &str = include_str!("../tests/fixtures/bellmedia_calendar.json");
        const SCHEDULE: &str = include_str!("../tests/fixtures/bellmedia_schedule.json");

        mock::reset();
        let now = time::rfc3339_unix("2026-08-13T12:00:00Z").expect("now parses");
        mock::set_now(now);
        let settings = configured(&format!(
            r#"{{"timezone":"UTC","bellmedia_base_url":"{BM_BASE}","teams":[{{"league":"cfl","team":"BC Lions"}}]}}"#
        ));
        mock::http_respond(
            http::Method::Get,
            &format!("{BM_BASE}/competitor/football/cfl?brand=tsn&lang=en"),
            200,
            COMPETITORS,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{BM_BASE}/leagueCalendar/sports/football/leagues/cfl?brand=tsn&lang=en"),
            200,
            CALENDAR,
        );
        for grouping in ["11", "12"] {
            let body = if grouping == "11" { SCHEDULE } else { "{}" };
            mock::http_respond(
                http::Method::Get,
                &format!(
                    "{BM_BASE}/schedule/sports/football/leagues/cfl?brand=tsn&lang=en&grouping={grouping}&nbDaysOrWeeksToShow=1&season=2026"
                ),
                200,
                body,
            );
        }

        let report = refresh(&settings).expect("bellmedia team refresh succeeds");
        assert!(report.contains("1 team schedule(s), 1 team list(s) refreshed"), "{report}");
        assert_eq!(mock::http_requests().len(), 4, "competitors once, calendar once, two groupings");
        let schedule = cache::load_team_schedule("cfl", "93775").expect("team schedule is cached");
        assert_eq!(schedule.len(), 3);
    }

    #[test]
    fn bellmedia_403_starts_the_wait_and_caches_no_day() {
        const BM_BASE: &str = "http://127.0.0.1:18995";
        const COMPETITORS: &str = include_str!("../tests/fixtures/bellmedia_competitors.json");

        mock::reset();
        mock::set_now(NOW);
        let settings =
            configured(&format!(r#"{{"leagues":["cfl"],"timezone":"UTC","bellmedia_base_url":"{BM_BASE}"}}"#));
        mock::http_respond(
            http::Method::Get,
            &format!("{BM_BASE}/competitor/football/cfl?brand=tsn&lang=en"),
            200,
            COMPETITORS,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{BM_BASE}/leagueCalendar/sports/football/leagues/cfl?brand=tsn&lang=en"),
            403,
            "",
        );

        let report = refresh(&settings).expect("a wait keeps the run ok");
        let until = time::iso8601(NOW + crate::providers::backoff::FIRST_WAIT_SECS).expect("until renders");
        assert_eq!(report, format!("refreshed 0 day(s) of 1 league(s), 0 events, bellmedia backoff until {until}"));
        assert!(!cache::is_present("cfl", 20261129), "a refused range caches no day");
    }

    #[test]
    fn nascar_refresh_stores_the_weekend_under_every_covered_day() {
        const NC_BASE: &str = "http://127.0.0.1:18993";
        const CUP: &str = include_str!("../tests/fixtures/nascar_cup.json");

        mock::reset();
        let now = time::rfc3339_unix("2026-02-01T12:00:00Z").expect("now parses");
        mock::set_now(now);
        let settings = configured(&format!(
            r#"{{"leagues":["nascar-cup"],"days_ahead":1,"timezone":"UTC","nascar_base_url":"{NC_BASE}"}}"#
        ));
        mock::http_respond(http::Method::Get, &format!("{NC_BASE}/2026/1/race_list_basic.json"), 200, CUP);

        let report = refresh(&settings).expect("nascar refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 2 events");
        assert_eq!(mock::http_requests().len(), 1, "one season request per run");
        for day in [20260201, 20260202] {
            let cached = cache::load("nascar-cup", day).expect("covered day is cached");
            assert_eq!(cached.len(), 1, "day {day}");
            assert_eq!(cached[0].id, "nascar-5593");
            assert_eq!(cached[0].sessions.len(), 3, "the race segments ride along");
        }
        assert_eq!(cache::load("nascar-cup", 20260130), Some(Vec::new()));
    }

    #[test]
    fn jolpica_refresh_stores_multiday_weekend_bounds_roster_and_isolates_backoff() {
        const JOLPICA_BASE: &str = "http://127.0.0.1:18982";
        const RACES_2026: &str = include_str!("../tests/fixtures/jolpica_races_2026.json");
        const QUALIFYING_1: &str = include_str!("../tests/fixtures/jolpica_qualifying_2026_1.json");
        const STANDINGS_2026: &str = include_str!("../tests/fixtures/jolpica_driverstandings_2026.json");

        mock::reset();
        mock::set_now(NOW); // 2026-11-29T12:00Z: Qatar GP weekend spans 20261127..=20261129; rounds 1 & 2 are outside window.
        let settings = configured(&format!(
            r#"{{"leagues":["f1-jolpica"],"days_ahead":1,"timezone":"UTC","jolpica_base_url":"{JOLPICA_BASE}"}}"#
        ));
        let races_url = format!("{JOLPICA_BASE}/2026/races.json");
        let qual_22_url = format!("{JOLPICA_BASE}/2026/22/qualifying.json");
        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        mock::http_respond(http::Method::Get, &qual_22_url, 200, QUALIFYING_1);

        let report = refresh(&settings).expect("jolpica refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 3 events");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [races_url.clone(), qual_22_url.clone()],
            "only the in-window race (round 22) triggers qualifying/roster; out-of-window rounds 1 & 2 make 0 calls"
        );
        for day in [20261127, 20261128, 20261129] {
            let cached = cache::load("f1-jolpica", day).expect("weekend day cached");
            assert_eq!(cached.len(), 1, "day {day} holds Qatar GP");
            assert_eq!(cached[0].id, "jolpica-2026-22");
            let race = cached[0].sessions.iter().find(|s| s.code == "race").unwrap();
            assert_eq!(race.results.len(), 3, "pre-race roster populated from qualifying grid");
            assert!(race.results.iter().all(|row| row.position.is_none()));
        }
        assert_eq!(cache::load("f1-jolpica", 20261130), Some(Vec::new()));

        // Fresh window skips all HTTP calls.
        let again = refresh(&settings).expect("fresh window costs no request");
        assert_eq!(again, "refreshed 0 day(s) of 1 league(s), 0 events, 5 already fresh");
        assert_eq!(mock::http_requests().len(), 2);

        // Pre-weekend run falls back to driverstandings once per season.
        mock::reset();
        let before_qatar = time::rfc3339_unix("2026-11-26T12:00:00Z").unwrap();
        mock::set_now(before_qatar);
        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        let standings_url = format!("{JOLPICA_BASE}/2026/driverstandings.json");
        mock::http_respond(http::Method::Get, &standings_url, 200, STANDINGS_2026);
        let pre = refresh(&settings).expect("pre-weekend refresh succeeds");
        assert_eq!(pre, "refreshed 5 day(s) of 1 league(s), 2 events");
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url().to_string()).collect::<Vec<_>>(),
            [races_url.clone(), standings_url]
        );

        // Single 403 on Jolpica isolates backoff to jolpica:backoff while ESPN still runs.
        mock::reset();
        mock::set_now(NOW);
        let mixed = configured(&format!(
            r#"{{"leagues":["nfl","f1-jolpica"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}","jolpica_base_url":"{JOLPICA_BASE}"}}"#
        ));
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &url(day), 200, "{}");
        }
        mock::http_respond(http::Method::Get, &races_url, 403, "");
        let mixed_report = refresh(&mixed).expect("jolpica 403 does not block espn");
        assert_eq!(
            mixed_report,
            format!(
                "refreshed 5 day(s) of 2 league(s), 0 events, jolpica backoff until {}",
                time::iso8601(NOW + 300).unwrap()
            )
        );
        assert!(cache::is_fresh("nfl", 20261129));
        assert!(!cache::is_present("f1-jolpica", 20261129));
    }

    #[test]
    fn jolpica_results_failure_uses_short_retry_ttl_and_preserves_final_status() {
        const JOLPICA_BASE: &str = "http://127.0.0.1:18982";
        const RACES_2026: &str = include_str!("../tests/fixtures/jolpica_races_2026.json");
        const QUALIFYING_1: &str = include_str!("../tests/fixtures/jolpica_qualifying_2026_1.json");
        const RESULTS_1: &str = include_str!("../tests/fixtures/jolpica_results_2026_1.json");

        mock::reset();
        let after_r1 = time::rfc3339_unix("2026-03-09T12:00:00Z").unwrap();
        mock::set_now(after_r1);
        let settings = configured(&format!(
            r#"{{"leagues":["f1-jolpica"],"days_ahead":1,"timezone":"UTC","jolpica_base_url":"{JOLPICA_BASE}"}}"#
        ));
        let races_url = format!("{JOLPICA_BASE}/2026/races.json");
        let qual_1_url = format!("{JOLPICA_BASE}/2026/1/qualifying.json");
        let results_1_url = format!("{JOLPICA_BASE}/2026/1/results.json");

        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        mock::http_respond(http::Method::Get, &qual_1_url, 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &results_1_url, 404, "");

        let report = refresh(&settings).expect("results failure keeps calendar fallback");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 2 events");
        for day in [20260307, 20260308] {
            assert!(cache::is_fresh("f1-jolpica", day));
            let events = cache::load("f1-jolpica", day).expect("affected day is cached");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].status.state, StatusState::Final);
            assert_eq!(events[0].race_laps, None);
        }

        // Affected past days expire after the short open-past TTL rather than 30 days.
        mock::advance(i64::from(cache::TTL_PAST_OPEN_SECS));
        assert!(!cache::is_fresh("f1-jolpica", 20260307));
        assert!(!cache::is_fresh("f1-jolpica", 20260308));

        // Once results succeed on retry, those past days settle with the 30-day TTL.
        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        mock::http_respond(http::Method::Get, &qual_1_url, 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &results_1_url, 200, RESULTS_1);
        let retry = refresh(&settings).expect("retry settles affected days");
        assert_eq!(retry, "refreshed 3 day(s) of 1 league(s), 2 events, 2 already fresh");
        let settled = cache::load("f1-jolpica", 20260308).expect("retried day is cached");
        assert_eq!(settled[0].race_laps, Some(58));

        mock::advance(i64::from(cache::TTL_PAST_OPEN_SECS));
        assert!(cache::is_fresh("f1-jolpica", 20260307));
        assert!(cache::is_fresh("f1-jolpica", 20260308));
    }

    #[test]
    fn jolpica_budget_stop_mid_enrichment_does_not_cache_unfinished_season() {
        const JOLPICA_BASE: &str = "http://127.0.0.1:18982";
        const RACES_2026: &str = include_str!("../tests/fixtures/jolpica_races_2026.json");

        mock::reset();
        let after_r1 = time::rfc3339_unix("2026-03-09T12:00:00Z").unwrap();
        mock::set_now(after_r1);
        let deadline = after_r1 + 10;
        let provider = jolpica::Provider::new(JOLPICA_BASE);
        mock::http_respond(http::Method::Get, &format!("{JOLPICA_BASE}/2026/races.json"), 200, RACES_2026);

        let today = time::date_of_key(20260309).unwrap();
        let mut failures = Vec::new();
        let outcome = refresh_jolpica_league(
            &provider,
            "f1-jolpica",
            today,
            1,
            &chrono_tz::Tz::UTC,
            deadline,
            &mut failures,
            |entry, now, race_deadline, roster| {
                mock::set_now(race_deadline);
                provider.enrich_race(entry, now, race_deadline, roster)
            },
        );
        assert!(outcome.stopped);
        assert_eq!(outcome.refreshed, 0);
        assert_eq!(outcome.stored_events, 0);
        assert!(failures.is_empty());
        for day in [20260307, 20260308, 20260309, 20260310, 20260311] {
            assert!(!cache::is_present("f1-jolpica", day), "unfinished season day {day} must not be cached");
        }

        // Full run report when budget expires before season fetch.
        mock::reset();
        mock::set_now(after_r1);
        let settings = configured(&format!(
            r#"{{"leagues":["f1-jolpica"],"days_ahead":1,"timezone":"UTC","jolpica_base_url":"{JOLPICA_BASE}"}}"#
        ));
        let report =
            refresh_run(&settings, after_r1 - FETCH_BUDGET_SECS + RUN_RESERVE_SECS).expect("budget stop is Ok");
        assert_eq!(report, "refreshed 0 day(s) of 1 league(s), 0 events, stopped at the run budget");
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn jolpica_results_failed_preserves_cached_classification_and_replaces_on_recovery() {
        const JOLPICA_BASE: &str = "http://127.0.0.1:18982";
        const RACES_2026: &str = include_str!("../tests/fixtures/jolpica_races_2026.json");
        const QUALIFYING_1: &str = include_str!("../tests/fixtures/jolpica_qualifying_2026_1.json");
        const RESULTS_1: &str = include_str!("../tests/fixtures/jolpica_results_2026_1.json");

        mock::reset();
        // Run 1 on race day evening (today = 2026-03-08, 30-min today TTL): full classification cached.
        let race_evening = time::rfc3339_unix("2026-03-08T12:00:00Z").unwrap();
        mock::set_now(race_evening);
        let settings = configured(&format!(
            r#"{{"leagues":["f1-jolpica"],"days_ahead":1,"timezone":"UTC","jolpica_base_url":"{JOLPICA_BASE}"}}"#
        ));
        let races_url = format!("{JOLPICA_BASE}/2026/races.json");
        let qual_1_url = format!("{JOLPICA_BASE}/2026/1/qualifying.json");
        let results_1_url = format!("{JOLPICA_BASE}/2026/1/results.json");

        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        mock::http_respond(http::Method::Get, &qual_1_url, 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &results_1_url, 200, RESULTS_1);
        refresh(&settings).expect("initial enrichment succeeds");
        let initial = cache::load("f1-jolpica", 20260308).expect("race day cached");
        assert_eq!(initial[0].race_laps, Some(58));
        let initial_race = initial[0].sessions.iter().find(|s| s.code == "race").unwrap();
        assert_eq!(initial_race.results[0].driver_name, "George Russell");
        assert_eq!(initial_race.results[0].position, Some(1));

        // Run 2 on the next day: 2026-03-08 expired (had today TTL). Results fetch fails (404),
        // so qualifying falls back to pre-race roster in enrich_race; task preserves cached
        // classification and lap count while keeping the short retry TTL.
        let next_day = time::rfc3339_unix("2026-03-09T12:00:00Z").unwrap();
        mock::set_now(next_day);
        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        mock::http_respond(http::Method::Get, &qual_1_url, 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &results_1_url, 404, "");
        refresh(&settings).expect("failed re-enrichment keeps cached classification");
        let cached = cache::load("f1-jolpica", 20260308).expect("re-fetched day cached");
        assert_eq!(cached[0].race_laps, Some(58), "lap count preserved on re-fetched day");
        let race = cached[0].sessions.iter().find(|s| s.code == "race").unwrap();
        assert_eq!(race.results[0].driver_name, "George Russell");
        assert_eq!(race.results[0].position, Some(1), "classified race result preserved on re-fetched day");
        assert!(cache::is_fresh("f1-jolpica", 20260308));
        mock::advance(i64::from(cache::TTL_PAST_OPEN_SECS) - 1);
        assert!(cache::is_fresh("f1-jolpica", 20260308));
        mock::advance(1);
        assert!(!cache::is_fresh("f1-jolpica", 20260308));

        // Run 3 succeeds with updated race classification (57 laps, different winner) and replaces cache.
        let updated_results = serde_json::json!({
            "MRData": {
                "RaceTable": {
                    "Races": [{
                        "season": "2026",
                        "round": "1",
                        "Results": [{
                            "position": "1",
                            "grid": "2",
                            "laps": "57",
                            "points": "25",
                            "status": "Finished",
                            "Driver": { "givenName": "Charles", "familyName": "Leclerc" },
                            "Constructor": { "name": "Ferrari" }
                        }]
                    }]
                }
            }
        })
        .to_string();
        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        mock::http_respond(http::Method::Get, &qual_1_url, 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &results_1_url, 200, updated_results);
        refresh(&settings).expect("recovery replaces cached classification");
        let recovered = cache::load("f1-jolpica", 20260308).expect("recovered day cached");
        assert_eq!(recovered[0].race_laps, Some(57));
        let race = recovered[0].sessions.iter().find(|s| s.code == "race").unwrap();
        assert_eq!(race.results.len(), 1);
        assert_eq!(race.results[0].driver_name, "Charles Leclerc");
        assert_eq!(race.results[0].position, Some(1));
        mock::advance(i64::from(cache::TTL_PAST_OPEN_SECS));
        assert!(cache::is_fresh("f1-jolpica", 20260308));
    }

    #[test]
    fn jolpica_invalid_races_payload_skips_empty_day_caching_unlike_empty_array() {
        const JOLPICA_BASE: &str = "http://127.0.0.1:18982";

        mock::reset();
        let after_r1 = time::rfc3339_unix("2026-03-09T12:00:00Z").unwrap();
        mock::set_now(after_r1);
        let settings = configured(&format!(
            r#"{{"leagues":["f1-jolpica"],"days_ahead":1,"timezone":"UTC","jolpica_base_url":"{JOLPICA_BASE}"}}"#
        ));
        let races_url = format!("{JOLPICA_BASE}/2026/races.json");

        mock::http_respond(http::Method::Get, &races_url, 200, r#"{"MRData":{}}"#);
        let err = refresh(&settings).unwrap_err();
        assert_eq!(err, "refreshed 0 day(s) of 1 league(s), 0 events, failed: f1-jolpica 2026");
        for day in [20260307, 20260308, 20260309, 20260310, 20260311] {
            assert!(!cache::is_present("f1-jolpica", day), "malformed races payload must not cache day {day}");
        }

        mock::http_respond(http::Method::Get, &races_url, 200, r#"{"MRData":{"RaceTable":{"Races":[]}}}"#);
        let ok = refresh(&settings).expect("valid empty season caches window days");
        assert_eq!(ok, "refreshed 5 day(s) of 1 league(s), 0 events");
        assert_eq!(cache::load("f1-jolpica", 20260308), Some(Vec::new()));
    }

    #[test]
    fn jolpica_qualifying_failure_and_enrich_err_preserve_cached_sessions_and_short_ttl() {
        const JOLPICA_BASE: &str = "http://127.0.0.1:18982";
        const RACES_2026: &str = include_str!("../tests/fixtures/jolpica_races_2026.json");
        const QUALIFYING_1: &str = include_str!("../tests/fixtures/jolpica_qualifying_2026_1.json");
        const RESULTS_1: &str = include_str!("../tests/fixtures/jolpica_results_2026_1.json");

        mock::reset();
        let race_evening = time::rfc3339_unix("2026-03-08T12:00:00Z").unwrap();
        mock::set_now(race_evening);
        let settings = configured(&format!(
            r#"{{"leagues":["f1-jolpica"],"days_ahead":1,"timezone":"UTC","jolpica_base_url":"{JOLPICA_BASE}"}}"#
        ));
        let races_url = format!("{JOLPICA_BASE}/2026/races.json");
        let qual_1_url = format!("{JOLPICA_BASE}/2026/1/qualifying.json");
        let results_1_url = format!("{JOLPICA_BASE}/2026/1/results.json");

        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        mock::http_respond(http::Method::Get, &qual_1_url, 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &results_1_url, 200, RESULTS_1);
        refresh(&settings).expect("initial enrichment succeeds");

        // Next day: 2026-03-08 expired; qualifying returns 404 while race results succeed.
        let next_day = time::rfc3339_unix("2026-03-09T12:00:00Z").unwrap();
        mock::set_now(next_day);
        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        mock::http_respond(http::Method::Get, &qual_1_url, 404, "");
        mock::http_respond(http::Method::Get, &results_1_url, 200, RESULTS_1);
        refresh(&settings).expect("qualifying failure preserves cached qualifying grid");

        let preserved = cache::load("f1-jolpica", 20260308).expect("day cached");
        assert_eq!(preserved[0].race_laps, Some(58));
        assert_eq!(preserved[0].sessions.iter().find(|s| s.code == "qualifying").unwrap().results.len(), 3);
        assert_eq!(preserved[0].sessions.iter().find(|s| s.code == "race").unwrap().results[0].position, Some(1));
        mock::advance(i64::from(cache::TTL_PAST_OPEN_SECS) - 1);
        assert!(cache::is_fresh("f1-jolpica", 20260308));
        mock::advance(1);
        assert!(!cache::is_fresh("f1-jolpica", 20260308));

        // Non-backoff Err from enrich also preserves cached classifications and keeps short TTL.
        let provider = jolpica::Provider::new(JOLPICA_BASE);
        mock::http_respond(http::Method::Get, &races_url, 200, RACES_2026);
        let today = time::date_of_key(20260309).unwrap();
        let mut failures = Vec::new();
        let outcome = refresh_jolpica_league(
            &provider,
            "f1-jolpica",
            today,
            1,
            &chrono_tz::Tz::UTC,
            clock::now_unix() + 1000,
            &mut failures,
            |_entry, _now, _deadline, _roster| Err(jolpica::Error::InvalidPayload("injected error".to_string())),
        );
        assert!(!outcome.stopped);
        assert!(failures.is_empty());
        let after_err = cache::load("f1-jolpica", 20260308).expect("day still cached");
        assert_eq!(after_err[0].race_laps, Some(58));
        assert_eq!(after_err[0].sessions.iter().find(|s| s.code == "qualifying").unwrap().results.len(), 3);
        assert_eq!(after_err[0].sessions.iter().find(|s| s.code == "race").unwrap().results[0].position, Some(1));
        mock::advance(i64::from(cache::TTL_PAST_OPEN_SECS) - 1);
        assert!(cache::is_fresh("f1-jolpica", 20260308));
        mock::advance(1);
        assert!(!cache::is_fresh("f1-jolpica", 20260308));
    }

    #[test]
    fn thesportsdb_refresh_fetches_stale_days_merges_capped_team_lists_and_skips_fresh() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";
        const EVENTS_4589: &str = include_str!("../tests/fixtures/thesportsdb_eventsday_4589_2026_03_01.json");
        const TEAMS_4589: &str = include_str!("../tests/fixtures/thesportsdb_teams_rfl_championship.json");

        mock::reset();
        let secret = "secret-key-77";
        let mar1 = time::rfc3339_unix("2026-03-01T12:00:00Z").unwrap();
        mock::set_now(mar1);

        let settings = configured(&format!(
            r#"{{
                "leagues":["rfl-championship"],
                "days_ahead":1,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "thesportsdb_api_key":"{secret}",
                "teams":[
                    {{"league":"rfl-championship","team":"Oldham RLFC"}},
                    {{"league":"rfl-championship","team":"BAR"}}
                ]
            }}"#
        ));

        for (day_str, body) in [
            ("2026-02-27", r#"{"events":null}"#),
            ("2026-02-28", r#"{"events":null}"#),
            ("2026-03-01", EVENTS_4589),
            ("2026-03-02", r#"{"events":null}"#),
            ("2026-03-03", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/{secret}/eventsday.php?d={day_str}&l=4589"),
                200,
                body,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/{secret}/eventsround.php?id=4589&r=5&s=2026"),
            200,
            EVENTS_4589,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/{secret}/eventsround.php?id=4589&r=6&s=2026"),
            200,
            r#"{"events":null}"#,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/{secret}/search_all_teams.php?l=English%20RFL%20Championship"),
            200,
            TEAMS_4589,
        );

        let report = refresh(&settings).expect("thesportsdb refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 3 events, 2 team schedule(s), 1 team list(s) refreshed");
        assert_eq!(mock::http_requests().len(), 8, "5 window days + round 5 completion + 1 team list + round 6 stop");

        let cached_teams = cache::load_teams("rfl-championship").expect("team list cached");
        assert_eq!(cached_teams.len(), 12, "10 search_all_teams rows merged with 2 uncapped event teams");
        let oldham_sched = cache::load_team_schedule("rfl-championship", "137538").expect("Oldham schedule cached");
        assert_eq!(oldham_sched.len(), 1);
        assert_eq!(oldham_sched[0].id, "tsdb-2396369");
        let barrow_sched = cache::load_team_schedule("rfl-championship", "140438").expect("Barrow schedule cached");
        assert_eq!(barrow_sched.len(), 1);
        assert_eq!(barrow_sched[0].id, "tsdb-2396370");

        // Second run while every day, team list, and team schedule are fresh sends zero HTTP requests.
        let second = refresh(&settings).expect("fresh second run succeeds");
        assert_eq!(
            second,
            "refreshed 0 day(s) of 1 league(s), 0 events, 0 team schedule(s), 0 team list(s) refreshed, 5 already fresh"
        );
        assert_eq!(mock::http_requests().len(), 8);
        assert!(mock::logs().iter().all(|entry| !entry.message.contains(secret)));
    }

    #[test]
    fn thesportsdb_backoff_and_budget_isolate_from_espn_and_never_leak_api_key() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";

        mock::reset();
        mock::set_now(NOW);
        let secret = "secret-key-88";
        for day in FETCHED_DAYS {
            mock::http_respond(http::Method::Get, &url(day), 200, "{}");
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/{secret}/eventsday.php?d=2026-11-27&l=4415"),
            403,
            "",
        );

        let mixed = configured(&format!(
            r#"{{"leagues":["nfl","super-league"],"days_ahead":1,"timezone":"UTC","espn_base_url":"{BASE}","thesportsdb_base_url":"{TSDB_BASE}","thesportsdb_api_key":"{secret}"}}"#
        ));
        let report = refresh(&mixed).expect("thesportsdb 403 does not block espn");
        let expected_until = time::iso8601(NOW + crate::providers::backoff::FIRST_WAIT_SECS).unwrap();
        assert_eq!(
            report,
            format!("refreshed 5 day(s) of 2 league(s), 0 events, thesportsdb backoff until {expected_until}")
        );
        assert!(!report.contains(secret));
        assert!(mock::logs().iter().all(|entry| !entry.message.contains(secret)));
        assert!(!cache::is_present("super-league", 20261127));
        assert!(cache::is_fresh("nfl", 20261129));

        // Run budget deadline stops before sending any request.
        mock::reset();
        mock::set_now(NOW);
        let single = configured(&format!(
            r#"{{"leagues":["super-league"],"days_ahead":1,"timezone":"UTC","thesportsdb_base_url":"{TSDB_BASE}"}}"#
        ));
        let stopped = refresh_run(&single, NOW - FETCH_BUDGET_SECS + RUN_RESERVE_SECS).expect("budget stop is Ok");
        assert_eq!(stopped, "refreshed 0 day(s) of 1 league(s), 0 events, stopped at the run budget");
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn thesportsdb_failed_day_fetch_skips_caching_empty_team_schedule_and_reports_failure() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";
        const TEAMS_4589: &str = include_str!("../tests/fixtures/thesportsdb_teams_rfl_championship.json");

        mock::reset();
        let mar1 = time::rfc3339_unix("2026-03-01T12:00:00Z").unwrap();
        mock::set_now(mar1);

        for day_str in ["2026-02-27", "2026-02-28", "2026-03-01", "2026-03-02", "2026-03-03"] {
            let day_url = format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4589");
            for _ in 0..crate::providers::HTTP_MAX_ATTEMPTS {
                mock::http_respond(http::Method::Get, &day_url, 503, "");
            }
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20RFL%20Championship"),
            200,
            TEAMS_4589,
        );

        let settings = configured(&format!(
            r#"{{
                "leagues":["rfl-championship"],
                "days_ahead":1,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"rfl-championship","team":"BAR"}}]
            }}"#
        ));

        let report = refresh(&settings).expect("200 team list keeps run Ok while reporting failed days");
        assert_eq!(
            report,
            "refreshed 0 day(s) of 1 league(s), 0 events, 0 team schedule(s), 1 team list(s) refreshed, failed: rfl-championship 20260227, rfl-championship 20260228, rfl-championship 20260301, +2 more"
        );
        assert_eq!(cache::load_team_schedule("rfl-championship", "140438"), None);
        assert!(
            !mock::kv_snapshot().keys().any(|key| key.starts_with("team:")),
            "no team schedule key may be cached when day fetches failed"
        );
        assert!(cache::load_teams("rfl-championship").is_some(), "the 200 team list is still cached");
    }

    #[test]
    fn thesportsdb_team_only_league_counts_days_and_skips_schedule_on_day_failure() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";
        const EVENTS_4589: &str = include_str!("../tests/fixtures/thesportsdb_eventsday_4589_2026_03_01.json");
        const TEAMS_4589: &str = include_str!("../tests/fixtures/thesportsdb_teams_rfl_championship.json");

        // Team-only league with 503 day fetches in refresh_thesportsdb_teams stores no team schedule.
        mock::reset();
        let mar1 = time::rfc3339_unix("2026-03-01T12:00:00Z").unwrap();
        mock::set_now(mar1);
        for day_str in ["2026-02-27", "2026-02-28", "2026-03-01", "2026-03-02", "2026-03-03"] {
            let day_url = format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4589");
            for _ in 0..crate::providers::HTTP_MAX_ATTEMPTS {
                mock::http_respond(http::Method::Get, &day_url, 503, "");
            }
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20RFL%20Championship"),
            200,
            TEAMS_4589,
        );
        let team_only = configured(&format!(
            r#"{{
                "leagues":[],
                "days_ahead":1,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"rfl-championship","team":"BAR"}}]
            }}"#
        ));
        let failed_report = refresh(&team_only).expect("200 team list keeps run Ok while reporting failed days");
        assert_eq!(
            failed_report,
            "no league is configured, 0 team schedule(s), 1 team list(s) refreshed, failed: rfl-championship 20260227, rfl-championship 20260228, rfl-championship 20260301, +2 more"
        );
        assert!(!mock::kv_snapshot().keys().any(|key| key.starts_with("team:")));

        // Team-only league with 200 days counts refreshed days and stored events via store_day_cached.
        mock::reset();
        mock::set_now(mar1);
        for day in [20260227, 20260228, 20260301, 20260302, 20260303] {
            cache::store("nfl", day, &[], cache::TTL_SCHEDULE_SECS).unwrap();
        }
        for (day_str, body) in [
            ("2026-02-27", r#"{"events":null}"#),
            ("2026-02-28", r#"{"events":null}"#),
            ("2026-03-01", EVENTS_4589),
            ("2026-03-02", r#"{"events":null}"#),
            ("2026-03-03", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4589"),
                200,
                body,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4589&r=5&s=2026"),
            200,
            EVENTS_4589,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4589&r=6&s=2026"),
            200,
            r#"{"events":null}"#,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20RFL%20Championship"),
            200,
            TEAMS_4589,
        );
        let mixed_team_only = configured(&format!(
            r#"{{
                "leagues":["nfl"],
                "days_ahead":1,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"rfl-championship","team":"BAR"}}]
            }}"#
        ));
        let ok_report = refresh(&mixed_team_only).expect("team-only refresh succeeds");
        assert_eq!(
            ok_report,
            "refreshed 5 day(s) of 1 league(s), 3 events, 1 team schedule(s), 1 team list(s) refreshed, 5 already fresh"
        );
        assert_eq!(cache::load_team_schedule("rfl-championship", "140438").map(|evs| evs.len()), Some(1));
    }

    fn tsdb_event_json(
        id: &str,
        home_id: &str,
        home: &str,
        away_id: &str,
        away: &str,
        round: i64,
        ts: &str,
    ) -> serde_json::Value {
        let date_str = ts.split_once('T').map_or(ts, |(date, _)| date);
        serde_json::json!({
            "idEvent": id,
            "strEvent": format!("{home} vs {away}"),
            "idHomeTeam": home_id,
            "idAwayTeam": away_id,
            "strHomeTeam": home,
            "strAwayTeam": away,
            "intRound": round.to_string(),
            "strSeason": "2026",
            "strTimestamp": ts,
            "dateEvent": date_str,
            "strTime": "14:00:00",
            "strStatus": "NS",
            "strPostponed": "no",
            "idLeague": "4415"
        })
    }

    #[test]
    fn thesportsdb_capped_day_completes_from_round_and_caches_round_per_run() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";
        const EVENTS_4415: &str = include_str!("../tests/fixtures/thesportsdb_eventsday_4415_2026_07_04.json");
        const ROUND_4415_17: &str = include_str!("../tests/fixtures/thesportsdb_eventsround_4415_2026_17.json");

        mock::reset();
        let jul4 = time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap();
        mock::set_now(jul4);

        // Build a capped 3-event day payload for 2026-07-05 in round 17 whose name differs
        // from the round copy fetched earlier in the run: the later day answer keeps its copy.
        let jul5_capped = serde_json::json!({
            "events": [
                {
                    "idEvent": "2395957",
                    "strEvent": "Stale Day Name",
                    "idHomeTeam": "135219",
                    "idAwayTeam": "135211",
                    "strHomeTeam": "Wakefield Trinity Wildcats",
                    "strAwayTeam": "Castleford Tigers",
                    "intRound": "17",
                    "strSeason": "2026",
                    "strTimestamp": "2026-07-05T11:30:00",
                    "dateEvent": "2026-07-05",
                    "strStatus": "NS"
                },
                tsdb_event_json("2395958", "135216", "Leeds Rhinos", "137398", "Bradford Bulls", 17, "2026-07-05T14:00:00"),
                tsdb_event_json("2395959", "135222", "Wigan Warriors", "135218", "St Helens", 17, "2026-07-05T16:30:00")
            ]
        })
        .to_string();

        for (day_str, body) in [
            ("2026-07-02", r#"{"events":null}"#),
            ("2026-07-03", r#"{"events":null}"#),
            ("2026-07-04", EVENTS_4415),
            ("2026-07-05", jul5_capped.as_str()),
            ("2026-07-06", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                200,
                body,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=17&s=2026"),
            200,
            ROUND_4415_17,
        );

        let settings = configured(&format!(
            r#"{{"leagues":["super-league"],"days_ahead":1,"timezone":"UTC","thesportsdb_base_url":"{TSDB_BASE}"}}"#
        ));
        let report = refresh(&settings).expect("capped day completion succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 7 events");

        let day4 = cache::load("super-league", 20260704).expect("jul 4 cached");
        assert_eq!(day4.len(), 4);
        assert_eq!(
            day4.iter().map(|ev| ev.id.as_str()).collect::<Vec<_>>(),
            ["tsdb-2395953", "tsdb-2395954", "tsdb-2395955", "tsdb-2395956"]
        );

        let day5 = cache::load("super-league", 20260705).expect("jul 5 cached");
        assert_eq!(day5.len(), 3);
        assert_eq!(day5[0].name, "Stale Day Name", "the later day answer keeps its own copy");

        let round_requests =
            mock::http_requests().into_iter().filter(|req| req.url().contains("eventsround.php")).count();
        assert_eq!(round_requests, 1, "round 17 is requested only once across both days in the same run");
    }

    #[test]
    fn thesportsdb_failed_round_keeps_day_answer_with_short_ttl_and_warns_without_key() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";
        const EVENTS_4415: &str = include_str!("../tests/fixtures/thesportsdb_eventsday_4415_2026_07_04.json");

        mock::reset();
        let secret = "secret-key-42";
        // Run on 2026-07-05 so 2026-07-04 is offset -1 (all 3 events FT -> normally 30-day TTL).
        let jul5 = time::rfc3339_unix("2026-07-05T12:00:00Z").unwrap();
        mock::set_now(jul5);

        for (day_str, body) in [
            ("2026-07-03", r#"{"events":null}"#),
            ("2026-07-04", EVENTS_4415),
            ("2026-07-05", r#"{"events":null}"#),
            ("2026-07-06", r#"{"events":null}"#),
            ("2026-07-07", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/{secret}/eventsday.php?d={day_str}&l=4415"),
                200,
                body,
            );
        }
        let round_url = format!("{TSDB_BASE}/{secret}/eventsround.php?id=4415&r=17&s=2026");
        for _ in 0..crate::providers::HTTP_MAX_ATTEMPTS {
            mock::http_respond(http::Method::Get, &round_url, 503, "");
        }

        let settings = configured(&format!(
            r#"{{"leagues":["super-league"],"days_ahead":1,"timezone":"UTC","thesportsdb_base_url":"{TSDB_BASE}","thesportsdb_api_key":"{secret}"}}"#
        ));
        let report = refresh(&settings).expect("failed round keeps day answer");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 3 events");

        let day4 = cache::load("super-league", 20260704).expect("day stored with its 3 events");
        assert_eq!(day4.len(), 3);
        assert!(cache::is_fresh("super-league", 20260704));

        // Short incomplete TTL (TTL_TODAY_SECS = 1800s) expires rather than 30-day TTL_ALL_FINAL_SECS.
        mock::advance(i64::from(cache::TTL_TODAY_SECS) - 1);
        assert!(cache::is_fresh("super-league", 20260704));
        mock::advance(1);
        assert!(!cache::is_fresh("super-league", 20260704));

        let logs = mock::logs();
        assert!(logs.iter().any(|entry| entry.level == LogLevel::Warn && entry.message.contains("round 17")));
        assert!(logs.iter().all(|entry| !entry.message.contains(secret)));
    }

    #[test]
    fn thesportsdb_failed_forward_round_keeps_stored_team_games() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";
        const TEAMS_URL: &str =
            "http://127.0.0.1:18983/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League";
        const TEAMS: &str = r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#;

        let day4 = serde_json::json!({"events": [
            tsdb_event_json("2395959", "135222", "Wigan Warriors", "135218", "St Helens", 17, "2026-07-04T16:30:00")
        ]})
        .to_string();
        let r17 = day4.clone();
        let r18 = serde_json::json!({"events": [
            tsdb_event_json("2396001", "135218", "St Helens", "135222", "Wigan Warriors", 18, "2026-07-11T15:00:00")
        ]})
        .to_string();
        let respond_days = |today: &str| {
            for (day_str, body) in [
                ("2026-07-02", r#"{"events":null}"#),
                ("2026-07-03", r#"{"events":null}"#),
                ("2026-07-04", day4.as_str()),
                ("2026-07-05", r#"{"events":null}"#),
                ("2026-07-06", r#"{"events":null}"#),
                ("2026-07-07", r#"{"events":null}"#),
                ("2026-07-08", r#"{"events":null}"#),
            ] {
                if day_str >= today {
                    mock::http_respond(
                        http::Method::Get,
                        &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                        200,
                        body,
                    );
                }
            }
        };
        let round_url = |round: u32| format!("{TSDB_BASE}/123/eventsround.php?id=4415&r={round}&s=2026");
        let settings = configured(&format!(
            r#"{{
                "leagues":["super-league"],
                "days_ahead":1,
                "team_schedule_days_ahead":30,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"super-league","team":"135222"}}]
            }}"#
        ));
        let schedule_ids = || {
            cache::load_team_schedule_present("super-league", "135222")
                .expect("Wigan schedule cached")
                .iter()
                .map(|ev| ev.id.clone())
                .collect::<Vec<_>>()
        };

        mock::reset();
        mock::set_now(time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap());
        respond_days("2026-07-02");
        mock::http_respond(http::Method::Get, TEAMS_URL, 200, TEAMS);
        mock::http_respond(http::Method::Get, &round_url(17), 200, r17.as_str());
        mock::http_respond(http::Method::Get, &round_url(18), 200, r18.as_str());
        mock::http_respond(http::Method::Get, &round_url(19), 200, r#"{"events":null}"#);
        refresh(&settings).expect("first refresh succeeds");
        assert_eq!(schedule_ids(), ["tsdb-2395959", "tsdb-2396001"]);

        // A day later the league days are stored again, which forces a rebuild, and the
        // round 18 request fails: the stored round 18 game stays in the schedule.
        mock::advance(86_400);
        respond_days("2026-07-03");
        mock::http_respond(http::Method::Get, TEAMS_URL, 200, TEAMS);
        mock::http_respond(http::Method::Get, &round_url(17), 200, r17.as_str());
        mock::http_fail(http::Method::Get, &round_url(18), "connection reset");
        refresh(&settings).expect("second refresh succeeds");
        assert_eq!(schedule_ids(), ["tsdb-2395959", "tsdb-2396001"]);

        // The round 17 game moves to other teams and round 18 fails again: the refresh
        // knows the round 17 game, so the stored Wigan copy is not restored.
        let r17_moved = serde_json::json!({"events": [
            tsdb_event_json("2395959", "135216", "Leeds Rhinos", "135218", "St Helens", 17, "2026-07-04T16:30:00")
        ]})
        .to_string();
        mock::advance(86_400);
        respond_days("2026-07-04");
        mock::http_respond(http::Method::Get, TEAMS_URL, 200, TEAMS);
        mock::http_respond(http::Method::Get, &round_url(17), 200, r17_moved.as_str());
        mock::http_fail(http::Method::Get, &round_url(18), "connection reset");
        refresh(&settings).expect("third refresh succeeds");
        assert_eq!(schedule_ids(), ["tsdb-2396001"]);
    }

    #[test]
    fn thesportsdb_stale_day_copy_does_not_drop_a_stored_team_game() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";
        const TEAMS_URL: &str =
            "http://127.0.0.1:18983/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League";
        const TEAMS: &str = r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#;

        // The day answer of 2026-07-03 still names the old participants; the round
        // answer of the same run names Wigan, so the stored schedule holds the game.
        let day3 = serde_json::json!({"events": [
            tsdb_event_json("2395950", "135216", "Leeds Rhinos", "135218", "St Helens", 17, "2026-07-03T18:00:00")
        ]})
        .to_string();
        let r17 = serde_json::json!({"events": [
            tsdb_event_json("2395950", "135222", "Wigan Warriors", "135218", "St Helens", 17, "2026-07-03T18:00:00")
        ]})
        .to_string();
        let round_url = |round: u32| format!("{TSDB_BASE}/123/eventsround.php?id=4415&r={round}&s=2026");
        let respond_days = || {
            for (day_str, body) in [
                ("2026-07-02", r#"{"events":null}"#),
                ("2026-07-03", day3.as_str()),
                ("2026-07-04", r#"{"events":null}"#),
                ("2026-07-05", r#"{"events":null}"#),
                ("2026-07-06", r#"{"events":null}"#),
            ] {
                mock::http_respond(
                    http::Method::Get,
                    &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                    200,
                    body,
                );
            }
        };
        let settings = configured(&format!(
            r#"{{
                "leagues":["super-league"],
                "days_ahead":1,
                "team_schedule_days_ahead":30,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"super-league","team":"135222"}}]
            }}"#
        ));
        let schedule_ids = || {
            cache::load_team_schedule_present("super-league", "135222")
                .expect("Wigan schedule cached")
                .iter()
                .map(|ev| ev.id.clone())
                .collect::<Vec<_>>()
        };

        mock::reset();
        mock::set_now(time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap());
        respond_days();
        mock::http_respond(http::Method::Get, TEAMS_URL, 200, TEAMS);
        mock::http_respond(http::Method::Get, &round_url(17), 200, r17.as_str());
        mock::http_respond(http::Method::Get, &round_url(18), 200, r#"{"events":null}"#);
        refresh(&settings).expect("first refresh succeeds");
        assert_eq!(schedule_ids(), ["tsdb-2395950"]);

        // An hour later today is stale again, which forces a rebuild, while the cached
        // 2026-07-03 day still holds the old copy. The round request fails.
        let day3_requests = || mock::http_requests().iter().filter(|req| req.url().contains("d=2026-07-03")).count();
        let day3_before = day3_requests();
        mock::advance(3600);
        respond_days();
        mock::http_respond(http::Method::Get, TEAMS_URL, 200, TEAMS);
        mock::http_fail(http::Method::Get, &round_url(17), "connection reset");
        refresh(&settings).expect("second refresh succeeds");
        assert_eq!(day3_requests(), day3_before, "the 2026-07-03 day stays cached");
        assert_eq!(schedule_ids(), ["tsdb-2395950"]);
    }

    #[test]
    fn thesportsdb_team_schedule_keeps_a_completion_round_game_outside_the_window() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";

        mock::reset();
        mock::set_now(time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap());

        // 2026-07-04 is capped at 3 round 17 games, so round 17 is fetched to complete
        // it. Round 17 also holds a Wigan game on 2026-07-11, outside the window.
        let day4 = serde_json::json!({"events": [
            tsdb_event_json("2395953", "135216", "Leeds Rhinos", "135218", "St Helens", 17, "2026-07-04T13:00:00"),
            tsdb_event_json("2395954", "135214", "Hull F.C.", "137398", "Bradford Bulls", 17, "2026-07-04T15:00:00"),
            tsdb_event_json("2395955", "135219", "Wakefield", "135211", "Castleford Tigers", 17, "2026-07-04T17:00:00")
        ]})
        .to_string();
        let r17 = serde_json::json!({"events": [
            tsdb_event_json("2395953", "135216", "Leeds Rhinos", "135218", "St Helens", 17, "2026-07-04T13:00:00"),
            tsdb_event_json("2395954", "135214", "Hull F.C.", "137398", "Bradford Bulls", 17, "2026-07-04T15:00:00"),
            tsdb_event_json("2395955", "135219", "Wakefield", "135211", "Castleford Tigers", 17, "2026-07-04T17:00:00"),
            tsdb_event_json("2395956", "135222", "Wigan Warriors", "135217", "Hull KR", 17, "2026-07-11T15:00:00")
        ]})
        .to_string();
        // The window also holds a round 18 game, so the forward rounds start at 18.
        let day5 = serde_json::json!({"events": [
            tsdb_event_json("2396001", "135216", "Leeds Rhinos", "135219", "Wakefield", 18, "2026-07-05T15:00:00")
        ]})
        .to_string();
        for (day_str, body) in [
            ("2026-07-02", r#"{"events":null}"#),
            ("2026-07-03", r#"{"events":null}"#),
            ("2026-07-04", day4.as_str()),
            ("2026-07-05", day5.as_str()),
            ("2026-07-06", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                200,
                body,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League"),
            200,
            r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=17&s=2026"),
            200,
            r17.as_str(),
        );
        mock::http_fail(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=18&s=2026"),
            "connection reset",
        );

        let settings = configured(&format!(
            r#"{{
                "leagues":["super-league"],
                "days_ahead":1,
                "team_schedule_days_ahead":30,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"super-league","team":"135222"}}]
            }}"#
        ));
        refresh(&settings).expect("refresh succeeds");

        let sched = cache::load_team_schedule_present("super-league", "135222").expect("Wigan schedule cached");
        assert_eq!(sched.iter().map(|ev| ev.id.as_str()).collect::<Vec<_>>(), ["tsdb-2395956"]);
    }

    const TSDB_TEST_BASE: &str = "http://127.0.0.1:18983";

    fn tsdb_respond(path: &str, body: &str) {
        mock::http_respond(http::Method::Get, &format!("{TSDB_TEST_BASE}/123/{path}"), 200, body);
    }

    fn tsdb_respond_days(days: &[(&str, &str)]) {
        for (day_str, body) in days {
            tsdb_respond(&format!("eventsday.php?d={day_str}&l=4415"), body);
        }
    }

    fn tsdb_events(events: &[serde_json::Value]) -> String { serde_json::json!({ "events": events }).to_string() }

    fn tsdb_wigan_settings() -> Settings {
        configured(&format!(
            r#"{{
                "leagues":["super-league"],
                "days_ahead":1,
                "team_schedule_days_ahead":30,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_TEST_BASE}",
                "teams":[{{"league":"super-league","team":"135222"}}]
            }}"#
        ))
    }

    fn tsdb_wigan_schedule() -> Vec<String> {
        cache::load_team_schedule_present("super-league", "135222")
            .expect("Wigan schedule cached")
            .iter()
            .map(|ev| ev.id.clone())
            .collect()
    }

    const TSDB_WIGAN_TEAMS: (&str, &str) = (
        "search_all_teams.php?l=English%20Rugby%20League%20Super%20League",
        r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#,
    );

    #[test]
    fn thesportsdb_capped_day_without_round_is_stored_as_incomplete() {
        mock::reset();
        mock::set_now(time::rfc3339_unix("2026-07-05T12:00:00Z").unwrap());
        let day4 = tsdb_events(&[
            tsdb_event_json("2395953", "135216", "Leeds Rhinos", "135218", "St Helens", 0, "2026-07-04T13:00:00"),
            tsdb_event_json("2395954", "135214", "Hull F.C.", "137398", "Bradford Bulls", 0, "2026-07-04T15:00:00"),
            tsdb_event_json("2395955", "135219", "Wakefield", "135211", "Castleford Tigers", 0, "2026-07-04T17:00:00"),
        ]);
        tsdb_respond_days(&[
            ("2026-07-03", r#"{"events":null}"#),
            ("2026-07-04", day4.as_str()),
            ("2026-07-05", r#"{"events":null}"#),
            ("2026-07-06", r#"{"events":null}"#),
            ("2026-07-07", r#"{"events":null}"#),
        ]);
        let settings = configured(&format!(
            r#"{{"leagues":["super-league"],"days_ahead":1,"timezone":"UTC","thesportsdb_base_url":"{TSDB_TEST_BASE}"}}"#
        ));
        refresh(&settings).expect("refresh succeeds");
        assert_eq!(cache::load("super-league", 20260704).expect("day cached").len(), 3);
        assert!(
            !mock::http_requests().iter().any(|req| req.url().contains("eventsround.php")),
            "no round is known to complete the day from"
        );
        mock::advance(i64::from(cache::TTL_TODAY_SECS) + 1);
        assert!(!cache::is_fresh("super-league", 20260704), "the capped day is retried soon");
    }

    #[test]
    fn thesportsdb_day_stored_after_the_schedule_rebuilds_it_in_a_later_run() {
        mock::reset();
        let t0 = time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap();
        mock::set_now(t0);
        let day4 = tsdb_events(&[tsdb_event_json(
            "2395959",
            "135222",
            "Wigan Warriors",
            "135218",
            "St Helens",
            17,
            "2026-07-04T16:30:00",
        )]);
        let null = r#"{"events":null}"#;
        tsdb_respond_days(&[
            ("2026-07-02", null),
            ("2026-07-03", null),
            ("2026-07-04", day4.as_str()),
            ("2026-07-05", null),
            ("2026-07-06", null),
        ]);
        tsdb_respond(TSDB_WIGAN_TEAMS.0, TSDB_WIGAN_TEAMS.1);
        tsdb_respond("eventsround.php?id=4415&r=17&s=2026", day4.as_str());
        tsdb_respond("eventsround.php?id=4415&r=18&s=2026", null);
        refresh(&tsdb_wigan_settings()).expect("first refresh succeeds");
        assert_eq!(tsdb_wigan_schedule(), ["tsdb-2395959"]);

        // A run that stopped before its team pass stored 2026-07-05 with a new
        // Wigan game. The schedule and every window day are still fresh.
        mock::advance(60);
        let mut added = cache::load("super-league", 20260704).expect("day cached")[0].clone();
        added.id = "tsdb-2395990".to_string();
        added.start_unix += 86_400;
        cache::store("super-league", 20260705, &[added], cache::TTL_TOMORROW_SECS).expect("day stored");
        mock::advance(60);
        assert!(cache::is_team_schedule_fresh("super-league", "135222"));
        tsdb_respond("eventsround.php?id=4415&r=17&s=2026", day4.as_str());
        tsdb_respond("eventsround.php?id=4415&r=18&s=2026", null);
        refresh(&tsdb_wigan_settings()).expect("second refresh succeeds");
        assert_eq!(tsdb_wigan_schedule(), ["tsdb-2395959", "tsdb-2395990"]);
    }

    #[test]
    fn thesportsdb_empty_window_finds_rounds_from_the_stored_schedule() {
        mock::reset();
        mock::set_now(time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap());
        let r17 = tsdb_events(&[tsdb_event_json(
            "2395959",
            "135222",
            "Wigan Warriors",
            "135218",
            "St Helens",
            17,
            "2026-07-04T16:30:00",
        )]);
        let r18 = tsdb_events(&[tsdb_event_json(
            "2396001",
            "135218",
            "St Helens",
            "135222",
            "Wigan Warriors",
            18,
            "2026-07-15T15:00:00",
        )]);
        let null = r#"{"events":null}"#;
        tsdb_respond_days(&[
            ("2026-07-02", null),
            ("2026-07-03", null),
            ("2026-07-04", r17.as_str()),
            ("2026-07-05", null),
            ("2026-07-06", null),
        ]);
        tsdb_respond(TSDB_WIGAN_TEAMS.0, TSDB_WIGAN_TEAMS.1);
        tsdb_respond("eventsround.php?id=4415&r=17&s=2026", r17.as_str());
        tsdb_respond("eventsround.php?id=4415&r=18&s=2026", r18.as_str());
        tsdb_respond("eventsround.php?id=4415&r=19&s=2026", null);
        refresh(&tsdb_wigan_settings()).expect("first refresh succeeds");
        assert_eq!(tsdb_wigan_schedule(), ["tsdb-2395959", "tsdb-2396001"]);

        // A break week: the window of 2026-07-09 is empty and the schedule expired.
        mock::set_now(time::rfc3339_unix("2026-07-09T12:00:00Z").unwrap());
        tsdb_respond_days(&[
            ("2026-07-07", null),
            ("2026-07-08", null),
            ("2026-07-09", null),
            ("2026-07-10", null),
            ("2026-07-11", null),
        ]);
        tsdb_respond(TSDB_WIGAN_TEAMS.0, TSDB_WIGAN_TEAMS.1);
        tsdb_respond("eventsround.php?id=4415&r=17&s=2026", r17.as_str());
        tsdb_respond("eventsround.php?id=4415&r=18&s=2026", r18.as_str());
        tsdb_respond("eventsround.php?id=4415&r=19&s=2026", null);
        refresh(&tsdb_wigan_settings()).expect("break week refresh succeeds");
        assert_eq!(tsdb_wigan_schedule(), ["tsdb-2395959", "tsdb-2396001"]);
    }

    #[test]
    fn thesportsdb_current_round_copy_replaces_a_cached_day_copy_before_the_team_filter() {
        mock::reset();
        let t0 = time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap();
        mock::set_now(t0);
        let game_wigan =
            tsdb_event_json("2395950", "135222", "Wigan Warriors", "135218", "St Helens", 17, "2026-07-03T18:00:00");
        let game_leeds =
            tsdb_event_json("2395950", "135216", "Leeds Rhinos", "135218", "St Helens", 17, "2026-07-03T18:00:00");
        let day3 = tsdb_events(&[game_wigan]);
        let day4_open = tsdb_events(&[tsdb_event_json(
            "2395953",
            "135214",
            "Hull F.C.",
            "137398",
            "Bradford Bulls",
            17,
            "2026-07-04T13:00:00",
        )]);
        let day4_capped = tsdb_events(&[
            tsdb_event_json("2395953", "135214", "Hull F.C.", "137398", "Bradford Bulls", 17, "2026-07-04T13:00:00"),
            tsdb_event_json("2395954", "135219", "Wakefield", "135211", "Castleford Tigers", 17, "2026-07-04T15:00:00"),
            tsdb_event_json("2395955", "135217", "Hull KR", "135213", "Warrington", 17, "2026-07-04T17:00:00"),
        ]);
        let day5 = tsdb_events(&[tsdb_event_json(
            "2396001",
            "135216",
            "Leeds Rhinos",
            "135219",
            "Wakefield",
            18,
            "2026-07-05T15:00:00",
        )]);
        let r17_moved = tsdb_events(&[
            game_leeds,
            tsdb_event_json("2395953", "135214", "Hull F.C.", "137398", "Bradford Bulls", 17, "2026-07-04T13:00:00"),
            tsdb_event_json("2395954", "135219", "Wakefield", "135211", "Castleford Tigers", 17, "2026-07-04T15:00:00"),
            tsdb_event_json("2395955", "135217", "Hull KR", "135213", "Warrington", 17, "2026-07-04T17:00:00"),
        ]);
        let null = r#"{"events":null}"#;
        tsdb_respond_days(&[
            ("2026-07-02", null),
            ("2026-07-03", day3.as_str()),
            ("2026-07-04", day4_open.as_str()),
            ("2026-07-05", day5.as_str()),
            ("2026-07-06", null),
        ]);
        tsdb_respond(TSDB_WIGAN_TEAMS.0, TSDB_WIGAN_TEAMS.1);
        tsdb_respond("eventsround.php?id=4415&r=18&s=2026", day5.as_str());
        tsdb_respond("eventsround.php?id=4415&r=19&s=2026", null);
        refresh(&tsdb_wigan_settings()).expect("first refresh succeeds");
        assert_eq!(tsdb_wigan_schedule(), ["tsdb-2395950"]);

        // Today is stale again and capped; its completion round names other teams for
        // the 2026-07-03 game, whose cached day copy still names Wigan.
        mock::advance(i64::from(cache::TTL_TODAY_SECS) + 1);
        tsdb_respond_days(&[("2026-07-04", day4_capped.as_str())]);
        tsdb_respond("eventsround.php?id=4415&r=17&s=2026", r17_moved.as_str());
        tsdb_respond("eventsround.php?id=4415&r=18&s=2026", day5.as_str());
        tsdb_respond("eventsround.php?id=4415&r=19&s=2026", null);
        refresh(&tsdb_wigan_settings()).expect("second refresh succeeds");
        assert_eq!(tsdb_wigan_schedule(), Vec::<String>::new());
    }

    #[test]
    fn thesportsdb_team_schedule_takes_the_later_copy_in_both_fetch_orders() {
        mock::reset();
        mock::set_now(time::rfc3339_unix("2026-07-04T08:00:00Z").unwrap());
        let null = r#"{"events":null}"#;
        // 2026-07-04 is capped, so round 17 is fetched after that day answer: the round
        // copy of 2395959 is the later one. 2026-07-05 is fetched after round 17: its day
        // copy of 2395990 is the later one.
        let day4 = tsdb_events(&[
            tsdb_event_json("2395953", "135216", "Leeds Rhinos", "135218", "St Helens", 17, "2026-07-04T13:00:00"),
            tsdb_event_json("2395954", "135214", "Hull F.C.", "137398", "Bradford Bulls", 17, "2026-07-04T15:00:00"),
            tsdb_event_json("2395959", "135222", "Wigan Warriors", "135219", "Wakefield", 17, "2026-07-04T16:30:00"),
        ]);
        let r17 = tsdb_events(&[
            tsdb_event_json("2395953", "135216", "Leeds Rhinos", "135218", "St Helens", 17, "2026-07-04T13:00:00"),
            tsdb_event_json("2395954", "135214", "Hull F.C.", "137398", "Bradford Bulls", 17, "2026-07-04T15:00:00"),
            tsdb_event_json("2395959", "135222", "Wigan Warriors", "135219", "Wakefield", 17, "2026-07-04T18:00:00"),
            tsdb_event_json(
                "2395990",
                "135211",
                "Castleford Tigers",
                "135222",
                "Wigan Warriors",
                17,
                "2026-07-05T14:00:00",
            ),
        ]);
        let day5 = tsdb_events(&[tsdb_event_json(
            "2395990",
            "135211",
            "Castleford Tigers",
            "135222",
            "Wigan Warriors",
            17,
            "2026-07-05T16:00:00",
        )]);
        tsdb_respond_days(&[
            ("2026-07-02", null),
            ("2026-07-03", null),
            ("2026-07-04", day4.as_str()),
            ("2026-07-05", day5.as_str()),
            ("2026-07-06", null),
        ]);
        tsdb_respond(TSDB_WIGAN_TEAMS.0, TSDB_WIGAN_TEAMS.1);
        tsdb_respond("eventsround.php?id=4415&r=17&s=2026", r17.as_str());
        tsdb_respond("eventsround.php?id=4415&r=18&s=2026", null);
        refresh(&tsdb_wigan_settings()).expect("refresh succeeds");

        let sched = cache::load_team_schedule_present("super-league", "135222").expect("Wigan schedule cached");
        let starts: Vec<(&str, i64)> = sched.iter().map(|ev| (ev.id.as_str(), ev.start_unix)).collect();
        assert_eq!(
            starts,
            [
                ("tsdb-2395959", time::rfc3339_unix("2026-07-04T18:00:00Z").unwrap()),
                ("tsdb-2395990", time::rfc3339_unix("2026-07-05T16:00:00Z").unwrap()),
            ]
        );
        let requests = mock::http_requests();
        let round17 = requests.iter().filter(|req| req.url().contains("r=17")).count();
        assert_eq!(round17, 1, "round 17 is fetched once, between the two day answers");
    }

    #[test]
    fn thesportsdb_team_schedule_fetches_forward_rounds_within_horizon_and_cap() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";

        mock::reset();
        let jul4 = time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap();
        mock::set_now(jul4);

        let day4 = serde_json::json!({"events": [
            tsdb_event_json("2395959", "135222", "Wigan Warriors", "135218", "St Helens", 17, "2026-07-04T16:30:00")
        ]})
        .to_string();
        let r17 = serde_json::json!({"events": [
            tsdb_event_json("2395959", "135222", "Wigan Warriors", "135218", "St Helens", 17, "2026-07-04T16:30:00"),
            tsdb_event_json("2395958", "135216", "Leeds Rhinos", "137398", "Bradford Bulls", 17, "2026-07-05T14:00:00")
        ]})
        .to_string();
        let r18 = serde_json::json!({"events": [
            tsdb_event_json("2396001", "135218", "St Helens", "135222", "Wigan Warriors", 18, "2026-07-11T15:00:00")
        ]})
        .to_string();
        let r19 = serde_json::json!({"events": [
            tsdb_event_json("2396011", "135222", "Wigan Warriors", "135216", "Leeds Rhinos", 19, "2026-07-18T19:00:00"),
            tsdb_event_json("2396012", "135218", "St Helens", "135214", "Hull F.C.", 19, "2026-07-25T15:00:00")
        ]})
        .to_string();

        for (day_str, body) in [
            ("2026-07-02", r#"{"events":null}"#),
            ("2026-07-03", r#"{"events":null}"#),
            ("2026-07-04", day4.as_str()),
            ("2026-07-05", r#"{"events":null}"#),
            ("2026-07-06", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                200,
                body,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League"),
            200,
            r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=17&s=2026"),
            200,
            r17.as_str(),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=18&s=2026"),
            200,
            r18.as_str(),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=19&s=2026"),
            200,
            r19.as_str(),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=20&s=2026"),
            200,
            r#"{"events":null}"#,
        );

        let settings = configured(&format!(
            r#"{{
                "leagues":["super-league"],
                "days_ahead":1,
                "team_schedule_days_ahead":30,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"super-league","team":"135222"}}]
            }}"#
        ));
        let report = refresh(&settings).expect("team schedule refresh succeeds");
        assert_eq!(report, "refreshed 5 day(s) of 1 league(s), 1 events, 1 team schedule(s), 1 team list(s) refreshed");

        let sched = cache::load_team_schedule("super-league", "135222").expect("Wigan schedule cached");
        assert_eq!(
            sched.iter().map(|ev| ev.id.as_str()).collect::<Vec<_>>(),
            ["tsdb-2395959", "tsdb-2396001", "tsdb-2396011"]
        );

        // Narrow horizon stops as soon as a round's latest start_unix passes now + team_schedule_days_ahead.
        mock::reset();
        mock::set_now(jul4);
        for (day_str, body) in [
            ("2026-07-02", r#"{"events":null}"#),
            ("2026-07-03", r#"{"events":null}"#),
            ("2026-07-04", day4.as_str()),
            ("2026-07-05", r#"{"events":null}"#),
            ("2026-07-06", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                200,
                body,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League"),
            200,
            r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=17&s=2026"),
            200,
            r17.as_str(),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=18&s=2026"),
            200,
            r18.as_str(),
        );
        // Round 18 is 2026-07-11 (7 days ahead > 5 days_ahead), so round 19 is never requested.
        let narrow = configured(&format!(
            r#"{{
                "leagues":["super-league"],
                "days_ahead":1,
                "team_schedule_days_ahead":5,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"super-league","team":"135222"}}]
            }}"#
        ));
        refresh(&narrow).expect("horizon stop succeeds");
        assert!(!mock::http_requests().iter().any(|req| req.url().contains("r=19")));
        let narrow_sched = cache::load_team_schedule("super-league", "135222").expect("narrow schedule cached");
        assert_eq!(narrow_sched.iter().map(|ev| ev.id.as_str()).collect::<Vec<_>>(), ["tsdb-2395959", "tsdb-2396001"]);

        // Cap at most 8 rounds per league per run even when team_schedule_days_ahead is 365.
        mock::reset();
        mock::set_now(jul4);
        for (day_str, body) in [
            ("2026-07-02", r#"{"events":null}"#),
            ("2026-07-03", r#"{"events":null}"#),
            ("2026-07-04", day4.as_str()),
            ("2026-07-05", r#"{"events":null}"#),
            ("2026-07-06", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                200,
                body,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League"),
            200,
            r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#,
        );
        for round in 17..=26 {
            let body = serde_json::json!({"events": [
                tsdb_event_json(&format!("23970{round}"), "135222", "Wigan Warriors", "135218", "St Helens", round, "2026-07-06T15:00:00")
            ]}).to_string();
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r={round}&s=2026"),
                200,
                body,
            );
        }
        let wide = configured(&format!(
            r#"{{
                "leagues":["super-league"],
                "days_ahead":1,
                "team_schedule_days_ahead":365,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[{{"league":"super-league","team":"135222"}}]
            }}"#
        ));
        refresh(&wide).expect("8-round cap succeeds");
        let round_reqs: Vec<String> = mock::http_requests()
            .into_iter()
            .map(|req| req.url().to_string())
            .filter(|url| url.contains("eventsround.php"))
            .collect();
        assert_eq!(round_reqs.len(), 8);
        assert!(round_reqs.iter().all(|url| !url.contains("r=25")));

        // Off-season (empty window, no round known) writes empty schedule with zero round requests.
        mock::reset();
        mock::set_now(jul4);
        for day_str in ["2026-07-02", "2026-07-03", "2026-07-04", "2026-07-05", "2026-07-06"] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                200,
                r#"{"events":null}"#,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League"),
            200,
            r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#,
        );
        refresh(&wide).expect("off-season refresh succeeds");
        assert!(!mock::http_requests().iter().any(|req| req.url().contains("eventsround.php")));
        assert_eq!(cache::load_team_schedule("super-league", "135222"), Some(Vec::new()));
    }

    #[test]
    fn thesportsdb_fresh_team_schedule_is_rebuilt_once_when_league_day_is_stored() {
        const TSDB_BASE: &str = "http://127.0.0.1:18983";

        mock::reset();
        let jul4 = time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap();
        mock::set_now(jul4);

        let initial_today = serde_json::json!({"events": [
            tsdb_event_json("2395959", "135222", "Wigan Warriors", "135218", "St Helens", 17, "2026-07-04T16:30:00")
        ]})
        .to_string();
        for (day_str, body) in [
            ("2026-07-02", r#"{"events":null}"#),
            ("2026-07-03", r#"{"events":null}"#),
            ("2026-07-04", initial_today.as_str()),
            ("2026-07-05", r#"{"events":null}"#),
            ("2026-07-06", r#"{"events":null}"#),
        ] {
            mock::http_respond(
                http::Method::Get,
                &format!("{TSDB_BASE}/123/eventsday.php?d={day_str}&l=4415"),
                200,
                body,
            );
        }
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League"),
            200,
            r#"{"teams":[{"idTeam":"135222","strTeam":"Wigan Warriors"}]}"#,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=17&s=2026"),
            200,
            initial_today.as_str(),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=18&s=2026"),
            200,
            r#"{"events":null}"#,
        );

        let settings = configured(&format!(
            r#"{{
                "leagues":["super-league"],
                "days_ahead":1,
                "timezone":"UTC",
                "thesportsdb_base_url":"{TSDB_BASE}",
                "teams":[
                    {{"league":"super-league","team":"135222","channel_id":"wigan-a"}},
                    {{"league":"super-league","team":"Wigan Warriors","channel_id":"wigan-b"}}
                ]
            }}"#
        ));
        let first = refresh(&settings).expect("first run succeeds");
        assert_eq!(first, "refreshed 5 day(s) of 1 league(s), 1 events, 1 team schedule(s), 1 team list(s) refreshed");

        // Advance past today's 30m TTL while the 8h team schedule is still fresh.
        mock::advance(i64::from(cache::TTL_TODAY_SECS));
        assert!(cache::is_team_schedule_fresh("super-league", "135222"));

        let updated_today = serde_json::json!({"events": [
            tsdb_event_json("2395959", "135222", "Wigan Warriors", "135218", "St Helens", 17, "2026-07-04T16:30:00"),
            tsdb_event_json("2395999", "135222", "Wigan Warriors", "135216", "Leeds Rhinos", 17, "2026-07-04T19:00:00")
        ]})
        .to_string();
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsday.php?d=2026-07-04&l=4415"),
            200,
            updated_today.as_str(),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=17&s=2026"),
            200,
            updated_today.as_str(),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{TSDB_BASE}/123/eventsround.php?id=4415&r=18&s=2026"),
            200,
            r#"{"events":null}"#,
        );

        let second = refresh(&settings).expect("second run rebuilds fresh team schedule");
        assert_eq!(
            second,
            "refreshed 1 day(s) of 1 league(s), 2 events, 1 team schedule(s), 0 team list(s) refreshed, 4 already fresh"
        );
        let rebuilt = cache::load_team_schedule("super-league", "135222").expect("rebuilt schedule cached");
        assert_eq!(rebuilt.iter().map(|ev| ev.id.as_str()).collect::<Vec<_>>(), ["tsdb-2395959", "tsdb-2395999"]);
    }

    #[test]
    fn load_cached_window_events_keeps_freshest_moved_game_copy() {
        mock::reset();
        let jul4 = time::rfc3339_unix("2026-07-04T12:00:00Z").unwrap();
        mock::set_now(jul4);
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 4).unwrap();

        let mut old_copy = Event {
            id: "tsdb-moved".to_string(),
            league: "super-league".to_string(),
            sport: "rugby".to_string(),
            name: "Old Time".to_string(),
            start_unix: jul4 + 3600,
            ..Event::default()
        };
        cache::store("super-league", 20260703, std::slice::from_ref(&old_copy), cache::TTL_SCHEDULE_SECS).unwrap();

        // Newer fetch on a later day wins over older fetch on an earlier day.
        mock::advance(60);
        let mut new_copy = old_copy.clone();
        new_copy.name = "New Time".to_string();
        new_copy.start_unix = jul4 + 7200;
        cache::store("super-league", 20260704, std::slice::from_ref(&new_copy), cache::TTL_TODAY_SECS).unwrap();

        let loaded = load_cached_window_events("super-league", today, 1);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].start_unix, jul4 + 7200);
        assert_eq!(loaded[0].name, "New Time");

        // Even an earlier day wins when it was fetched more recently.
        mock::advance(60);
        old_copy.name = "Rescheduled Back".to_string();
        old_copy.start_unix = jul4 + 9000;
        cache::store("super-league", 20260703, &[old_copy], cache::TTL_TODAY_SECS).unwrap();

        let reloaded = load_cached_window_events("super-league", today, 1);
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].start_unix, jul4 + 9000);
        assert_eq!(reloaded[0].name, "Rescheduled Back");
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
