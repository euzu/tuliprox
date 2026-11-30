//! The rpc exports: cached events, the match report, the planned channels, the
//! configured team channels, the aliases and the stream corrections.
//!
//! Every read call answers from the KV store and never fetches: a UI or an MCP
//! tool must not turn into a provider call. The write calls only touch the
//! plugin's own user data.

use crate::{
    cache, leagues,
    lifecycle::identity::FeedSide,
    model::Event,
    pipeline,
    state::{
        match_cache,
        matches::{self, MatchCounts},
        plans, user,
    },
    team::TeamCatalog,
    time, Settings,
};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc};
use tuliprox_plugin_sdk::prelude::*;

/// The rpc methods of `manifest.yml`.
pub const GET_EVENTS: &str = "get-events";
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
/// The lookback default: yesterday is still in a guide, whatever the hour.
const DEFAULT_LOOKBACK_DAYS: i64 = 1;
/// How many uncached days the answer names.
const MISSING_LISTED: usize = 64;
/// The host refuses an rpc result above 256 KiB; the answers stop here, well
/// short of it, so the JSON wrapper and the lists fit too.
const MAX_RESULT_BYTES: usize = 200 * 1024;
/// Room left beside the items for the answer's own fields and the JSON wrapper.
const ENVELOPE_RESERVE_BYTES: usize = 8 * 1024;
/// Per-method payload budgets, each below the host cap.
const EVENTS_BUDGET_BYTES: usize = MAX_RESULT_BYTES - ENVELOPE_RESERVE_BYTES;
const REPORT_BUDGET_BYTES: usize = 96 * 1024;
const CHANNELS_BUDGET_BYTES: usize = 96 * 1024;
const TEAMS_BUDGET_BYTES: usize = 64 * 1024;
const ALIASES_BUDGET_BYTES: usize = 64 * 1024;
/// The match report lists at most this many streams.
const MAX_REPORT_STREAMS: usize = 2_000;

/// Whether one more entry fits the budget; the running size is updated when it
/// does.
fn fits(used: &mut usize, size: usize, budget: usize) -> bool {
    if used.saturating_add(size) > budget {
        return false;
    }
    *used = used.saturating_add(size);
    true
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
    let report_settings = Arc::clone(&settings);
    let channels_settings = Arc::clone(&settings);
    let teams_settings = Arc::clone(&settings);
    rpc::Router::new()
        .route(GET_EVENTS, move |request: Option<GetEvents>| get_events(&events_settings, &request.unwrap_or_default()))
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

    let configured = settings.league_codes();
    let codes = match request.league.as_deref().map(str::trim).filter(|league| !league.is_empty()) {
        Some(league) => vec![league_code(league)?],
        None => configured.clone(),
    };

    let mut found: Vec<Event> = Vec::new();
    let mut missing_days: Vec<String> = Vec::new();
    for code in &codes {
        let mut day = from;
        loop {
            match cache::load(code, time::key_of(day)) {
                Some(mut events) => found.append(&mut events),
                None => {
                    if missing_days.len() < MISSING_LISTED {
                        missing_days.push(format!("{code}:{}", time::key_of(day)));
                    }
                }
            }
            match time::shift(day, 1) {
                Some(next) if next <= to => day = next,
                _ => break,
            }
        }
    }

    found.sort_by(|left, right| (left.start_unix, &left.id).cmp(&(right.start_unix, &right.id)));
    let mut seen = HashSet::new();
    found.retain(|event| seen.insert(event.id.clone()));
    let offset = request.offset.unwrap_or(0);
    let total = found.len();
    let mut views: Vec<EventView> = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    for event in found.into_iter().skip(offset) {
        let view = EventView {
            league_name: leagues::get(&event.league)
                .map_or_else(|| event.league.clone(), |league| league.display().to_string()),
            stop_unix: event.end_unix(),
            event,
        };
        // The comma between two entries and the answer's own fields are covered by
        // the slack between this budget and the host's limit.
        let size = serde_json::to_string(&view).map_or(EVENTS_BUDGET_BYTES, |json| json.len() + 1);
        if views.len() >= limit || !fits(&mut bytes, size, EVENTS_BUDGET_BYTES) {
            truncated = true;
            break;
        }
        views.push(view);
    }
    if offset >= total && offset > 0 {
        truncated = false;
    }

    Ok(EventsView {
        now,
        timezone: tz.name().to_string(),
        from: from.to_string(),
        to: to.to_string(),
        leagues: codes,
        next_offset: truncated.then_some(offset.saturating_add(views.len())),
        events: views,
        truncated,
        missing_days,
    })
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
    let mut bytes = 0usize;
    let mut truncated = false;
    let mut listed = 0usize;
    let mut teams = Vec::new();
    for entry in entries {
        if league.is_some_and(|wanted| !wanted.eq_ignore_ascii_case(&entry.config.league)) {
            continue;
        }
        if skip > 0 {
            skip -= 1;
            continue;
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
                    logo: team.logo_url.clone(),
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
        let size = serde_json::to_string(&view).map_or(TEAMS_BUDGET_BYTES, |json| json.len() + 1);
        if !fits(&mut bytes, size, TEAMS_BUDGET_BYTES) {
            truncated = true;
            break;
        }
        teams.push(view);
        listed += 1;
    }
    omitted.sort();
    Ok(TeamsView {
        now,
        timezone: tz.name().to_string(),
        next_offset: truncated.then_some(offset.saturating_add(listed)),
        teams,
        omitted,
        truncated,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// The last match report, per configured input.
pub fn get_match_report(settings: &Settings, request: &GetMatchReport) -> Result<MatchReportView, String> {
    let now = clock::now_unix();
    let tz = settings.timezone_or_utc();
    let inputs: Vec<String> = match request.input.as_deref().map(str::trim).filter(|input| !input.is_empty()) {
        Some(input) => vec![input.to_string()],
        None => settings.sources().into_iter().map(|source| source.input).collect(),
    };
    let events = pipeline::cached_events(settings, &settings.all_league_codes(), &tz, now);
    let offset = request.offset.unwrap_or(0);
    let mut skip = offset;
    let mut bytes = 0usize;
    let mut listed = 0usize;
    let mut truncated = false;
    let mut views = Vec::new();
    'inputs: for input in inputs {
        let report = matches::load(&input)?.unwrap_or_else(|| crate::state::matches::MatchReport {
            input: input.clone(),
            generated_at: 0,
            streams: Vec::new(),
        });
        let counts = report.counts();
        let mut streams = Vec::new();
        for record in report.streams {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if listed >= MAX_REPORT_STREAMS {
                truncated = true;
                break 'inputs;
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
            let size = serde_json::to_string(&view).map_or(REPORT_BUDGET_BYTES, |json| json.len() + 1);
            if !fits(&mut bytes, size, REPORT_BUDGET_BYTES) {
                truncated = true;
                break 'inputs;
            }
            streams.push(view);
            listed += 1;
        }
        views.push(InputReportView { input, generated_at: report.generated_at, counts, streams });
    }
    Ok(MatchReportView {
        now,
        next_offset: truncated.then_some(offset.saturating_add(listed)),
        inputs: views,
        truncated,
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
    /// Skip this many channels of each binding; the next page of a truncated
    /// answer.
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// The stored plan of one or every known destination.
pub fn get_channels(_settings: &Settings, request: &GetChannels) -> Result<ChannelsView, String> {
    let now = clock::now_unix();
    let wanted = match request.binding.as_deref().map(str::trim).filter(|binding| !binding.is_empty()) {
        Some(binding) => select_bindings(binding)?,
        None => plans::bindings()?,
    };
    // One position over every binding, in the stable order of the plan index: a
    // page boundary may fall inside a binding, and the next offset continues
    // where the previous page stopped instead of restarting per binding.
    let offset = request.offset.unwrap_or(0);
    let mut skip = offset;
    let mut bytes = 0usize;
    let mut truncated = false;
    let mut listed = 0usize;
    let mut views = Vec::new();
    for binding in wanted {
        let Some(state) = plans::load(&binding.kind, &binding.name)? else { continue };
        let total = state.channels.len();
        let mut page = Vec::new();
        let mut stop = false;
        let mut skipped_here = 0usize;
        for channel in state.channels {
            if skip > 0 {
                skip -= 1;
                skipped_here += 1;
                continue;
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
            };
            let size = serde_json::to_string(&view).map_or(CHANNELS_BUDGET_BYTES, |json| json.len() + 1);
            if !fits(&mut bytes, size, CHANNELS_BUDGET_BYTES) {
                truncated = true;
                stop = true;
                break;
            }
            page.push(view);
            listed += 1;
        }
        if page.len() < total.saturating_sub(skipped_here) {
            truncated = true;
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
        next_offset: truncated.then_some(offset.saturating_add(listed)),
        bindings: views,
        truncated,
    })
}

fn select_bindings(text: &str) -> Result<Vec<plans::Binding>, String> {
    if let Some((kind, name)) = text.split_once(':') {
        let kind = kind.trim().to_ascii_lowercase();
        let name = name.trim();
        if !matches!(kind.as_str(), "input" | "target") {
            return Err(format!("`{kind}` is not a binding kind (input or target)"));
        }
        if name.is_empty() {
            return Err("the binding has no name".to_string());
        }
        return Ok(vec![plans::Binding { kind, name: name.to_string() }]);
    }
    let name = text.trim();
    let known: Vec<plans::Binding> = plans::bindings()?.into_iter().filter(|binding| binding.name == name).collect();
    if known.is_empty() {
        Ok(vec![plans::Binding { kind: "target".to_string(), name: name.to_string() }])
    } else {
        Ok(known)
    }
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
    pub league: String,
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
    let mut bytes = 0usize;
    let mut truncated = false;
    let mut aliases = Vec::new();
    for view in all.into_iter().skip(offset) {
        let size = serde_json::to_string(&view).map_or(ALIASES_BUDGET_BYTES, |json| json.len() + 1);
        if !fits(&mut bytes, size, ALIASES_BUDGET_BYTES) {
            truncated = true;
            break;
        }
        aliases.push(view);
    }
    Ok(AliasesView {
        count,
        next_offset: truncated.then_some(offset.saturating_add(aliases.len())),
        aliases,
        truncated,
    })
}

/// Adds or replaces one alias.
pub fn set_alias(request: &SetAlias) -> Result<AliasView, String> {
    let entry = user::set_alias(&request.alias, &request.team_name, &request.league)?;
    invalidate_failures();
    Ok(AliasView { alias: entry.alias, team_name: entry.team_name, league: entry.league })
}

/// A changed alias or correction invalidates every remembered failure: those
/// were evaluated with the old data and would otherwise suppress the fix.
fn invalidate_failures() {
    if let Err(err) = match_cache::clear_all_failed() {
        warn!("the cached match failures could not be cleared: {err}");
    }
}

/// Removes one alias.
pub fn delete_alias(request: &AliasRef) -> Result<DeletedView, String> {
    let deleted = user::delete_alias(&request.alias)?;
    if deleted {
        invalidate_failures();
    }
    Ok(DeletedView { deleted })
}

/// Payload of `set-correction`. `event_id` absent, null or `ignore` pins the
/// stream to "ignore".
#[derive(Debug, Default, Deserialize)]
pub struct SetCorrection {
    pub stream_key: String,
    #[serde(default)]
    pub event_id: Option<String>,
}

/// Payload of `delete-correction`.
#[derive(Debug, Default, Deserialize)]
pub struct CorrectionRef {
    pub stream_key: String,
}

/// The answer of `set-correction`.
#[derive(Debug, Serialize)]
pub struct CorrectionView {
    pub stream_key: String,
    pub target: String,
}

/// Pins a stream key to an event id, or to "ignore".
pub fn set_correction(request: &SetCorrection) -> Result<CorrectionView, String> {
    let target = user::set_correction(&request.stream_key, request.event_id.as_deref())?;
    invalidate_failures();
    Ok(CorrectionView { stream_key: request.stream_key.trim().to_string(), target })
}

/// Removes a stream correction.
pub fn delete_correction(request: &CorrectionRef) -> Result<DeletedView, String> {
    let deleted = user::delete_correction(&request.stream_key)?;
    if deleted {
        invalidate_failures();
    }
    Ok(DeletedView { deleted })
}

// =============================================================================
// helpers
// =============================================================================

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
    let code = text.trim().to_ascii_lowercase();
    let valid = !code.is_empty()
        && code.len() <= 41
        && code.chars().all(|character| character.is_ascii_alphanumeric() || character == '.' || character == '-');
    if valid {
        Ok(code)
    } else {
        Err(format!("`{text}` is not a league code"))
    }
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
        for budget in
            [EVENTS_BUDGET_BYTES, REPORT_BUDGET_BYTES, CHANNELS_BUDGET_BYTES, TEAMS_BUDGET_BYTES, ALIASES_BUDGET_BYTES]
        {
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
        // The settings cap the team list at 200 entries, so the nfl list stays
        // under it while the padded channel ids still force several pages.
        let nfl: Vec<Team> = (0..150).map(|index| team(&format!("n{index:03}"), &format!("Alpha {index}"))).collect();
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
            let channel_id = format!("{}{}", entry.id, "x".repeat(200));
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
        call(SET_CORRECTION, r#"{"stream_key":"10","event_id":"evt-1"}"#).expect("the correction is stored");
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
            &call(SET_CORRECTION, r#"{"stream_key":"10","event_id":"evt-1"}"#).expect("the correction is stored"),
        )
        .expect("the answer is json");
        assert_eq!(pinned["target"], "evt-1");
        let ignored: serde_json::Value = serde_json::from_str(
            &call(SET_CORRECTION, r#"{"stream_key":"11","event_id":"ignore"}"#).expect("the correction is stored"),
        )
        .expect("the answer is json");
        assert_eq!(ignored["target"], user::IGNORE);
        let removed: serde_json::Value = serde_json::from_str(
            &call(DELETE_CORRECTION, r#"{"stream_key":"10"}"#).expect("the correction is deleted"),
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
}
