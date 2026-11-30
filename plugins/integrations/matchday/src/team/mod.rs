//! Team channels: one guide channel per configured team, and the managed channels
//! that carry its game streams.
//!
//! A team channel is an EPG-only guide channel with a stable id (`DetroitLions.nfl`
//! by default). Its programmes come from the team's cached schedule: the games
//! rendered through a team template from the team's point of view, and the
//! pregame, postgame, idle and offseason filler around them. A managed team
//! channel additionally reuses the streams the event matcher found for the team's
//! current game, so the guide id and the live channel are one channel.
//!
//! The modules split the work:
//!
//! | Module | Content |
//! | --- | --- |
//! | [`channel_id`] | the channel id formatter behind `channel_id_format` |
//! | [`config`] | the configured entries, their defaults and the team lookup |
//! | [`epg`] | the guide channel's name, logo and programmes |
//! | [`managed`] | the lifecycle verdict and the managed channel |
//!
//! Everything here is pure: the schedules and the matched streams arrive as
//! parameters, and the run's `now` is passed in.

pub mod channel_id;
pub mod config;
pub mod epg;
pub mod managed;

use crate::{
    cache,
    lifecycle::groups::GroupContext,
    model::{Event, Team},
    pipeline::{MAX_CHANNELS, MAX_PROGRAMMES},
    settings::PluginTemplates,
    state::plans::StoredMember,
    templates::model::{Template, TemplateType},
    Settings,
};
use chrono_tz::Tz;
pub use config::{TeamLifecycle, TeamMode, TeamParams, TeamSettings};
use std::collections::{BTreeMap, BTreeSet};
use tuliprox_plugin_sdk::prelude::*;

/// The most programmes one team's guide may write. A season of filler is a few
/// hundred rows; anything past this is a schedule that is not a schedule.
pub const MAX_TEAM_PROGRAMMES: usize = 5_000;

/// One configured team resolved against the cached team list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamEntry {
    pub config: TeamSettings,
    pub team: Team,
    /// The guide id, from the entry or from `channel_id_format`.
    pub channel_id: String,
}

impl TeamEntry {
    /// The team schedule cache key of this entry.
    #[must_use]
    pub fn schedule_key(&self) -> String { cache::team_key(&self.config.league, &self.team.id) }
}

/// The configured teams, resolved against the team lists the refresh task cached.
pub struct TeamCatalog<'a> {
    settings: &'a Settings,
    teams: BTreeMap<String, Vec<Team>>,
}

impl<'a> TeamCatalog<'a> {
    /// A catalog over the cached team lists, keyed by league code.
    #[must_use]
    pub fn new(settings: &'a Settings, teams: BTreeMap<String, Vec<Team>>) -> Self { Self { settings, teams } }

    /// The resolved entries, and the entries that could not be resolved.
    #[must_use]
    pub fn entries(&self) -> (Vec<TeamEntry>, Vec<String>) {
        let mut entries = Vec::new();
        let mut omitted = Vec::new();
        let mut used: BTreeSet<String> = BTreeSet::new();
        for config in self.settings.teams() {
            let list = self.teams.get(&config.league).map_or(&[][..], Vec::as_slice);
            let Some(team) = config::resolve_team(&config.team, list) else {
                omitted.push(format!(
                    "team `{}` of `{}` is not in the cached team list; run the refresh task or check the name",
                    config.team, config.league
                ));
                continue;
            };
            match self.channel_id(&config, team, &mut used) {
                Some(channel_id) => entries.push(TeamEntry { config, team: team.clone(), channel_id }),
                None => omitted.push(format!(
                    "team `{}` of `{}` has no usable channel id; set `channel_id` or fix `channel_id_format`",
                    config.team, config.league
                )),
            }
        }
        (entries, omitted)
    }

    fn channel_id(&self, config: &TeamSettings, team: &Team, used: &mut BTreeSet<String>) -> Option<String> {
        let league = config.league.as_str();
        let league_row = crate::leagues::get(league);
        let league_display = crate::templates::league_info::league_alias(league);
        let sport = if team.sport.trim().is_empty() {
            league_row.map(|row| row.sport.clone()).unwrap_or_default()
        } else {
            team.sport.clone()
        };
        let base =
            config.channel_id.as_deref().map(str::trim).filter(|id| !id.is_empty()).map(str::to_string).unwrap_or_else(
                || {
                    channel_id::render(
                        self.settings.channel_id_format(),
                        &channel_id::ChannelIdParts {
                            team_name: team.display(),
                            team_abbrev: Some(&team.abbreviation),
                            provider_team_id: Some(&team.id),
                            league_id: league,
                            league_display: &league_display,
                            sport: Some(&sport),
                        },
                    )
                },
            );
        let base = base.trim().to_string();
        if !valid_channel_id(&base) {
            return None;
        }
        // Two entries that render the same id (the same team twice, or a
        // hand-set collision) stay distinct: the provider id, then a counter.
        // The suffix must not push the id past the host limit, and a provider id
        // that is not usable inside an id leaves the team out.
        let mut candidate = base.clone();
        if used.contains(&candidate.to_ascii_lowercase()) {
            warn!("team channel id `{base}` is taken, disambiguating it with the provider id");
            candidate = disambiguated_channel_id(&base, &format!(".{}", team.id))?;
        }
        let mut counter = 2u32;
        while used.contains(&candidate.to_ascii_lowercase()) {
            candidate = disambiguated_channel_id(&base, &format!(".{}.{counter}", team.id))?;
            counter = counter.saturating_add(1);
        }
        used.insert(candidate.to_ascii_lowercase());
        Some(candidate)
    }
}

/// `base` with `suffix` appended inside the host's id limit.
///
/// The base is cut on a character boundary when the suffix would overflow the
/// limit, and the result must still be an id the host accepts.
fn disambiguated_channel_id(base: &str, suffix: &str) -> Option<String> {
    let room = MAX_CHANNEL_ID_BYTES.checked_sub(suffix.len())?.min(base.len());
    let mut end = room;
    while !base.is_char_boundary(end) {
        end = end.checked_sub(1)?;
    }
    let candidate = format!("{}{suffix}", base.get(..end)?);
    valid_channel_id(&candidate).then_some(candidate)
}

/// Whether a team channel id is one the host accepts: non-blank, at most 256
/// bytes, and free of whitespace and control characters. A managed team channel
/// uses the id as its channel id too, where the host rejects whitespace; an
/// invalid id would reject the whole snapshot, so the team is left out instead.
#[must_use]
pub fn valid_channel_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id.len() <= MAX_CHANNEL_ID_BYTES
        && !id.chars().any(|character| character.is_control() || character.is_whitespace())
}

/// The host's limit on a guide id.
pub const MAX_CHANNEL_ID_BYTES: usize = 256;

/// The team template of one entry: the assigned name, else the starter for the
/// sport and league, else the first team template of the catalog.
#[must_use]
pub fn team_template<'a>(
    templates: &'a PluginTemplates,
    assigned: Option<&str>,
    sport: &str,
    league: &str,
) -> Option<&'a Template> {
    if let Some(name) = assigned.map(str::trim).filter(|name| !name.is_empty()) {
        if let Some(template) = templates.template(name) {
            return Some(template);
        }
        warn!("team template `{name}` is not in the catalog, using the starter");
    }
    templates
        .template(team_starter(sport, league))
        .or_else(|| templates.items.iter().find(|template| template.template_type == TemplateType::Team))
}

/// The built-in team starter for a sport and league.
fn team_starter(sport: &str, league: &str) -> &'static str {
    match sport.trim().to_ascii_lowercase().as_str() {
        "soccer" => "Soccer Team (Starter)",
        _ if league.to_ascii_lowercase().contains("college") => "College Team (Starter)",
        _ => "Default Team (Starter)",
    }
}

/// The first matched stream of the team's current game, when the event matcher
/// produced one.
fn game_member<'a>(games: &'a BTreeMap<String, Vec<StoredMember>>, event_id: &str) -> Option<&'a StoredMember> {
    games.get(event_id).and_then(|members| members.first())
}

/// Everything one reconcile run's team pass reads.
pub struct TeamPlanInput<'a> {
    pub settings: &'a Settings,
    pub tz: Tz,
    pub now: i64,
    pub entries: &'a [TeamEntry],
    /// The cached schedules, keyed by [`TeamEntry::schedule_key`].
    pub schedules: &'a BTreeMap<String, Vec<Event>>,
    /// The members of each planned event channel, keyed by event id.
    pub games: &'a BTreeMap<String, Vec<StoredMember>>,
    /// The programmes the host still accepts on this binding.
    pub programme_budget: usize,
    /// The managed channels the host still accepts on this binding.
    pub channel_budget: usize,
    /// The instant after which no guide programme is rendered any more: the
    /// channels are still emitted, their programmes wait for the next run.
    pub programme_deadline_unix: i64,
}

/// What one reconcile run's team pass returns.
#[derive(Debug, Default)]
pub struct TeamPlan {
    pub guide_channels: Vec<EpgChannel>,
    pub programmes: Vec<EpgProgrammeV11>,
    pub channels: Vec<ManagedChannelV11>,
    /// Teams that could not be resolved or rendered, with the reason.
    pub omitted: Vec<String>,
    /// Managed channels that are absent now, with the lifecycle reason.
    pub reported: Vec<String>,
    /// Whether a host limit cut a guide short.
    pub capped: bool,
    /// Teams whose programmes were not rendered because the hook budget ran out.
    pub rendering_stopped: usize,
}

/// Builds the guide channels, their programmes and the managed team channels of
/// one destination.
#[must_use]
pub fn plan(input: &TeamPlanInput<'_>) -> TeamPlan {
    let mut plan = TeamPlan::default();
    if input.entries.is_empty() {
        return plan;
    }
    let settings = input.settings;
    let lifecycle = settings.lifecycle();
    let timing = lifecycle.timing.clone();
    let templates = settings.templates();
    let render = templates.render.settings(input.tz, input.now);
    let filler = settings.filler();
    let params = TeamParams::new(settings.team_schedule_days_ahead());
    let groups = settings.channel_group();
    let mut capped = false;

    for entry in input.entries {
        let team = &entry.team;
        let league = entry.config.league.as_str();
        let sport = if team.sport.trim().is_empty() {
            crate::leagues::get(league).map(|row| row.sport.clone()).unwrap_or_default()
        } else {
            team.sport.clone()
        };
        let Some(template) = team_template(&templates, entry.config.template.as_deref(), &sport, league) else {
            plan.omitted.push(format!("team `{}` has no team template in the catalog", team.display()));
            continue;
        };
        let identity = epg::channel_identity(template, &render, team, league, &entry.channel_id);
        plan.guide_channels.push(EpgChannel {
            id: entry.channel_id.clone(),
            names: vec![identity.name.clone()],
            icon: identity.logo.clone(),
        });
        let Some(cached) = input.schedules.get(&entry.schedule_key()) else {
            // An unfetched schedule is not an empty one: the channel keeps its
            // name and id, but a guide of invented idle days would be a lie.
            plan.reported.push(format!(
                "team `{}` (`{}`): its schedule is not cached yet, so the guide has no programmes",
                identity.name, entry.channel_id
            ));
            continue;
        };
        let events: &[Event] = cached;

        if clock::now_unix() >= input.programme_deadline_unix {
            // The channel and its managed streams still publish; only the guide
            // programmes wait for the next run.
            plan.rendering_stopped += 1;
        } else {
            let rendered = epg::guide(&epg::GuideRequest {
                template,
                render: &render,
                timing: &timing,
                filler,
                params,
                team,
                config_league: league,
                channel_id: &entry.channel_id,
                identity: &identity,
                events,
                now: input.now,
                tz: input.tz,
                pregame_minutes: filler.pregame_minutes,
                postgame_minutes: filler.postgame_minutes,
            });
            let room = input.programme_budget.saturating_sub(plan.programmes.len()).min(MAX_TEAM_PROGRAMMES);
            if rendered.len() > room {
                capped = true;
                warn!(
                    "team `{}`: only {room} of {} guide programmes fit the host limit",
                    identity.name,
                    rendered.len()
                );
            }
            plan.programmes.extend(rendered.into_iter().take(room));
        }

        if entry.config.mode != TeamMode::Managed {
            continue;
        }
        let game = managed::current_game(events, &team.id, template, &timing, input.now);
        let member = game.and_then(|event| game_member(input.games, &event.id));
        match (game, member) {
            (Some(event), Some(member)) => {
                if plan.channels.len() >= input.channel_budget.min(MAX_CHANNELS) {
                    capped = true;
                    plan.omitted.push(format!(
                        "team `{}`: the binding reached its managed-channel limit, `{}` was dropped",
                        identity.name, entry.channel_id
                    ));
                    continue;
                }
                let group = crate::lifecycle::groups::resolve_group(
                    groups.mode_for(league),
                    &groups.static_group,
                    &GroupContext { sport: Some(&sport), league: Some(league), exception_keyword: None },
                );
                debug!(
                    "team `{}`: game `{}` is inside its window, managed channel `{}`",
                    identity.name, event.id, entry.channel_id
                );
                plan.channels.push(managed::channel(
                    &identity.name,
                    identity.logo.as_deref().unwrap_or_default(),
                    &entry.channel_id,
                    &group,
                    member,
                ));
            }
            (_, None) if game.is_some() => plan.reported.push(format!(
                "team `{}` (`{}`): no managed channel, the game has no matched stream",
                identity.name, entry.channel_id
            )),
            _ => plan.reported.push(format!(
                "team `{}` (`{}`): no managed channel, {}",
                identity.name,
                entry.channel_id,
                managed::absence_reason(entry.config.lifecycle, events, &team.id, params.schedule_days(), input.now)
            )),
        }
    }

    plan.capped = capped;
    if plan.rendering_stopped > 0 {
        warn!(
            "the hook's time budget is spent; {} team guide(s) were emitted without programmes",
            plan.rendering_stopped
        );
    }
    plan
}

/// Every logo URL the configured team guides resolve: the channel icon of each
/// team, the game-programme icons and the filler art.
///
/// This runs before a channel exists, with the same inputs the guide renders
/// with, so it sees exactly the art a reconcile run emits.
#[must_use]
pub fn logo_urls(settings: &Settings, tz: Tz, now: i64, entries: &[TeamEntry]) -> Vec<String> {
    let lifecycle = settings.lifecycle();
    let timing = lifecycle.timing.clone();
    let templates = settings.templates();
    let render = templates.render.settings(tz, now);
    let filler = settings.filler();
    let params = TeamParams::new(settings.team_schedule_days_ahead());
    let mut urls = Vec::new();
    for entry in entries {
        let team = &entry.team;
        let league = entry.config.league.as_str();
        let sport = if team.sport.trim().is_empty() {
            crate::leagues::get(league).map(|row| row.sport.clone()).unwrap_or_default()
        } else {
            team.sport.clone()
        };
        let Some(template) = team_template(&templates, entry.config.template.as_deref(), &sport, league) else {
            continue;
        };
        let identity = epg::channel_identity(template, &render, team, league, &entry.channel_id);
        if let Some(logo) = identity.logo.as_deref().filter(|logo| !logo.trim().is_empty()) {
            urls.push(logo.to_string());
        }
        let Some(events) = cache::load_team_schedule(league, &team.id) else { continue };
        let rendered = epg::guide(&epg::GuideRequest {
            template,
            render: &render,
            timing: &timing,
            filler,
            params,
            team,
            config_league: league,
            channel_id: &entry.channel_id,
            identity: &identity,
            events: &events,
            now,
            tz,
            pregame_minutes: filler.pregame_minutes,
            postgame_minutes: filler.postgame_minutes,
        });
        urls.extend(rendered.into_iter().filter_map(|programme| programme.icon));
    }
    urls
}

/// The cached schedules of `entries`, keyed by [`TeamEntry::schedule_key`].
///
/// One freshness policy for every reader: only a schedule still inside its TTL
/// is read. A stale schedule is not used to build a guide, so it must not open
/// or close a game window either.
#[must_use]
pub fn load_schedules(entries: &[TeamEntry]) -> BTreeMap<String, Vec<Event>> {
    let mut schedules = BTreeMap::new();
    for entry in entries {
        if let Some(events) = cache::load_team_schedule(&entry.config.league, &entry.team.id) {
            schedules.insert(entry.schedule_key(), events);
        }
    }
    schedules
}

/// The team game windows, for the playlist-update fingerprint.
///
/// One row per game names whether its create window has opened and whether its
/// delete time has passed, as the event fingerprint does, plus one row per
/// managed team naming its season state. Opening a game window therefore
/// triggers a playlist update even when the event channels themselves did not
/// change.
#[must_use]
pub fn window_rows(
    settings: &Settings,
    now: i64,
    entries: &[TeamEntry],
    schedules: &BTreeMap<String, Vec<Event>>,
) -> Vec<String> {
    let timing = settings.lifecycle().timing;
    let templates = settings.templates();
    let params = TeamParams::new(settings.team_schedule_days_ahead());
    let mut rows = Vec::new();
    for entry in entries {
        let team = &entry.team;
        let events: &[Event] = schedules.get(&entry.schedule_key()).map_or(&[][..], Vec::as_slice);
        let sport = if team.sport.trim().is_empty() {
            crate::leagues::get(&entry.config.league).map(|row| row.sport.clone()).unwrap_or_default()
        } else {
            team.sport.clone()
        };
        let template = team_template(&templates, entry.config.template.as_deref(), &sport, &entry.config.league);
        let duration = template.and_then(crate::lifecycle::assignment::template_duration_override);
        let games = epg::sorted_schedule(events, &team.id);
        if games.is_empty() {
            rows.push(format!("team:{}:no-games", entry.channel_id));
        }
        for event in &games {
            let window = crate::lifecycle::timing::lifecycle_window(event, duration, None, &timing);
            let opened = now >= window.create_at_unix;
            let ended = window.delete_at_unix.is_some_and(|delete| now >= delete);
            rows.push(format!("team:{}:{}:{opened}:{ended}", entry.channel_id, event.id));
        }
        if entry.config.mode == TeamMode::Managed {
            let season = template.map_or("off", |template| {
                managed::season_label(events, &team.id, template, &timing, now, params.schedule_days())
            });
            rows.push(format!("team:{}:{}:{season}", entry.channel_id, entry.config.lifecycle.as_str()));
        }
    }
    rows.sort();
    rows.dedup();
    rows
}

/// The programmes a team guide writes for one binding, capped.
#[must_use]
pub fn programme_budget(programmes_used: usize) -> usize { MAX_PROGRAMMES.saturating_sub(programmes_used) }

#[cfg(test)]
mod tests;
