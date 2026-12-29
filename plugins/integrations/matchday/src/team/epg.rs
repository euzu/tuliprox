//! The guide of a team channel: the team's games and the filler around them.
//!
//! Every programme is rendered for the team's point of view. The game context
//! carries the team, the opponent and the home/away side of the game being
//! shown, while `.next` and `.last` describe the neighbouring games of the whole
//! schedule, so "Coming up: ... at {game_time.next}" reads correctly before the
//! next game starts.
//!
//! A game is written when it has not finished before the lookback window and
//! starts inside today plus [`TeamParams::output_days_ahead`] days. A game that
//! finished on an earlier day is gone; a game that finished today keeps its
//! programme while `include_final_events` is on. The filler generator fills the
//! days around the games, including idle content and the offseason register.

use super::config::TeamParams;
use crate::{
    filler::{
        event_end_unix,
        team::{channel_context, FillerGenerator},
        FillerConfig, FillerOptions, MidnightCrossover, POSTPONED_LABEL,
    },
    lifecycle::{assignment::template_duration_override, timing::TimingSettings},
    model::{Event, StatusState, Team, TeamStats},
    templates::{
        conditions::ConditionSelector,
        context::{GameContext, RenderSettings, TeamChannelContext, TemplateContext},
        model::Template,
        resolver::{apply_art_base_url, TemplateResolver},
    },
    time,
};
use chrono_tz::Tz;
use std::collections::BTreeMap;
use tuliprox_plugin_sdk::prelude::*;

/// The channel-level fields a team template renders without a game.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelIdentity {
    /// The guide channel's display name.
    pub name: String,
    /// The guide channel's icon, when the template or the team carries one.
    pub logo: Option<String>,
}

/// The gameless context of one team channel: no game, no statistics.
///
/// `{league}` is the league's short display name (`NFL`) and `{league_id}` its
/// code, as they have always been for a team channel; every game-backed
/// variable resolves empty, so a channel's name does not change between runs.
#[must_use]
pub fn gameless_context(team: &Team, league: &str, channel_id: &str) -> TemplateContext {
    let display = crate::templates::league_info::league_display_name(league);
    let mut extra_vars = BTreeMap::new();
    extra_vars.insert("league".to_string(), crate::templates::league_info::league_alias(league));
    extra_vars.insert("league_id".to_string(), league.to_string());
    extra_vars.insert("league_code".to_string(), league.to_string());
    extra_vars.insert("team_name".to_string(), team.display().to_string());
    let non_empty = |value: &str| (!value.trim().is_empty()).then(|| value.to_string());
    TemplateContext {
        game_context: None,
        team_config: TeamChannelContext {
            team_id: team.id.clone(),
            league: league.to_string(),
            sport: team.sport.clone(),
            team_name: team.display().to_string(),
            team_abbrev: non_empty(&team.abbreviation),
            team_short_name: non_empty(&team.short_name),
            team_logo_url: team.logo_url.clone(),
            league_name: Some(display),
            channel_id: Some(channel_id.to_string()),
            ..TeamChannelContext::default()
        },
        team: Some(team.clone()),
        extra_vars,
        ..TemplateContext::default()
    }
}

/// The channel name and logo of a team channel, rendered from its template.
#[must_use]
pub fn channel_identity(
    template: &Template,
    render: &RenderSettings,
    team: &Team,
    league: &str,
    channel_id: &str,
) -> ChannelIdentity {
    let context = gameless_context(team, league, channel_id);
    let resolver = TemplateResolver::new(render.clone());
    let rendered = resolver.resolve(&template.team_channel_name, &context);
    let name = if rendered.trim().is_empty() { team.display().to_string() } else { rendered };
    let logo = template
        .team_channel_logo_url
        .as_deref()
        .filter(|art| !art.trim().is_empty())
        .map(|art| resolver.resolve_art(art, &context))
        .filter(|art| !art.trim().is_empty())
        .or_else(|| {
            team.logo_url
                .as_deref()
                .map(|art| apply_art_base_url(art, &render.art_base_url))
                .filter(|art| !art.trim().is_empty())
        });
    ChannelIdentity { name, logo }
}

/// One game from the team's side, plus the neighbouring games.
fn game_context(event: &Event, team_id: &str, stats: &BTreeMap<String, TeamStats>) -> GameContext {
    let is_home = event.home.id == team_id;
    let (team, opponent) = if is_home { (&event.home, &event.away) } else { (&event.away, &event.home) };
    GameContext {
        event: Some(event.clone()),
        is_home,
        team: Some(team.clone()),
        opponent: Some(opponent.clone()),
        opponent_stats: stats.get(&opponent.id).cloned(),
        ..GameContext::default()
    }
}

/// The template context of one game of a team guide.
fn event_context(
    event: &Event,
    team: &Team,
    team_league: &str,
    next: Option<&Event>,
    last: Option<&Event>,
    stats: &BTreeMap<String, TeamStats>,
    team_stats: Option<&TeamStats>,
) -> (TemplateContext, GameContext) {
    let is_home = event.home.id == team.id;
    let (side, opponent) = if is_home { (&event.home, &event.away) } else { (&event.away, &event.home) };
    let league = if event.league.trim().is_empty() { team_league.to_string() } else { event.league.clone() };
    let game = GameContext {
        event: Some(event.clone()),
        is_home,
        team: Some(side.clone()),
        opponent: Some(opponent.clone()),
        opponent_stats: stats.get(&opponent.id).cloned(),
        ..GameContext::default()
    };
    let config = TeamChannelContext {
        team_id: team.id.clone(),
        league: league.clone(),
        sport: if event.sport.trim().is_empty() { team.sport.clone() } else { event.sport.clone() },
        team_name: side.display().to_string(),
        team_abbrev: (!side.abbreviation.trim().is_empty()).then(|| side.abbreviation.clone()),
        team_short_name: (!side.short_name.trim().is_empty()).then(|| side.short_name.clone()),
        team_logo_url: side.logo_url.clone(),
        league_name: crate::leagues::get(&league).map(|row| row.display().to_string()),
        soccer_primary_league_id: Some(team_league.to_string()),
        ..TeamChannelContext::default()
    };
    let context = TemplateContext {
        game_context: Some(game.clone()),
        team_config: config,
        team: Some(side.clone()),
        team_stats: team_stats.cloned(),
        next_game: next.map(|event| game_context(event, &team.id, stats)),
        last_game: last.map(|event| game_context(event, &team.id, stats)),
        ..TemplateContext::default()
    };
    (context, game)
}

/// Whether an event is one of the team's games.
#[must_use]
pub fn involves(event: &Event, team_id: &str) -> bool { event.home.id == team_id || event.away.id == team_id }

/// The events of one team's guide, earliest first.
#[must_use]
pub fn sorted_schedule<'a>(events: &'a [Event], team_id: &str) -> Vec<&'a Event> {
    let mut games: Vec<&Event> = events.iter().filter(|event| involves(event, team_id)).collect();
    games.sort_by(|left, right| (left.start_unix, &left.id).cmp(&(right.start_unix, &right.id)));
    games
}

/// Which game programmes the guide carries.
struct GuideWindow {
    today: chrono::NaiveDate,
    cutoff: chrono::NaiveDate,
    earliest_start: i64,
    now: i64,
    include_final_events: bool,
}

fn include(guide: &GuideWindow, event: &Event, event_end: i64, tz: &Tz) -> bool {
    let event_day = time::local_date(tz, event.start_unix);
    if event.is_final() && event_end < guide.now {
        match event_day {
            Some(day) if day < guide.today => return false,
            Some(day) if day == guide.today && !guide.include_final_events => return false,
            _ => {}
        }
    }
    if event.start_unix < guide.earliest_start {
        return false;
    }
    event_day.is_none_or(|day| day <= guide.cutoff)
}

/// What every game programme of one guide renders with.
struct ProgrammeRender<'a> {
    template: &'a Template,
    resolver: &'a TemplateResolver,
    channel_id: &'a str,
    identity: &'a ChannelIdentity,
    tz: Tz,
}

/// One rendered game programme.
fn event_programme(
    event: &Event,
    context: &TemplateContext,
    game: &GameContext,
    duration: f64,
    render: &ProgrammeRender<'_>,
) -> Option<EpgProgrammeV11> {
    let ProgrammeRender { template, resolver, channel_id, identity, tz } = *render;
    let start = event.start_unix;
    let stop = event_end_unix(event, duration, &tz);
    if stop <= start {
        return None;
    }
    let variables = resolver.build_variables(context);
    let selection =
        ConditionSelector::new().select_fields(&template.conditional_descriptions, Some(context), Some(game));
    let pick = |field: &str, fallback: &str| -> String {
        selection
            .fields
            .get(field)
            .filter(|value| !value.trim().is_empty())
            .map_or_else(|| fallback.to_string(), |value| value.clone())
    };
    let resolve = |text: &str| resolver.resolve_with_map(text, &variables);
    let mut title = resolve(&pick("title", &template.title_format));
    let mut subtitle = resolve(&pick("subtitle", &template.subtitle_template));
    let description = selection.fields.get("description").map(|text| resolve(text)).unwrap_or_default();
    if event.status.state == StatusState::Postponed {
        title = format!("{POSTPONED_LABEL}{title}");
        if !subtitle.is_empty() {
            subtitle = format!("{POSTPONED_LABEL}{subtitle}");
        }
    }
    let art = selection
        .fields
        .get("program_art_url")
        .or_else(|| selection.fields.get("art_url"))
        .cloned()
        .unwrap_or_else(|| template.art().to_string());
    let icon = (!art.trim().is_empty())
        .then(|| resolver.resolve_art(&art, context))
        .filter(|art| !art.trim().is_empty())
        .or_else(|| identity.logo.clone())
        .or_else(|| {
            event
                .home
                .logo_url
                .as_deref()
                .map(|art| apply_art_base_url(art, &resolver.settings().art_base_url))
                .filter(|art| !art.trim().is_empty())
        });
    let categories = template
        .xmltv_categories
        .iter()
        .map(|category| if category.contains('{') { resolve(category) } else { category.clone() })
        .filter(|category| !category.trim().is_empty())
        .map(|category| EpgCategory { value: category, lang: None })
        .collect();
    Some(EpgProgrammeV11 {
        channel: channel_id.to_string(),
        start,
        stop,
        title: (!title.trim().is_empty()).then_some(title),
        description: (!description.trim().is_empty()).then_some(description),
        categories,
        catchup_id: None,
        icon,
        is_live: template.xmltv_flags.live && event.status.state == StatusState::Live,
        is_new: template.xmltv_flags.new,
        previously_shown: false,
        extra: Vec::new(),
        sub_title: (!subtitle.trim().is_empty()).then_some(subtitle),
        episode_nums: Vec::new(),
    })
}

/// Renders the guide of one team: its games and the filler around them, sorted by
/// start time.
#[must_use]
pub fn guide(request: &GuideRequest<'_>) -> Vec<EpgProgrammeV11> {
    let template = request.template;
    let render = request.render;
    let timing = request.timing;
    let params = request.params;
    let team = request.team;
    let config_league = request.config_league;
    let channel_id = request.channel_id;
    let identity = request.identity;
    let events = request.events;
    let now = request.now;
    let tz = request.tz;
    let pregame_minutes = request.pregame_minutes;
    let postgame_minutes = request.postgame_minutes;
    let schedule = sorted_schedule(events, &team.id);
    let stats_by_team = crate::stats::stats_map(events);
    let team_stats = crate::stats::team_stats(config_league, &team.id);
    let Some(today) = time::local_date(&tz, now) else { return Vec::new() };
    let Some(cutoff) = time::shift(today, i64::from(params.output_days_ahead)) else { return Vec::new() };
    let window = GuideWindow {
        today,
        cutoff,
        earliest_start: now.saturating_sub(params.lookback_hours.saturating_mul(3600)),
        now,
        include_final_events: params.include_final_events,
    };
    let resolver = TemplateResolver::new(render.clone());
    let mut programmes = Vec::new();
    for (index, event) in schedule.iter().enumerate() {
        let duration = template_duration_override(template).unwrap_or_else(|| timing.duration(&event.sport));
        let event_end = event_end_unix(event, duration, &tz);
        if !include(&window, event, event_end, &tz) {
            continue;
        }
        let next = schedule.get(index + 1).copied();
        let last = index.checked_sub(1).and_then(|previous| schedule.get(previous).copied());
        let (context, game) =
            event_context(event, team, config_league, next, last, &stats_by_team, team_stats.as_ref());
        if let Some(programme) = event_programme(
            event,
            &context,
            &game,
            duration,
            &ProgrammeRender { template, resolver: &resolver, channel_id, identity, tz },
        ) {
            programmes.push(programme);
        }
    }

    let filler_settings = request.filler;
    if filler_settings.pregame_enabled || filler_settings.postgame_enabled || filler_settings.idle_enabled {
        let base = FillerConfig::from_template(template);
        let config = FillerConfig {
            pregame_enabled: filler_settings.pregame_enabled && base.pregame_enabled,
            postgame_enabled: filler_settings.postgame_enabled && base.postgame_enabled,
            idle_enabled: filler_settings.idle_enabled && base.idle_enabled,
            ..base
        };
        let options = FillerOptions {
            output_days_ahead: params.output_days_ahead,
            lookback_hours: params.lookback_hours,
            epg_timezone: tz.name().to_string(),
            midnight_crossover_mode: MidnightCrossover::Postgame,
            sport_durations: timing.sport_durations.clone(),
            stats_by_team,
            default_duration: timing.default_duration_hours,
            pregame_buffer_minutes: pregame_minutes,
            postgame_buffer_minutes: postgame_minutes,
            prepend_postponed_label: true,
            now_unix: now,
            art_base_url: render.art_base_url.clone(),
            matchup_order: render.matchup_order,
            time_format_24h: render.time_format_24h,
            show_timezone: render.show_timezone,
        };
        let schedule: Vec<Event> = schedule.into_iter().cloned().collect();
        let team_config = channel_context(team, config_league);
        let filler =
            FillerGenerator::new(options, config).generate(&schedule, channel_id, &team_config, team_stats.as_ref());
        programmes.extend(filler.into_iter().filter(|programme| programme.stop > programme.start).map(|programme| {
            EpgProgrammeV11 {
                channel: programme.channel_id,
                start: programme.start,
                stop: programme.stop,
                title: (!programme.title.trim().is_empty()).then_some(programme.title),
                description: programme.description,
                categories: programme.categories.into_iter().map(|value| EpgCategory { value, lang: None }).collect(),
                catchup_id: None,
                icon: programme.icon,
                is_live: programme.is_live,
                is_new: programme.is_new,
                previously_shown: false,
                extra: Vec::new(),
                sub_title: programme.subtitle,
                episode_nums: Vec::new(),
            }
        }));
    }
    programmes
        .sort_by(|left, right| (left.start, &left.channel, left.stop).cmp(&(right.start, &right.channel, right.stop)));
    programmes
}

/// Everything one team's guide needs.
pub struct GuideRequest<'a> {
    pub template: &'a Template,
    pub render: &'a RenderSettings,
    pub timing: &'a TimingSettings,
    pub filler: crate::settings::FillerSettings,
    pub params: TeamParams,
    pub team: &'a Team,
    /// The team's own league code.
    pub config_league: &'a str,
    pub channel_id: &'a str,
    pub identity: &'a ChannelIdentity,
    /// The team's full cached schedule.
    pub events: &'a [Event],
    pub now: i64,
    pub tz: Tz,
    /// How far before a game the pregame filler reaches.
    pub pregame_minutes: i64,
    /// How far after a game the postgame filler reaches.
    pub postgame_minutes: i64,
}
