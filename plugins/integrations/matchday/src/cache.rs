//! The KV cache of provider days.
//!
//! | key | value |
//! | --- | --- |
//! | `events:<league>:<yyyymmdd>` | a chunked JSON array of events, with expiry and event count |
//! | `team:<league>:<team id>` | a chunked JSON array, one team's schedule |
//! | `teams:<league>` | a chunked JSON array, one league's team list |
//! | `stats:<league>:<team id>` | one team's record, streak, ranks and scoring averages |
//! | `rankings:<league>` | a league's poll rankings as `{team id: rank}` |
//! | `standings:<league>` | one league's standings table for the player answer |
//! | `standingsattempt:<league>` | when the standings fetch of a league last failed, against asking again inside the hour |
//! | `season:<slot>` | one team's season games and bye week, fetched for a player; the slot is a stable hash of `<league>:<team id>` and the value names its owner |
//! | `seasonfail:<slot>` | when the season fetch of the slot's owner last failed, against asking again |
//! | `espn:season-window` | the shared counter of the season fetches of this window |
//! | `cache:index` | the registry of the cache keys written, for the sweep |
//!
//! Every value goes through [`crate::state::chunk`], whose index carries the
//! [`Meta`] record: `expires_at`, `fetched_at` and the event count. The expiry
//! lives in the index instead of an SDK TTL envelope, because the envelope hides
//! the value it guards: a stale day still names the chunks it left behind, and
//! they can be deleted instead of counting against the plugin's 50 MiB quota.
//!
//! Reading never mutates the store. [`load`] returns an entry even past its
//! expiry ("stale but present"), so an ESPN outage cannot drop live channels;
//! only the refresh task decides freshness ([`is_fresh`]) and overwrites. The
//! refresh task's sweep ([`sweep`]) is the one place that deletes: entries past
//! their expiry and outside the current read window, and entries of leagues or
//! teams that are no longer configured. Seasons and their failure memories are
//! the exception: they live in fixed slots outside the registry and the sweep,
//! bounded by [`SEASON_SLOTS`] whatever teams players ask for.
//!
//! The TTL follows the day: a day whose events are all final is settled and kept
//! for 30 days, a past day that still has an open event is re-read after 2 hours,
//! today after 30 minutes (live scores, flexed kickoff times), tomorrow after
//! 4 hours, and later days — and team schedules — after 8 hours. Team statistics
//! and poll rankings move slowly: 4 and 6 hours.

use crate::{
    model::{Event, Team, TeamStats},
    state::chunk::{self, Meta},
    time,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use tuliprox_plugin_sdk::prelude::*;

/// A scoreboard or a team schedule: results do not move.
pub const TTL_SCHEDULE_SECS: u32 = 8 * 3600;
/// A past day whose events are all final: the score is settled.
pub const TTL_ALL_FINAL_SECS: u32 = 30 * 24 * 3600;
/// A past day that still has an event without a final score.
pub const TTL_PAST_OPEN_SECS: u32 = 2 * 3600;
/// Today: live scores and flexed kickoff times.
pub const TTL_TODAY_SECS: u32 = 30 * 60;
/// Tomorrow: a kickoff time can still move.
pub const TTL_TOMORROW_SECS: u32 = 4 * 3600;
/// Team identity: name, logo, colour.
pub const TTL_TEAM_INFO_SECS: u32 = 24 * 3600;
/// A team's record, streak, rank and scoring averages.
pub const TTL_TEAM_STATS_SECS: u32 = 4 * 3600;
/// A league's poll rankings: polls are published weekly.
pub const TTL_RANKINGS_SECS: u32 = 6 * 3600;
/// A league's standings table: the refresh task asks at most once an hour.
pub const TTL_STANDINGS_SECS: u32 = 3600;
/// A team's season fetched for a player: schedules move slowly.
pub const TTL_SEASON_SECS: u32 = 3 * 3600;
/// How long a failed season fetch keeps its team from being asked again.
pub const SEASON_FAIL_SECS: i64 = 5 * 60;
/// The most season fetches the whole plugin starts inside one window.
pub const SEASON_FETCH_LIMIT: u32 = 20;
/// The length of one season fetch window.
pub const SEASON_FETCH_WINDOW_SECS: i64 = 10 * 60;
/// The fixed season slots. Storage is bounded by slots times games:
/// `SEASON_SLOTS` slots with at most `MAX_SEASON_GAMES` games each stay
/// clearly below the 50 MiB store quota.
pub const SEASON_SLOTS: usize = 128;

/// The cache key of one league day. `day` is a `YYYYMMDD` key.
#[must_use]
pub fn key(league: &str, day: i64) -> String { format!("events:{}:{day}", league.trim()) }

/// The cache key of one team's schedule. The id is a provider id, so it goes
/// through [`crate::state::key_part`]: a value with a `:` or a control character
/// cannot name another key.
#[must_use]
pub fn team_key(league: &str, team_id: &str) -> String {
    format!("team:{}:{}", league.trim(), crate::state::key_part(team_id))
}

/// The cache key of one league's team list.
#[must_use]
pub fn team_list_key(league: &str) -> String { format!("teams:{}", league.trim()) }

/// The cache key of one team's season statistics. The id is a provider id, so it
/// goes through [`crate::state::key_part`].
#[must_use]
pub fn stats_key(league: &str, team_id: &str) -> String {
    format!("stats:{}:{}", league.trim(), crate::state::key_part(team_id))
}

/// The cache key of one league's poll rankings.
#[must_use]
pub fn rankings_key(league: &str) -> String { format!("rankings:{}", league.trim()) }

/// The cache key of one league's standings table.
#[must_use]
pub fn standings_key(league: &str) -> String { format!("standings:{}", league.trim()) }

/// The fixed slot of one team's season: a stable hash of
/// `<league lowercase>:<team id>` modulo [`SEASON_SLOTS`], from
/// [`crate::state::digest`], so the slot is the same in every build and run.
/// Any team id lands in a numbered slot, so no id can name another key.
fn season_slot(league: &str, team_id: &str) -> usize {
    let owner = format!("{}:{}", league.trim().to_ascii_lowercase(), team_id.trim());
    let hash = u64::from_str_radix(&crate::state::digest(&owner), 16).unwrap_or_default();
    (hash % SEASON_SLOTS as u64) as usize
}

/// The cache key of the season slot of one team.
#[must_use]
pub fn season_key(league: &str, team_id: &str) -> String { format!("season:{}", season_slot(league, team_id)) }

/// The cache key of the failure-memory slot of one team.
#[must_use]
pub fn season_fail_key(league: &str, team_id: &str) -> String { format!("seasonfail:{}", season_slot(league, team_id)) }

/// The TTL of a day `offset` days from today.
#[must_use]
pub fn ttl_for(offset: i64, all_final: bool) -> u32 {
    match offset {
        // A past day only settles once every event it holds is final.
        ..=-1 if all_final => TTL_ALL_FINAL_SECS,
        ..=-1 => TTL_PAST_OPEN_SECS,
        0 => TTL_TODAY_SECS,
        1 => TTL_TOMORROW_SECS,
        _ => TTL_SCHEDULE_SECS,
    }
}

/// Whether every event of a day is final. A day without events counts as final:
/// there is nothing left to update.
#[must_use]
pub fn all_final(events: &[Event]) -> bool { events.iter().all(Event::is_final) }

fn meta_for(count: usize, ttl_secs: u32) -> Meta {
    let now = clock::now_unix();
    Meta {
        fetched_at: Some(now),
        expires_at: Some(now.saturating_add(i64::from(ttl_secs))),
        count: Some(u32::try_from(count).unwrap_or(u32::MAX)),
    }
}

fn expired(meta: &Meta) -> bool { meta.expires_at.is_some_and(|expires_at| clock::now_unix() >= expires_at) }

/// The index record of a cache key. The check is cheap: it reads the index only
/// and does not prove the parts it names exist.
fn header(key: &str) -> Option<chunk::Header> {
    match chunk::header(key) {
        Ok(header) => header,
        Err(err) => {
            debug!("the cache index of {key} is unreadable: {err}");
            None
        }
    }
}

fn fresh_header(key: &str) -> Option<chunk::Header> { header(key).filter(|header| !expired(&header.meta)) }

fn load_value<T: DeserializeOwned>(key: &str) -> Option<T> { chunk::load::<T>(key).ok().flatten() }

fn load_key(key: &str) -> Option<Vec<Event>> { load_value::<Vec<Event>>(key) }

fn store_key(key: &str, events: &[Event], ttl_secs: u32, reference: CacheRef) -> Result<(), String> {
    chunk::store_meta(key, &events.to_vec(), meta_for(events.len(), ttl_secs))?;
    register(reference)
}

/// Whether a league day's index is cached. An expired day is still present.
///
/// The index is read alone, so a day whose parts were lost to the quota still
/// counts as present; [`load`] returns `None` for it.
#[must_use]
pub fn is_present(league: &str, day: i64) -> bool { header(&key(league, day)).is_some() }

/// Whether a league day is cached and still inside its TTL.
#[must_use]
pub fn is_fresh(league: &str, day: i64) -> bool { fresh_header(&key(league, day)).is_some() }

/// The cached events of a league day, or `None` when absent or incomplete. A
/// cached day without events is `Some(vec![])`. An expired day is returned too:
/// the caller reads stale-but-present data instead of dropping a live channel.
#[must_use]
pub fn load(league: &str, day: i64) -> Option<Vec<Event>> { load_key(&key(league, day)) }

/// The events of a league day with their index record, expired or not.
#[must_use]
pub fn load_with_meta(league: &str, day: i64) -> Option<(Vec<Event>, Meta)> {
    chunk::load_meta::<Vec<Event>>(&key(league, day)).ok().flatten()
}

/// The index record of a league day without reading its events.
#[must_use]
pub fn meta(league: &str, day: i64) -> Option<Meta> { header(&key(league, day)).map(|header| header.meta) }

/// Stores the events of a league day for `ttl_secs`. An earlier store of the
/// same day is replaced.
pub fn store(league: &str, day: i64, events: &[Event], ttl_secs: u32) -> Result<(), String> {
    store_key(&key(league, day), events, ttl_secs, CacheRef::Day { league: league.trim().to_string(), day })
}

/// Whether a team's schedule is cached. An expired schedule is still present.
#[must_use]
pub fn is_team_schedule_present(league: &str, team_id: &str) -> bool { header(&team_key(league, team_id)).is_some() }

/// Whether a team's schedule is cached and still inside its TTL.
#[must_use]
pub fn is_team_schedule_fresh(league: &str, team_id: &str) -> bool {
    fresh_header(&team_key(league, team_id)).is_some()
}

/// When a team's cached schedule was built, expired or not.
#[must_use]
pub fn team_schedule_fetched_at(league: &str, team_id: &str) -> Option<i64> {
    header(&team_key(league, team_id))?.meta.fetched_at
}

/// A team's cached schedule, or `None` when it is absent, incomplete or past
/// its TTL. A team guide built from a schedule the refresh task has not
/// confirmed is not published.
#[must_use]
pub fn load_team_schedule(league: &str, team_id: &str) -> Option<Vec<Event>> {
    fresh_header(&team_key(league, team_id))?;
    load_key(&team_key(league, team_id))
}

/// A team's cached schedule, expired or not, for a read that must not drop data
/// during a provider outage.
#[must_use]
pub fn load_team_schedule_present(league: &str, team_id: &str) -> Option<Vec<Event>> {
    load_key(&team_key(league, team_id))
}

/// Stores a team's schedule for `ttl_secs`.
pub fn store_team_schedule(league: &str, team_id: &str, events: &[Event], ttl_secs: u32) -> Result<(), String> {
    store_key(
        &team_key(league, team_id),
        events,
        ttl_secs,
        CacheRef::TeamSchedule { league: league.trim().to_string(), team: team_id.trim().to_string() },
    )
}

/// Whether a league's team list is cached. An expired list is still present.
#[must_use]
pub fn is_teams_present(league: &str) -> bool { header(&team_list_key(league)).is_some() }

/// Whether a league's team list is cached and still inside its TTL.
#[must_use]
pub fn is_teams_fresh(league: &str) -> bool { fresh_header(&team_list_key(league)).is_some() }

/// A league's cached team list, or `None` when absent or incomplete. An expired
/// list is returned too.
#[must_use]
pub fn load_teams(league: &str) -> Option<Vec<Team>> { chunk::load::<Vec<Team>>(&team_list_key(league)).ok().flatten() }

/// Stores a league's team list for `ttl_secs`.
pub fn store_teams(league: &str, teams: &[Team], ttl_secs: u32) -> Result<(), String> {
    chunk::store_meta(&team_list_key(league), &teams.to_vec(), meta_for(teams.len(), ttl_secs))?;
    register(CacheRef::Teams { league: league.trim().to_string() })
}

/// Whether a team's statistics are cached. An expired entry is still present.
#[must_use]
pub fn is_team_stats_present(league: &str, team_id: &str) -> bool { header(&stats_key(league, team_id)).is_some() }

/// Whether a team's statistics are cached and still inside their TTL.
#[must_use]
pub fn is_team_stats_fresh(league: &str, team_id: &str) -> bool { fresh_header(&stats_key(league, team_id)).is_some() }

/// A team's cached statistics. An expired entry is returned too: the guide reads
/// stale-but-present records instead of dropping them during a provider outage.
#[must_use]
/// The cached statistics of one team. A team the provider has no record for is
/// cached as missing, so a refresh run does not ask for it again inside the same
/// window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StatsEntry {
    Stats(Box<TeamStats>),
    Missing,
}

/// A team's cached statistics. An expired entry is returned too: the guide reads
/// stale-but-present records instead of dropping them during a provider outage.
/// A team the provider had no record for reads as `None` until the window passes.
#[must_use]
pub fn load_team_stats(league: &str, team_id: &str) -> Option<TeamStats> {
    match load_value::<StatsEntry>(&stats_key(league, team_id))? {
        StatsEntry::Stats(stats) => Some(*stats),
        StatsEntry::Missing => None,
    }
}

/// Stores a team's statistics for `ttl_secs`, or its absence when the provider
/// answered with no record.
pub fn store_team_stats(league: &str, team_id: &str, stats: Option<&TeamStats>, ttl_secs: u32) -> Result<(), String> {
    let entry = stats.map_or(StatsEntry::Missing, |stats| StatsEntry::Stats(Box::new(stats.clone())));
    chunk::store_meta(&stats_key(league, team_id), &entry, meta_for(1, ttl_secs))?;
    register(CacheRef::Stats { league: league.trim().to_string(), team: team_id.trim().to_string() })
}

/// Whether a league's poll rankings are cached. An expired entry is still
/// present.
#[must_use]
pub fn is_rankings_present(league: &str) -> bool { header(&rankings_key(league)).is_some() }

/// Whether a league's poll rankings are cached and still inside their TTL.
#[must_use]
pub fn is_rankings_fresh(league: &str) -> bool { fresh_header(&rankings_key(league)).is_some() }

/// A league's cached poll rankings as `{team id: rank}`. An expired entry is
/// returned too.
#[must_use]
pub fn load_rankings(league: &str) -> Option<BTreeMap<String, i64>> { load_value(&rankings_key(league)) }

/// Stores a league's poll rankings for `ttl_secs`. An empty map is stored too:
/// most leagues publish no poll, and that answer is worth remembering.
pub fn store_rankings(league: &str, rankings: &BTreeMap<String, i64>, ttl_secs: u32) -> Result<(), String> {
    chunk::store_meta(&rankings_key(league), &rankings, meta_for(rankings.len(), ttl_secs))?;
    register(CacheRef::Rankings { league: league.trim().to_string() })
}

/// Whether a league's standings table is cached. An expired entry is still
/// present, and an empty table counts as present: the league was asked and
/// has no table.
#[must_use]
pub fn is_standings_present(league: &str) -> bool { header(&standings_key(league)).is_some() }

/// Whether a league's standings table is cached and still inside its TTL.
#[must_use]
pub fn is_standings_fresh(league: &str) -> bool { fresh_header(&standings_key(league)).is_some() }

/// A league's cached standings table with the time it was fetched, expired or
/// not. An empty table is `Some`: the refresh task asked and the league
/// answered with no table.
#[must_use]
pub fn load_standings(league: &str) -> Option<(crate::model::StandingsTable, Option<i64>)> {
    let (table, meta) = chunk::load_meta::<crate::model::StandingsTable>(&standings_key(league)).ok().flatten()?;
    Some((table, meta.fetched_at))
}

/// Stores a league's standings table for `ttl_secs`, an empty one too: a
/// league without a table is not asked again before the TTL ends.
pub fn store_standings(league: &str, table: &crate::model::StandingsTable, ttl_secs: u32) -> Result<(), String> {
    let rows = table.groups.iter().map(|group| group.rows.len()).sum::<usize>();
    chunk::store_meta(&standings_key(league), table, meta_for(rows, ttl_secs))?;
    register(CacheRef::Standings { league: league.trim().to_string() })
}

/// The cache key of one league's failed standings attempt.
#[must_use]
pub fn standings_attempt_key(league: &str) -> String { format!("standingsattempt:{}", league.trim()) }

/// Whether a league's failed standings attempt is cached. An expired entry is
/// still present.
fn is_standings_attempt_present(league: &str) -> bool { header(&standings_attempt_key(league)).is_some() }

/// Whether a league's standings fetch failed inside [`TTL_STANDINGS_SECS`]:
/// the failed request counts as the attempt for the hour, and the cached
/// table of the league stays as it is.
#[must_use]
pub fn is_standings_attempt_fresh(league: &str) -> bool { fresh_header(&standings_attempt_key(league)).is_some() }

/// Remembers a failed standings request at the host clock, for one standings
/// TTL, so the next scheduled run does not ask the same league again.
pub fn store_standings_attempt(league: &str, at: i64) -> Result<(), String> {
    chunk::store_meta(&standings_attempt_key(league), &at, meta_for(0, TTL_STANDINGS_SECS))?;
    register(CacheRef::StandingsAttempt { league: league.trim().to_string() })
}

/// One team's season as the cache keeps it: its owner, the bye week and the
/// games. The owner names the team the slot currently holds; a reader whose
/// team differs reads the slot as empty.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SeasonEntry {
    #[serde(default)]
    pub league: String,
    #[serde(default)]
    pub team: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bye_week: Option<i64>,
    #[serde(default)]
    pub games: Vec<Event>,
}

/// Whether a stored owner names the asked team. The league compares without
/// case, the team id as the provider gave it.
fn owner_matches(league: &str, team: &str, asked_league: &str, asked_team: &str) -> bool {
    league.eq_ignore_ascii_case(asked_league.trim()) && team == asked_team.trim()
}

/// The slot read behind the season answers: the entry and its index record,
/// but only when the slot still holds the asked team.
fn read_season(league: &str, team_id: &str) -> Option<(SeasonEntry, Meta)> {
    let (entry, meta) = chunk::load_meta::<SeasonEntry>(&season_key(league, team_id)).ok().flatten()?;
    owner_matches(&entry.league, &entry.team, league, team_id).then_some((entry, meta))
}

/// Whether a team's season is cached and still inside its TTL. Another team
/// in the same slot is never fresh: the slot is read, not only its index.
#[must_use]
pub fn is_season_fresh(league: &str, team_id: &str) -> bool {
    read_season(league, team_id).is_some_and(|(_, meta)| !expired(&meta))
}

/// A team's cached season with the time it was fetched and whether it is
/// still inside its TTL, from one read of its slot: the player call derives
/// the season, the fetch time and the freshness together. A stale season is
/// still served when no fetch is allowed.
#[must_use]
pub fn load_season_with_freshness(league: &str, team_id: &str) -> Option<(SeasonEntry, Option<i64>, bool)> {
    let (entry, meta) = read_season(league, team_id)?;
    let fresh = !expired(&meta);
    Some((entry, meta.fetched_at, fresh))
}

/// A team's cached season with the time it was fetched, expired or not: a
/// stale season is still served when no fetch is allowed.
#[must_use]
pub fn load_season(league: &str, team_id: &str) -> Option<(SeasonEntry, Option<i64>)> {
    let (entry, fetched_at, _) = load_season_with_freshness(league, team_id)?;
    Some((entry, fetched_at))
}

/// Stores a team's season for `ttl_secs` and answers the fetch time written
/// into its index. The owner is stamped from the call, and storing overwrites
/// whatever team the slot held: it is a cache. The games are cut to the
/// season bound again here, so no caller can store more than the answer
/// serves.
pub fn store_season(league: &str, team_id: &str, entry: &SeasonEntry, ttl_secs: u32) -> Result<i64, String> {
    let mut stored = entry.clone();
    stored.league = league.trim().to_ascii_lowercase();
    stored.team = team_id.trim().to_string();
    stored.games.truncate(crate::providers::espn::MAX_SEASON_GAMES);
    let meta = meta_for(stored.games.len(), ttl_secs);
    let fetched_at = meta.fetched_at.unwrap_or(0);
    chunk::store_meta(&season_key(league, team_id), &stored, meta)?;
    Ok(fetched_at)
}

/// The failure memory of a slot: its owner and the host clock of the failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SeasonFailEntry {
    #[serde(default)]
    league: String,
    #[serde(default)]
    team: String,
    #[serde(default)]
    at: i64,
}

/// Whether a team's season fetch failed inside the failure memory window.
/// Another team in the same slot is not remembered.
#[must_use]
pub fn is_season_fail_fresh(league: &str, team_id: &str) -> bool {
    let Some((entry, meta)) = chunk::load_meta::<SeasonFailEntry>(&season_fail_key(league, team_id)).ok().flatten()
    else {
        return false;
    };
    owner_matches(&entry.league, &entry.team, league, team_id) && !expired(&meta)
}

/// Remembers that a team's season fetch failed at the host clock, so a broken
/// team is not asked on every click inside [`SEASON_FAIL_SECS`]. The memory
/// lives in the failure slots and never removes the stale season of its team.
pub fn store_season_fail(league: &str, team_id: &str, at: i64) -> Result<(), String> {
    let entry = SeasonFailEntry { league: league.trim().to_ascii_lowercase(), team: team_id.trim().to_string(), at };
    let ttl = u32::try_from(SEASON_FAIL_SECS.max(0)).unwrap_or(u32::MAX);
    chunk::store_meta(&season_fail_key(league, team_id), &entry, meta_for(1, ttl))
}

/// The KV key of the shared season fetch counter.
const SEASON_WINDOW_KEY: &str = "espn:season-window";

/// The persisted season fetch window: its start and the fetches it counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SeasonWindow {
    #[serde(default)]
    started_at: i64,
    #[serde(default)]
    count: u32,
}

/// Spends one season fetch of the current window, counted before the request
/// is sent. `true` when the fetch may go ahead, `false` when the window
/// already counted [`SEASON_FETCH_LIMIT`] fetches.
///
/// The counter lives in the plugin KV store, which every instance of the
/// plugin shares, so the limit holds over the whole plugin and not per
/// instance; an in-memory counter would spend the limit once per instance.
/// KV writes commit at the end of a guest call and there is no
/// compare-and-swap, so calls that run at the same moment can both read the
/// same count - the same limit the cache registry already accepts. A counter
/// that cannot be read or cannot be stored refuses the fetch: an unreadable
/// counter is not a missing one, and an unstored count would let later calls
/// pass the same check again. An unreadable counter is overwritten with a
/// fresh window while refusing, so one bad value cannot refuse every fetch.
#[must_use]
pub fn try_consume_season_fetch(now: i64) -> bool {
    let window = match chunk::load::<SeasonWindow>(SEASON_WINDOW_KEY) {
        Ok(window) => window.unwrap_or_default(),
        Err(err) => {
            warn!("the season fetch counter could not be read: {err}");
            let fresh = SeasonWindow { started_at: now, count: 1 };
            if let Err(store_err) = chunk::store(SEASON_WINDOW_KEY, &fresh) {
                warn!("the season fetch counter could not be stored: {store_err}");
            }
            return false;
        }
    };
    let mut window = if window.started_at <= now
        && now < window.started_at.saturating_add(SEASON_FETCH_WINDOW_SECS)
        && window.started_at > 0
    {
        window
    } else {
        SeasonWindow { started_at: now, count: 0 }
    };
    if window.count >= SEASON_FETCH_LIMIT {
        return false;
    }
    window.count = window.count.saturating_add(1);
    if let Err(err) = chunk::store(SEASON_WINDOW_KEY, &window) {
        warn!("the season fetch counter could not be stored: {err}");
        return false;
    }
    true
}

// =============================================================================
// data fingerprint
// =============================================================================

/// A fingerprint of the cached league days a matcher evaluated a stream
/// against: one row per day naming the generation of its index, or `-` when the
/// day has no index. A refreshed schedule changes the fingerprint, so a
/// failure remembered against the old data is invalidated on the next run.
#[must_use]
pub fn data_fingerprint(leagues: &[String], days: &[i64]) -> String {
    let mut rows: Vec<String> = Vec::with_capacity(leagues.len().saturating_mul(days.len()));
    for league in leagues {
        for day in days {
            let generation =
                header(&key(league, *day)).map_or_else(|| "-".to_string(), |header| header.generation.to_string());
            rows.push(format!("{}:{day}:{generation}", league.trim()));
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(rows.join("|").as_bytes());
    hasher.finalize().iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

// =============================================================================
// registry and sweep
// =============================================================================

/// One cache key the registry tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CacheRef {
    Day { league: String, day: i64 },
    TeamSchedule { league: String, team: String },
    Teams { league: String },
    Stats { league: String, team: String },
    Rankings { league: String },
    Standings { league: String },
    StandingsAttempt { league: String },
}

/// The registry of the cache keys written, for the sweep. It is a hint, not the
/// data: every tracked entry lives under its own key, so a row lost to a concurrent
/// load-mutate-store only survives one sweep longer, and the next store of the
/// key adds it back. No reader needs it; the sweep simply skips what it cannot
/// name.
const INDEX_KEY: &str = "cache:index";

fn registry() -> Vec<CacheRef> { chunk::load::<Vec<CacheRef>>(INDEX_KEY).ok().flatten().unwrap_or_default() }

fn register(reference: CacheRef) -> Result<(), String> {
    let mut entries = registry();
    if entries.contains(&reference) {
        return Ok(());
    }
    entries.push(reference);
    entries.sort_by_key(|entry| format!("{entry:?}"));
    chunk::store(INDEX_KEY, &entries)
}

fn configured_leagues(leagues: &[String], league: &str) -> bool {
    leagues.iter().any(|code| code.eq_ignore_ascii_case(league))
}

/// The widest day window a run reads. A window beyond it comes from a failed
/// date shift, not from a configuration.
const MAX_WINDOW_DAYS: i64 = 400;

/// The calendar day keys from `from_day` to `to_day`, inclusive.
///
/// A `YYYYMMDD` key is a date, not a count: `20261231 + 1` is no date at all and
/// the difference of two keys is not a number of days. Walking the keys as
/// integers skips every month boundary and yields the whole year boundary
/// window empty, so the days are stepped through the calendar instead. A bound
/// that names no date, or a window wider than [`MAX_WINDOW_DAYS`], yields no
/// day.
fn day_keys(from_day: i64, to_day: i64) -> Vec<i64> {
    let (Some(from), Some(to)) = (time::date_of_key(from_day), time::date_of_key(to_day)) else {
        return Vec::new();
    };
    let span = (to - from).num_days();
    if !(0..=MAX_WINDOW_DAYS).contains(&span) {
        return Vec::new();
    }
    (0..=span).filter_map(|offset| time::shift(from, offset).map(time::key_of)).collect()
}

/// The teams whose statistics a run refreshes: the teams of the cached events
/// of `leagues` in the day window, the configured teams, and the opponents named
/// in the configured teams' cached schedules. The refresh fills exactly these
/// and the sweep keeps exactly these relevant.
///
/// A window that names no calendar day, or spans more than [`MAX_WINDOW_DAYS`],
/// reaches only the configured teams: a failed date shift makes the bounds
/// meaningless.
#[must_use]
pub fn stats_teams(
    leagues: &[String],
    from_day: i64,
    to_day: i64,
    teams: &[(String, String)],
) -> BTreeSet<crate::stats::TeamRef> {
    let mut relevant = BTreeSet::new();
    let days = day_keys(from_day, to_day);
    for league in leagues {
        for day in &days {
            let Some(events) = load(league, *day) else { continue };
            relevant.extend(crate::stats::teams_in_events(&events));
        }
    }
    for (league, team_id) in teams {
        if let Some(reference) = crate::stats::TeamRef::new(league, team_id) {
            relevant.insert(reference);
        }
        if let Some(schedule) = load_team_schedule_present(league, team_id) {
            relevant.extend(crate::stats::teams_in_events(&schedule));
        }
    }
    relevant
}

/// Deletes the cache entries the read window no longer covers: a league day
/// that is expired and outside `from_day ..= to_day` or of a league that is no
/// longer configured, a team schedule or team list that is expired and no
/// longer configured, and team statistics whose team no longer appears in the
/// configured events or team channels. A league that only a configured team
/// names is configured: its team list, statistics, poll and standings table
/// belong to that team channel. A standings table of a league that is no
/// longer configured is deleted once expired, like the other league entries.
/// Seasons and their failure memories are not registry entries and are never
/// swept: the fixed [`SEASON_SLOTS`] bound them. `Ok` is the number of keys
/// removed.
pub fn sweep(from_day: i64, to_day: i64, leagues: &[String], teams: &[(String, String)]) -> Result<usize, String> {
    // A `teams[]` entry names a league the global list need not repeat.
    let configured = |league: &str| {
        configured_leagues(leagues, league)
            || teams.iter().any(|(code, _)| code.trim().eq_ignore_ascii_case(league.trim()))
    };
    let entries = registry();
    let relevant_teams: BTreeSet<(String, String)> =
        if entries.iter().any(|entry| matches!(entry, CacheRef::Stats { .. })) {
            stats_teams(leagues, from_day, to_day, teams)
                .into_iter()
                .map(|reference| (reference.league.to_ascii_lowercase(), reference.team_id))
                .collect()
        } else {
            BTreeSet::new()
        };
    let mut kept: Vec<CacheRef> = Vec::with_capacity(entries.len());
    let mut removed = 0usize;
    for entry in entries {
        let (key, within, present) = match &entry {
            CacheRef::Day { league, day } => {
                (key(league, *day), configured(league) && *day >= from_day && *day <= to_day, is_present(league, *day))
            }
            CacheRef::TeamSchedule { league, team } => (
                team_key(league, team),
                teams.iter().any(|(code, id)| code.eq_ignore_ascii_case(league) && id.eq_ignore_ascii_case(team)),
                is_team_schedule_present(league, team),
            ),
            CacheRef::Teams { league } => (team_list_key(league), configured(league), is_teams_present(league)),
            CacheRef::Stats { league, team } => (
                stats_key(league, team),
                configured(league) && relevant_teams.contains(&(league.to_ascii_lowercase(), team.clone())),
                is_team_stats_present(league, team),
            ),
            CacheRef::Rankings { league } => (rankings_key(league), configured(league), is_rankings_present(league)),
            CacheRef::Standings { league } => (standings_key(league), configured(league), is_standings_present(league)),
            CacheRef::StandingsAttempt { league } => {
                (standings_attempt_key(league), configured(league), is_standings_attempt_present(league))
            }
        };
        let expired = header(&key).is_none_or(|header| expired(&header.meta));
        let drop = !present || (expired && !within);
        if drop {
            if present {
                match chunk::delete(&key) {
                    Ok(()) => removed += 1,
                    Err(err) => {
                        warn!("could not sweep {key}: {err}");
                        kept.push(entry);
                        continue;
                    }
                }
            }
        } else {
            kept.push(entry);
        }
    }
    if kept.len() != registry().len() {
        chunk::store(INDEX_KEY, &kept)?;
    }
    Ok(removed)
}

/// The cache day key of `today` moved by `offset` days.
#[must_use]
pub fn day_key_offset(today: chrono::NaiveDate, offset: i64) -> Option<i64> {
    time::shift(today, offset).map(time::key_of)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Status, StatusState};
    use tuliprox_plugin_sdk::mock;

    fn team(id: &str, name: &str) -> Team {
        Team {
            id: id.to_string(),
            provider: "espn".to_string(),
            name: name.to_string(),
            short_name: name.to_string(),
            abbreviation: name.chars().take(3).collect(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            logo_url: None,
            color: None,
            location: None,
            ..Team::default()
        }
    }

    fn event(id: &str, start_unix: i64, state: StatusState) -> Event {
        Event {
            id: id.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            name: "Detroit Lions at Kansas City Chiefs".to_string(),
            short_name: "DET @ KC".to_string(),
            start_unix,
            home: team("12", "Kansas City Chiefs"),
            away: team("8", "Detroit Lions"),
            status: Status { state, detail: None, period: None, clock: None },
            venue: None,
            broadcasts: Vec::new(),
            home_score: None,
            away_score: None,
            season_type: None,
            neutral_site: false,
            time_tbd: false,
            ..Event::default()
        }
    }

    /// Events big enough that the day needs more than one chunk.
    fn bulky(count: usize) -> Vec<Event> {
        let padding = "x".repeat(600);
        (0..count)
            .map(|index| {
                let mut event = event(&format!("event-{index}"), 1_000 + index as i64, StatusState::Scheduled);
                event.name = padding.clone();
                event
            })
            .collect()
    }

    fn keys(prefix: &str) -> Vec<String> {
        mock::kv_snapshot().keys().filter(|key| key.starts_with(prefix)).cloned().collect()
    }

    /// A team id that lands in the same season slot as `team`, found by trying
    /// ids in order: the fixed slots fill quickly.
    fn team_sharing_slot(league: &str, team: &str) -> String {
        let slot = season_slot(league, team);
        (0..100_000)
            .map(|index| index.to_string())
            .find(|id| id != team && season_slot(league, id) == slot)
            .expect("a colliding team id is found quickly")
    }

    #[test]
    fn a_stored_day_reads_back_in_order() {
        mock::reset();
        mock::set_now(1_000_000);
        let events = [event("b", 2_000, StatusState::Final), event("a", 1_000, StatusState::Final)];
        store("nfl", 20261129, &events, TTL_SCHEDULE_SECS).expect("the mock store accepts the day");

        assert!(is_fresh("nfl", 20261129));
        assert_eq!(load("nfl", 20261129).as_deref(), Some(&events[..]));
        assert_eq!(load("nfl", 20261130), None, "another day is another entry");
        assert_eq!(load("nba", 20261129), None);
        assert_eq!(key("nfl", 20261129), "events:nfl:20261129");
        assert_eq!(meta("nfl", 20261129).and_then(|meta| meta.count), Some(2));
    }

    #[test]
    fn a_day_without_events_is_cached_and_reads_as_empty() {
        mock::reset();
        mock::set_now(500);
        store("nfl", 20261129, &[], TTL_SCHEDULE_SECS).expect("the mock store accepts an empty day");
        assert!(is_fresh("nfl", 20261129));
        assert_eq!(load("nfl", 20261129), Some(Vec::new()));
        assert_eq!(load("nfl", 20261128), None, "absent is not empty");
    }

    #[test]
    fn an_expired_entry_reads_as_stale_but_present_and_is_never_dropped_on_read() {
        mock::reset();
        mock::set_now(2_000_000);
        let events = [event("a", 1_000, StatusState::Scheduled)];
        store("nfl", 20261129, &events, TTL_TODAY_SECS).expect("the mock store accepts the day");

        mock::advance(i64::from(TTL_TODAY_SECS));
        assert!(!is_fresh("nfl", 20261129), "the ttl has passed");
        assert!(is_present("nfl", 20261129), "the entry is still there");
        assert_eq!(load("nfl", 20261129).as_deref(), Some(&events[..]), "a read returns the stale day");
        assert!(keys("events:nfl:20261129").len() >= 2, "a read never mutates the store");
    }

    #[test]
    fn the_sweep_drops_an_expired_day_outside_the_window_and_keeps_one_inside() {
        mock::reset();
        mock::set_now(3_000_000);
        store("nfl", 20261120, &[event("old", 1, StatusState::Final)], TTL_PAST_OPEN_SECS)
            .expect("the mock store accepts the day");
        store("nfl", 20261129, &[event("today", 2, StatusState::Scheduled)], TTL_PAST_OPEN_SECS)
            .expect("the mock store accepts the day");
        mock::advance(i64::from(TTL_PAST_OPEN_SECS));

        let removed = sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs");
        assert_eq!(removed, 1);
        assert_eq!(load("nfl", 20261120), None, "the expired day outside the window is gone");
        assert!(load("nfl", 20261129).is_some(), "the expired day inside the window stays until refreshed");
        assert_eq!(sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs"), 0);
    }

    #[test]
    fn the_sweep_drops_the_keys_of_an_unconfigured_league_and_team() {
        mock::reset();
        mock::set_now(4_000_000);
        store("nba", 20261129, &[event("a", 1, StatusState::Final)], TTL_PAST_OPEN_SECS)
            .expect("the mock store accepts the day");
        store_team_schedule("nfl", "8", &[event("a", 1, StatusState::Scheduled)], TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the schedule");
        store_teams("nfl", &[team("8", "Detroit Lions")], TTL_TEAM_INFO_SECS).expect("the mock store accepts the list");
        mock::advance(i64::from(TTL_SCHEDULE_SECS));

        let removed = sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs");
        assert_eq!(removed, 2, "the nba day and the unconfigured team schedule");
        assert_eq!(load("nba", 20261129), None);
        assert_eq!(load_team_schedule("nfl", "8"), None);
        assert!(is_teams_fresh("nfl"), "the configured league's team list stays while fresh");
    }

    #[test]
    fn the_data_fingerprint_changes_when_a_day_holds_other_events() {
        mock::reset();
        mock::set_now(5_000_000);
        let first = data_fingerprint(&["nfl".to_string()], &[20261129]);
        assert_eq!(first, data_fingerprint(&["nfl".to_string()], &[20261129]), "an unchanged cache is stable");
        store("nfl", 20261129, &[], TTL_SCHEDULE_SECS).expect("the mock store accepts the day");
        let second = data_fingerprint(&["nfl".to_string()], &[20261129]);
        assert_ne!(first, second, "a first store changes the fingerprint");
        store("nfl", 20261129, &[event("a", 1, StatusState::Scheduled)], TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the day");
        assert_ne!(second, data_fingerprint(&["nfl".to_string()], &[20261129]), "other events invalidate it");
        // The generation is the value's digest: a re-fetch of the same events
        // leaves the fingerprint alone, so the cached failures stay valid.
        let third = data_fingerprint(&["nfl".to_string()], &[20261129]);
        store("nfl", 20261129, &[event("a", 1, StatusState::Scheduled)], TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the day");
        assert_eq!(third, data_fingerprint(&["nfl".to_string()], &[20261129]));
    }

    #[test]
    fn the_ttl_follows_the_day_and_its_finality() {
        assert_eq!(ttl_for(-1, true), TTL_ALL_FINAL_SECS);
        assert_eq!(ttl_for(-3, true), TTL_ALL_FINAL_SECS);
        assert_eq!(ttl_for(-1, false), TTL_PAST_OPEN_SECS);
        assert_eq!(ttl_for(0, false), TTL_TODAY_SECS);
        assert_eq!(ttl_for(0, true), TTL_TODAY_SECS, "today is live even when the games ended early");
        assert_eq!(ttl_for(1, false), TTL_TOMORROW_SECS);
        assert_eq!(ttl_for(2, false), TTL_SCHEDULE_SECS);
        assert_eq!(ttl_for(14, false), TTL_SCHEDULE_SECS);
        assert!(all_final(&[event("a", 1, StatusState::Final), event("b", 2, StatusState::Final)]));
        assert!(!all_final(&[event("a", 1, StatusState::Final), event("b", 2, StatusState::Live)]));
        assert!(!all_final(&[event("a", 1, StatusState::Postponed)]));
        assert!(all_final(&[]), "a day without events has nothing to update");
    }

    #[test]
    fn a_day_bigger_than_one_value_is_split_and_rejoins() {
        mock::reset();
        mock::set_now(7_000);
        let events = bulky(2_000);
        store("nfl", 20261129, &events, TTL_SCHEDULE_SECS).expect("the split day is stored");

        assert!(mock::kv_snapshot().contains_key("events:nfl:20261129"), "one index key");
        let parts = keys("events:nfl:20261129:");
        assert!(parts.len() > 1, "the events go into several parts, got {}", parts.len());
        let stored = mock::kv_snapshot();
        assert!(stored.values().all(|value| value.len() <= chunk::MAX_VALUE_BYTES), "no value outgrows the kv limit");
        assert_eq!(load("nfl", 20261129).map(|events| events.len()), Some(2_000));
        assert_eq!(load("nfl", 20261129).map(|events| events[1_999].id.clone()), Some("event-1999".to_string()));

        store("nfl", 20261129, &events[..1], TTL_SCHEDULE_SECS).expect("the shorter day is stored");
        assert_eq!(keys("events:nfl:20261129:").len(), 1, "the old generation is dropped");
        assert_eq!(load("nfl", 20261129).map(|events| events.len()), Some(1));
    }

    #[test]
    fn a_missing_part_reads_as_absent() {
        mock::reset();
        mock::set_now(9_000);
        let events = bulky(2_000);
        store("nfl", 20261129, &events, TTL_SCHEDULE_SECS).expect("the split day is stored");
        let index = header(&key("nfl", 20261129)).expect("the day has an index");
        let part = format!("{}:{}:1", key("nfl", 20261129), index.generation);
        kv::delete(&part).expect("the mock store deletes");
        assert_eq!(load("nfl", 20261129), None);
    }

    #[test]
    fn a_day_whose_parts_are_missing_reads_as_absent_while_its_index_is_present() {
        mock::reset();
        mock::set_now(9_500);
        store("nfl", 20261129, &bulky(2_000), TTL_SCHEDULE_SECS).expect("the split day is stored");
        let index = header(&key("nfl", 20261129)).expect("the index exists");
        let part = format!("{}:{}:1", key("nfl", 20261129), index.generation);
        kv::delete(&part).expect("the mock store deletes");

        assert!(is_present("nfl", 20261129), "the presence check reads the index only");
        assert!(is_fresh("nfl", 20261129), "and the index is still inside its ttl");
        assert_eq!(meta("nfl", 20261129).and_then(|meta| meta.count), Some(2_000));
        assert_eq!(load("nfl", 20261129), None, "reading the value needs every part");
    }

    #[test]
    fn a_team_schedule_is_cached_under_its_own_key_and_ttl() {
        mock::reset();
        mock::set_now(1_000_000);
        let events = [event("a", 2_000, StatusState::Scheduled), event("b", 3_000, StatusState::Scheduled)];
        store_team_schedule("nfl", "8", &events, TTL_SCHEDULE_SECS).expect("the mock store accepts the schedule");

        assert_eq!(team_key("nfl", "8"), "team:nfl:8");
        assert!(is_team_schedule_fresh("nfl", "8"));
        assert_eq!(load_team_schedule("nfl", "8").as_deref(), Some(&events[..]));
        assert_eq!(load_team_schedule("nfl", "12"), None, "another team is another entry");
        assert_eq!(load_team_schedule("nba", "8"), None, "another league is another entry");

        mock::advance(i64::from(TTL_SCHEDULE_SECS));
        assert!(!is_team_schedule_fresh("nfl", "8"));
        assert!(is_team_schedule_present("nfl", "8"), "a stale schedule is still readable");
        assert_eq!(load_team_schedule("nfl", "8"), None, "a stale schedule is not used to build a guide");
        assert_eq!(load_team_schedule_present("nfl", "8").as_deref(), Some(&events[..]));
    }

    #[test]
    fn a_team_list_is_cached_for_a_day() {
        mock::reset();
        mock::set_now(5_000_000);
        let teams = [team("8", "Detroit Lions"), team("12", "Kansas City Chiefs")];
        store_teams("nfl", &teams, TTL_TEAM_INFO_SECS).expect("the mock store accepts the list");

        assert_eq!(team_list_key("nfl"), "teams:nfl");
        assert!(is_teams_fresh("nfl"));
        let loaded = load_teams("nfl").expect("the list is cached");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "Detroit Lions");

        mock::advance(i64::from(TTL_TEAM_INFO_SECS) - 1);
        assert!(is_teams_fresh("nfl"), "still inside the ttl");
        mock::advance(1);
        assert!(!is_teams_fresh("nfl"), "the ttl has passed");
        assert!(is_teams_present("nfl"), "a stale list is still readable");
        assert_eq!(load_teams("nfl").map(|teams| teams.len()), Some(2));
    }

    #[test]
    fn a_day_key_is_the_local_date_moved_by_the_offset() {
        let today = time::date_of_key(20261129).expect("a valid date");
        assert_eq!(day_key_offset(today, -1), Some(20261128));
        assert_eq!(day_key_offset(today, 0), Some(20261129));
        assert_eq!(day_key_offset(today, 14), Some(20261213));
        assert_eq!(day_key_offset(today, -2), Some(20261127));
    }

    #[test]
    fn team_statistics_expire_after_four_hours_and_read_stale() {
        mock::reset();
        mock::set_now(6_000_000);
        let stats = TeamStats { record: "10-7".to_string(), wins: 10, losses: 7, ..TeamStats::default() };
        store_team_stats("nfl", "8", Some(&stats), TTL_TEAM_STATS_SECS).expect("the mock store accepts the stats");

        assert_eq!(stats_key("nfl", "8"), "stats:nfl:8");
        assert!(is_team_stats_fresh("nfl", "8"));
        assert_eq!(load_team_stats("nfl", "8"), Some(stats.clone()));
        assert_eq!(load_team_stats("nfl", "12"), None, "another team is another entry");

        mock::advance(i64::from(TTL_TEAM_STATS_SECS) - 1);
        assert!(is_team_stats_fresh("nfl", "8"), "still inside the ttl");
        mock::advance(1);
        assert!(!is_team_stats_fresh("nfl", "8"), "the ttl has passed");
        assert!(is_team_stats_present("nfl", "8"));
        assert_eq!(load_team_stats("nfl", "8"), Some(stats), "an expired record is still read");
    }

    #[test]
    fn a_team_without_a_record_is_cached_as_missing_and_reads_as_absent() {
        mock::reset();
        mock::set_now(6_500_000);
        store_team_stats("nfl", "8", None, TTL_TEAM_STATS_SECS).expect("the mock store accepts the marker");

        assert!(is_team_stats_fresh("nfl", "8"), "a missing record is fresh for the window too");
        assert_eq!(load_team_stats("nfl", "8"), None, "a missing record is no record");
        mock::advance(i64::from(TTL_TEAM_STATS_SECS));
        assert!(!is_team_stats_fresh("nfl", "8"), "the window passes and the team is asked again");
    }

    #[test]
    fn a_league_ranking_list_is_cached_for_six_hours() {
        mock::reset();
        mock::set_now(7_000_000);
        let ranks = BTreeMap::from([("194".to_string(), 1), ("61".to_string(), 3)]);
        store_rankings("college-football", &ranks, TTL_RANKINGS_SECS).expect("the mock store accepts the ranks");

        assert_eq!(rankings_key("college-football"), "rankings:college-football");
        assert!(is_rankings_fresh("college-football"));
        assert_eq!(load_rankings("college-football"), Some(ranks.clone()));

        mock::advance(i64::from(TTL_RANKINGS_SECS));
        assert!(!is_rankings_fresh("college-football"));
        assert_eq!(load_rankings("college-football"), Some(ranks), "an expired poll is still read");
    }

    #[test]
    fn an_empty_ranking_list_is_cached_too() {
        mock::reset();
        mock::set_now(7_500_000);
        store_rankings("nba", &BTreeMap::new(), TTL_RANKINGS_SECS).expect("the mock store accepts the empty map");
        assert!(is_rankings_fresh("nba"));
        assert_eq!(load_rankings("nba"), Some(BTreeMap::new()));
    }

    #[test]
    fn the_sweep_drops_statistics_of_a_team_that_left_the_window() {
        mock::reset();
        mock::set_now(8_000_000);
        let stats = TeamStats { record: "10-7".to_string(), ..TeamStats::default() };
        store("nfl", 20261129, &[event("a", 1, StatusState::Scheduled)], TTL_SCHEDULE_SECS).expect("the day is cached");
        store_team_stats("nfl", "12", Some(&stats), TTL_TEAM_STATS_SECS).expect("the stats are cached");
        store_team_stats("nfl", "8", Some(&stats), TTL_TEAM_STATS_SECS).expect("the stats are cached");
        mock::advance(i64::from(TTL_TEAM_STATS_SECS));

        // The event names team 12 as home and team 8 as away, so both stay.
        assert_eq!(sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs"), 0);

        let mut only_home = event("b", 1, StatusState::Scheduled);
        only_home.away.id = "99".to_string();
        store("nfl", 20261129, &[only_home], TTL_SCHEDULE_SECS).expect("the day is replaced");
        assert_eq!(sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs"), 1);
        assert_eq!(load_team_stats("nfl", "8"), None, "the team left the events");
        assert!(load_team_stats("nfl", "12").is_some(), "the team still plays");
    }

    #[test]
    fn the_sweep_keeps_the_statistics_of_an_opponent_in_a_configured_teams_schedule() {
        mock::reset();
        mock::set_now(8_200_000);
        let stats = TeamStats { record: "10-7".to_string(), ..TeamStats::default() };
        // The configured team is 8; its cached schedule names 8 and 12 as the two
        // sides, and no league day names either.
        let mut schedule = event("g1", 1, StatusState::Scheduled);
        schedule.home.id = "12".to_string();
        schedule.away.id = "8".to_string();
        store_team_schedule("nfl", "8", &[schedule], TTL_SCHEDULE_SECS).expect("the schedule is cached");
        store_team_stats("nfl", "8", Some(&stats), TTL_TEAM_STATS_SECS).expect("the stats are cached");
        store_team_stats("nfl", "12", Some(&stats), TTL_TEAM_STATS_SECS).expect("the stats are cached");
        mock::advance(i64::from(TTL_TEAM_STATS_SECS));

        let configured = vec![("nfl".to_string(), "8".to_string())];
        let removed = sweep(20261128, 20261130, &["nfl".to_string()], &configured).expect("the sweep runs");
        assert_eq!(removed, 0, "the configured team and its scheduled opponent both stay relevant");
        assert!(load_team_stats("nfl", "8").is_some());
        assert!(load_team_stats("nfl", "12").is_some(), "the opponent of a configured team stays");
    }

    #[test]
    fn the_sweep_drops_rankings_of_an_unconfigured_league() {
        mock::reset();
        mock::set_now(8_500_000);
        store_rankings("college-football", &BTreeMap::new(), TTL_RANKINGS_SECS).expect("the ranks are cached");
        store_rankings("nba", &BTreeMap::new(), TTL_RANKINGS_SECS).expect("the ranks are cached");
        mock::advance(i64::from(TTL_RANKINGS_SECS));

        assert_eq!(sweep(20261128, 20261130, &["college-football".to_string()], &[]).expect("the sweep runs"), 1);
        assert!(is_rankings_present("college-football"), "the configured league's poll stays");
        assert!(!is_rankings_present("nba"), "the unconfigured league's poll is gone");
    }

    #[test]
    fn a_day_window_is_walked_through_the_calendar() {
        assert_eq!(day_keys(20261130, 20261202), [20261130, 20261201, 20261202], "20261132 does not exist");
        assert_eq!(
            day_keys(20261228, 20270103),
            [20261228, 20261229, 20261230, 20261231, 20270101, 20270102, 20270103],
            "a year boundary is a week, not 875 keys"
        );
        assert!(day_keys(20270103, 20261228).is_empty(), "a reversed window holds no day");
        assert!(day_keys(i64::MIN, 20270103).is_empty(), "a bound that is no date holds no day");
        assert!(day_keys(20261228, 20361228).is_empty(), "a window beyond the bound is no window");
    }

    #[test]
    fn the_statistics_of_a_window_across_a_year_boundary_are_read() {
        mock::reset();
        mock::set_now(8_800_000);
        let mut first = event("a", 1, StatusState::Scheduled);
        first.home.id = "12".to_string();
        first.away.id = "8".to_string();
        store("nfl", 20261231, &[first], TTL_SCHEDULE_SECS).expect("the day is cached");
        let mut second = event("b", 2, StatusState::Scheduled);
        second.home.id = "61".to_string();
        second.away.id = "99".to_string();
        store("nfl", 20270101, &[second], TTL_SCHEDULE_SECS).expect("the day is cached");

        let teams = stats_teams(&["nfl".to_string()], 20261228, 20270103, &[]);
        let ids: Vec<&str> = teams.iter().map(|reference| reference.team_id.as_str()).collect();
        assert_eq!(ids, ["12", "61", "8", "99"], "both sides of the year boundary name their teams");
    }

    #[test]
    fn the_sweep_keeps_the_keys_of_a_league_a_configured_team_names() {
        mock::reset();
        mock::set_now(8_900_000);
        let stats = TeamStats { record: "10-7".to_string(), ..TeamStats::default() };
        store_teams("nfl", &[team("8", "Detroit Lions")], TTL_TEAM_INFO_SECS).expect("the list is cached");
        store_rankings("nfl", &BTreeMap::new(), TTL_RANKINGS_SECS).expect("the poll is cached");
        store_team_stats("nfl", "8", Some(&stats), TTL_TEAM_STATS_SECS).expect("the record is cached");
        mock::advance(i64::from(TTL_TEAM_INFO_SECS));

        // No league is in `leagues`; the configured team is the only reference.
        let configured = vec![("nfl".to_string(), "8".to_string())];
        assert_eq!(sweep(20261128, 20261130, &[], &configured).expect("the sweep runs"), 0);
        assert!(is_teams_present("nfl"), "the team list of the team's league stays");
        assert!(is_rankings_present("nfl"), "its poll stays");
        assert!(is_team_stats_present("nfl", "8"), "its record stays");
    }

    #[test]
    fn the_season_fetch_window_counts_twenty_then_refuses_until_it_ends() {
        mock::reset();
        mock::set_now(20_000_000);
        let start = 20_000_000;
        for spent in 1..=SEASON_FETCH_LIMIT {
            assert!(try_consume_season_fetch(start), "fetch {spent} of the window is allowed");
        }
        assert!(!try_consume_season_fetch(start), "the twenty-first fetch is refused");
        assert!(!try_consume_season_fetch(start + SEASON_FETCH_WINDOW_SECS - 1), "the window has not ended yet");
        assert!(try_consume_season_fetch(start + SEASON_FETCH_WINDOW_SECS), "the window ends and counts afresh");
        assert!(try_consume_season_fetch(start + SEASON_FETCH_WINDOW_SECS + 1));
    }

    #[test]
    fn a_season_is_fresh_for_its_ttl_and_reads_after_it() {
        mock::reset();
        mock::set_now(21_000_000);
        let entry = SeasonEntry {
            league: "nfl".to_string(),
            team: "8".to_string(),
            bye_week: Some(6),
            games: vec![event("g1", 1_800_000_000, StatusState::Final)],
        };
        let fetched_at = store_season("nfl", "8", &entry, TTL_SEASON_SECS).expect("the season stores");
        assert_eq!(fetched_at, 21_000_000);
        assert!(is_season_fresh("nfl", "8"));
        assert_eq!(load_season("nfl", "8"), Some((entry.clone(), Some(21_000_000))));

        mock::advance(i64::from(TTL_SEASON_SECS) - 1);
        assert!(is_season_fresh("nfl", "8"), "still inside the ttl");
        mock::advance(1);
        assert!(!is_season_fresh("nfl", "8"), "the ttl has passed");
        assert_eq!(load_season("nfl", "8"), Some((entry, Some(21_000_000))), "a stale season still reads");
        assert_eq!(load_season("nfl", "12"), None);
    }

    #[test]
    fn a_failed_season_is_remembered_for_five_minutes() {
        mock::reset();
        mock::set_now(22_000_000);
        assert!(!is_season_fail_fresh("nfl", "8"));
        store_season_fail("nfl", "8", 22_000_000).expect("the failure stores");
        assert!(is_season_fail_fresh("nfl", "8"));
        assert!(!is_season_fail_fresh("nfl", "12"), "another team is not remembered");
        mock::advance(SEASON_FAIL_SECS - 1);
        assert!(is_season_fail_fresh("nfl", "8"));
        mock::advance(1);
        assert!(!is_season_fail_fresh("nfl", "8"), "the memory has passed");
    }

    #[test]
    fn an_unreadable_or_unstored_season_window_refuses_the_fetch() {
        mock::reset();
        mock::set_now(20_000_000);
        assert!(try_consume_season_fetch(20_000_000), "a missing counter starts a window");

        // A counter that cannot be read is not a missing one.
        chunk::store(SEASON_WINDOW_KEY, &"not-a-window").expect("the wrong value stores");
        assert!(!try_consume_season_fetch(20_000_000), "an unreadable counter refuses the fetch");
        assert!(
            try_consume_season_fetch(20_000_000),
            "the refusal stored a fresh window, so the next fetch goes ahead"
        );

        mock::reset();
        mock::set_now(20_000_000);
        mock::set_kv_unavailable("quota");
        assert!(!try_consume_season_fetch(20_000_000), "a counter that cannot be stored spends no fetch");
    }

    #[test]
    fn the_sweep_drops_the_standings_of_an_unconfigured_league_after_the_ttl() {
        mock::reset();
        mock::set_now(23_000_000);
        let table = crate::model::StandingsTable::default();
        store_standings("nfl", &table, TTL_STANDINGS_SECS).expect("the table stores");
        store_standings("nba", &table, TTL_STANDINGS_SECS).expect("the table stores");

        let removed = sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs");
        assert_eq!(removed, 0, "a fresh table stays even when its league left");
        assert!(is_standings_present("nba"));

        mock::advance(i64::from(TTL_STANDINGS_SECS));
        let removed = sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs");
        assert_eq!(removed, 1, "after the ttl the unconfigured league's table goes");
        assert!(is_standings_present("nfl"), "expired but configured stays");
        assert!(!is_standings_present("nba"));
    }

    #[test]
    fn the_sweep_drops_a_failed_standings_attempt_of_an_unconfigured_league_after_the_ttl() {
        mock::reset();
        mock::set_now(24_000_000);
        store_standings_attempt("nfl", 24_000_000).expect("the attempt stores");
        store_standings_attempt("nba", 24_000_000).expect("the attempt stores");
        assert!(is_standings_attempt_fresh("nba"));

        let removed = sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs");
        assert_eq!(removed, 0, "a fresh attempt stays even when its league left");

        mock::advance(i64::from(TTL_STANDINGS_SECS));
        assert!(!is_standings_attempt_fresh("nba"), "the attempt memory has passed");
        let removed = sweep(20261128, 20261130, &["nfl".to_string()], &[]).expect("the sweep runs");
        assert_eq!(removed, 1, "after the ttl the unconfigured league's attempt goes");
        assert!(is_standings_attempt_present("nfl"), "expired but configured stays");
        assert!(!is_standings_attempt_present("nba"));
    }

    #[test]
    fn the_slot_of_a_team_is_a_fixed_number() {
        assert_eq!(season_slot("nfl", "8"), 117, "the stable hash guards the slot");
        assert_eq!(season_key("nfl", "8"), "season:117");
        assert_eq!(season_slot(" NFL ", " 8 "), 117, "the league is trimmed and lowercased");
        assert_eq!(season_fail_key("nfl", "8"), "seasonfail:117");
    }

    #[test]
    fn a_second_team_in_a_slot_evicts_the_first() {
        mock::reset();
        mock::set_now(26_000_000);
        let other = team_sharing_slot("nfl", "8");
        let first = SeasonEntry {
            league: "nfl".to_string(),
            team: "8".to_string(),
            bye_week: Some(1),
            games: vec![event("a", 1, StatusState::Final)],
        };
        store_season("nfl", "8", &first, TTL_SEASON_SECS).expect("the first season stores");
        assert_eq!(load_season("nfl", "8"), Some((first, Some(26_000_000))));

        let second =
            SeasonEntry { league: "nfl".to_string(), team: other.clone(), bye_week: Some(2), games: Vec::new() };
        store_season("nfl", &other, &second, TTL_SEASON_SECS).expect("the second season stores");
        assert_eq!(load_season("nfl", "8"), None, "the first team reads as not cached");
        assert!(!is_season_fresh("nfl", "8"), "and never as fresh");
        assert_eq!(load_season("nfl", &other), Some((second, Some(26_000_000))));
        assert!(is_season_fresh("nfl", &other));
        let slot = format!("season:{}:", season_slot("nfl", "8"));
        assert_eq!(keys(&slot).len(), 1, "the overwritten slot leaves no parts of the first team");
    }

    #[test]
    fn the_failure_of_one_team_does_not_block_a_team_in_its_slot() {
        mock::reset();
        mock::set_now(27_000_000);
        let other = team_sharing_slot("nfl", "8");
        store_season_fail("nfl", "8", 27_000_000).expect("the failure stores");
        assert!(is_season_fail_fresh("nfl", "8"));
        assert!(!is_season_fail_fresh("nfl", &other), "the other team asks for its own season");
    }

    #[test]
    fn a_failure_keeps_the_stale_season_of_its_team() {
        mock::reset();
        mock::set_now(28_000_000);
        let entry = SeasonEntry {
            league: "nfl".to_string(),
            team: "8".to_string(),
            bye_week: Some(4),
            games: vec![event("g1", 1_800_000_000, StatusState::Final)],
        };
        store_season("nfl", "8", &entry, TTL_SEASON_SECS).expect("the season stores");
        mock::advance(i64::from(TTL_SEASON_SECS));
        assert!(!is_season_fresh("nfl", "8"), "the season is stale");

        store_season_fail("nfl", "8", 28_000_000 + i64::from(TTL_SEASON_SECS)).expect("the failure stores");
        assert!(is_season_fail_fresh("nfl", "8"));
        assert_eq!(
            load_season("nfl", "8"),
            Some((entry, Some(28_000_000))),
            "the stale season survives its failure memory"
        );
        assert!(!is_season_fresh("nfl", "8"));
    }

    #[test]
    fn a_thousand_teams_leave_at_most_128_season_keys() {
        mock::reset();
        mock::set_now(29_000_000);
        for index in 0..1000 {
            store_season("nfl", &index.to_string(), &SeasonEntry::default(), TTL_SEASON_SECS)
                .expect("the season stores");
        }
        let slots: BTreeSet<usize> = (0..1000).map(|index| season_slot("nfl", &index.to_string())).collect();
        let indexes = keys("season:")
            .iter()
            .filter(|key| {
                key.strip_prefix("season:")
                    .is_some_and(|slot| !slot.is_empty() && slot.bytes().all(|byte| byte.is_ascii_digit()))
            })
            .count();
        assert_eq!(indexes, slots.len(), "one index key per used slot");
        assert_eq!(slots.len(), SEASON_SLOTS, "a thousand teams fill every slot and no more");
    }

    #[test]
    fn a_provider_id_with_a_key_separator_cannot_name_another_key() {
        assert_eq!(team_key("nfl", "8"), "team:nfl:8", "a provider id is unchanged");
        assert_eq!(stats_key(" nfl ", " 8 "), "stats:nfl:8");
        assert_eq!(team_key("nfl", "8:12"), "team:nfl:8_12");
        assert_eq!(stats_key("nfl", "8:12"), "stats:nfl:8_12", "the separator of the key is out of reach");
    }
}
