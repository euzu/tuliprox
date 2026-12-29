//! The rpc exports: cached events, the match report, the planned channels, the
//! configured team channels, the aliases and the stream corrections.
//!
//! Every read call answers from the KV store and never fetches: a UI or an MCP
//! tool must not turn into a provider call. The write calls only touch the
//! plugin's own user data.

use crate::{
    cache, leagues,
    lifecycle::identity::{base_event_id, FeedSide},
    model::{Event, StatusState},
    pipeline,
    settings::FallbackStreams,
    state::{
        match_cache,
        matches::{self, MatchCounts},
        plans::{self, StoredChannel},
        registry::{resolve_input_name, seen_entries},
        user,
    },
    team::{self, managed, team_template, TeamCatalog, TeamMode},
    time, Settings,
};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc};
use tuliprox_plugin_sdk::prelude::*;

/// The rpc methods of `manifest.yml`.
pub const GET_EVENTS: &str = "get-events";
pub const GET_PLAYER_EVENTS: &str = "get-player-events";
pub const GET_PLAYER_STANDINGS: &str = "get-player-standings";
pub const GET_PLAYER_TEAM_SEASON: &str = "get-player-team-season";
pub const GET_MATCH_REPORT: &str = "get-match-report";
pub const GET_CHANNELS: &str = "get-channels";
pub const GET_TEAMS: &str = "get-teams";
pub const SET_ALIAS: &str = "set-alias";
pub const DELETE_ALIAS: &str = "delete-alias";
pub const LIST_ALIASES: &str = "list-aliases";
pub const SET_CORRECTION: &str = "set-correction";
pub const DELETE_CORRECTION: &str = "delete-correction";

const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 500;
/// The widest range one call serves; more is a mistake, not a request.
const MAX_RANGE_DAYS: i64 = 31;
/// The widest range the player answer serves, both ends included.
const PLAYER_RANGE_DAYS: i64 = 7;
/// The lookback default: yesterday is still in a guide, whatever the hour.
const DEFAULT_LOOKBACK_DAYS: i64 = 1;
/// How many uncached days the answer names.
const MISSING_LISTED: usize = 64;
/// The host refuses an rpc result above 256 KiB; the answers stop here, well
/// short of it, so the JSON wrapper and the lists fit too.
const MAX_RESULT_BYTES: usize = 200 * 1024;
/// Room left beside the items for the answer's own fields and the JSON wrapper.
const ENVELOPE_RESERVE_BYTES: usize = 8 * 1024;
/// Hard byte ceiling for the serialized items of one page, leaving room for the
/// response envelope under [`MAX_RESULT_BYTES`].
const HARD_BUDGET_BYTES: usize = MAX_RESULT_BYTES - ENVELOPE_RESERVE_BYTES;
/// Per-method payload budgets, each below the host cap.
const EVENTS_BUDGET_BYTES: usize = HARD_BUDGET_BYTES;
const PLAYER_EVENTS_BUDGET_BYTES: usize = HARD_BUDGET_BYTES;
const PLAYER_STANDINGS_BUDGET_BYTES: usize = HARD_BUDGET_BYTES;
const PLAYER_SEASON_BUDGET_BYTES: usize = HARD_BUDGET_BYTES;
/// Timeout of one season request from a player hook, per phase and in total:
/// a soccer season asks two URLs, so both stay below the five-second hook
/// deadline with room for parsing and answering.
const SEASON_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// The most `managed_channel_ref` objects one player answer carries: the host
/// refuses an answer with more.
const MAX_PLAYER_CHANNEL_REFS: usize = 2_000;
const REPORT_BUDGET_BYTES: usize = 96 * 1024;
const CHANNELS_BUDGET_BYTES: usize = 96 * 1024;
const TEAMS_BUDGET_BYTES: usize = 64 * 1024;
const ALIASES_BUDGET_BYTES: usize = 64 * 1024;
/// The match report lists at most this many streams.
const MAX_REPORT_STREAMS: usize = 2_000;

const fn is_zero(count: &usize) -> bool { *count == 0 }

const fn is_false(flag: &bool) -> bool { !*flag }

/// Whether one more entry fits the budget; the running size is updated when it
/// does.
fn fits(used: &mut usize, size: usize, budget: usize) -> bool {
    if used.saturating_add(size) > budget {
        return false;
    }
    *used = used.saturating_add(size);
    true
}

/// Serialized JSON byte length of `value`, including the list-separator byte.
fn serialized_size<T: Serialize>(value: &T) -> usize {
    serde_json::to_string(value).map_or(HARD_BUDGET_BYTES.saturating_add(1), |json| json.len().saturating_add(1))
}

enum PageStep<T> {
    Push(T),
    Skipped,
    Stop,
}

/// Shared byte and item budget across the five paged read RPCs.
///
/// Every page advances past at least one entry from `offset`: when the head
/// entry exceeds the method's soft `budget` yet fits [`HARD_BUDGET_BYTES`], it
/// ships alone; when it exceeds [`HARD_BUDGET_BYTES`], `shorten` trims it in
/// place if possible, and otherwise the entry is skipped with
/// [`Self::skipped_oversized`] incremented so `next_offset` still advances.
struct PageBudget {
    budget: usize,
    max_items: usize,
    used: usize,
    advanced: usize,
    skipped_oversized: usize,
    truncated: bool,
}

impl PageBudget {
    const fn new(budget: usize, max_items: usize) -> Self {
        Self { budget, max_items, used: 0, advanced: 0, skipped_oversized: 0, truncated: false }
    }

    const fn exhausted(&self) -> bool {
        self.advanced >= self.max_items || (self.advanced > 0 && self.used >= self.budget)
    }

    const fn stop(&mut self) { self.truncated = true; }

    fn push<T: Serialize>(&mut self, mut entry: T, shorten: impl FnOnce(&mut T)) -> PageStep<T> {
        if self.exhausted() {
            self.truncated = true;
            return PageStep::Stop;
        }
        let size = serialized_size(&entry);
        if fits(&mut self.used, size, self.budget) {
            self.advanced = self.advanced.saturating_add(1);
            return PageStep::Push(entry);
        }
        if self.advanced > 0 {
            self.truncated = true;
            return PageStep::Stop;
        }
        if size <= HARD_BUDGET_BYTES {
            self.used = size;
            self.advanced = 1;
            return PageStep::Push(entry);
        }
        shorten(&mut entry);
        let shortened = serialized_size(&entry);
        if shortened <= HARD_BUDGET_BYTES {
            self.used = shortened;
            self.advanced = 1;
            return PageStep::Push(entry);
        }
        self.used = HARD_BUDGET_BYTES;
        self.advanced = 1;
        self.skipped_oversized = self.skipped_oversized.saturating_add(1);
        PageStep::Skipped
    }

    fn next_offset(&self, offset: usize) -> Option<usize> {
        self.truncated.then_some(offset.saturating_add(self.advanced))
    }
}

// =============================================================================
// get-events
// =============================================================================

/// Payload of `get-events` (see `rpc/get-events.schema.json`). Every field is
/// optional.
#[derive(Debug, Default, Deserialize)]
pub struct GetEvents {
    /// League code; absent or empty reads every configured league.
    #[serde(default)]
    pub league: Option<String>,
    /// First local day, `YYYY-MM-DD`. Defaults to yesterday.
    #[serde(default)]
    pub from: Option<String>,
    /// Last local day, `YYYY-MM-DD`. Defaults to today plus `days_ahead`.
    #[serde(default)]
    pub to: Option<String>,
    /// At most this many events, earliest first.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Skip this many events; the next page of a truncated answer.
    #[serde(default)]
    pub offset: Option<usize>,
}

/// One event as the answer carries it: the cached event plus the estimated end.
#[derive(Debug, Serialize)]
pub struct EventView {
    #[serde(flatten)]
    pub event: Event,
    /// Unix seconds the event plausibly ends, from the sport's usual length.
    pub stop_unix: i64,
    /// The league's display name, for a listing that has no league table at hand.
    pub league_name: String,
}

/// The answer of `get-events`.
#[derive(Debug, Serialize)]
pub struct EventsView {
    /// The host clock the local days were computed from.
    pub now: i64,
    pub timezone: String,
    pub from: String,
    pub to: String,
    /// The leagues the answer covers, in the configured order.
    pub leagues: Vec<String>,
    pub events: Vec<EventView>,
    /// `true` when `limit` or the result size budget cut the list short.
    pub truncated: bool,
    /// Entries skipped on this page because one entry exceeded the hard limit.
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_oversized: usize,
    /// Days that are not in the cache yet (`<league>:<yyyymmdd>`), at most 64.
    pub missing_days: Vec<String>,
    /// The offset of the next page, when the answer was cut short.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// `rpc.call`: dispatch by method name.
pub fn call(method: &str, payload: &str) -> Result<String, String> {
    let settings = Settings::current()?;
    let events_settings = Arc::clone(&settings);
    let player_settings = Arc::clone(&settings);
    let standings_settings = Arc::clone(&settings);
    let season_settings = Arc::clone(&settings);
    let report_settings = Arc::clone(&settings);
    let channels_settings = Arc::clone(&settings);
    let teams_settings = Arc::clone(&settings);
    rpc::Router::new()
        .route(GET_EVENTS, move |request: Option<GetEvents>| get_events(&events_settings, &request.unwrap_or_default()))
        .route(GET_PLAYER_EVENTS, move |request: Option<GetPlayerEvents>| {
            get_player_events(&player_settings, &request.unwrap_or_default())
        })
        .route(GET_PLAYER_STANDINGS, move |request: Option<GetPlayerStandings>| {
            get_player_standings(&standings_settings, &request.unwrap_or_default())
        })
        .route(GET_PLAYER_TEAM_SEASON, move |request: Option<GetPlayerTeamSeason>| {
            get_player_team_season(&season_settings, &request.unwrap_or_default())
        })
        .route(GET_MATCH_REPORT, move |request: Option<GetMatchReport>| {
            get_match_report(&report_settings, &request.unwrap_or_default())
        })
        .route(GET_CHANNELS, move |request: Option<GetChannels>| {
            get_channels(&channels_settings, &request.unwrap_or_default())
        })
        .route(GET_TEAMS, move |request: Option<GetTeams>| get_teams(&teams_settings, &request.unwrap_or_default()))
        .route(LIST_ALIASES, |request: Option<Page>| list_aliases(&request.unwrap_or_default()))
        .route(SET_ALIAS, |request: SetAlias| set_alias(&request))
        .route(DELETE_ALIAS, |request: AliasRef| delete_alias(&request))
        .route(SET_CORRECTION, |request: SetCorrection| set_correction(&request))
        .route(DELETE_CORRECTION, |request: CorrectionRef| delete_correction(&request))
        .dispatch(method, payload)
        .map(truncate_result)
}

/// Keeps an answer inside the host's result budget.
fn truncate_result(answer: String) -> String {
    if answer.len() <= MAX_RESULT_BYTES {
        answer
    } else {
        format!("{{\"error\":\"the answer is larger than {MAX_RESULT_BYTES} bytes\"}}")
    }
}

/// The cached events of the requested days.
pub fn get_events(settings: &Settings, request: &GetEvents) -> Result<EventsView, String> {
    let tz = settings.timezone_or_utc();
    let now = clock::now_unix();
    let today =
        time::local_date(&tz, now).ok_or_else(|| format!("the host clock reading {now} is outside the calendar"))?;
    let from = match &request.from {
        Some(text) => parse_day(text)?,
        None => time::shift(today, -DEFAULT_LOOKBACK_DAYS)
            .ok_or_else(|| "the default from-date is outside the calendar".to_string())?,
    };
    let to = match &request.to {
        Some(text) => parse_day(text)?,
        None => time::shift(today, i64::from(settings.days_ahead()))
            .ok_or_else(|| "the default to-date is outside the calendar".to_string())?,
    };
    if to < from {
        return Err(format!("`to` {to} is before `from` {from}"));
    }
    if (to - from).num_days() >= MAX_RANGE_DAYS {
        return Err(format!("the range is at most {MAX_RANGE_DAYS} days"));
    }
    let limit = request.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let codes = match request.league.as_deref().map(str::trim).filter(|league| !league.is_empty()) {
        Some(league) => vec![league_code(league)?],
        None => settings.all_league_codes(),
    };

    let mut missing_days: Vec<String> = Vec::new();
    let mut found: Vec<Event> = cached_range(&codes, from, to, |code, day| {
        if missing_days.len() < MISSING_LISTED {
            missing_days.push(format!("{code}:{}", time::key_of(day)));
        }
    })
    .into_iter()
    .map(|(event, _)| event)
    .collect();

    found.sort_by(|left, right| (left.start_unix, &left.id).cmp(&(right.start_unix, &right.id)));
    let mut seen = HashSet::new();
    found.retain(|event| seen.insert(event.id.clone()));
    let offset = request.offset.unwrap_or(0);
    let mut page = PageBudget::new(EVENTS_BUDGET_BYTES, limit);
    let mut views: Vec<EventView> = Vec::new();
    for event in found.into_iter().skip(offset) {
        if page.exhausted() {
            page.stop();
            break;
        }
        let view = EventView {
            league_name: leagues::get(&event.league)
                .map_or_else(|| event.league.clone(), |league| league.display().to_string()),
            stop_unix: event.end_unix(),
            event,
        };
        match page.push(view, |_| {}) {
            PageStep::Push(view) => views.push(view),
            PageStep::Skipped => {}
            PageStep::Stop => break,
        }
    }

    Ok(EventsView {
        now,
        timezone: tz.name().to_string(),
        from: from.to_string(),
        to: to.to_string(),
        leagues: codes,
        next_offset: page.next_offset(offset),
        events: views,
        truncated: page.truncated,
        skipped_oversized: page.skipped_oversized,
        missing_days,
    })
}

// =============================================================================
// get-player-events
// =============================================================================

/// Payload of `get-player-events` (see `rpc/get-player-events.schema.json`).
/// Every field is optional; the caller's playlist is never named here, the host
/// resolves the channel references it answers with.
#[derive(Debug, Default, Deserialize)]
pub struct GetPlayerEvents {
    /// First local day, `YYYY-MM-DD`. Defaults to today.
    #[serde(default)]
    pub from: Option<String>,
    /// Last local day, `YYYY-MM-DD`. Defaults to tomorrow.
    #[serde(default)]
    pub to: Option<String>,
    /// League code; absent or empty reads every configured league.
    #[serde(default)]
    pub league: Option<String>,
    /// Keep only the events that are live at the host clock.
    #[serde(default)]
    pub live_only: Option<bool>,
    /// At most this many events, earliest first.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// One side of an event as a player sees it.
#[derive(Debug, Serialize)]
pub struct PlayerTeamView {
    /// `<provider>:<sport>:<provider team id>`, the same key in every league.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub abbreviation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<i64>,
}

/// The managed channel reference the host resolves: the binding it belongs to
/// and the id the managed-channel reconcile published for it.
#[derive(Debug, Serialize)]
pub struct ManagedChannelRef {
    /// `input` or `target`.
    pub destination: String,
    /// The binding name.
    pub name: String,
    /// The managed channel id.
    pub id: String,
}

/// One channel of the caller's playlist that shows the event.
#[derive(Debug, Serialize)]
pub struct PlayerChannelView {
    /// `event` or `team`.
    pub kind: &'static str,
    /// The card segment of a racing or combat-sport channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment: Option<String>,
    /// The team of a team channel: its abbreviation, else its provider id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Resolved by the host against the caller's target.
    pub managed_channel_ref: ManagedChannelRef,
}

/// One event as the player answer carries it.
#[derive(Debug, Serialize)]
pub struct PlayerEventView {
    pub id: String,
    pub league: String,
    pub sport: String,
    pub name: String,
    /// UTC unix seconds.
    pub start: i64,
    /// UTC unix seconds the event plausibly ends, from the sport's usual length.
    pub end: i64,
    /// `scheduled`, `live`, `final`, `postponed` or `cancelled`.
    pub status: StatusState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<String>,
    /// Absent for a single-entry event (a race, a tournament day).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<PlayerTeamView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub away: Option<PlayerTeamView>,
    /// The racing venue's circuit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circuit: Option<String>,
    /// The racing weekend's sessions, in their stored order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<String>,
    /// The tennis tournament's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tournament: Option<String>,
    /// The tennis round's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<String>,
    /// A combat-sport card's weight class.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_class: Option<String>,
    /// The host clock the event's day was cached at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<i64>,
    /// The caller's channels that show the event, once the host resolved them.
    pub channels: Vec<PlayerChannelView>,
    /// `true` when an oversized answer dropped this event's channel list.
    #[serde(skip_serializing_if = "is_false")]
    pub channels_truncated: bool,
}

/// One league the player answer reads, also when it has no event in the range.
#[derive(Debug, Serialize)]
pub struct PlayerLeagueView {
    pub code: String,
    pub name: String,
    /// The short display form from the built-in table, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    /// Whether the league can have tables and team seasons: an ESPN league with team endpoints.
    #[serde(skip_serializing_if = "is_false")]
    pub team_data: bool,
}

/// The answer of `get-player-events`.
#[derive(Debug, Serialize)]
pub struct PlayerEventsView {
    /// The host clock the local days were computed from.
    pub now: i64,
    pub timezone: String,
    pub from: String,
    pub to: String,
    /// Every league the call reads, in read order.
    pub leagues: Vec<PlayerLeagueView>,
    pub events: Vec<PlayerEventView>,
    /// `true` when `limit` or the result size budget cut the list short.
    pub truncated: bool,
    /// Entries skipped on this page because one entry exceeded the hard limit.
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_oversized: usize,
}

/// The cached events of the requested days with the channels of the caller's
/// playlist that show them.
///
/// The answer names no input, provider or URL: a channel is a binding and a
/// managed id the host resolves against the caller's own target. A reference the
/// playlist does not carry is dropped by the host, so an event of another target
/// or an ended channel never reaches the player.
///
/// # Errors
/// A date that is not a day, a range longer than seven days or running
/// backwards, and a league code that is not one. A stored plan that cannot be
/// read is logged and skipped: its error text names KV keys the player must not
/// see.
pub fn get_player_events(settings: &Settings, request: &GetPlayerEvents) -> Result<PlayerEventsView, String> {
    let tz = settings.timezone_or_utc();
    let now = clock::now_unix();
    let today =
        time::local_date(&tz, now).ok_or_else(|| format!("the host clock reading {now} is outside the calendar"))?;
    let from = match &request.from {
        Some(text) => parse_day(text)?,
        None => today,
    };
    let to = match &request.to {
        Some(text) => parse_day(text)?,
        None => time::shift(today, 1).ok_or_else(|| "the default to-date is outside the calendar".to_string())?,
    };
    if to < from {
        return Err(format!("`to` {to} is before `from` {from}"));
    }
    if (to - from).num_days() >= PLAYER_RANGE_DAYS {
        return Err(format!("the range is longer than {PLAYER_RANGE_DAYS} days"));
    }
    let limit = request.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let codes = match request.league.as_deref().map(str::trim).filter(|league| !league.is_empty()) {
        Some(league) => vec![league_code(league)?],
        None => player_league_codes(settings),
    };

    // ESPN buckets a scoreboard day in US Eastern, so a game of the local range can sit
    // in a neighbouring bucket: read one day beyond each end and filter by local date.
    let read_from = time::shift(from, -1).unwrap_or(from);
    let read_to = time::shift(to, 1).unwrap_or(to);
    let mut found = cached_range(&codes, read_from, read_to, |_, _| {});
    for (game, fetched_at) in team_schedule_games(settings, &codes) {
        match found.iter_mut().find(|(event, _)| event.id == game.id) {
            Some(held) if held.1.unwrap_or(i64::MIN) >= fetched_at.unwrap_or(i64::MIN) => {}
            Some(held) => *held = (game, fetched_at),
            None => found.push((game, fetched_at)),
        }
    }
    let live_allowed = request.live_only.unwrap_or(false) || (from <= today && today <= to);
    found.retain(|(event, _)| {
        time::local_date(&tz, event.start_unix).is_some_and(|day| from <= day && day <= to)
            || (live_allowed && event.status.state == StatusState::Live)
    });
    found.sort_by(|left, right| (left.0.start_unix, &left.0.id).cmp(&(right.0.start_unix, &right.0.id)));
    let mut seen = HashSet::new();
    found.retain(|(event, _)| seen.insert(event.id.clone()));
    if request.live_only.unwrap_or(false) {
        found.retain(|(event, _)| event.status.state == StatusState::Live);
    }

    let league_views: Vec<PlayerLeagueView> = codes.iter().map(|code| player_league_view(code)).collect();
    // The league list spends from the same budget as the events, so the whole
    // answer stays under the host cap also with the configured maximum leagues
    // plus the leagues of the configured teams.
    let leagues_bytes = serde_json::to_string(&league_views).map_or(0, |json| json.len());
    let events_budget = PLAYER_EVENTS_BUDGET_BYTES.saturating_sub(leagues_bytes.saturating_add(64));

    let mut channels = player_channels(settings, found.iter().map(|(event, _)| event), now);
    let mut page = PageBudget::new(events_budget, limit);
    let mut views: Vec<PlayerEventView> = Vec::new();
    let mut dropped_channels = false;
    let mut channel_refs = 0usize;
    for (event, fetched_at) in found {
        if page.exhausted() {
            page.stop();
            break;
        }
        let mut view = PlayerEventView {
            channels: channels.remove(&event.id).unwrap_or_default(),
            ..PlayerEventView::of(&event, fetched_at)
        };
        // The host refuses an answer that carries more channel references than its
        // cap. An event that would pass it waits for a later call; the first event
        // alone ships with its channels cut to the cap.
        if channel_refs.saturating_add(view.channels.len()) > MAX_PLAYER_CHANNEL_REFS {
            if channel_refs > 0 {
                page.stop();
                break;
            }
            view.channels.truncate(MAX_PLAYER_CHANNEL_REFS);
            view.channels_truncated = true;
        }
        match page.push(view, shorten_player_event) {
            PageStep::Push(view) => {
                channel_refs = channel_refs.saturating_add(view.channels.len());
                dropped_channels = dropped_channels || view.channels_truncated;
                views.push(view);
            }
            PageStep::Skipped => {}
            PageStep::Stop => break,
        }
    }

    let mut answer = PlayerEventsView {
        now,
        timezone: tz.name().to_string(),
        from: from.to_string(),
        to: to.to_string(),
        leagues: league_views,
        events: views,
        truncated: page.truncated || dropped_channels,
        skipped_oversized: page.skipped_oversized,
    };
    // A first event that shipped alone can still pass the host cap together
    // with the league list; cut channels, then events from the end, until it fits.
    cut_player_answer_to_cap(&mut answer);
    Ok(answer)
}

impl PlayerEventView {
    /// The player view of one cached event, without its channels.
    fn of(event: &Event, fetched_at: Option<i64>) -> Self {
        let two_sided = event.home != event.away;
        Self {
            id: event.id.clone(),
            league: event.league.clone(),
            sport: event.sport.clone(),
            name: event.name.clone(),
            start: event.start_unix,
            end: event.end_unix(),
            status: event.status.state,
            period: event.status.period,
            clock: event.status.clock.clone(),
            home: two_sided.then(|| PlayerTeamView::of(&event.home, event.home_score, &event.sport)),
            away: two_sided.then(|| PlayerTeamView::of(&event.away, event.away_score, &event.sport)),
            circuit: event.circuit_name.clone(),
            sessions: event
                .sessions
                .iter()
                .map(|session| session.name.clone())
                .filter(|name| !name.is_empty())
                .collect(),
            tournament: event.tournament_name.clone(),
            round: event.round_name.clone(),
            weight_class: event.weight_class.clone(),
            updated: fetched_at,
            channels: Vec::new(),
            channels_truncated: false,
        }
    }
}

/// The stable key of one team: `<provider>:<sport>:<provider team id>`.
/// The sport is the team's own, else the event's. The league plays no part, so
/// the same club keys alike in its league and in a cup. `None` when the
/// provider or the id is empty, or the key holds a character outside
/// `A-Za-z0-9:._-` or is longer than 128 characters.
fn player_team_key(team: &crate::model::Team, event_sport: &str) -> Option<String> {
    let sport = if team.sport.is_empty() { event_sport } else { team.sport.as_str() };
    if team.provider.is_empty() || team.id.is_empty() {
        return None;
    }
    let key = format!("{}:{sport}:{}", team.provider, team.id);
    let valid = key.len() <= 128
        && key.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'.' | b'_' | b'-'));
    valid.then_some(key)
}

/// Whether a league can have tables and team seasons: an ESPN league with team endpoints.
pub(crate) fn league_has_team_data(code: &str) -> bool {
    leagues::route(code).is_some_and(|route| !crate::providers::espn::team_endpoints_absent(&route))
}

/// One read league by its code and the built-in table. A code the table does
/// not know names itself and carries neither short name nor logo.
fn player_league_view(code: &str) -> PlayerLeagueView {
    match leagues::get(code) {
        Some(league) => PlayerLeagueView {
            code: code.to_string(),
            name: league.display().to_string(),
            short_name: league.league_alias.clone().filter(|alias| !alias.is_empty()),
            logo: league.logo_url.clone().filter(|url| !url.is_empty()),
            team_data: league_has_team_data(code),
        },
        None => PlayerLeagueView {
            code: code.to_string(),
            name: code.to_string(),
            short_name: None,
            logo: None,
            team_data: league_has_team_data(code),
        },
    }
}

impl PlayerTeamView {
    /// One side of the event, with the score the event carries.
    fn of(team: &crate::model::Team, score: Option<i64>, event_sport: &str) -> Self {
        Self {
            id: player_team_key(team, event_sport),
            name: team.display().to_string(),
            abbreviation: team.abbreviation.clone(),
            logo: team.logo_url.clone(),
            score,
        }
    }
}

/// Cuts an answer that still passes the host cap: the channels of the last event
/// first, then whole events from the end, until the serialized answer fits.
fn cut_player_answer_to_cap(answer: &mut PlayerEventsView) {
    while serde_json::to_string(answer).map_or(usize::MAX, |json| json.len()) > MAX_RESULT_BYTES {
        match answer.events.last_mut() {
            Some(last) if !last.channels.is_empty() => shorten_player_event(last),
            Some(_) => {
                answer.events.pop();
            }
            None => break,
        }
        answer.truncated = true;
    }
}

/// Drops the channel list of an event that does not fit the page on its own.
fn shorten_player_event(view: &mut PlayerEventView) {
    if view.channels.is_empty() {
        return;
    }
    view.channels = Vec::new();
    view.channels_truncated = true;
}

/// The leagues the player answer reads: every configured league and the league
/// of every configured team channel.
pub(crate) fn player_league_codes(settings: &Settings) -> Vec<String> {
    let mut codes = settings.all_league_codes();
    for config in settings.teams() {
        if !codes.contains(&config.league) {
            codes.push(config.league);
        }
    }
    codes
}

// =============================================================================
// get-player-standings
// =============================================================================

/// Payload of `get-player-standings` (see `rpc/get-player-standings.schema.json`).
#[derive(Debug, Default, Deserialize)]
pub struct GetPlayerStandings {
    /// League code; required, and one the player answer reads.
    #[serde(default)]
    pub league: Option<String>,
}

/// One team of a standings row as the player answer carries it.
#[derive(Debug, Serialize)]
pub struct PlayerStandingsTeamView {
    /// The `player_team_key` of the team, the favourite-team key form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abbreviation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
}

/// One row of a standings group as the player answer carries it.
#[derive(Debug, Serialize)]
pub struct PlayerStandingsRowView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<i64>,
    pub team: PlayerStandingsTeamView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<crate::model::StandingsNote>,
    pub stats: Vec<crate::model::StandingsStat>,
}

/// One group of a standings table as the player answer carries it.
#[derive(Debug, Serialize)]
pub struct PlayerStandingsGroupView {
    pub name: String,
    pub rows: Vec<PlayerStandingsRowView>,
}

/// The answer of `get-player-standings`.
#[derive(Debug, Serialize)]
pub struct PlayerStandingsView {
    pub league: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<String>,
    /// The host clock the cached table was fetched at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<i64>,
    pub groups: Vec<PlayerStandingsGroupView>,
    /// `false` when the league has no table in the cache (yet).
    pub available: bool,
    /// `true` when the parser bounds or the size budget cut the table short.
    pub truncated: bool,
}

/// The cached standings table of one league.
///
/// The call only reads the cache: the `refresh-schedules` task writes the
/// table, so a player call never makes a request. A stale table is served.
///
/// # Errors
/// A missing or malformed league code, and a league the player answer does
/// not read. A known league without a table answers `available: false`.
pub fn get_player_standings(settings: &Settings, request: &GetPlayerStandings) -> Result<PlayerStandingsView, String> {
    let code = requested_league(request.league.as_deref())?;
    if !player_league_codes(settings).iter().any(|known| known == &code) {
        return Err(format!("`{code}` is not a configured league"));
    }
    let (table, updated) = cache::load_standings(&code).unwrap_or_default();
    let sport = leagues::route(&code).map_or_else(String::new, |route| route.sport);
    let mut groups: Vec<PlayerStandingsGroupView> = Vec::new();
    for group in &table.groups {
        let mut rows: Vec<PlayerStandingsRowView> = Vec::new();
        for row in &group.rows {
            let id = row.team.id.as_deref().map(|team_id| {
                let team = crate::model::Team {
                    id: team_id.to_string(),
                    provider: crate::providers::espn::PROVIDER.to_string(),
                    sport: sport.clone(),
                    ..crate::model::Team::default()
                };
                player_team_key(&team, &sport)
            });
            rows.push(PlayerStandingsRowView {
                rank: row.rank,
                team: PlayerStandingsTeamView {
                    id: id.flatten(),
                    name: row.team.name.clone(),
                    abbreviation: row.team.abbreviation.clone(),
                    logo: row.team.logo.clone(),
                },
                note: row.note.clone(),
                stats: row.stats.clone(),
            });
        }
        groups.push(PlayerStandingsGroupView { name: group.name.clone(), rows });
    }
    let mut answer = PlayerStandingsView {
        league: code.clone(),
        name: player_league_view(&code).name,
        season: table.season.clone(),
        updated,
        groups,
        available: table.has_rows(),
        truncated: table.truncated,
    };
    // The parser bounds keep even the widest table small, but long names can
    // still pass the host cap together: drop rows from the end until it fits.
    while serde_json::to_string(&answer).map_or(usize::MAX, |json| json.len()) > PLAYER_STANDINGS_BUDGET_BYTES {
        match answer.groups.last_mut() {
            Some(group) if !group.rows.is_empty() => {
                group.rows.pop();
            }
            Some(_) => {
                answer.groups.pop();
            }
            None => break,
        }
        answer.truncated = true;
    }
    Ok(answer)
}

/// A requested league code: present, and a league code.
fn requested_league(league: Option<&str>) -> Result<String, String> {
    let text = league.map(str::trim).filter(|text| !text.is_empty()).ok_or("`league` is required")?;
    league_code(text)
}

// =============================================================================
// get-player-team-season
// =============================================================================

/// Payload of `get-player-team-season` (see `rpc/get-player-team-season.schema.json`).
#[derive(Debug, Default, Deserialize)]
pub struct GetPlayerTeamSeason {
    /// A team key as `get-player-events` carries it in `home.id` / `away.id`.
    #[serde(default)]
    pub team: Option<String>,
    /// League code; required, and one the player answer reads.
    #[serde(default)]
    pub league: Option<String>,
}

/// The answer of `get-player-team-season`.
#[derive(Debug, Serialize)]
pub struct PlayerTeamSeasonView {
    /// The team key as requested.
    pub team: String,
    pub league: String,
    /// The host clock the answer was built at.
    pub now: i64,
    pub timezone: String,
    /// The host clock the served season was fetched at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<i64>,
    /// `false` when no season could be served; `reason` says why.
    pub available: bool,
    /// `unsupported`, `busy` or `failed`, when `available` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The bye week of an American schedule, when the provider names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bye_week: Option<i64>,
    /// The season games, earliest first, without channels.
    pub games: Vec<PlayerEventView>,
    /// `true` when the game bound or the size budget cut the list short.
    pub truncated: bool,
}

/// One team's season: its played and coming games.
///
/// Unlike `get-player-standings` this call may fetch from ESPN, because the
/// plugin does not know the favourite teams a visit asks about. The fetch is
/// bounded three ways - a three-hour cache, a plugin-wide budget of twenty
/// fetches in ten minutes counted before the request, and the ESPN backoff
/// gate - and each URL is asked once with a short timeout, so the call stays
/// inside the hook deadline. A stale season is served when no fetch is
/// allowed or a fetch fails; a failed fetch is remembered for five minutes.
///
/// # Errors
/// A missing league or team, a league code that is not one, and a team key
/// that is not `<provider>:<sport>:<id>` with a provider id. A well-formed
/// key of another provider or sport, a league the player answer does not
/// read, and a league without team endpoints answer `available: false` with
/// `reason: "unsupported"`.
pub fn get_player_team_season(
    settings: &Settings,
    request: &GetPlayerTeamSeason,
) -> Result<PlayerTeamSeasonView, String> {
    let now = clock::now_unix();
    let tz = settings.timezone_or_utc();
    let code = requested_league(request.league.as_deref())?;
    let team_text =
        request.team.as_deref().map(str::trim).filter(|text| !text.is_empty()).ok_or("`team` is required")?;
    let (provider, sport, team_id) = parse_player_team_key(team_text)?;

    let empty = |view: &mut PlayerTeamSeasonView, reason: &str| {
        view.available = false;
        view.reason = Some(reason.to_string());
    };
    let mut answer = PlayerTeamSeasonView {
        team: team_text.to_string(),
        league: code.clone(),
        now,
        timezone: tz.name().to_string(),
        updated: None,
        available: false,
        reason: None,
        bye_week: None,
        games: Vec::new(),
        truncated: false,
    };

    let route = leagues::route(&code);
    let supported = provider.eq_ignore_ascii_case(crate::providers::espn::PROVIDER)
        && route.as_ref().is_some_and(|route| sport.eq_ignore_ascii_case(&route.sport))
        && player_league_codes(settings).iter().any(|known| known == &code)
        && league_has_team_data(&code);
    if !supported {
        empty(&mut answer, "unsupported");
        return Ok(answer);
    }

    let read = cache::load_season_with_freshness(&code, &team_id);
    let fresh = read.as_ref().is_some_and(|(_, _, is_fresh)| *is_fresh);
    let mut served = read.map(|(entry, fetched_at, _)| (entry, fetched_at));
    let mut blocked: Option<&str> = None;
    if !fresh {
        if cache::is_season_fail_fresh(&code, &team_id) {
            blocked = Some("failed");
        } else if crate::providers::backoff::Gate::ESPN.active(now).is_some() || !cache::try_consume_season_fetch(now) {
            // The backoff gate is read first, so a wait spends no fetch budget.
            blocked = Some("busy");
        } else {
            let provider = crate::providers::espn::Provider::new(settings.base_url());
            match provider.team_season(&code, &team_id, &tz, SEASON_TIMEOUT) {
                Ok((games, bye_week)) => {
                    let entry = cache::SeasonEntry { league: code.clone(), team: team_id.clone(), bye_week, games };
                    let fetched_at = match cache::store_season(&code, &team_id, &entry, cache::TTL_SEASON_SECS) {
                        Ok(fetched_at) => fetched_at,
                        Err(err) => {
                            warn!("the season of `{code}` team `{team_id}` could not be cached: {err}");
                            now
                        }
                    };
                    served = Some((entry, Some(fetched_at)));
                }
                Err(err) => {
                    if err.backoff_until().is_some() {
                        blocked = Some("busy");
                    } else {
                        blocked = Some("failed");
                        if let Err(store_err) = cache::store_season_fail(&code, &team_id, now) {
                            warn!("the failed season of `{code}` team `{team_id}` could not be kept: {store_err}");
                        }
                        debug!("the season of `{code}` team `{team_id}` could not be fetched: {err}");
                    }
                }
            }
        }
    }

    let Some((entry, fetched_at)) = served else {
        empty(&mut answer, blocked.unwrap_or("failed"));
        return Ok(answer);
    };
    answer.available = true;
    answer.updated = fetched_at;
    answer.bye_week = entry.bye_week;
    let mut page = PageBudget::new(PLAYER_SEASON_BUDGET_BYTES, crate::providers::espn::MAX_SEASON_GAMES);
    for game in &entry.games {
        if page.exhausted() {
            page.stop();
            break;
        }
        match page.push(PlayerEventView::of(game, fetched_at), shorten_player_event) {
            PageStep::Push(view) => answer.games.push(view),
            PageStep::Skipped => {}
            PageStep::Stop => break,
        }
    }
    answer.truncated =
        page.truncated || page.skipped_oversized > 0 || entry.games.len() > crate::providers::espn::MAX_SEASON_GAMES;
    while serde_json::to_string(&answer).map_or(usize::MAX, |json| json.len()) > MAX_RESULT_BYTES {
        match answer.games.pop() {
            Some(_) => answer.truncated = true,
            None => break,
        }
    }
    Ok(answer)
}

/// A team key as the player answers carry it: `provider`, `sport` and the
/// provider team id, checked with the provider id rules.
fn parse_player_team_key(text: &str) -> Result<(String, String, String), String> {
    let malformed = || format!("`{text}` is not a team key");
    if text.len() > 128 {
        return Err(malformed());
    }
    let parts: Vec<&str> = text.split(':').collect();
    let [provider, sport, raw_id] = parts.as_slice() else {
        return Err(malformed());
    };
    if [provider, sport, raw_id].iter().any(|part| part.trim().is_empty()) {
        return Err(malformed());
    }
    let id = crate::providers::validate_path_id(raw_id).map_err(|_| malformed())?;
    Ok((provider.trim().to_string(), sport.trim().to_string(), id.to_string()))
}

/// The channel references of `events`, by event id.
///
/// Every stored plan contributes its event channels, and every configured
/// managed team whose game is inside its window contributes its team channel for
/// each known binding. The host drops a reference the caller's playlist does not
/// carry, so a binding that did not publish the channel costs the player nothing.
fn player_channels<'a>(
    settings: &Settings,
    events: impl Iterator<Item = &'a Event>,
    now: i64,
) -> std::collections::BTreeMap<String, Vec<PlayerChannelView>> {
    let present: std::collections::BTreeSet<&str> = events.map(|event| event.id.as_str()).collect();
    let bindings = match known_bindings(&seen_entries()) {
        Ok(bindings) => bindings,
        Err(err) => {
            warn!("the known bindings could not be read, the player answer carries no channels: {err}");
            return std::collections::BTreeMap::new();
        }
    };
    let mode = settings.fallback_streams();
    let mut by_event: std::collections::BTreeMap<String, Vec<PlayerChannelView>> = std::collections::BTreeMap::new();
    for binding in &bindings {
        let state = match plans::load(&binding.kind, &binding.name) {
            Ok(Some(state)) => state,
            Ok(None) => continue,
            Err(err) => {
                warn!("the stored plan of `{}:{}` is skipped for the player answer: {err}", binding.kind, binding.name);
                continue;
            }
        };
        for channel in &state.channels {
            if !channel_window_open(channel, now) {
                continue;
            }
            let Some(event_id) = channel_event_id(channel, &present) else { continue };
            let view = PlayerChannelView {
                kind: "event",
                segment: channel_segment(&channel.event_id, event_id, channel.segment.as_deref()).map(str::to_string),
                team: None,
                managed_channel_ref: ManagedChannelRef {
                    destination: binding.kind.clone(),
                    name: binding.name.clone(),
                    id: managed_channel_id(&channel.id, mode),
                },
            };
            by_event.entry(event_id.to_string()).or_default().push(view);
        }
    }
    for team_channel in player_team_channels(settings, &present, now) {
        for binding in &bindings {
            by_event.entry(team_channel.event_id.clone()).or_default().push(PlayerChannelView {
                kind: "team",
                segment: None,
                team: Some(team_channel.team.clone()),
                managed_channel_ref: ManagedChannelRef {
                    destination: binding.kind.clone(),
                    name: binding.name.clone(),
                    id: team_channel.channel_id.clone(),
                },
            });
        }
    }
    by_event
}

/// A managed team channel of a configured team whose game window is open now.
struct TeamChannelEntry {
    event_id: String,
    channel_id: String,
    /// The team's abbreviation, else its provider id.
    team: String,
}

/// The managed team channels the configured teams publish right now, as
/// [`crate::team::plan`] emits them: a `managed` team whose current game is
/// inside its lifecycle window.
fn player_team_channels(
    settings: &Settings,
    present: &std::collections::BTreeSet<&str>,
    now: i64,
) -> Vec<TeamChannelEntry> {
    let configured = settings.teams();
    if configured.is_empty() {
        return Vec::new();
    }
    let mut lists: std::collections::BTreeMap<String, Vec<crate::model::Team>> = std::collections::BTreeMap::new();
    for config in &configured {
        lists.entry(config.league.clone()).or_insert_with(|| cache::load_teams(&config.league).unwrap_or_default());
    }
    let (entries, _omitted) = TeamCatalog::new(settings, lists).entries();
    let templates = settings.templates();
    let timing = settings.lifecycle().timing;
    let schedules = team::load_schedules(&entries);
    let mut found = Vec::new();
    for entry in &entries {
        if entry.config.mode != TeamMode::Managed {
            continue;
        }
        let Some(schedule) = schedules.get(&entry.schedule_key()) else { continue };
        let league = entry.config.league.as_str();
        let sport = if entry.team.sport.trim().is_empty() {
            leagues::get(league).map(|row| row.sport.clone()).unwrap_or_default()
        } else {
            entry.team.sport.clone()
        };
        let Some(template) = team_template(&templates, entry.config.template.as_deref(), &sport, league) else {
            continue;
        };
        let Some(game) = managed::current_game(schedule, &entry.team.id, template, &timing, now) else { continue };
        if !present.contains(game.id.as_str()) {
            continue;
        }
        let team = if entry.team.abbreviation.trim().is_empty() {
            entry.team.id.clone()
        } else {
            entry.team.abbreviation.clone()
        };
        found.push(TeamChannelEntry { event_id: game.id.clone(), channel_id: entry.channel_id.clone(), team });
    }
    found
}

/// The id the playlist carries for a planned channel: the plan id, or the first
/// failover member's id in `failover` mode.
fn managed_channel_id(plan_id: &str, mode: FallbackStreams) -> String {
    match mode {
        FallbackStreams::BestOnly => plan_id.to_string(),
        FallbackStreams::Failover => format!("{plan_id}#0"),
    }
}

/// Whether the stored channel may still be in the playlist: a channel past its
/// delete or end instant is gone there too.
fn channel_window_open(channel: &StoredChannel, now: i64) -> bool {
    channel.delete_at_unix.or(channel.end_at_unix).is_none_or(|until| now < until)
}

/// The event id a stored channel belongs to, from the events the answer lists.
///
/// A segment channel stores the effective id (`<event>-<segment>`), so the base
/// of the stored id is tried when the stored id is not an event id itself.
fn channel_event_id<'a>(channel: &'a StoredChannel, present: &std::collections::BTreeSet<&str>) -> Option<&'a str> {
    if present.contains(channel.event_id.as_str()) {
        return Some(channel.event_id.as_str());
    }
    let base = base_event_id(&channel.event_id);
    present.contains(base).then_some(base)
}

/// The card segment of a stored channel, from its own field or from the suffix
/// of its effective event id.
fn channel_segment<'a>(event_id: &'a str, base: &str, segment: Option<&'a str>) -> Option<&'a str> {
    segment
        .or_else(|| event_id.strip_prefix(base).and_then(|rest| rest.strip_prefix('-')).filter(|part| !part.is_empty()))
}

// =============================================================================
// get-teams
// =============================================================================

/// Payload of `get-teams`. Every field is optional.
#[derive(Debug, Default, Deserialize)]
pub struct GetTeams {
    /// League code; absent or empty reads every configured team.
    #[serde(default)]
    pub league: Option<String>,
    /// Skip this many teams; the next page of a truncated answer.
    #[serde(default)]
    pub offset: Option<usize>,
}

/// One configured team channel, resolved against the cached data.
#[derive(Debug, Serialize)]
pub struct TeamChannelView {
    pub league: String,
    pub team_id: String,
    pub team_name: String,
    /// The guide id (`DetroitLions.nfl`).
    pub channel_id: String,
    /// The guide channel's rendered name.
    pub channel_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_logo: Option<String>,
    pub mode: &'static str,
    pub lifecycle: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Whether the team's schedule is in the cache.
    pub schedule_cached: bool,
    /// The team's cached games.
    pub games: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_game: Option<EventSummary>,
}

/// The answer of `get-teams`.
#[derive(Debug, Serialize)]
pub struct TeamsView {
    pub now: i64,
    pub timezone: String,
    pub teams: Vec<TeamChannelView>,
    /// Configured teams that could not be resolved, with the reason.
    pub omitted: Vec<String>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_oversized: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// The configured team channels, resolved against the cached team lists and
/// schedules.
pub fn get_teams(settings: &Settings, request: &GetTeams) -> Result<TeamsView, String> {
    let now = clock::now_unix();
    let tz = settings.timezone_or_utc();
    let league = request.league.as_deref().map(str::trim).filter(|league| !league.is_empty());

    let mut lists: std::collections::BTreeMap<String, Vec<crate::model::Team>> = std::collections::BTreeMap::new();
    for config in settings.teams() {
        lists.entry(config.league.clone()).or_insert_with(|| cache::load_teams(&config.league).unwrap_or_default());
    }
    let (entries, mut omitted) = TeamCatalog::new(settings, lists).entries();
    let templates = settings.templates();
    let render = templates.render.settings(tz, now);
    let logos = settings.cache_logos().then(crate::logos::LogoMap::load);
    // The league filter narrows the list before the offset is consumed, so the
    // offset counts the rows the answer actually pages over.
    let offset = request.offset.unwrap_or(0);
    let mut skip = offset;
    let mut page = PageBudget::new(TEAMS_BUDGET_BYTES, usize::MAX);
    let mut teams = Vec::new();
    for entry in entries {
        if league.is_some_and(|wanted| !wanted.eq_ignore_ascii_case(&entry.config.league)) {
            continue;
        }
        if skip > 0 {
            skip -= 1;
            continue;
        }
        if page.exhausted() {
            page.stop();
            break;
        }
        let team = &entry.team;
        let sport = if team.sport.trim().is_empty() {
            leagues::get(&entry.config.league).map(|row| row.sport.clone()).unwrap_or_default()
        } else {
            team.sport.clone()
        };
        let identity =
            crate::team::team_template(&templates, entry.config.template.as_deref(), &sport, &entry.config.league)
                .map(|template| {
                    crate::team::epg::channel_identity(template, &render, team, &entry.config.league, &entry.channel_id)
                })
                .unwrap_or_else(|| crate::team::epg::ChannelIdentity {
                    name: team.display().to_string(),
                    logo: team
                        .logo_url
                        .as_deref()
                        .map(|logo| crate::templates::resolver::apply_art_base_url(logo, &render.art_base_url))
                        .filter(|logo| !logo.trim().is_empty()),
                });
        let schedule = cache::load_team_schedule_present(&entry.config.league, &team.id);
        let games = schedule.as_deref().unwrap_or(&[]);
        let next_game = crate::team::managed::next_game(games, &team.id, now).map(EventSummary::of);
        let view = TeamChannelView {
            league: entry.config.league.clone(),
            team_id: team.id.clone(),
            team_name: team.display().to_string(),
            channel_id: entry.channel_id,
            channel_name: identity.name,
            channel_logo: identity
                .logo
                .map(|logo| logos.as_ref().map_or(logo.clone(), |map| crate::logos::mapped(map, &logo).to_string())),
            mode: entry.config.mode.as_str(),
            lifecycle: entry.config.lifecycle.as_str(),
            template: entry.config.template.clone(),
            schedule_cached: schedule.is_some(),
            games: games.iter().filter(|event| crate::team::epg::involves(event, &team.id)).count(),
            next_game,
        };
        match page.push(view, |_| {}) {
            PageStep::Push(view) => teams.push(view),
            PageStep::Skipped => {}
            PageStep::Stop => break,
        }
    }
    omitted.sort();
    Ok(TeamsView {
        now,
        timezone: tz.name().to_string(),
        next_offset: page.next_offset(offset),
        teams,
        omitted,
        truncated: page.truncated,
        skipped_oversized: page.skipped_oversized,
    })
}

// =============================================================================
// get-match-report
// =============================================================================

/// Payload of `get-match-report`.
#[derive(Debug, Default, Deserialize)]
pub struct GetMatchReport {
    /// One configured input; absent reads every configured source.
    #[serde(default)]
    pub input: Option<String>,
    /// Skip this many streams; the next page of a truncated answer.
    #[serde(default)]
    pub offset: Option<usize>,
}

/// The matched event, summarized for the report.
#[derive(Debug, Serialize)]
pub struct EventSummary {
    pub id: String,
    pub league: String,
    pub name: String,
    pub start_unix: i64,
}

impl EventSummary {
    fn of(event: &Event) -> Self {
        Self {
            id: event.id.clone(),
            league: event.league.clone(),
            name: event.name.clone(),
            start_unix: event.start_unix,
        }
    }
}

/// One stream's row in the match report.
#[derive(Debug, Serialize)]
pub struct StreamMatchView {
    pub stream_key: String,
    pub stream_name: String,
    pub group: String,
    pub category: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<EventSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyword: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feed_side: Option<String>,
    pub confidence: f64,
}

/// One input's section of the match report.
#[derive(Debug, Serialize)]
pub struct InputReportView {
    pub input: String,
    pub generated_at: i64,
    pub counts: MatchCounts,
    pub streams: Vec<StreamMatchView>,
}

/// The answer of `get-match-report`.
#[derive(Debug, Serialize)]
pub struct MatchReportView {
    pub now: i64,
    pub inputs: Vec<InputReportView>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_oversized: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Applies the live stream corrections over the stored report rows so changes
/// made since the last `playlist.loaded` pass appear at once. A correction
/// belongs to the input of the row it pins.
fn overlay_corrections(streams: &mut [crate::state::matches::StreamMatch], corrections: &user::Corrections) {
    let user_corrected = crate::matching::result::MatchMethod::UserCorrected.as_str();
    for record in streams {
        if let Some(target) = corrections.get(&record.input, &record.stream_key) {
            record.match_method = Some(user_corrected.to_string());
            record.detail = Some("user correction".to_string());
            record.confidence = 0.0;
            if target == user::IGNORE {
                record.category = crate::state::matches::MatchCategory::Filtered;
                record.event_id = None;
                record.reason = Some(crate::matching::result::FilteredReason::UserSkipped.as_str().to_string());
            } else {
                record.category = crate::state::matches::MatchCategory::Matched;
                record.event_id = Some(target.to_string());
                record.reason = None;
            }
        } else if record.match_method.as_deref() == Some(user_corrected) {
            // The pin built the stored row, so the verdict it replaced is gone; the
            // guide already drops the stream until the next pass matches it again.
            record.category = crate::state::matches::MatchCategory::Failed;
            record.event_id = None;
            record.match_method = None;
            record.confidence = 0.0;
            record.reason = Some(crate::matching::result::FailedReason::CorrectionRemoved.as_str().to_string());
            record.detail = Some("the correction was removed; the next pass matches it again".to_string());
        }
    }
}

/// The last match report, per configured input.
pub fn get_match_report(settings: &Settings, request: &GetMatchReport) -> Result<MatchReportView, String> {
    let now = clock::now_unix();
    let tz = settings.timezone_or_utc();
    let seen = seen_entries();
    let raw_inputs: Vec<String> = match request.input.as_deref().map(str::trim).filter(|input| !input.is_empty()) {
        Some(input) => vec![input.to_string()],
        None => settings.sources().into_iter().map(|source| source.input).collect(),
    };
    let mut inputs: Vec<String> = Vec::with_capacity(raw_inputs.len());
    for raw in raw_inputs {
        let resolved = resolve_input_name(&seen, &raw);
        if !inputs.iter().any(|existing| existing.eq_ignore_ascii_case(&resolved)) {
            inputs.push(resolved);
        }
    }
    let events = pipeline::cached_events(settings, &settings.all_league_codes(), &tz, now);
    let corrections = user::corrections()?;
    let offset = request.offset.unwrap_or(0);
    let mut skip = offset;
    let mut page = PageBudget::new(REPORT_BUDGET_BYTES, MAX_REPORT_STREAMS);
    let mut views = Vec::new();
    for input in inputs {
        let mut report = matches::load(&input)?.unwrap_or_else(|| crate::state::matches::MatchReport {
            input: input.clone(),
            generated_at: 0,
            streams: Vec::new(),
        });
        overlay_corrections(&mut report.streams, &corrections);
        let counts = report.counts();
        let mut streams = Vec::new();
        let mut stop = false;
        for record in report.streams {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if page.exhausted() {
                page.stop();
                stop = true;
                break;
            }
            let event = record.event_id.as_ref().and_then(|id| events.get(id)).map(EventSummary::of);
            let view = StreamMatchView {
                stream_key: record.stream_key,
                stream_name: record.stream_name,
                group: record.group,
                category: record.category.as_str(),
                event,
                reason: record.reason,
                detail: record.detail,
                match_method: record.match_method,
                segment: record.segment,
                keyword: record.keyword,
                feed_side: record.feed_side.map(FeedSide::as_str).map(str::to_string),
                confidence: record.confidence,
            };
            match page.push(view, |_| {}) {
                PageStep::Push(view) => streams.push(view),
                PageStep::Skipped => {}
                PageStep::Stop => {
                    stop = true;
                    break;
                }
            }
        }
        views.push(InputReportView { input: report.input, generated_at: report.generated_at, counts, streams });
        if stop {
            break;
        }
    }
    Ok(MatchReportView {
        now,
        next_offset: page.next_offset(offset),
        inputs: views,
        truncated: page.truncated,
        skipped_oversized: page.skipped_oversized,
    })
}

// =============================================================================
// get-channels
// =============================================================================

/// Payload of `get-channels`. A binding is `kind:name` (`input:Provider A`,
/// `target:Main TV`); a bare name reads every plan with that name.
#[derive(Debug, Default, Deserialize)]
pub struct GetChannels {
    #[serde(default)]
    pub binding: Option<String>,
    /// Skip this many channels across all bindings, in binding order; the next
    /// page of a truncated answer.
    #[serde(default)]
    pub offset: Option<usize>,
}

/// One stream behind a planned channel.
#[derive(Debug, Serialize)]
pub struct MemberView {
    pub stream_key: String,
    pub input: String,
    pub url: String,
    pub name: String,
}

/// One planned channel.
#[derive(Debug, Serialize)]
pub struct ChannelView {
    pub id: String,
    pub event_id: String,
    pub name: String,
    pub group: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyword: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create_at_unix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_at_unix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete_at_unix: Option<i64>,
    pub members: Vec<MemberView>,
    #[serde(skip_serializing_if = "is_false")]
    pub members_truncated: bool,
}

fn shorten_channel(view: &mut ChannelView) {
    if view.members.is_empty() {
        return;
    }
    view.members_truncated = true;
    while serialized_size(view) > HARD_BUDGET_BYTES && !view.members.is_empty() {
        view.members.truncate(view.members.len() / 2);
    }
}

/// One destination's plan.
#[derive(Debug, Serialize)]
pub struct BindingView {
    pub kind: String,
    pub name: String,
    pub updated_at: i64,
    /// The total number of channels in the stored plan, before paging.
    pub total: usize,
    pub channels: Vec<ChannelView>,
}

/// The answer of `get-channels`.
#[derive(Debug, Serialize)]
pub struct ChannelsView {
    pub now: i64,
    pub bindings: Vec<BindingView>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_oversized: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// The stored plan of one or every known destination.
pub fn get_channels(_settings: &Settings, request: &GetChannels) -> Result<ChannelsView, String> {
    let now = clock::now_unix();
    let wanted = match request.binding.as_deref().map(str::trim).filter(|binding| !binding.is_empty()) {
        Some(binding) => select_bindings(binding)?,
        None => known_bindings(&seen_entries())?,
    };
    // One position over every binding, in the stable order of the plan index: a
    // page boundary may fall inside a binding, and the next offset continues
    // where the previous page stopped instead of restarting per binding.
    let offset = request.offset.unwrap_or(0);
    let mut skip = offset;
    let mut budget = PageBudget::new(CHANNELS_BUDGET_BYTES, usize::MAX);
    let mut views = Vec::new();
    for binding in wanted {
        let Some(state) = plans::load(&binding.kind, &binding.name)? else { continue };
        let total = state.channels.len();
        let mut page = Vec::new();
        let mut stop = false;
        for channel in state.channels {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if budget.exhausted() {
                budget.stop();
                stop = true;
                break;
            }
            let view = ChannelView {
                id: channel.id,
                event_id: channel.event_id,
                name: channel.name,
                group: channel.group,
                number: channel.number,
                segment: channel.segment,
                keyword: channel.keyword,
                create_at_unix: channel.create_at_unix,
                end_at_unix: channel.end_at_unix,
                delete_at_unix: channel.delete_at_unix,
                members: channel
                    .members
                    .into_iter()
                    .map(|member| MemberView {
                        stream_key: member.stream_key,
                        input: member.input,
                        url: member.url,
                        name: member.name,
                    })
                    .collect(),
                members_truncated: false,
            };
            match budget.push(view, shorten_channel) {
                PageStep::Push(view) => page.push(view),
                PageStep::Skipped => {}
                PageStep::Stop => {
                    stop = true;
                    break;
                }
            }
        }
        views.push(BindingView {
            kind: state.kind,
            name: state.name,
            updated_at: state.updated_at,
            total,
            channels: page,
        });
        if stop {
            break;
        }
    }
    Ok(ChannelsView {
        now,
        next_offset: budget.next_offset(offset),
        bindings: views,
        truncated: budget.truncated,
        skipped_oversized: budget.skipped_oversized,
    })
}

fn known_bindings(
    seen: &std::collections::BTreeMap<String, crate::state::registry::SeenEntry>,
) -> Result<Vec<plans::Binding>, String> {
    let mut list = plans::bindings()?;
    for (key, entry) in seen {
        if !key.starts_with("plan:") {
            continue;
        }
        let Some((kind, name)) = entry.owner.split_once(':') else { continue };
        let candidate = plans::Binding { kind: kind.to_string(), name: name.to_string() };
        if !list.contains(&candidate) {
            list.push(candidate);
        }
    }
    Ok(list)
}

fn select_bindings(text: &str) -> Result<Vec<plans::Binding>, String> {
    let seen = seen_entries();
    let bindings = known_bindings(&seen)?;
    if let Some((kind, name)) = text.split_once(':') {
        let kind = kind.trim().to_ascii_lowercase();
        let name = name.trim();
        if !matches!(kind.as_str(), "input" | "target") {
            return Err(format!("`{kind}` is not a binding kind (input or target)"));
        }
        if name.is_empty() {
            return Err("the binding has no name".to_string());
        }
        if let Some(exact) = bindings.iter().find(|binding| binding.kind == kind && binding.name == name) {
            return Ok(vec![exact.clone()]);
        }
        let matched: Vec<plans::Binding> = bindings
            .into_iter()
            .filter(|binding| binding.kind == kind && binding.name.eq_ignore_ascii_case(name))
            .collect();
        if !matched.is_empty() {
            return Ok(matched);
        }
        let resolved = if kind == "input" { resolve_input_name(&seen, name) } else { name.to_string() };
        return Ok(vec![plans::Binding { kind, name: resolved }]);
    }
    let name = text.trim();
    let exact: Vec<plans::Binding> = bindings.iter().filter(|binding| binding.name == name).cloned().collect();
    if !exact.is_empty() {
        return Ok(exact);
    }
    let matched: Vec<plans::Binding> =
        bindings.into_iter().filter(|binding| binding.name.eq_ignore_ascii_case(name)).collect();
    if !matched.is_empty() {
        return Ok(matched);
    }
    Ok(vec![plans::Binding { kind: "target".to_string(), name: name.to_string() }])
}

// =============================================================================
// aliases and corrections
// =============================================================================

/// Payload of `set-alias`.
#[derive(Debug, Default, Deserialize)]
pub struct SetAlias {
    pub alias: String,
    pub team_name: String,
    #[serde(default)]
    pub league: Option<String>,
}

/// Payload of `delete-alias`.
#[derive(Debug, Default, Deserialize)]
pub struct AliasRef {
    pub alias: String,
}

/// One alias as the answer carries it.
#[derive(Debug, Serialize)]
pub struct AliasView {
    pub alias: String,
    pub team_name: String,
    pub league: String,
}

/// The answer of `list-aliases`.
#[derive(Debug, Serialize)]
pub struct AliasesView {
    pub count: usize,
    pub aliases: Vec<AliasView>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_oversized: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Payload of a read method whose list is paged.
#[derive(Debug, Default, Deserialize)]
pub struct Page {
    #[serde(default)]
    pub offset: Option<usize>,
}

/// The answer of a delete call.
#[derive(Debug, Serialize)]
pub struct DeletedView {
    pub deleted: bool,
}

/// The stored aliases, one page at a time.
pub fn list_aliases(request: &Page) -> Result<AliasesView, String> {
    let all: Vec<AliasView> = user::aliases()?
        .into_iter()
        .map(|entry| AliasView { alias: entry.alias, team_name: entry.team_name, league: entry.league })
        .collect();
    let count = all.len();
    let offset = request.offset.unwrap_or(0);
    let mut page = PageBudget::new(ALIASES_BUDGET_BYTES, usize::MAX);
    let mut aliases = Vec::new();
    for view in all.into_iter().skip(offset) {
        if page.exhausted() {
            page.stop();
            break;
        }
        match page.push(view, |_| {}) {
            PageStep::Push(view) => aliases.push(view),
            PageStep::Skipped => {}
            PageStep::Stop => break,
        }
    }
    Ok(AliasesView {
        count,
        next_offset: page.next_offset(offset),
        aliases,
        truncated: page.truncated,
        skipped_oversized: page.skipped_oversized,
    })
}

/// Adds or replaces one alias.
pub fn set_alias(request: &SetAlias) -> Result<AliasView, String> {
    let entry = user::set_alias(&request.alias, &request.team_name, request.league.as_deref().unwrap_or_default())?;
    invalidate_cached_matches();
    Ok(AliasView { alias: entry.alias, team_name: entry.team_name, league: entry.league })
}

/// A changed alias invalidates both cached matches and failures: a positive
/// match made through the old alias would otherwise keep replaying. User pins
/// stay untouched.
fn invalidate_cached_matches() {
    if let Err(err) = match_cache::clear_all_unpinned() {
        warn!("the cached match entries could not be cleared: {err}");
    }
}

/// A changed correction invalidates every remembered failure: those were
/// evaluated with the old data and would otherwise suppress the fix.
fn invalidate_failures() {
    if let Err(err) = match_cache::clear_all_failed() {
        warn!("the cached match failures could not be cleared: {err}");
    }
}

/// Removes one alias.
pub fn delete_alias(request: &AliasRef) -> Result<DeletedView, String> {
    let deleted = user::delete_alias(&request.alias)?;
    if deleted {
        invalidate_cached_matches();
    }
    Ok(DeletedView { deleted })
}

/// Payload of `set-correction`. `event_id` absent, null or `ignore` pins the
/// stream to "ignore". Provider stream ids are per provider, so the correction
/// names the input the stream belongs to.
#[derive(Debug, Default, Deserialize)]
pub struct SetCorrection {
    /// The input of the stream, resolved case-insensitively.
    pub input: String,
    pub stream_key: String,
    #[serde(default)]
    pub event_id: Option<String>,
}

/// Payload of `delete-correction`.
#[derive(Debug, Default, Deserialize)]
pub struct CorrectionRef {
    /// The input of the stream, resolved case-insensitively.
    pub input: String,
    pub stream_key: String,
}

/// The answer of `set-correction`.
#[derive(Debug, Serialize)]
pub struct CorrectionView {
    pub input: String,
    pub stream_key: String,
    pub target: String,
}

/// Pins a stream key to an event id, or to "ignore".
pub fn set_correction(request: &SetCorrection) -> Result<CorrectionView, String> {
    let input = resolve_input_name(&seen_entries(), &request.input);
    let target = user::set_correction(&input, &request.stream_key, request.event_id.as_deref())?;
    invalidate_failures();
    Ok(CorrectionView { input, stream_key: request.stream_key.trim().to_string(), target })
}

/// Removes a stream correction.
pub fn delete_correction(request: &CorrectionRef) -> Result<DeletedView, String> {
    let input = resolve_input_name(&seen_entries(), &request.input);
    let deleted = user::delete_correction(&input, &request.stream_key)?;
    if deleted {
        invalidate_failures();
    }
    Ok(DeletedView { deleted })
}

// =============================================================================
// helpers
// =============================================================================

/// The cached events of `codes` between two local days, each with the host clock
/// its day was fetched at. A day the cache does not hold is passed to `missing`,
/// which also decides how many of them a caller wants named.
///
/// A card is stored under every day it spans, so one event id can come from
/// several days with different copies. The copy with the newest `fetched_at`
/// wins, then the later day, the order [`pipeline::cached_pool`] uses.
fn cached_range(
    codes: &[String],
    from: NaiveDate,
    to: NaiveDate,
    mut missing: impl FnMut(&str, NaiveDate),
) -> Vec<(Event, Option<i64>)> {
    let mut freshest: crate::pipeline::Freshest<(Event, Option<i64>)> = std::collections::BTreeMap::new();
    for code in codes {
        let mut day = from;
        let mut offset = 0usize;
        loop {
            match cache::load_with_meta(code, time::key_of(day)) {
                Some((events, meta)) => {
                    let rank = (meta.fetched_at.unwrap_or(i64::MIN), offset);
                    for event in events {
                        crate::pipeline::keep_freshest(&mut freshest, event.id.clone(), rank, (event, meta.fetched_at));
                    }
                }
                None => missing(code, day),
            }
            match time::shift(day, 1) {
                Some(next) if next <= to => {
                    day = next;
                    offset = offset.saturating_add(1);
                }
                _ => break,
            }
        }
    }
    freshest.into_values().map(|(copy, _)| copy).collect()
}

/// The cached schedule games of the configured teams whose league is in `codes`,
/// each with the time its schedule was fetched. A league configured only through
/// `teams[]` has no scoreboard days, so its games come from here. An event listed
/// by two schedules keeps the freshest copy.
fn team_schedule_games(settings: &Settings, codes: &[String]) -> Vec<(Event, Option<i64>)> {
    let mut lists: std::collections::BTreeMap<String, Vec<crate::model::Team>> = std::collections::BTreeMap::new();
    for config in settings.teams() {
        if codes.contains(&config.league) {
            lists.entry(config.league.clone()).or_insert_with(|| cache::load_teams(&config.league).unwrap_or_default());
        }
    }
    let (entries, _) = TeamCatalog::new(settings, lists).entries();
    let mut freshest: crate::pipeline::Freshest<(Event, Option<i64>)> = std::collections::BTreeMap::new();
    for entry in entries {
        if !codes.contains(&entry.config.league) {
            continue;
        }
        let Ok(Some((events, meta))) = crate::state::chunk::load_meta::<Vec<Event>>(&entry.schedule_key()) else {
            continue;
        };
        let rank = (meta.fetched_at.unwrap_or(i64::MIN), 0);
        for event in events {
            crate::pipeline::keep_freshest(&mut freshest, event.id.clone(), rank, (event, meta.fetched_at));
        }
    }
    freshest.into_values().map(|(copy, _)| copy).collect()
}

/// A `YYYY-MM-DD` day. The cache keys use the day without dashes, so both forms
/// are accepted.
fn parse_day(text: &str) -> Result<NaiveDate, String> {
    let text = text.trim();
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Ok(date);
    }
    if let Some(date) = text.parse::<i64>().ok().and_then(time::date_of_key) {
        return Ok(date);
    }
    Err(format!("`{text}` is not a date (YYYY-MM-DD)"))
}

/// A league code as it may appear in a cache key.
fn league_code(text: &str) -> Result<String, String> {
    crate::settings::league_code(text).ok_or_else(|| format!("`{text}` is not a league code"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{Status, StatusState, Team},
        state::matches::{MatchCategory, MatchReport, StreamMatch},
    };
    use std::sync::PoisonError;
    use tuliprox_plugin_sdk::mock;

    /// 2026-11-29T12:00Z, a Sunday.
    const NOW: i64 = 1_795_953_600;

    fn configured(json: &str) -> Settings { Settings::parse(json).expect("the test settings parse") }

    fn team(id: &str, name: &str) -> Team {
        Team {
            id: id.to_string(),
            provider: "espn".to_string(),
            name: name.to_string(),
            short_name: name.to_string(),
            abbreviation: name.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            logo_url: None,
            color: None,
            location: None,
            ..Team::default()
        }
    }

    fn event(id: &str, start_unix: i64, league: &str) -> Event {
        Event {
            id: id.to_string(),
            league: league.to_string(),
            sport: "football".to_string(),
            name: "Detroit Lions at Kansas City Chiefs".to_string(),
            short_name: "DET @ KC".to_string(),
            start_unix,
            home: team("12", "Kansas City Chiefs"),
            away: team("8", "Detroit Lions"),
            status: Status { state: StatusState::Scheduled, detail: None, period: None, clock: None },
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

    fn seed() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[event("b", NOW + 3600, "nfl")], cache::TTL_SCHEDULE_SECS).unwrap();
        cache::store(
            "nfl",
            20261128,
            &[event("a", NOW - 7200, "nfl"), event("c", NOW - 3600, "nfl")],
            cache::TTL_ALL_FINAL_SECS,
        )
        .unwrap();
    }

    fn query(settings: &Settings, json: &str) -> serde_json::Value {
        let request: GetEvents = serde_json::from_str(json).expect("the request is json");
        serde_json::to_value(get_events(settings, &request).expect("the call succeeds")).expect("the answer is json")
    }

    #[test]
    fn league_codes_accept_underscores() {
        assert_eq!(league_code(" Ger.DFB_Pokal ").as_deref(), Ok("ger.dfb_pokal"));
        assert!(league_code("bad code").is_err());
        assert!(league_code("").is_err());
    }

    #[test]
    fn the_answer_lists_cached_events_earliest_first_with_their_end() {
        seed();
        let settings = configured(r#"{"leagues":["nfl"],"days_ahead":1}"#);
        let answer = query(&settings, r#"{"from":"2026-11-28","to":"2026-11-29"}"#);

        assert_eq!(answer["now"], NOW);
        assert_eq!(answer["timezone"], "UTC");
        assert_eq!(answer["from"], "2026-11-28");
        assert_eq!(answer["to"], "2026-11-29");
        assert_eq!(answer["leagues"], serde_json::json!(["nfl"]));
        let ids: Vec<&str> = answer["events"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["a", "c", "b"]);
        assert_eq!(answer["events"][2]["stop_unix"], NOW + 3600 + 3 * 3600 + 1800, "football runs 3.5 h");
        assert_eq!(answer["events"][2]["league_name"], "National Football League");
        assert_eq!(answer["events"][2]["home"]["name"], "Kansas City Chiefs");
        assert_eq!(answer["events"][0]["status"]["state"], "scheduled");
        assert_eq!(answer["truncated"], false);
        assert_eq!(answer["missing_days"], serde_json::json!([]));
    }

    #[test]
    fn the_defaults_are_yesterday_to_today_plus_the_lookahead() {
        seed();
        let settings = configured(r#"{"leagues":["nfl"],"days_ahead":1}"#);
        let answer = query(&settings, "{}");
        assert_eq!(answer["from"], "2026-11-28");
        assert_eq!(answer["to"], "2026-11-30");
        assert_eq!(answer["missing_days"], serde_json::json!(["nfl:20261130"]), "a day the task has not cached");
        assert_eq!(answer["events"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_league_the_settings_do_not_track_is_read_from_its_own_days() {
        seed();
        cache::store("eng.1", 20261129, &[event("s", NOW, "eng.1")], cache::TTL_SCHEDULE_SECS).unwrap();
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = query(&settings, r#"{"league":"ENG.1","from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["leagues"], serde_json::json!(["eng.1"]));
        assert_eq!(answer["events"].as_array().unwrap().len(), 1);
        assert_eq!(answer["events"][0]["league_name"], "English Premier League");
    }

    #[test]
    fn a_full_page_of_events_fits_the_guard_through_the_call() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        let padding = "x".repeat(600);
        let many: Vec<Event> = (0..400)
            .map(|index| {
                let mut event = event(&format!("e{index}"), NOW + index, "l0");
                event.name = padding.clone();
                event
            })
            .collect();
        cache::store("l0", 20261129, &many, cache::TTL_SCHEDULE_SECS).unwrap();
        // Many configured leagues widen the answer's envelope (the league list and
        // the missing-day names): a page that fills the item budget must still fit.
        let leagues: Vec<String> = (0..100).map(|index| format!(r#""l{index}""#)).collect();
        Settings::init(&format!(r#"{{"leagues":[{}]}}"#, leagues.join(","))).expect("the test settings load");

        let answer: serde_json::Value = serde_json::from_str(
            &call(GET_EVENTS, r#"{"from":"2026-11-29","to":"2026-11-29","limit":500}"#).expect("the call succeeds"),
        )
        .expect("the answer is json");
        assert_eq!(answer.get("error"), None, "a full page is served, not the size error");
        assert_eq!(answer["truncated"], true);
        let listed = answer["events"].as_array().expect("the answer has a page");
        assert!(!listed.is_empty(), "the page is not empty");
        let size = serde_json::to_string(&answer).expect("the answer serializes").len();
        assert!(size <= MAX_RESULT_BYTES, "the answer stays under the guard, {size} bytes");
    }

    #[test]
    fn every_paging_budget_leaves_room_for_the_envelope() {
        for budget in [
            EVENTS_BUDGET_BYTES,
            PLAYER_EVENTS_BUDGET_BYTES,
            REPORT_BUDGET_BYTES,
            CHANNELS_BUDGET_BYTES,
            TEAMS_BUDGET_BYTES,
            ALIASES_BUDGET_BYTES,
        ] {
            assert!(budget + ENVELOPE_RESERVE_BYTES <= MAX_RESULT_BYTES, "{budget} is inside the guard");
        }
        const { assert!(EVENTS_BUDGET_BYTES <= MAX_RESULT_BYTES - ENVELOPE_RESERVE_BYTES) };
    }

    #[test]
    fn the_channel_pages_walk_every_channel_once_across_bindings() {
        mock::reset();
        mock::set_now(NOW);
        let padding = "x".repeat(20_000);
        for (kind, name) in [("target", "A"), ("target", "B")] {
            let state = plans::PlanState {
                kind: kind.to_string(),
                name: name.to_string(),
                updated_at: NOW,
                channels: (0..5)
                    .map(|index| plans::StoredChannel {
                        id: format!("{name}-{index}"),
                        event_id: index.to_string(),
                        name: format!("{padding}{name}{index}"),
                        ..plans::StoredChannel::default()
                    })
                    .collect(),
                ..plans::PlanState::default()
            };
            plans::store(&state).expect("the mock store accepts the plan");
        }
        let settings = configured("{}");

        let mut seen: Vec<String> = Vec::new();
        let mut offset = 0usize;
        for _ in 0..20 {
            let page =
                get_channels(&settings, &GetChannels { binding: None, offset: Some(offset) }).expect("the page reads");
            for binding in &page.bindings {
                for channel in &binding.channels {
                    seen.push(channel.id.clone());
                }
            }
            match page.next_offset {
                Some(next) => {
                    assert!(next > offset, "the offset moves forward");
                    offset = next;
                }
                None => break,
            }
        }
        seen.sort();
        let mut expected: Vec<String> = (0..5).flat_map(|index| [format!("A-{index}"), format!("B-{index}")]).collect();
        expected.sort();
        assert_eq!(seen, expected, "every channel of both bindings exactly once");
    }

    #[test]
    fn the_team_pages_walk_every_filtered_team_once() {
        mock::reset();
        mock::set_now(NOW);
        // The settings cap the team list at 200 entries, so the combined list
        // stays under it while the padded channel ids still force several pages.
        let nfl: Vec<Team> = (0..175).map(|index| team(&format!("n{index:03}"), &format!("Alpha {index}"))).collect();
        let nba: Vec<Team> = (0..20).map(|index| team(&format!("b{index:03}"), &format!("Bravo {index}"))).collect();
        crate::cache::store_teams("nfl", &nfl, crate::cache::TTL_TEAM_INFO_SECS).expect("the team list is cached");
        crate::cache::store_teams("nba", &nba, crate::cache::TTL_TEAM_INFO_SECS).expect("the team list is cached");
        // The nba entries come first: a filter applied after the offset would
        // consume nba rows and skip nfl teams that page 1 already listed.
        let mut configs = Vec::new();
        for entry in &nba {
            configs.push(format!(r#"{{"league":"nba","team":"{}"}}"#, entry.id));
        }
        for entry in &nfl {
            let channel_id = format!("{}{}", entry.id, "x".repeat(240));
            configs.push(format!(r#"{{"league":"nfl","team":"{}","channel_id":"{channel_id}"}}"#, entry.id));
        }
        let settings = configured(&format!(r#"{{"leagues":["nfl","nba"],"teams":[{}]}}"#, configs.join(",")));

        // The offset counts filtered rows, not raw entries: two skipped nfl rows
        // are the first two nfl teams, never an nba entry.
        let tail = get_teams(&settings, &GetTeams { league: Some("nfl".to_string()), offset: Some(2) })
            .expect("the page reads");
        assert!(tail.teams.iter().all(|row| row.league == "nfl"));
        assert_eq!(tail.teams.first().map(|row| row.team_id.as_str()), Some("n002"));

        let mut seen: Vec<String> = Vec::new();
        let mut offset = 0usize;
        let mut pages = 0usize;
        for _ in 0..400 {
            let page = get_teams(&settings, &GetTeams { league: Some("nfl".to_string()), offset: Some(offset) })
                .expect("the page reads");
            pages += 1;
            for row in &page.teams {
                assert_eq!(row.league, "nfl", "the filter holds on every page");
                seen.push(row.team_id.clone());
            }
            match page.next_offset {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
        assert!(pages > 1, "the budget forced several pages, got {pages}");
        seen.sort();
        let mut expected: Vec<String> = nfl.iter().map(|entry| entry.id.clone()).collect();
        expected.sort();
        assert_eq!(seen, expected, "every filtered team exactly once");
    }

    #[test]
    fn the_limit_cuts_the_list_and_says_so() {
        seed();
        let settings = configured(r#"{"leagues":["nfl"]}"#);
        let answer = query(&settings, r#"{"from":"2026-11-28","to":"2026-11-29","limit":1}"#);
        assert_eq!(answer["events"].as_array().unwrap().len(), 1);
        assert_eq!(answer["truncated"], true);
        let capped = query(&settings, r#"{"from":"2026-11-28","to":"2026-11-29","limit":9000}"#);
        assert_eq!(capped["events"].as_array().unwrap().len(), 3);
        assert_eq!(capped["truncated"], false);
    }

    #[test]
    fn a_large_answer_stops_at_the_size_budget() {
        mock::reset();
        mock::set_now(NOW);
        let padding = "x".repeat(600);
        let many: Vec<Event> = (0..400)
            .map(|index| {
                let mut event = event(&format!("e{index}"), NOW + index, "nfl");
                event.name = padding.clone();
                event
            })
            .collect();
        cache::store("nfl", 20261129, &many, cache::TTL_SCHEDULE_SECS).unwrap();

        let settings = configured(r#"{"leagues":["nfl"]}"#);
        let answer = query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29","limit":500}"#);
        assert_eq!(answer["truncated"], true);
        let listed = answer["events"].as_array().unwrap().len();
        assert!(listed > 0 && listed < 400, "the budget cut the list, listed {listed}");
        let size = serde_json::to_string(&answer).expect("the answer serializes").len();
        assert!(size <= MAX_RESULT_BYTES + 4096, "the answer stays inside the rpc budget, {size} bytes");
    }

    #[test]
    fn bad_dates_ranges_and_league_codes_are_refused() {
        seed();
        let settings = configured(r#"{"leagues":["nfl"]}"#);
        let refused = |json: &str| get_events(&settings, &serde_json::from_str(json).unwrap()).unwrap_err();
        assert!(refused(r#"{"from":"tomorrow"}"#).contains("not a date"));
        assert!(refused(r#"{"to":"2026-02-30"}"#).contains("not a date"));
        let backwards = refused(r#"{"from":"2026-11-30","to":"2026-11-29"}"#);
        assert!(backwards.contains("before `from`"), "{backwards}");
        let wide = refused(r#"{"from":"2026-01-01","to":"2026-12-31"}"#);
        assert!(wide.contains("at most 31 days"), "{wide}");
        assert!(refused(r#"{"league":"no pe"}"#).contains("not a league code"));
        let wide_request: GetEvents = serde_json::from_str(r#"{"from":"2026-01-01","to":"2026-01-31"}"#).unwrap();
        assert!(get_events(&settings, &wide_request).is_ok(), "30 days between the ends fit");
    }

    #[test]
    fn a_day_without_a_cache_entry_is_named_and_does_not_fail_the_call() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(r#"{"leagues":["nfl","nba"]}"#);
        let answer = query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["events"], serde_json::json!([]));
        assert_eq!(answer["missing_days"], serde_json::json!(["nfl:20261129", "nba:20261129"]));
    }

    #[test]
    fn a_bad_timezone_falls_back_to_utc_with_a_warning() {
        seed();
        let settings = configured(r#"{"leagues":["nfl"],"timezone":"Mars/Olympus"}"#);
        let answer = query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["timezone"], "UTC");
        assert!(mock::logs().iter().any(|line| line.message.contains("Mars/Olympus")), "the fallback is logged");
    }

    #[test]
    fn the_local_day_range_follows_the_timezone() {
        mock::reset();
        // 2026-11-29T23:30Z: still the 29th in UTC, already the 30th in Berlin.
        mock::set_now(1_795_995_000);
        let settings = configured(r#"{"leagues":["nfl"],"timezone":"Europe/Berlin"}"#);
        let answer = query(&settings, "{}");
        assert_eq!(answer["from"], "2026-11-29");
        assert_eq!(answer["to"], "2026-12-03");
        assert_eq!(answer["timezone"], "Europe/Berlin");
    }

    #[test]
    fn the_match_report_lists_matched_and_unmatched_streams() {
        seed();
        let settings = configured(r#"{"leagues":["nfl"],"sources":[{"input":"Provider A"}]}"#);
        let report = MatchReport {
            input: "Provider A".to_string(),
            generated_at: NOW,
            streams: vec![
                StreamMatch {
                    stream_key: "10".to_string(),
                    stream_name: "NFL: Detroit Lions at Kansas City Chiefs".to_string(),
                    group: "Sports".to_string(),
                    provider_stream_id: "10".to_string(),
                    input: "Provider A".to_string(),
                    category: MatchCategory::Matched,
                    event_id: Some("b".to_string()),
                    league: Some("nfl".to_string()),
                    match_method: Some("fuzzy".to_string()),
                    segment: None,
                    feed_side: None,
                    keyword: Some("4K".to_string()),
                    reason: None,
                    detail: None,
                    confidence: 0.98,
                    last_pass: 1,
                },
                StreamMatch {
                    stream_key: "11".to_string(),
                    stream_name: "NFL: something else".to_string(),
                    group: "Sports".to_string(),
                    provider_stream_id: "11".to_string(),
                    input: "Provider A".to_string(),
                    category: MatchCategory::Failed,
                    event_id: None,
                    reason: Some("no_event_found".to_string()),
                    ..StreamMatch::default()
                },
            ],
        };
        matches::store(&report).expect("the mock store accepts the report");

        let answer =
            serde_json::to_value(get_match_report(&settings, &GetMatchReport::default()).expect("the report reads"))
                .expect("the answer is json");
        assert_eq!(answer["inputs"][0]["input"], "Provider A");
        assert_eq!(answer["inputs"][0]["counts"]["matched"], 1);
        assert_eq!(answer["inputs"][0]["counts"]["failed"], 1);
        assert_eq!(answer["inputs"][0]["streams"][0]["event"]["id"], "b");
        assert_eq!(answer["inputs"][0]["streams"][0]["event"]["start_unix"], NOW + 3600);
        assert_eq!(answer["inputs"][0]["streams"][0]["keyword"], "4K");
        assert_eq!(answer["inputs"][0]["streams"][1]["reason"], "no_event_found");
        assert_eq!(answer["truncated"], false);
    }

    #[test]
    fn the_channel_report_reads_a_known_binding() {
        mock::reset();
        mock::set_now(NOW);
        let state = plans::PlanState {
            kind: "target".to_string(),
            name: "Main TV".to_string(),
            updated_at: NOW,
            last_reset_unix: None,
            relayout_pending: false,
            channels: vec![plans::StoredChannel {
                id: "matchday-event-1".to_string(),
                event_id: "1".to_string(),
                number: Some(101),
                name: "NFL | DET/KC".to_string(),
                group: "Football | NFL".to_string(),
                members: vec![plans::StoredMember {
                    stream_key: "10".to_string(),
                    input: "Provider A".to_string(),
                    url: "https://provider.example/10.ts".to_string(),
                    name: "NFL: DET at KC".to_string(),
                    provider_stream_id: "10".to_string(),
                }],
                ..plans::StoredChannel::default()
            }],
        };
        plans::store(&state).expect("the mock store accepts the plan");
        let settings = configured("{}");

        let all = get_channels(&settings, &GetChannels::default()).expect("the plans read");
        assert_eq!(all.bindings.len(), 1);
        assert_eq!(all.bindings[0].name, "Main TV");
        assert_eq!(all.bindings[0].channels[0].id, "matchday-event-1");
        assert_eq!(all.bindings[0].channels[0].members[0].url, "https://provider.example/10.ts");

        let named = get_channels(
            &settings,
            &GetChannels { binding: Some("target:Main TV".to_string()), ..GetChannels::default() },
        )
        .expect("the named plan reads");
        assert_eq!(named.bindings.len(), 1);
        let bare =
            get_channels(&settings, &GetChannels { binding: Some("Main TV".to_string()), ..GetChannels::default() })
                .expect("a bare name reads");
        assert_eq!(bare.bindings.len(), 1);
        let unknown = get_channels(
            &settings,
            &GetChannels { binding: Some("bogus:thing".to_string()), ..GetChannels::default() },
        );
        assert!(unknown.is_err());
    }

    #[test]
    fn an_alias_or_correction_write_clears_the_cached_failures() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        Settings::init(r#"{"leagues":[]}"#).expect("the test settings load");
        let failure = crate::matching::result::FailedReason::Team1NotFound;

        let mut cache = crate::matching::matcher::StreamMatchCache::new();
        cache.set_failed("fp", failure, None, 1, "schedule-1");
        match_cache::save("Provider A", &cache).expect("the cache stores");
        call(SET_ALIAS, r#"{"alias":"KC","team_name":"Kansas City Chiefs"}"#).expect("the alias is stored");
        assert!(match_cache::load("Provider A").expect("the cache reads").is_empty(), "the alias invalidates it");

        cache.set_failed("fp", failure, None, 1, "schedule-1");
        match_cache::save("Provider A", &cache).expect("the cache stores");
        call(SET_CORRECTION, r#"{"input":"Provider A","stream_key":"10","event_id":"evt-1"}"#)
            .expect("the correction is stored");
        assert!(match_cache::load("Provider A").expect("the cache reads").is_empty(), "the correction invalidates it");
    }

    #[test]
    fn a_read_serves_an_expired_day_without_touching_the_store() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[event("b", NOW + 3600, "nfl")], cache::TTL_TODAY_SECS)
            .expect("the mock store accepts the day");
        mock::advance(i64::from(cache::TTL_TODAY_SECS));
        assert!(!cache::is_fresh("nfl", 20261129), "the day is expired");
        let settings = configured(r#"{"leagues":["nfl"]}"#);
        let before = mock::kv_snapshot();
        let answer = query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["events"].as_array().unwrap().len(), 1, "the stale day is still served");
        assert_eq!(mock::kv_snapshot(), before, "a read rpc never mutates the kv store");
    }

    #[test]
    fn the_read_methods_page_their_lists_and_report_the_next_offset() {
        mock::reset();
        mock::set_now(NOW);
        let state = plans::PlanState {
            kind: "target".to_string(),
            name: "Main TV".to_string(),
            updated_at: NOW,
            channels: (1..=2)
                .map(|index| plans::StoredChannel {
                    id: format!("matchday-event-{index}"),
                    event_id: index.to_string(),
                    number: Some(100 + index),
                    ..plans::StoredChannel::default()
                })
                .collect(),
            ..plans::PlanState::default()
        };
        plans::store(&state).expect("the mock store accepts the plan");
        let settings = configured("{}");

        let page =
            get_channels(&settings, &GetChannels { binding: Some("target:Main TV".to_string()), offset: Some(1) })
                .expect("the page reads");
        assert_eq!(page.bindings.len(), 1);
        assert_eq!(page.bindings[0].total, 2);
        assert_eq!(page.bindings[0].channels.len(), 1);
        assert_eq!(page.bindings[0].channels[0].id, "matchday-event-2");
        assert!(!page.truncated);
        assert_eq!(page.next_offset, None);

        let report = MatchReport {
            input: "Provider A".to_string(),
            generated_at: NOW,
            streams: vec![
                StreamMatch {
                    stream_key: "10".to_string(),
                    category: MatchCategory::Failed,
                    reason: Some("no_event_found".to_string()),
                    ..StreamMatch::default()
                },
                StreamMatch {
                    stream_key: "11".to_string(),
                    category: MatchCategory::Failed,
                    reason: Some("no_event_found".to_string()),
                    ..StreamMatch::default()
                },
            ],
        };
        matches::store(&report).expect("the mock store accepts the report");
        let settings = configured(r#"{"sources":[{"input":"Provider A"}]}"#);
        let view =
            get_match_report(&settings, &GetMatchReport { input: None, offset: Some(1) }).expect("the report reads");
        assert_eq!(view.inputs.len(), 1);
        assert_eq!(view.inputs[0].streams.len(), 1);
        assert_eq!(view.inputs[0].streams[0].stream_key, "11");
        assert!(!view.truncated);
    }

    #[test]
    fn aliases_and_corrections_round_trip_through_the_call() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        Settings::init(r#"{"leagues":[]}"#).expect("the test settings load");

        let set: serde_json::Value = serde_json::from_str(
            &call(SET_ALIAS, r#"{"alias":"KC","team_name":"Kansas City Chiefs","league":"NFL"}"#)
                .expect("the alias is stored"),
        )
        .expect("the answer is json");
        assert_eq!(set["alias"], "KC");
        assert_eq!(set["league"], "nfl");
        let listed: serde_json::Value =
            serde_json::from_str(&call(LIST_ALIASES, "{}").expect("the aliases read")).expect("the answer is json");
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["aliases"][0]["team_name"], "Kansas City Chiefs");
        let deleted: serde_json::Value =
            serde_json::from_str(&call(DELETE_ALIAS, r#"{"alias":"kc"}"#).expect("the alias is deleted"))
                .expect("the answer is json");
        assert_eq!(deleted["deleted"], true);

        let pinned: serde_json::Value = serde_json::from_str(
            &call(SET_CORRECTION, r#"{"input":"Provider A","stream_key":"10","event_id":"evt-1"}"#)
                .expect("the correction is stored"),
        )
        .expect("the answer is json");
        assert_eq!(pinned["target"], "evt-1");
        let ignored: serde_json::Value = serde_json::from_str(
            &call(SET_CORRECTION, r#"{"input":"Provider A","stream_key":"11","event_id":"ignore"}"#)
                .expect("the correction is stored"),
        )
        .expect("the answer is json");
        assert_eq!(ignored["target"], user::IGNORE);
        let removed: serde_json::Value = serde_json::from_str(
            &call(DELETE_CORRECTION, r#"{"input":"Provider A","stream_key":"10"}"#).expect("the correction is deleted"),
        )
        .expect("the answer is json");
        assert_eq!(removed["deleted"], true);
        assert_eq!(user::corrections().expect("the corrections read").len(), 1);
    }

    #[test]
    fn the_team_report_reads_the_configured_teams_from_the_cache() {
        mock::reset();
        mock::set_now(NOW);
        crate::cache::store_teams(
            "nfl",
            &[team("12", "Kansas City Chiefs"), team("8", "Detroit Lions")],
            crate::cache::TTL_TEAM_INFO_SECS,
        )
        .expect("the team list is cached");
        crate::cache::store_team_schedule(
            "nfl",
            "8",
            &[event("evt-1", NOW + 6 * 3600, "nfl")],
            crate::cache::TTL_SCHEDULE_SECS,
        )
        .expect("the schedule is cached");
        let settings = configured(
            r#"{"leagues":["nfl"],"teams":[{"league":"nfl","team":"Detroit Lions","mode":"managed"},{"league":"nfl","team":"Chicago Bears"}]}"#,
        );

        let view = get_teams(&settings, &GetTeams::default()).expect("the call succeeds");
        assert_eq!(view.now, NOW);
        assert_eq!(view.teams.len(), 1);
        let row = &view.teams[0];
        assert_eq!(row.league, "nfl");
        assert_eq!(row.team_id, "8");
        assert_eq!(row.team_name, "Detroit Lions");
        assert_eq!(row.channel_id, "DetroitLions.nfl");
        assert_eq!(row.channel_name, "NFL | Detroit Lions");
        assert_eq!(row.mode, "managed");
        assert_eq!(row.lifecycle, "persistent");
        assert!(row.schedule_cached);
        assert_eq!(row.games, 1);
        assert_eq!(row.next_game.as_ref().map(|game| game.id.as_str()), Some("evt-1"));
        assert_eq!(view.omitted.len(), 1);
        assert!(view.omitted[0].contains("Chicago Bears"), "{:?}", view.omitted);

        let filtered = get_teams(&settings, &GetTeams { league: Some("nba".to_string()), ..GetTeams::default() })
            .expect("the call succeeds");
        assert!(filtered.teams.is_empty(), "the league filter narrows the answer");
    }

    #[test]
    fn the_rpc_dispatch_serves_every_method_and_rejects_the_rest() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        seed();
        Settings::init(r#"{"leagues":[]}"#).expect("the test settings load");
        let unknown = call("nope", "").unwrap_err();
        for method in [
            GET_EVENTS,
            GET_PLAYER_EVENTS,
            GET_MATCH_REPORT,
            GET_CHANNELS,
            GET_TEAMS,
            LIST_ALIASES,
            SET_ALIAS,
            DELETE_ALIAS,
            SET_CORRECTION,
            DELETE_CORRECTION,
        ] {
            assert!(unknown.contains(method), "the error names `{method}`: {unknown}");
        }
        assert!(call(GET_EVENTS, r#"{"limit":"x"}"#).unwrap_err().contains("invalid `get-events` payload"));
        let answer: serde_json::Value =
            serde_json::from_str(&call(GET_EVENTS, "{}").expect("the call succeeds")).expect("the answer is json");
        assert_eq!(answer["events"], serde_json::json!([]), "no league is configured");
        let channels: serde_json::Value =
            serde_json::from_str(&call(GET_CHANNELS, "{}").expect("the call succeeds")).expect("the answer is json");
        assert_eq!(channels["bindings"], serde_json::json!([]));
    }

    #[test]
    fn get_match_report_keeps_the_partial_input_when_the_budget_cuts_mid_input() {
        mock::reset();
        mock::set_now(NOW);
        let padding = "x".repeat(12_000);
        let total = 10usize;
        let report = MatchReport {
            input: "Provider A".to_string(),
            generated_at: NOW,
            streams: (0..total)
                .map(|index| StreamMatch {
                    stream_key: format!("s{index:02}"),
                    stream_name: format!("{padding}-{index}"),
                    group: "Sports".to_string(),
                    input: "Provider A".to_string(),
                    category: MatchCategory::Failed,
                    reason: Some("no_event_found".to_string()),
                    ..StreamMatch::default()
                })
                .collect(),
        };
        matches::store(&report).expect("the mock store accepts the report");
        let settings = configured(r#"{"sources":[{"input":"Provider A"}]}"#);

        let mut seen = Vec::new();
        let mut offset = 0usize;
        let mut pages = 0usize;
        for _ in 0..20 {
            let page = get_match_report(&settings, &GetMatchReport { input: None, offset: Some(offset) })
                .expect("the page reads");
            pages += 1;
            for input in &page.inputs {
                for stream in &input.streams {
                    seen.push(stream.stream_key.clone());
                }
            }
            match page.next_offset {
                Some(next) => {
                    assert!(next > offset, "the offset moves forward");
                    offset = next;
                }
                None => break,
            }
        }
        let expected: Vec<String> = (0..total).map(|index| format!("s{index:02}")).collect();
        assert_eq!(pages, 2);
        assert_eq!(seen, expected);
    }

    #[test]
    fn every_paged_read_rpc_advances_past_an_entry_above_its_page_budget() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);

        // 1. get-events: first entry exceeds EVENTS_BUDGET_BYTES (the hard budget).
        let huge_event = Event { name: "x".repeat(EVENTS_BUDGET_BYTES + 8_192), ..event("e0", NOW, "nfl") };
        let small_event = event("e1", NOW + 60, "nfl");
        cache::store("nfl", 20261129, &[huge_event, small_event], cache::TTL_SCHEDULE_SECS).unwrap();

        // 2. get-teams: first entry exceeds TEAMS_BUDGET_BYTES while fitting the hard budget.
        let mut big_team = team("t0", &format!("Alpha {}", "x".repeat(36_000)));
        big_team.short_name = "Alpha".to_string();
        big_team.abbreviation = "ALP".to_string();
        let teams = [big_team, team("t1", "Bravo")];
        cache::store_teams("nfl", &teams, cache::TTL_TEAM_INFO_SECS).unwrap();

        // 3. get-match-report: first stream exceeds REPORT_BUDGET_BYTES while fitting the hard budget.
        let report = MatchReport {
            input: "Provider A".to_string(),
            generated_at: NOW,
            streams: vec![
                StreamMatch {
                    stream_key: "s0".to_string(),
                    stream_name: "x".repeat(REPORT_BUDGET_BYTES + 4_096),
                    input: "Provider A".to_string(),
                    category: MatchCategory::Failed,
                    reason: Some("no_event_found".to_string()),
                    ..StreamMatch::default()
                },
                StreamMatch {
                    stream_key: "s1".to_string(),
                    stream_name: "small".to_string(),
                    input: "Provider A".to_string(),
                    category: MatchCategory::Failed,
                    reason: Some("no_event_found".to_string()),
                    ..StreamMatch::default()
                },
            ],
        };
        matches::store(&report).unwrap();

        // 4. get-channels: first channel exceeds HARD_BUDGET_BYTES via members; second fits.
        let state = plans::PlanState {
            kind: "target".to_string(),
            name: "Main TV".to_string(),
            updated_at: NOW,
            channels: vec![
                plans::StoredChannel {
                    id: "c0".to_string(),
                    event_id: "1".to_string(),
                    name: "Big Channel".to_string(),
                    members: (0..2_500)
                        .map(|index| plans::StoredMember {
                            stream_key: format!("m{index}"),
                            input: "Provider A".to_string(),
                            url: format!("https://provider.example/live/{index}.ts"),
                            name: format!("Stream member number {index}"),
                            provider_stream_id: format!("m{index}"),
                        })
                        .collect(),
                    ..plans::StoredChannel::default()
                },
                plans::StoredChannel {
                    id: "c1".to_string(),
                    event_id: "2".to_string(),
                    name: "Small Channel".to_string(),
                    ..plans::StoredChannel::default()
                },
            ],
            ..plans::PlanState::default()
        };
        plans::store(&state).unwrap();

        // 5. list-aliases: first alias exceeds ALIASES_BUDGET_BYTES while fitting the hard budget.
        user::set_alias("a0", &"x".repeat(ALIASES_BUDGET_BYTES + 4_096), "nfl").unwrap();
        user::set_alias("a1", "Kansas City Chiefs", "nfl").unwrap();

        let config = r#"{"leagues":["nfl"],"sources":[{"input":"Provider A"}],"teams":[{"league":"nfl","team":"t0","channel_id":"t0-guide"},{"league":"nfl","team":"t1"}]}"#;
        Settings::init(config).unwrap();

        // Walk get-events through call() so MAX_RESULT_BYTES is checked on every page.
        let ev_page0: serde_json::Value =
            serde_json::from_str(&call(GET_EVENTS, r#"{"from":"2026-11-29","to":"2026-11-29","offset":0}"#).unwrap())
                .unwrap();
        assert_eq!(ev_page0.get("error"), None);
        assert_eq!(ev_page0["truncated"], true);
        assert_eq!(ev_page0["skipped_oversized"], 1);
        assert_eq!(ev_page0["next_offset"], 1);
        let ev_page1: serde_json::Value =
            serde_json::from_str(&call(GET_EVENTS, r#"{"from":"2026-11-29","to":"2026-11-29","offset":1}"#).unwrap())
                .unwrap();
        assert_eq!(ev_page1["truncated"], false);
        let ev_ids: Vec<&str> =
            ev_page1["events"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ev_ids, ["e1"]);

        // Walk get-teams.
        let settings = Settings::current().unwrap();
        let tm0 = get_teams(&settings, &GetTeams { league: None, offset: Some(0) }).unwrap();
        assert_eq!(tm0.teams.iter().map(|row| row.team_id.as_str()).collect::<Vec<_>>(), ["t0"]);
        assert_eq!(tm0.next_offset, Some(1));
        let tm1 = get_teams(&settings, &GetTeams { league: None, offset: Some(1) }).unwrap();
        assert_eq!(tm1.teams.iter().map(|row| row.team_id.as_str()).collect::<Vec<_>>(), ["t1"]);
        assert_eq!(tm1.next_offset, None);

        // Walk get-match-report.
        let rp0 = get_match_report(&settings, &GetMatchReport { input: None, offset: Some(0) }).unwrap();
        assert_eq!(rp0.inputs[0].streams.iter().map(|row| row.stream_key.as_str()).collect::<Vec<_>>(), ["s0"]);
        assert_eq!(rp0.next_offset, Some(1));
        let rp1 = get_match_report(&settings, &GetMatchReport { input: None, offset: Some(1) }).unwrap();
        assert_eq!(rp1.inputs[0].streams.iter().map(|row| row.stream_key.as_str()).collect::<Vec<_>>(), ["s1"]);
        assert_eq!(rp1.next_offset, None);

        // Walk get-channels through call() so MAX_RESULT_BYTES is checked too.
        let ch0: serde_json::Value = serde_json::from_str(&call(GET_CHANNELS, r#"{"offset":0}"#).unwrap()).unwrap();
        assert_eq!(ch0.get("error"), None);
        assert_eq!(ch0["bindings"][0]["channels"][0]["id"], "c0");
        assert_eq!(ch0["bindings"][0]["channels"][0]["members_truncated"], true);
        assert_eq!(ch0["next_offset"], 1);
        let ch1: serde_json::Value = serde_json::from_str(&call(GET_CHANNELS, r#"{"offset":1}"#).unwrap()).unwrap();
        assert_eq!(ch1["bindings"][0]["channels"][0]["id"], "c1");
        assert_eq!(ch1.get("next_offset"), None);

        // Walk list-aliases.
        let al0 = list_aliases(&Page { offset: Some(0) }).unwrap();
        assert_eq!(al0.aliases.iter().map(|row| row.alias.as_str()).collect::<Vec<_>>(), ["a0"]);
        assert_eq!(al0.next_offset, Some(1));
        let al1 = list_aliases(&Page { offset: Some(1) }).unwrap();
        assert_eq!(al1.aliases.iter().map(|row| row.alias.as_str()).collect::<Vec<_>>(), ["a1"]);
        assert_eq!(al1.next_offset, None);
    }

    #[test]
    fn set_alias_accepts_a_null_league() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        Settings::init(r#"{"leagues":[]}"#).expect("the test settings load");

        let answer: serde_json::Value = serde_json::from_str(
            &call(SET_ALIAS, r#"{"alias":"KC","team_name":"Kansas City Chiefs","league":null}"#)
                .expect("a null league matches the schema"),
        )
        .expect("the answer is json");
        assert_eq!(answer["alias"], "KC");
        assert_eq!(answer["team_name"], "Kansas City Chiefs");
        assert_eq!(answer["league"], "");
    }

    #[test]
    fn get_events_without_a_league_reads_source_override_leagues_too() {
        seed();
        cache::store("eng.1", 20261129, &[event("epl-1", NOW + 1800, "eng.1")], cache::TTL_SCHEDULE_SECS).unwrap();
        let settings =
            configured(r#"{"leagues":["nfl"],"days_ahead":1,"sources":[{"input":"Provider A","leagues":["eng.1"]}]}"#);

        let answer = query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["leagues"], serde_json::json!(["nfl", "eng.1"]));
        let ids: Vec<&str> = answer["events"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["epl-1", "b"]);
    }

    #[test]
    fn alias_writes_clear_positive_cached_matches_while_keeping_user_pins() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        Settings::init(r#"{"leagues":[]}"#).expect("the test settings load");

        let ev = event("evt-1", NOW, "nfl");
        let pinned = event("evt-pin", NOW, "nfl");
        let mut cache = crate::matching::matcher::StreamMatchCache::new();
        cache.set_match("fp-match", &ev, "nfl", crate::matching::result::MatchMethod::Alias, 1);
        cache.set_failed("fp-fail", crate::matching::result::FailedReason::Team1NotFound, None, 1, "schedule-1");
        cache.set_user_correction("fp-pin", Some(&pinned), Some("nfl"));
        match_cache::save("Provider A", &cache).expect("the cache stores");

        call(SET_ALIAS, r#"{"alias":"KC","team_name":"Kansas City Chiefs"}"#).expect("the alias is stored");
        let after_set = match_cache::load("Provider A").expect("the cache reads");
        assert_eq!(after_set.get("fp-match"), None);
        assert_eq!(after_set.get("fp-fail"), None);
        assert_eq!(after_set.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-pin"));

        let mut cache = after_set;
        cache.set_match("fp-match-2", &ev, "nfl", crate::matching::result::MatchMethod::Alias, 2);
        match_cache::save("Provider A", &cache).expect("the cache stores");

        call(DELETE_ALIAS, r#"{"alias":"KC"}"#).expect("the alias is deleted");
        let after_delete = match_cache::load("Provider A").expect("the cache reads");
        assert_eq!(after_delete.get("fp-match-2"), None);
        assert_eq!(after_delete.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-pin"));
    }

    #[test]
    fn get_match_report_overlays_saved_and_deleted_corrections() {
        seed();
        let settings = configured(r#"{"leagues":["nfl"],"sources":[{"input":"Provider A"}]}"#);
        let report = MatchReport {
            input: "Provider A".to_string(),
            generated_at: NOW,
            streams: vec![
                StreamMatch {
                    stream_key: "10".to_string(),
                    stream_name: "NFL: mystery stream".to_string(),
                    group: "Sports".to_string(),
                    input: "Provider A".to_string(),
                    category: MatchCategory::Failed,
                    reason: Some("no_event_found".to_string()),
                    ..StreamMatch::default()
                },
                StreamMatch {
                    stream_key: "11".to_string(),
                    stream_name: "NFL: Detroit Lions at Kansas City Chiefs".to_string(),
                    group: "Sports".to_string(),
                    input: "Provider A".to_string(),
                    category: MatchCategory::Matched,
                    event_id: Some("b".to_string()),
                    match_method: Some("fuzzy".to_string()),
                    confidence: 0.92,
                    ..StreamMatch::default()
                },
                StreamMatch {
                    stream_key: "12".to_string(),
                    stream_name: "NFL: pinned by hand".to_string(),
                    group: "Sports".to_string(),
                    input: "Provider A".to_string(),
                    category: MatchCategory::Matched,
                    event_id: Some("b".to_string()),
                    match_method: Some("user_corrected".to_string()),
                    detail: Some("user correction".to_string()),
                    confidence: 0.8,
                    ..StreamMatch::default()
                },
            ],
        };
        matches::store(&report).expect("the mock store accepts the report");

        set_correction(&SetCorrection {
            input: "Provider A".to_string(),
            stream_key: "10".to_string(),
            event_id: Some("b".to_string()),
        })
        .expect("the correction stores");
        set_correction(&SetCorrection {
            input: "Provider A".to_string(),
            stream_key: "11".to_string(),
            event_id: Some("ignore".to_string()),
        })
        .expect("the ignore stores");
        // The pin of stream 12 was stored in the row and is deleted since.
        set_correction(&SetCorrection {
            input: "Provider A".to_string(),
            stream_key: "12".to_string(),
            event_id: Some("b".to_string()),
        })
        .expect("the correction stores");
        let removed =
            delete_correction(&CorrectionRef { input: "Provider A".to_string(), stream_key: "12".to_string() })
                .expect("the correction is deleted");
        assert!(removed.deleted);

        let view = get_match_report(&settings, &GetMatchReport::default()).expect("the report reads");
        assert_eq!(view.inputs[0].counts, MatchCounts { total: 3, matched: 1, failed: 1, filtered: 1, excluded: 0 });
        let rows = &view.inputs[0].streams;
        assert_eq!(rows[0].category, "matched");
        assert_eq!(rows[0].event.as_ref().map(|ev| ev.id.as_str()), Some("b"));
        assert_eq!(rows[0].match_method.as_deref(), Some("user_corrected"));
        assert_eq!(rows[0].reason, None);
        assert_eq!(rows[1].category, "filtered");
        assert_eq!(rows[1].event.as_ref().map(|ev| ev.id.as_str()), None);
        assert_eq!(rows[1].match_method.as_deref(), Some("user_corrected"));
        assert_eq!(rows[1].reason.as_deref(), Some("user_skipped"));
        assert_eq!(rows[1].confidence, 0.0, "an ignored stream carries no stale confidence");
        assert_eq!(rows[2].category, "failed");
        assert_eq!(rows[2].event.as_ref().map(|ev| ev.id.as_str()), None);
        assert_eq!(rows[2].match_method, None);
        assert_eq!(rows[2].reason.as_deref(), Some("correction_removed"));
        assert_eq!(rows[2].detail.as_deref(), Some("the correction was removed; the next pass matches it again"));
        assert_eq!(rows[2].confidence, 0.0, "a removed correction leaves no confidence behind");
    }

    #[test]
    fn a_correction_of_one_input_does_not_touch_the_same_stream_key_of_another() {
        seed();
        let settings = configured(r#"{"leagues":["nfl"],"sources":[{"input":"Provider A"},{"input":"Provider B"}]}"#);
        for input in ["Provider A", "Provider B"] {
            matches::store(&MatchReport {
                input: input.to_string(),
                generated_at: NOW,
                streams: vec![StreamMatch {
                    stream_key: "10".to_string(),
                    stream_name: "NFL: mystery stream".to_string(),
                    group: "Sports".to_string(),
                    input: input.to_string(),
                    category: MatchCategory::Failed,
                    reason: Some("no_event_found".to_string()),
                    ..StreamMatch::default()
                }],
            })
            .expect("the mock store accepts the report");
        }

        let pinned = set_correction(&SetCorrection {
            input: "provider a".to_string(),
            stream_key: "10".to_string(),
            event_id: Some("b".to_string()),
        })
        .expect("the correction stores");
        assert_eq!(pinned.input, "Provider A", "the input resolves to the spelling the hooks stored");
        assert_eq!(user::corrections().expect("the corrections read").get("Provider A", "10"), Some("b"));

        let view = get_match_report(&settings, &GetMatchReport::default()).expect("the report reads");
        assert_eq!(view.inputs.len(), 2);
        assert_eq!(view.inputs[0].input, "Provider A");
        assert_eq!(view.inputs[0].streams[0].category, "matched");
        assert_eq!(view.inputs[0].streams[0].match_method.as_deref(), Some("user_corrected"));
        assert_eq!(view.inputs[1].input, "Provider B");
        assert_eq!(view.inputs[1].streams[0].category, "failed", "input B's stream `10` is a different stream");
        assert_eq!(view.inputs[1].streams[0].match_method, None);
        assert_eq!(view.inputs[1].streams[0].reason.as_deref(), Some("no_event_found"));

        let removed =
            delete_correction(&CorrectionRef { input: "Provider B".to_string(), stream_key: "10".to_string() })
                .expect("the delete runs");
        assert!(!removed.deleted, "input B never had a correction");
        assert_eq!(user::corrections().expect("the corrections read").len(), 1);
    }

    #[test]
    fn a_correction_request_without_an_input_is_refused() {
        let _guard = crate::testing::SETTINGS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        mock::reset();
        mock::set_now(NOW);
        Settings::init(r#"{"leagues":[]}"#).expect("the test settings load");
        assert!(call(SET_CORRECTION, r#"{"stream_key":"10","event_id":"evt-1"}"#).is_err());
        assert!(call(DELETE_CORRECTION, r#"{"stream_key":"10"}"#).is_err());
        assert!(user::corrections().expect("the corrections read").is_empty());
    }

    #[test]
    fn the_event_range_keeps_the_freshest_copy_of_an_event_stored_under_several_days() {
        mock::reset();
        let mut old = event("x", NOW, "nfl");
        old.name = "older copy".to_string();
        let mut new = event("x", NOW, "nfl");
        new.name = "newer copy".to_string();
        // The later day is fetched later: it wins over the earlier day.
        mock::set_now(NOW - 600);
        cache::store("nfl", 20261128, &[old.clone()], cache::TTL_SCHEDULE_SECS).unwrap();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[new.clone()], cache::TTL_SCHEDULE_SECS).unwrap();
        let settings = configured(r#"{"leagues":["nfl"]}"#);
        let answer = query(&settings, r#"{"from":"2026-11-28","to":"2026-11-29"}"#);
        let names: Vec<&str> =
            answer["events"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["newer copy"]);

        // The earlier day is fetched later: the fetch time decides, not the day.
        mock::reset();
        mock::set_now(NOW - 600);
        cache::store("nfl", 20261129, &[new], cache::TTL_SCHEDULE_SECS).unwrap();
        mock::set_now(NOW);
        cache::store("nfl", 20261128, &[old], cache::TTL_SCHEDULE_SECS).unwrap();
        let answer = query(&settings, r#"{"from":"2026-11-28","to":"2026-11-29"}"#);
        let names: Vec<&str> =
            answer["events"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["older copy"]);
        let player = player_query(&settings, r#"{"from":"2026-11-28","to":"2026-11-29"}"#);
        assert_eq!(player["events"][0]["name"], "older copy");
        assert_eq!(player["events"][0]["updated"], NOW);
    }

    #[test]
    fn an_unreadable_plan_is_skipped_and_its_key_never_reaches_the_player() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        player_plan("target", "Main TV", vec![stored_channel("matchday-event-401547417", PLAYER_EVENT)]);
        player_plan("input", "SecretProvider", Vec::new());
        crate::state::chunk::store(&plans::key("input", "SecretProvider"), &"not a plan").expect("the value stores");
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(
            answer["events"][0]["channels"],
            serde_json::json!([{
                "kind": "event",
                "managed_channel_ref": player_ref("target", "Main TV", "matchday-event-401547417")
            }]),
            "the readable binding is still listed"
        );
        assert!(!answer.to_string().contains("SecretProvider"), "the unreadable plan's key is not leaked");
    }

    #[test]
    fn an_unreadable_binding_list_answers_the_events_without_channels() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        player_plan("target", "Main TV", vec![stored_channel("matchday-event-401547417", PLAYER_EVENT)]);
        crate::state::chunk::store("plan-bindings", &"not a list").expect("the value stores");
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["events"][0]["id"], PLAYER_EVENT);
        assert_eq!(answer["events"][0]["channels"], serde_json::json!([]));
        assert!(!answer.to_string().contains("plan-bindings"));
    }

    /// A plan of `count` channels that all show `event_id`, with short ids so the
    /// byte budget stays out of the way of the reference cap.
    fn many_channels(event_id: &str, prefix: &str, count: usize) -> Vec<plans::StoredChannel> {
        (0..count).map(|index| stored_channel(&format!("{prefix}{index}"), event_id)).collect()
    }

    #[test]
    fn the_player_answer_stops_before_it_passes_the_host_reference_cap() {
        mock::reset();
        mock::set_now(NOW);
        let day: Vec<Event> = (0..2).map(|index| player_event(&format!("e{index}"), NOW + index)).collect();
        cache::store("nfl", 20261129, &day, cache::TTL_TODAY_SECS).expect("the day is cached");
        let mut channels = many_channels("e0", "a", 1_100);
        channels.extend(many_channels("e1", "b", 1_100));
        player_plan("target", "T", channels);
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        let events = answer["events"].as_array().expect("the events are a list");
        let refs: usize = events.iter().map(|event| event["channels"].as_array().map_or(0, Vec::len)).sum();
        assert!(refs <= MAX_PLAYER_CHANNEL_REFS, "{refs} references pass the host cap");
        assert_eq!(events.len(), 1, "the second event would pass the cap and waits");
        assert_eq!(answer["truncated"], true);
    }

    #[test]
    fn a_first_event_over_the_reference_cap_ships_with_its_channels_cut() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event("e0", NOW)], cache::TTL_TODAY_SECS).expect("the day is cached");
        player_plan("target", "T", many_channels("e0", "a", 2_100));
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        let events = answer["events"].as_array().expect("the events are a list");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["channels"].as_array().map(Vec::len), Some(MAX_PLAYER_CHANNEL_REFS));
        assert_eq!(events[0]["channels_truncated"], true);
        assert_eq!(answer["truncated"], true);
    }

    #[test]
    fn the_unfiltered_channel_listing_includes_a_binding_the_hint_lost() {
        mock::reset();
        mock::set_now(NOW);
        player_plan("target", "Main TV", vec![stored_channel("matchday-event-1", "1")]);
        // A concurrent reconcile dropped the row from the binding hint; the plan
        // and its registry row remain.
        plans::unregister("target", "Main TV").expect("the hint row is dropped");
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let all = get_channels(&settings, &GetChannels::default()).expect("the listing reads");
        assert_eq!(all.bindings.len(), 1, "the binding the registry still knows is listed");
        assert_eq!(all.bindings[0].name, "Main TV");
        let named = get_channels(&settings, &GetChannels { binding: Some("target:Main TV".to_string()), offset: None })
            .expect("the listing reads");
        assert_eq!(named.bindings.len(), 1);
    }

    #[test]
    fn input_names_resolve_case_insensitively_across_read_rpcs() {
        mock::reset();
        mock::set_now(NOW);
        let report = MatchReport {
            input: "ProviderA".to_string(),
            generated_at: NOW,
            streams: vec![StreamMatch {
                stream_key: "10".to_string(),
                stream_name: "NFL: DET at KC".to_string(),
                group: "Sports".to_string(),
                input: "ProviderA".to_string(),
                category: MatchCategory::Failed,
                reason: Some("no_event_found".to_string()),
                ..StreamMatch::default()
            }],
        };
        matches::store(&report).expect("the mock store accepts the report");
        plans::store(&plans::PlanState {
            kind: "input".to_string(),
            name: "ProviderA".to_string(),
            updated_at: NOW,
            channels: vec![plans::StoredChannel {
                id: "ch-1".to_string(),
                event_id: "1".to_string(),
                name: "NFL 1".to_string(),
                ..plans::StoredChannel::default()
            }],
            ..plans::PlanState::default()
        })
        .expect("the mock store accepts the plan");

        let settings = configured(r#"{"sources":[{"input":"providera"}]}"#);
        let from_sources = get_match_report(&settings, &GetMatchReport::default()).expect("the report reads");
        assert_eq!(from_sources.inputs.len(), 1);
        assert_eq!(from_sources.inputs[0].input, "ProviderA");
        assert_eq!(from_sources.inputs[0].streams.len(), 1);

        let from_param =
            get_match_report(&settings, &GetMatchReport { input: Some("PROVIDERA".to_string()), offset: None })
                .expect("the report reads");
        assert_eq!(from_param.inputs.len(), 1);
        assert_eq!(from_param.inputs[0].input, "ProviderA");
        assert_eq!(from_param.inputs[0].streams.len(), 1);

        let by_kind =
            get_channels(&settings, &GetChannels { binding: Some("input:providera".to_string()), offset: None })
                .expect("the plan reads");
        assert_eq!(by_kind.bindings.len(), 1);
        assert_eq!(by_kind.bindings[0].name, "ProviderA");
        assert_eq!(by_kind.bindings[0].channels.len(), 1);

        let by_bare = get_channels(&settings, &GetChannels { binding: Some("providera".to_string()), offset: None })
            .expect("the plan reads");
        assert_eq!(by_bare.bindings.len(), 1);
        assert_eq!(by_bare.bindings[0].name, "ProviderA");
        assert_eq!(by_bare.bindings[0].channels.len(), 1);
    }

    // --- get-player-events ----------------------------------------------------

    const PLAYER_EVENT: &str = "401547417";

    /// The seeded fixture with the abbreviations and logos a player sees.
    fn player_event(id: &str, start_unix: i64) -> Event {
        let mut home = team("12", "Kansas City Chiefs");
        home.abbreviation = "KC".to_string();
        home.logo_url = Some("https://logo.example/kc.png".to_string());
        let mut away = team("8", "Detroit Lions");
        away.abbreviation = "DET".to_string();
        away.logo_url = Some("https://logo.example/det.png".to_string());
        Event { home, away, ..event(id, start_unix, "nfl") }
    }

    /// One stored plan of a binding.
    fn player_plan(kind: &str, name: &str, channels: Vec<plans::StoredChannel>) {
        plans::store(&plans::PlanState {
            kind: kind.to_string(),
            name: name.to_string(),
            updated_at: NOW,
            channels,
            ..plans::PlanState::default()
        })
        .expect("the mock store accepts the plan");
    }

    /// One planned channel whose window is still open at `NOW`.
    fn stored_channel(id: &str, event_id: &str) -> plans::StoredChannel {
        plans::StoredChannel {
            id: id.to_string(),
            event_id: event_id.to_string(),
            number: Some(101),
            create_at_unix: Some(NOW - 3600),
            end_at_unix: Some(NOW + 3600),
            delete_at_unix: Some(NOW + 7200),
            ..plans::StoredChannel::default()
        }
    }

    fn player_query(settings: &Settings, json: &str) -> serde_json::Value {
        let request: GetPlayerEvents = serde_json::from_str(json).expect("the request is json");
        serde_json::to_value(get_player_events(settings, &request).expect("the call succeeds"))
            .expect("the answer is json")
    }

    fn player_ref(destination: &str, name: &str, id: &str) -> serde_json::Value {
        serde_json::json!({ "destination": destination, "name": name, "id": id })
    }

    #[test]
    fn the_player_answer_carries_the_event_and_the_refs_of_both_bindings() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        player_plan("target", "Main TV", vec![stored_channel("matchday-event-401547417", PLAYER_EVENT)]);
        player_plan("input", "Provider A", vec![stored_channel("matchday-event-401547417", PLAYER_EVENT)]);
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(
            answer,
            serde_json::json!({
                "now": NOW,
                "timezone": "UTC",
                "from": "2026-11-29",
                "to": "2026-11-29",
                "leagues": [{
                    "code": "nfl",
                    "name": "National Football League",
                    "short_name": "NFL",
                    "logo": "https://a.espncdn.com/i/teamlogos/leagues/500/nfl.png",
                    "team_data": true
                }],
                "events": [{
                    "id": PLAYER_EVENT,
                    "league": "nfl",
                    "sport": "football",
                    "name": "Detroit Lions at Kansas City Chiefs",
                    "start": NOW,
                    "end": NOW + 3 * 3600 + 1800,
                    "status": "scheduled",
                    "home": {
                        "id": "espn:football:12",
                        "name": "Kansas City Chiefs",
                        "abbreviation": "KC",
                        "logo": "https://logo.example/kc.png"
                    },
                    "away": {
                        "id": "espn:football:8",
                        "name": "Detroit Lions",
                        "abbreviation": "DET",
                        "logo": "https://logo.example/det.png"
                    },
                    "updated": NOW,
                    "channels": [
                        {
                            "kind": "event",
                            "managed_channel_ref": player_ref(
                                "input",
                                "Provider A",
                                "matchday-event-401547417"
                            )
                        },
                        {
                            "kind": "event",
                            "managed_channel_ref": player_ref(
                                "target",
                                "Main TV",
                                "matchday-event-401547417"
                            )
                        }
                    ]
                }],
                "truncated": false
            })
        );
        assert_eq!(mock::http_requests().len(), 0, "a read call never reaches ESPN");
    }

    #[test]
    fn only_espn_leagues_with_team_endpoints_carry_team_data() {
        assert!(league_has_team_data("nfl"));
        assert!(league_has_team_data("eng.1"), "a table soccer league");
        assert!(league_has_team_data("eng.2"), "a dotted soccer slug routes to ESPN");
        assert!(!league_has_team_data("ufc"), "a fight card has no team endpoints");
        assert!(!league_has_team_data("f1"), "racing has no team endpoints");
        assert!(!league_has_team_data("ger.3"), "another provider serves this league");
        assert!(!league_has_team_data("epl"), "a bare unknown code routes nowhere");
        assert!(player_league_view("nfl").team_data);
        assert!(!player_league_view("ufc").team_data);
        let with_data = serde_json::to_string(&player_league_view("nfl")).expect("the view serializes");
        assert!(with_data.contains("\"team_data\":true"), "the flag ships when it holds: {with_data}");
        let without_data = serde_json::to_string(&player_league_view("ufc")).expect("the view serializes");
        assert!(!without_data.contains("team_data"), "the flag is left out when it does not hold: {without_data}");
    }

    #[test]
    fn a_team_key_of_exactly_128_characters_is_valid_and_longer_is_not() {
        // The key is below: espn (4) + colon + football (8) + colon + provider id.
        let at_limit = team(&"x".repeat(114), "Exact");
        assert_eq!(player_team_key(&at_limit, "football").map(|key| key.len()), Some(128));
        let over_limit = team(&"x".repeat(115), "Over");
        assert_eq!(player_team_key(&over_limit, "football"), None);
    }

    #[test]
    fn a_multibyte_team_name_survives_the_player_answer() {
        mock::reset();
        mock::set_now(NOW);
        let name = "Borussia Mönchengladbach 東京FCアントラーズ ".repeat(20);
        let mut named = player_event(PLAYER_EVENT, NOW);
        named.home.name = name.clone();
        cache::store("nfl", 20261129, &[named], cache::TTL_TODAY_SECS).expect("the day is cached");
        player_plan("target", "Main TV", vec![stored_channel("matchday-event-401547417", PLAYER_EVENT)]);
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["events"][0]["home"]["name"], serde_json::json!(name));
        assert_eq!(answer["events"][0]["home"]["id"], serde_json::json!("espn:football:12"));
    }

    #[test]
    fn the_cut_loop_drops_channels_then_events_until_the_cap_fits() {
        fn answer_with(name_len: usize) -> PlayerEventsView {
            let mut big = player_event("big", NOW);
            big.home.name = "A".repeat(name_len);
            let mut view = PlayerEventView::of(&big, Some(NOW));
            view.channels = (0..50)
                .map(|index| PlayerChannelView {
                    kind: "event",
                    segment: None,
                    team: None,
                    managed_channel_ref: ManagedChannelRef {
                        destination: "target".to_string(),
                        name: format!("Channel {index}"),
                        id: format!("channel-{index}"),
                    },
                })
                .collect();
            PlayerEventsView {
                now: NOW,
                timezone: "UTC".to_string(),
                from: "2026-11-29".to_string(),
                to: "2026-11-30".to_string(),
                leagues: (0..300)
                    .map(|index| PlayerLeagueView {
                        code: format!("league-{index}"),
                        name: format!("League {index}"),
                        short_name: None,
                        logo: None,
                        team_data: false,
                    })
                    .collect(),
                events: vec![view],
                truncated: false,
                skipped_oversized: 0,
            }
        }
        fn size(answer: &PlayerEventsView) -> usize {
            serde_json::to_string(answer).expect("the answer serializes").len()
        }

        // Over the cap by less than the channels take: the event stays, its channels go.
        let mut answer = answer_with(190_000);
        assert!(size(&answer) > MAX_RESULT_BYTES, "the answer starts over the cap");
        cut_player_answer_to_cap(&mut answer);
        assert!(size(&answer) <= MAX_RESULT_BYTES, "the cut answer fits the cap");
        assert_eq!(answer.events.len(), 1, "dropping the channels was enough");
        assert!(answer.events[0].channels.is_empty());
        assert!(answer.events[0].channels_truncated);
        assert!(answer.truncated);

        // Still over the cap without channels: the whole event goes.
        let mut answer = answer_with(200_000);
        assert!(size(&answer) > MAX_RESULT_BYTES, "the answer starts over the cap");
        cut_player_answer_to_cap(&mut answer);
        assert!(size(&answer) <= MAX_RESULT_BYTES, "the cut answer fits the cap");
        assert!(answer.events.is_empty(), "the oversized first event is cut whole");
        assert!(answer.truncated);
    }

    #[test]
    fn a_segment_channel_maps_back_to_its_event() {
        let mut segment_only = stored_channel("matchday-event-401547417-race", "401547417-race");
        segment_only.segment = Some("race".to_string());
        let mut segment_field = stored_channel("matchday-event-401547417-prelims", "401547417");
        segment_field.segment = Some("prelims".to_string());
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        player_plan("target", "Main TV", vec![segment_only, segment_field]);
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(
            answer["events"][0]["channels"],
            serde_json::json!([
                {
                    "kind": "event",
                    "segment": "race",
                    "managed_channel_ref": player_ref("target", "Main TV", "matchday-event-401547417-race")
                },
                {
                    "kind": "event",
                    "segment": "prelims",
                    "managed_channel_ref": player_ref("target", "Main TV", "matchday-event-401547417-prelims")
                }
            ])
        );
    }

    #[test]
    fn a_managed_team_channel_of_a_playing_team_is_referenced() {
        mock::reset();
        mock::set_now(NOW);
        let kickoff = NOW + 3600;
        let mut detroit = team("8", "Detroit Lions");
        detroit.abbreviation = "DET".to_string();
        cache::store_teams("nfl", &[team("12", "Kansas City Chiefs"), detroit], crate::cache::TTL_TEAM_INFO_SECS)
            .expect("the team list is cached");
        cache::store_team_schedule("nfl", "8", &[player_event(PLAYER_EVENT, kickoff)], crate::cache::TTL_SCHEDULE_SECS)
            .expect("the schedule is cached");
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, kickoff)], cache::TTL_SCHEDULE_SECS)
            .expect("the day is cached");
        player_plan("target", "Main TV", Vec::new());
        let settings = configured(
            r#"{"leagues":["nfl"],"teams":[{"league":"nfl","team":"8","mode":"managed"}],
               "lifecycle":{"create":"before_event","pre_buffer_minutes":120}}"#,
        );

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(
            answer["events"][0]["channels"],
            serde_json::json!([{
                "kind": "team",
                "team": "DET",
                "managed_channel_ref": player_ref("target", "Main TV", "DetroitLions.nfl")
            }])
        );
    }

    #[test]
    fn an_ended_channel_is_not_referenced() {
        let mut deleted = stored_channel("matchday-event-401547417", PLAYER_EVENT);
        deleted.delete_at_unix = Some(NOW - 1);
        let mut ended = stored_channel("matchday-event-401547417-input", PLAYER_EVENT);
        ended.delete_at_unix = None;
        ended.end_at_unix = Some(NOW - 1);
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW - 7200)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        player_plan("target", "Main TV", vec![deleted, ended]);
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["events"][0]["channels"], serde_json::json!([]));
    }

    #[test]
    fn live_only_keeps_the_event_in_progress_with_its_period_and_clock() {
        let mut live = player_event("live-1", NOW - 600);
        live.status =
            Status { state: StatusState::Live, detail: None, period: Some(2), clock: Some("03:12".to_string()) };
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[live, player_event("pre-1", NOW + 7200)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29","live_only":true}"#);
        assert_eq!(answer["events"].as_array().map(Vec::len), Some(1));
        assert_eq!(answer["events"][0]["id"], "live-1");
        assert_eq!(answer["events"][0]["status"], "live");
        assert_eq!(answer["events"][0]["period"], 2);
        assert_eq!(answer["events"][0]["clock"], "03:12");

        let both = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(both["events"].as_array().map(Vec::len), Some(2), "without the flag both are listed");
    }

    #[test]
    fn the_league_filter_narrows_the_answer_and_the_default_reads_the_team_leagues_too() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        let mut nba_event = player_event("nba-1", NOW + 600);
        nba_event.league = "nba".to_string();
        nba_event.sport = "basketball".to_string();
        let mut lakers = team("1", "Los Angeles Lakers");
        lakers.league = "nba".to_string();
        cache::store_teams("nba", &[lakers], cache::TTL_TEAM_INFO_SECS).expect("the team list is cached");
        cache::store_team_schedule("nba", "1", &[nba_event], cache::TTL_SCHEDULE_SECS).expect("the schedule is cached");
        let settings = configured(r#"{"leagues":["nfl"],"teams":[{"league":"nba","team":"1"}]}"#);

        let all = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        let ids: Vec<&str> =
            all["events"].as_array().expect("events").iter().filter_map(|event| event["id"].as_str()).collect();
        assert_eq!(ids, [PLAYER_EVENT, "nba-1"], "the league of the configured team is read too");

        let narrowed = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29","league":"NBA"}"#);
        assert_eq!(narrowed["events"].as_array().map(Vec::len), Some(1));
        assert_eq!(narrowed["events"][0]["id"], "nba-1");

        let refused: GetPlayerEvents = serde_json::from_str(r#"{"league":"no pe"}"#).expect("the request is json");
        assert_eq!(
            get_player_events(&settings, &refused).expect_err("a league code with a space is refused"),
            "`no pe` is not a league code"
        );
    }

    /// 2026-11-29T00:00:00Z, 01:00 in Berlin and 19:00 on the 28th in US Eastern.
    const BERLIN_MIDNIGHT: i64 = 1_795_910_400;

    fn nba_game(id: &str, start_unix: i64, state: StatusState) -> Event {
        let mut game = event(id, start_unix, "nba");
        game.sport = "basketball".to_string();
        game.status.state = state;
        game
    }

    fn event_ids(answer: &serde_json::Value) -> Vec<&str> {
        answer["events"].as_array().expect("events").iter().filter_map(|event| event["id"].as_str()).collect()
    }

    #[test]
    fn a_us_game_after_the_local_midnight_is_found_in_the_neighbouring_bucket() {
        mock::reset();
        mock::set_now(BERLIN_MIDNIGHT + 1800);
        // ESPN files the game under the 28th (US Eastern); Berlin sees it on the 29th.
        cache::store("nba", 20261128, &[nba_game("live-1", BERLIN_MIDNIGHT, StatusState::Live)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        // Starts 2026-12-01 01:00 in Berlin, filed under the 30th: outside 29th..=30th.
        cache::store(
            "nba",
            20261130,
            &[nba_game("later-1", BERLIN_MIDNIGHT + 2 * 86_400, StatusState::Scheduled)],
            cache::TTL_TODAY_SECS,
        )
        .expect("the day is cached");
        let settings = configured(r#"{"leagues":["nba"],"timezone":"Europe/Berlin"}"#);

        let answer = player_query(&settings, "{}");
        assert_eq!(answer["from"], "2026-11-29");
        assert_eq!(answer["to"], "2026-11-30");
        assert_eq!(event_ids(&answer), ["live-1"]);

        let live = player_query(&settings, r#"{"live_only":true}"#);
        assert_eq!(event_ids(&live), ["live-1"]);
    }

    #[test]
    fn a_team_only_league_is_answered_from_the_cached_team_schedule() {
        mock::reset();
        mock::set_now(NOW);
        let mut lakers = team("13", "Los Angeles Lakers");
        lakers.league = "nba".to_string();
        cache::store_teams("nba", &[lakers], cache::TTL_TEAM_INFO_SECS).expect("the team list is cached");
        let inside = nba_game("nba-in", NOW + 3600, StatusState::Scheduled);
        let outside = nba_game("nba-out", NOW + 10 * 86_400, StatusState::Scheduled);
        cache::store_team_schedule("nba", "13", &[inside, outside], cache::TTL_SCHEDULE_SECS)
            .expect("the schedule is cached");
        let settings = configured(r#"{"leagues":["nfl"],"teams":[{"league":"nba","team":"13"}]}"#);

        assert_eq!(event_ids(&player_query(&settings, "{}")), ["nba-in"]);
        assert_eq!(event_ids(&player_query(&settings, r#"{"league":"nba"}"#)), ["nba-in"]);
        assert!(event_ids(&player_query(&settings, r#"{"league":"nfl"}"#)).is_empty());
    }

    #[test]
    fn an_event_without_competitor_ids_keeps_both_sides() {
        let mut fight = event("fight-1", NOW, "ufc");
        fight.home = Team { name: "Mario Bautista".to_string(), ..Team::default() };
        fight.away = Team { name: "Vinicius Oliveira".to_string(), ..Team::default() };
        let view = serde_json::to_value(PlayerEventView::of(&fight, None)).expect("the view is json");
        assert_eq!(view["home"]["name"], "Mario Bautista");
        assert_eq!(view["away"]["name"], "Vinicius Oliveira");

        let mut race = event("race-1", NOW, "f1");
        race.home = Team { id: "event_9".to_string(), name: "Grand Prix".to_string(), ..Team::default() };
        race.away = race.home.clone();
        let view = serde_json::to_value(PlayerEventView::of(&race, None)).expect("the view is json");
        assert!(view.get("home").is_none() && view.get("away").is_none(), "a single entry has no sides");
    }

    #[test]
    fn the_defaults_are_today_and_tomorrow() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event("today-1", NOW + 3600)], cache::TTL_SCHEDULE_SECS)
            .expect("the day is cached");
        cache::store("nfl", 20261130, &[player_event("tomorrow-1", NOW + 86_400)], cache::TTL_SCHEDULE_SECS)
            .expect("the day is cached");
        cache::store("nfl", 20261201, &[player_event("later-1", NOW + 2 * 86_400)], cache::TTL_SCHEDULE_SECS)
            .expect("the day is cached");
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, "{}");
        assert_eq!(answer["from"], "2026-11-29");
        assert_eq!(answer["to"], "2026-11-30");
        let ids: Vec<&str> =
            answer["events"].as_array().expect("events").iter().filter_map(|event| event["id"].as_str()).collect();
        assert_eq!(ids, ["today-1", "tomorrow-1"]);
    }

    #[test]
    fn the_range_is_at_most_seven_days_and_must_not_run_backwards() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(r#"{"leagues":["nfl"]}"#);
        let call = |json: &str| {
            let request: GetPlayerEvents = serde_json::from_str(json).expect("the request is json");
            get_player_events(&settings, &request)
        };
        assert!(call(r#"{"from":"2026-11-23","to":"2026-11-29"}"#).is_ok(), "seven days with both ends fit");
        assert_eq!(
            call(r#"{"from":"2026-11-22","to":"2026-11-29"}"#).expect_err("eight days are too many"),
            "the range is longer than 7 days"
        );
        assert_eq!(
            call(r#"{"from":"2026-11-29","to":"2026-11-28"}"#).expect_err("a backwards range is a mistake"),
            "`to` 2026-11-28 is before `from` 2026-11-29"
        );
        assert_eq!(
            call(r#"{"from":"29.11.2026"}"#).expect_err("a day in another format is a mistake"),
            "`29.11.2026` is not a date (YYYY-MM-DD)"
        );
    }

    #[test]
    fn an_event_with_more_channels_than_the_budget_ships_without_them() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        let padding = "x".repeat(180);
        let channels: Vec<plans::StoredChannel> = (0..800)
            .map(|index| stored_channel(&format!("matchday-event-401547417-{index:04}{padding}"), PLAYER_EVENT))
            .collect();
        player_plan("target", "Main TV", channels);
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["events"][0]["id"], PLAYER_EVENT);
        assert_eq!(answer["events"][0]["channels"], serde_json::json!([]), "the channel list is the part cut");
        assert_eq!(answer["events"][0]["channels_truncated"], true);
        assert_eq!(answer["truncated"], true, "the cut is reported to the client");
        let size = serde_json::to_string(&answer).expect("the answer serializes").len();
        assert!(size <= MAX_RESULT_BYTES, "the answer stays inside the rpc budget, {size} bytes");
    }

    #[test]
    fn the_failover_mode_references_the_first_member_of_the_group() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        player_plan("target", "Main TV", vec![stored_channel("matchday-event-401547417", PLAYER_EVENT)]);
        let settings = configured(r#"{"leagues":["nfl"],"fallback_streams":"failover"}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(
            answer["events"][0]["channels"],
            serde_json::json!([{
                "kind": "event",
                "managed_channel_ref": player_ref("target", "Main TV", "matchday-event-401547417#0")
            }])
        );
    }

    #[test]
    fn a_large_player_answer_stops_at_the_size_budget() {
        mock::reset();
        mock::set_now(NOW);
        let padding = "x".repeat(600);
        let many: Vec<Event> = (0..400)
            .map(|index| Event { name: padding.clone(), ..player_event(&format!("e{index}"), NOW + index) })
            .collect();
        cache::store("nfl", 20261129, &many, cache::TTL_SCHEDULE_SECS).expect("the day is cached");
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29","limit":500}"#);
        assert_eq!(answer["truncated"], true);
        let listed = answer["events"].as_array().map(Vec::len).unwrap_or_default();
        assert!(listed > 0 && listed < 400, "the budget cut the list, listed {listed}");
        let size = serde_json::to_string(&answer).expect("the answer serializes").len();
        assert!(size <= MAX_RESULT_BYTES, "the answer stays inside the rpc budget, {size} bytes");
    }

    #[test]
    fn the_limit_cuts_the_player_list_and_says_so() {
        mock::reset();
        mock::set_now(NOW);
        let day: Vec<Event> = (0..3).map(|index| player_event(&format!("e{index}"), NOW + index)).collect();
        cache::store("nfl", 20261129, &day, cache::TTL_TODAY_SECS).expect("the day is cached");
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let cut = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29","limit":2}"#);
        assert_eq!(cut["events"].as_array().map(Vec::len), Some(2));
        assert_eq!(cut["truncated"], true);
        let wide = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29","limit":9000}"#);
        assert_eq!(wide["events"].as_array().map(Vec::len), Some(3), "the limit clamps to 500, above the list");
        assert_eq!(wide["truncated"], false);
    }

    #[test]
    fn the_player_team_key_names_the_sport_and_ignores_the_league() {
        // The test `team` helper keys as espn with sport football in league nfl.
        let mut in_league = team("12", "Example FC");
        in_league.sport = "soccer".to_string();
        in_league.league = "eng.1".to_string();
        let mut in_cup = in_league.clone();
        in_cup.league = "fa-cup".to_string();
        assert_eq!(player_team_key(&in_league, "soccer"), Some("espn:soccer:12".to_string()));
        assert_eq!(player_team_key(&in_cup, "soccer"), Some("espn:soccer:12".to_string()));

        let mut football = team("12", "Example FC");
        football.league = "nfl".to_string();
        let mut basketball = football.clone();
        basketball.sport = "basketball".to_string();
        basketball.league = "nba".to_string();
        assert_eq!(player_team_key(&football, "football"), Some("espn:football:12".to_string()));
        assert_eq!(player_team_key(&basketball, "basketball"), Some("espn:basketball:12".to_string()));
        assert_ne!(player_team_key(&football, "football"), player_team_key(&basketball, "basketball"));

        // The team's sport wins; the event's sport only fills an empty one.
        let mut no_sport = team("12", "Example FC");
        no_sport.sport = String::new();
        assert_eq!(player_team_key(&no_sport, "hockey"), Some("espn:hockey:12".to_string()));
        assert_eq!(player_team_key(&in_league, "hockey"), Some("espn:soccer:12".to_string()));

        let mut missing_id = team("12", "Example FC");
        missing_id.id = String::new();
        assert_eq!(player_team_key(&missing_id, "football"), None);
        let mut missing_provider = team("12", "Example FC");
        missing_provider.provider = String::new();
        assert_eq!(player_team_key(&missing_provider, "football"), None);
        let mut spaced_id = team("12", "Example FC");
        spaced_id.id = "bad id".to_string();
        assert_eq!(player_team_key(&spaced_id, "football"), None);
        let mut long_id = team("12", "Example FC");
        long_id.id = "x".repeat(130);
        assert_eq!(player_team_key(&long_id, "football"), None);

        // A team without a key carries no id in the answer.
        let view = serde_json::to_value(PlayerTeamView::of(&missing_id, None, "football")).expect("the view is json");
        assert!(view.get("id").is_none(), "a missing team id is omitted: {view}");
    }

    #[test]
    fn the_player_logos_stay_absolute_with_cached_logos() {
        mock::reset();
        mock::set_now(NOW);
        let league_logo = "https://a.espncdn.com/i/teamlogos/leagues/500/nfl.png";
        let cached = |url: &str| (url.to_string(), format!("/resource/{url}"));
        crate::logos::LogoMap::from_pairs([cached(league_logo), cached("https://logo.example/kc.png")])
            .store()
            .expect("the map is stored");
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");

        let settings = configured(r#"{"leagues":["nfl"],"cache_logos":true}"#);
        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(answer["leagues"][0]["logo"], league_logo);
        assert_eq!(answer["events"][0]["home"]["logo"], "https://logo.example/kc.png");
    }

    #[test]
    fn the_player_answer_lists_every_read_league_also_without_events() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261129, &[player_event(PLAYER_EVENT, NOW)], cache::TTL_TODAY_SECS)
            .expect("the day is cached");
        let settings = configured(r#"{"leagues":["nfl","nba"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29"}"#);
        assert_eq!(
            answer["leagues"],
            serde_json::json!([
                {
                    "code": "nfl",
                    "name": "National Football League",
                    "short_name": "NFL",
                    "logo": "https://a.espncdn.com/i/teamlogos/leagues/500/nfl.png",
                    "team_data": true
                },
                {
                    "code": "nba",
                    "name": "National Basketball Association",
                    "short_name": "NBA",
                    "logo": "https://a.espncdn.com/i/teamlogos/leagues/500/nba.png",
                    "team_data": true
                }
            ])
        );
        assert_eq!(answer["events"].as_array().map(Vec::len), Some(1), "only nfl has an event in the range");
    }

    #[test]
    fn an_unknown_dotted_league_code_names_itself_in_the_league_list() {
        mock::reset();
        mock::set_now(NOW);
        let settings = configured(r#"{"leagues":["nfl"]}"#);

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29","league":"xyz.9"}"#);
        assert_eq!(
            answer["leagues"],
            serde_json::json!([{"code": "xyz.9", "name": "xyz.9", "team_data": true}]),
            "a dotted slug routes to ESPN soccer and carries team endpoints"
        );
        assert_eq!(answer["events"], serde_json::json!([]));
        assert_eq!(answer["truncated"], false);
    }

    #[test]
    fn forty_leagues_plus_a_team_league_stay_inside_the_host_cap() {
        mock::reset();
        mock::set_now(NOW);
        let padding = "x".repeat(600);
        let many: Vec<Event> = (0..400)
            .map(|index| Event { name: padding.clone(), ..player_event(&format!("e{index}"), NOW + index) })
            .collect();
        cache::store("lg.1", 20261129, &many, cache::TTL_SCHEDULE_SECS).expect("the day is cached");
        let leagues: Vec<String> = (1..=40).map(|index| format!("lg.{index}")).collect();
        let settings = Settings::parse(&format!(
            r#"{{"leagues":{},"teams":[{{"league":"nba","team":"1"}}]}}"#,
            serde_json::to_string(&leagues).expect("the league list is json")
        ))
        .expect("the test settings parse");

        let answer = player_query(&settings, r#"{"from":"2026-11-29","to":"2026-11-29","limit":500}"#);
        assert_eq!(answer["leagues"].as_array().map(Vec::len), Some(41), "40 configured plus the team league");
        assert_eq!(answer["leagues"][0], serde_json::json!({"code": "lg.1", "name": "lg.1", "team_data": true}));
        assert_eq!(answer["leagues"][40]["code"], "nba");
        assert_eq!(answer["truncated"], true);
        let size = serde_json::to_string(&answer).expect("the answer serializes").len();
        assert!(size <= MAX_RESULT_BYTES, "the answer stays inside the rpc budget, {size} bytes");
    }

    #[test]
    fn the_manifest_exports_the_player_method_for_the_player_audience() {
        const MANIFEST: &str = include_str!("../manifest.yml");
        let block: Vec<&str> = MANIFEST
            .lines()
            .skip_while(|line| !line.contains("- name: get-player-events"))
            .take(6)
            .map(str::trim)
            .collect();
        assert_eq!(
            block,
            [
                "- name: get-player-events",
                "kind: read",
                "audience: player",
                "mcp: false",
                "description: Sports events with the channels of the caller's playlist that show them.",
                "input_schema: rpc/get-player-events.schema.json",
            ]
        );
        assert_eq!(MANIFEST.matches("- name: get-player-events").count(), 1, "one export, not a duplicate");
    }

    #[test]
    fn the_player_schema_is_a_closed_object_of_the_documented_fields() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../rpc/get-player-events.schema.json")).expect("the schema is json");
        assert_eq!(schema["title"], "get-player-events");
        assert_eq!(schema["additionalProperties"], false);
        let mut fields: Vec<&str> = schema["properties"]
            .as_object()
            .expect("the properties are an object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(fields, ["from", "league", "limit", "live_only", "to"]);
        assert_eq!(schema["properties"]["limit"]["minimum"], 1);
        assert_eq!(schema["properties"]["limit"]["maximum"], 500);
        assert_eq!(schema["properties"]["from"]["pattern"], "^[0-9]{4}-[0-9]{2}-[0-9]{2}$");
        assert_eq!(schema["properties"]["to"]["pattern"], "^[0-9]{4}-[0-9]{2}-[0-9]{2}$");
        assert_eq!(schema["properties"]["live_only"]["type"], serde_json::json!(["boolean", "null"]));
    }

    // --- get-player-standings -------------------------------------------------

    const STANDINGS_BASE: &str = "http://127.0.0.1:18980";

    fn standings_settings() -> Settings {
        configured(&format!(r#"{{"leagues":["nfl","ger.1"],"espn_base_url":"{STANDINGS_BASE}"}}"#))
    }

    fn store_nfl_table() {
        let payload: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/espn_standings_nfl.json"))
                .expect("the fixture is json");
        let table = crate::providers::espn::standings::parse(&payload, "football");
        cache::store_standings("nfl", &table, cache::TTL_STANDINGS_SECS).expect("the table stores");
    }

    #[test]
    fn the_player_standings_answer_reads_the_cache_and_makes_no_request() {
        mock::reset();
        mock::set_now(NOW);
        store_nfl_table();
        let settings = standings_settings();

        let answer = get_player_standings(&settings, &GetPlayerStandings { league: Some("NFL".to_string()) })
            .expect("the call succeeds");
        assert!(mock::http_requests().is_empty(), "a player call never fetches");
        assert_eq!(answer.league, "nfl");
        assert_eq!(answer.name, "National Football League");
        assert_eq!(answer.season.as_deref(), Some("2026"));
        assert_eq!(answer.updated, Some(NOW));
        assert!(answer.available);
        assert!(!answer.truncated);
        assert_eq!(answer.groups.len(), 2);
        let row = &answer.groups[0].rows[0];
        assert_eq!(row.team.id.as_deref(), Some("espn:football:2"), "the favourite team key form");
        assert_eq!(row.team.name, "Buffalo Bills");
        assert_eq!(row.team.abbreviation.as_deref(), Some("BUF"));
        assert_eq!(
            row.stats.iter().map(|stat| (stat.key.as_str(), stat.value.as_str())).collect::<Vec<_>>(),
            [("wins", "13"), ("losses", "2"), ("pct", ".867"), ("gb", "-"), ("diff", "+119"), ("streak", "W3")]
        );
    }

    #[test]
    fn a_stale_standings_table_is_served_and_a_missing_one_is_unavailable() {
        mock::reset();
        mock::set_now(NOW);
        let settings = standings_settings();

        let answer = get_player_standings(&settings, &GetPlayerStandings { league: Some("ger.1".to_string()) })
            .expect("a known league without a table is no error");
        assert!(!answer.available);
        assert!(answer.groups.is_empty());
        assert_eq!(answer.updated, None);

        store_nfl_table();
        mock::advance(2 * i64::from(cache::TTL_STANDINGS_SECS));
        let stale = get_player_standings(&settings, &GetPlayerStandings { league: Some("nfl".to_string()) })
            .expect("the call succeeds");
        assert!(stale.available, "a stale table is served");
        assert_eq!(stale.updated, Some(NOW));
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn the_player_standings_refuses_an_unconfigured_or_malformed_league() {
        mock::reset();
        mock::set_now(NOW);
        let settings = standings_settings();
        assert_eq!(
            get_player_standings(&settings, &GetPlayerStandings { league: Some("nba".to_string()) })
                .expect_err("an unconfigured league is an error"),
            "`nba` is not a configured league"
        );
        assert_eq!(
            get_player_standings(&settings, &GetPlayerStandings { league: Some("n fl".to_string()) })
                .expect_err("a malformed code is an error"),
            "`n fl` is not a league code"
        );
        assert_eq!(
            get_player_standings(&settings, &GetPlayerStandings::default()).expect_err("the league is required"),
            "`league` is required"
        );
    }

    // --- get-player-team-season -----------------------------------------------

    fn season_request(team: &str, league: &str) -> GetPlayerTeamSeason {
        GetPlayerTeamSeason { team: Some(team.to_string()), league: Some(league.to_string()) }
    }

    fn season_json(answer: &PlayerTeamSeasonView) -> serde_json::Value {
        serde_json::to_value(answer).expect("the answer is json")
    }

    #[test]
    fn the_player_team_season_fetches_once_and_then_reads_the_cache() {
        mock::reset();
        mock::set_now(NOW);
        mock::http_respond(
            http::Method::Get,
            &format!("{STANDINGS_BASE}/football/nfl/teams/8/schedule"),
            200,
            include_str!("../tests/fixtures/espn_team_season_nfl.json"),
        );
        let settings = standings_settings();

        let answer =
            get_player_team_season(&settings, &season_request("espn:football:8", "nfl")).expect("the call succeeds");
        let json = season_json(&answer);
        assert_eq!(answer.team, "espn:football:8");
        assert_eq!(answer.league, "nfl");
        assert_eq!(answer.now, NOW);
        assert!(answer.available);
        assert_eq!(answer.reason, None);
        assert_eq!(answer.bye_week, Some(6));
        assert_eq!(answer.updated, Some(NOW));
        assert!(!answer.truncated);
        let ids: Vec<&str> = answer.games.iter().map(|game| game.id.as_str()).collect();
        assert_eq!(ids, ["401872923", "401873020", "401873155"]);
        assert_eq!(json["games"][0]["home"]["id"], "espn:football:8");
        assert_eq!(json["games"][0]["channels"], serde_json::json!([]), "a season carries no channels");
        assert_eq!(mock::http_requests().len(), 1);
        assert_eq!(mock::http_requests()[0].timeout_value(), Some(std::time::Duration::from_secs(2)));

        let again =
            get_player_team_season(&settings, &season_request("espn:football:8", "nfl")).expect("the call succeeds");
        assert!(again.available);
        assert_eq!(mock::http_requests().len(), 1, "the fresh cache answers without a request");
    }

    #[test]
    fn the_player_team_season_serves_the_stale_season_when_the_fetch_fails() {
        mock::reset();
        mock::set_now(NOW);
        let entry = cache::SeasonEntry {
            league: "nfl".to_string(),
            team: "8".to_string(),
            bye_week: Some(3),
            games: vec![player_event("old-1", NOW)],
        };
        cache::store_season("nfl", "8", &entry, cache::TTL_SEASON_SECS).expect("the season stores");
        mock::advance(i64::from(cache::TTL_SEASON_SECS) + 1);
        mock::http_respond(http::Method::Get, &format!("{STANDINGS_BASE}/football/nfl/teams/8/schedule"), 503, "");
        let settings = standings_settings();

        let answer =
            get_player_team_season(&settings, &season_request("espn:football:8", "nfl")).expect("the call succeeds");
        assert!(answer.available, "the stale season is served");
        assert_eq!(answer.bye_week, Some(3));
        assert_eq!(answer.updated, Some(NOW));
        assert_eq!(answer.games.iter().map(|game| game.id.as_str()).collect::<Vec<_>>(), ["old-1"]);
        assert_eq!(mock::http_requests().len(), 1, "one attempt was made");
    }

    #[test]
    fn the_player_team_season_is_busy_at_the_fetch_limit_and_asks_after_the_window() {
        mock::reset();
        mock::set_now(NOW);
        for _ in 0..cache::SEASON_FETCH_LIMIT {
            assert!(cache::try_consume_season_fetch(NOW));
        }
        let settings = standings_settings();

        let busy =
            get_player_team_season(&settings, &season_request("espn:football:8", "nfl")).expect("the call succeeds");
        assert!(!busy.available);
        assert_eq!(busy.reason.as_deref(), Some("busy"));
        assert!(mock::http_requests().is_empty(), "over the limit nothing is asked");

        mock::advance(cache::SEASON_FETCH_WINDOW_SECS);
        mock::http_respond(
            http::Method::Get,
            &format!("{STANDINGS_BASE}/football/nfl/teams/8/schedule"),
            200,
            include_str!("../tests/fixtures/espn_team_season_nfl.json"),
        );
        let after =
            get_player_team_season(&settings, &season_request("espn:football:8", "nfl")).expect("the call succeeds");
        assert!(after.available, "the window ended, so the fetch goes through");
        assert_eq!(mock::http_requests().len(), 1);
    }

    #[test]
    fn a_failed_season_fetch_is_not_asked_again_for_five_minutes() {
        mock::reset();
        mock::set_now(NOW);
        let url = format!("{STANDINGS_BASE}/football/nfl/teams/8/schedule");
        mock::http_respond(http::Method::Get, &url, 503, "");
        let settings = standings_settings();

        let first =
            get_player_team_season(&settings, &season_request("espn:football:8", "nfl")).expect("the call succeeds");
        assert!(!first.available);
        assert_eq!(first.reason.as_deref(), Some("failed"));
        assert_eq!(mock::http_requests().len(), 1);

        let again =
            get_player_team_season(&settings, &season_request("espn:football:8", "nfl")).expect("the call succeeds");
        assert_eq!(again.reason.as_deref(), Some("failed"));
        assert_eq!(mock::http_requests().len(), 1, "the failure is remembered");

        mock::advance(cache::SEASON_FAIL_SECS + 1);
        mock::http_respond(http::Method::Get, &url, 503, "");
        let later =
            get_player_team_season(&settings, &season_request("espn:football:8", "nfl")).expect("the call succeeds");
        assert_eq!(later.reason.as_deref(), Some("failed"));
        assert_eq!(mock::http_requests().len(), 2, "after the memory the team is asked again");
    }

    #[test]
    fn a_soccer_season_through_the_player_call_joins_both_answers() {
        mock::reset();
        mock::set_now(NOW);
        mock::http_respond(
            http::Method::Get,
            &format!("{STANDINGS_BASE}/soccer/ger.1/teams/132/schedule"),
            200,
            include_str!("../tests/fixtures/espn_team_season_soccer.json"),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{STANDINGS_BASE}/soccer/ger.1/teams/132/schedule?fixture=true"),
            200,
            include_str!("../tests/fixtures/espn_team_season_soccer_fixture.json"),
        );
        let settings = standings_settings();

        let answer =
            get_player_team_season(&settings, &season_request("espn:soccer:132", "ger.1")).expect("the call succeeds");
        assert!(answer.available);
        assert_eq!(answer.bye_week, None);
        let ids: Vec<&str> = answer.games.iter().map(|game| game.id.as_str()).collect();
        assert_eq!(ids, ["401934397", "401884687", "401884682"]);
        assert_eq!(mock::http_requests().len(), 2);
        assert!(mock::http_requests()[1].url().contains("fixture=true"));
    }

    #[test]
    fn a_team_key_of_another_provider_or_sport_is_unsupported() {
        mock::reset();
        mock::set_now(NOW);
        let settings = standings_settings();
        for (team, league) in [
            ("other:football:8", "nfl"),
            ("espn:basketball:8", "nfl"),
            ("espn:football:8", "ger.1"),
            ("espn:basketball:8", "nba"),
        ] {
            let answer = get_player_team_season(&settings, &season_request(team, league)).expect("the call succeeds");
            assert!(!answer.available, "{team} in {league}");
            assert_eq!(answer.reason.as_deref(), Some("unsupported"), "{team} in {league}");
        }
        let ufc = configured(&format!(r#"{{"leagues":["ufc"],"espn_base_url":"{STANDINGS_BASE}"}}"#));
        let card = get_player_team_season(&ufc, &season_request("espn:mma:1", "ufc")).expect("the call succeeds");
        assert_eq!(card.reason.as_deref(), Some("unsupported"), "a card league has no team season");
        assert!(mock::http_requests().is_empty(), "an unsupported key costs no request");
    }

    #[test]
    fn a_malformed_team_key_or_league_is_an_error() {
        mock::reset();
        mock::set_now(NOW);
        let settings = standings_settings();
        for team in ["espn:football", "espn:football:8:9", "espn:football:8/9", "espn:football:8 9", ":football:8"] {
            assert_eq!(
                get_player_team_season(&settings, &season_request(team, "nfl"))
                    .expect_err("a malformed key is an error"),
                format!("`{team}` is not a team key"),
                "{team}"
            );
        }
        assert_eq!(
            get_player_team_season(&settings, &GetPlayerTeamSeason { team: None, league: Some("nfl".to_string()) })
                .expect_err("the team is required"),
            "`team` is required"
        );
        assert_eq!(
            get_player_team_season(&settings, &season_request("espn:football:8", "n fl"))
                .expect_err("a malformed league"),
            "`n fl` is not a league code"
        );
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn the_manifest_exports_the_standings_and_season_methods_for_the_player_audience() {
        const MANIFEST: &str = include_str!("../manifest.yml");
        for (name, schema) in [
            ("get-player-standings", "rpc/get-player-standings.schema.json"),
            ("get-player-team-season", "rpc/get-player-team-season.schema.json"),
        ] {
            let block: Vec<&str> = MANIFEST
                .lines()
                .skip_while(|line| !line.contains(&format!("- name: {name}")))
                .take(6)
                .map(str::trim)
                .collect();
            assert_eq!(block[0], format!("- name: {name}"));
            assert_eq!(block[1], "kind: read");
            assert_eq!(block[2], "audience: player");
            assert_eq!(block[3], "mcp: false");
            assert_eq!(block[5], format!("input_schema: {schema}"));
            assert_eq!(MANIFEST.matches(&format!("- name: {name}")).count(), 1, "one export of {name}");
        }
        let standings: serde_json::Value =
            serde_json::from_str(include_str!("../rpc/get-player-standings.schema.json")).expect("the schema is json");
        assert_eq!(standings["title"], "get-player-standings");
        assert_eq!(standings["additionalProperties"], false);
        assert_eq!(standings["required"], serde_json::json!(["league"]));
        let season: serde_json::Value = serde_json::from_str(include_str!("../rpc/get-player-team-season.schema.json"))
            .expect("the schema is json");
        assert_eq!(season["title"], "get-player-team-season");
        assert_eq!(season["additionalProperties"], false);
        assert_eq!(season["required"], serde_json::json!(["team", "league"]));
    }
}
