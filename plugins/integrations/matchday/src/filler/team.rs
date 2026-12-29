//! Team-channel filler: pregame, postgame and idle around a schedule.

use super::{
    event_end_unix, is_event_postponed,
    time_blocks::{crosses_midnight, day_start, filler_chunks_unix, shift},
    FillerConfig, FillerOptions, FillerType, Programme, POSTPONED_LABEL,
};
use crate::{
    model::{Event, Team, TeamStats},
    templates::{
        conditions::{ConditionRow, ConditionSelector},
        context::{GameContext, TeamChannelContext, TemplateContext},
        model::FillerTemplate,
        resolver::TemplateResolver,
    },
};
use chrono::{NaiveDate, NaiveDateTime};
use chrono_tz::Tz;

/// Generates team-channel filler programmes.
#[derive(Debug, Clone)]
pub struct FillerGenerator {
    options: FillerOptions,
    config: FillerConfig,
}

impl FillerGenerator {
    /// A generator with the given options and register configuration.
    #[must_use]
    pub fn new(options: FillerOptions, config: FillerConfig) -> Self { Self { options, config } }

    /// The options in use.
    #[must_use]
    pub fn options(&self) -> &FillerOptions { &self.options }

    /// The registers in use.
    #[must_use]
    pub fn config(&self) -> &FillerConfig { &self.config }

    /// Generates filler for every day of the guide window.
    #[must_use]
    pub fn generate(
        &self,
        events: &[Event],
        channel_id: &str,
        team_config: &TeamChannelContext,
        team_stats: Option<&TeamStats>,
    ) -> Vec<Programme> {
        let tz = self.options.timezone();
        let mut events: Vec<Event> = events.to_vec();
        events.sort_by_key(|event| event.start_unix);

        let now = self.options.now_unix;
        let epg_start = now.saturating_sub(self.options.lookback_hours.saturating_mul(3600));
        let epg_end = now.saturating_add(i64::from(self.options.output_days_ahead) * 86_400);

        let Some(mut date) = crate::time::local_date(&tz, epg_start) else {
            return Vec::new();
        };
        let Some(end_date) = crate::time::local_date(&tz, epg_end) else {
            return Vec::new();
        };

        let mut programmes = Vec::new();
        while date <= end_date {
            programmes.extend(self.generate_day(&DayRequest {
                tz: &tz,
                date,
                events: &events,
                channel_id,
                team_config,
                team_stats,
                epg_start,
            }));
            let Some(next) = shift(date, 1) else { break };
            date = next;
        }
        programmes
    }

    /// Generates filler for one local day.
    #[must_use]
    pub fn generate_day(&self, day: &DayRequest<'_>) -> Vec<Programme> {
        let DayRequest { tz, date, events, channel_id, team_config, team_stats, epg_start } = *day;
        let first_date = crate::time::local_date(tz, epg_start);
        let day_start_unix = if first_date == Some(date) {
            epg_start - epg_start.rem_euclid(60)
        } else {
            match day_start(tz, date) {
                Some(value) => value,
                None => return Vec::new(),
            }
        };
        let Some(next_date) = shift(date, 1) else {
            return Vec::new();
        };
        let Some(day_end_unix) = day_start(tz, next_date) else {
            return Vec::new();
        };

        let event_date = |event: &Event| crate::time::local_date(tz, event.start_unix);
        let previous_date = shift(date, -1);
        let day_events: Vec<&Event> = events.iter().filter(|event| event_date(event) == Some(date)).collect();
        let previous_events: Vec<&Event> = events.iter().filter(|event| event_date(event) == previous_date).collect();
        let prev_day_last = previous_events.last().copied();
        let next_future = events.iter().find(|event| event_date(event).is_some_and(|d| d > date));
        let last_past = events.iter().rev().find(|event| event.start_unix < day_start_unix);

        if day_events.is_empty() {
            self.idle_day(
                tz,
                day_start_unix,
                day_end_unix,
                prev_day_last,
                next_future,
                last_past,
                channel_id,
                team_config,
                team_stats,
            )
        } else {
            self.game_day(
                tz,
                day_start_unix,
                day_end_unix,
                &day_events,
                prev_day_last,
                next_future,
                last_past,
                channel_id,
                team_config,
                team_stats,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn game_day(
        &self,
        tz: &Tz,
        day_start_unix: i64,
        day_end_unix: i64,
        day_events: &[&Event],
        prev_day_last: Option<&Event>,
        next_future: Option<&Event>,
        last_past: Option<&Event>,
        channel_id: &str,
        team_config: &TeamChannelContext,
        team_stats: Option<&TeamStats>,
    ) -> Vec<Programme> {
        let mut programmes = Vec::new();

        let mut skip_pregame_until = day_start_unix;
        if let Some(previous) = prev_day_last {
            let previous_end = self.estimate_end(previous, tz);
            if previous_end > day_start_unix {
                skip_pregame_until = previous_end;
            }
        }

        let first_game = day_events.first().copied();
        let last_game = day_events.last().copied();

        // The hours a capped pregame block leaves empty stay in the guide: the game
        // programme starts at its kickoff, so nothing else covers them.
        if self.config.idle_enabled && self.config.pregame_enabled {
            if let Some(first) = first_game {
                let pregame_start = self.pregame_start(skip_pregame_until, first.start_unix);
                if skip_pregame_until < pregame_start {
                    let context = self.build_context(team_config, team_stats, Some(first), last_past, None);
                    programmes.extend(self.create_programmes(
                        tz,
                        skip_pregame_until,
                        pregame_start,
                        FillerType::Idle,
                        &context,
                        channel_id,
                        false,
                        last_past,
                        Some(first),
                    ));
                }
            }
        }

        if self.config.pregame_enabled {
            let Some(first) = first_game else {
                return programmes;
            };
            // The game programme starts at the event; the setting only caps how far
            // back the pregame filler reaches.
            let pregame_end = first.start_unix;
            let pregame_start = self.pregame_start(skip_pregame_until, pregame_end);
            if pregame_start < pregame_end {
                let context = self.build_context(team_config, team_stats, Some(first), last_past, Some(first));
                programmes.extend(self.create_programmes(
                    tz,
                    pregame_start,
                    pregame_end,
                    FillerType::Pregame,
                    &context,
                    channel_id,
                    false,
                    None,
                    Some(first),
                ));
            }
        }

        if self.config.postgame_enabled {
            let Some(last) = last_game else {
                return programmes;
            };
            let postgame_start = self.estimate_end(last, tz);
            let postgame_end = self.postgame_end(postgame_start, day_end_unix);
            let next_game = day_events.iter().find(|event| event.start_unix > last.start_unix).copied().or(next_future);
            if !crosses_midnight(last.start_unix, postgame_start, tz) && postgame_start < postgame_end {
                let context = self.build_context(team_config, team_stats, next_game, Some(last), Some(last));
                programmes.extend(self.create_programmes(
                    tz,
                    postgame_start,
                    postgame_end,
                    FillerType::Postgame,
                    &context,
                    channel_id,
                    false,
                    Some(last),
                    next_game,
                ));
                // The hours a capped postgame block leaves empty stay in the guide.
                if self.config.idle_enabled && postgame_end < day_end_unix {
                    let context = self.build_context(team_config, team_stats, next_game, Some(last), None);
                    programmes.extend(self.create_programmes(
                        tz,
                        postgame_end,
                        day_end_unix,
                        FillerType::Idle,
                        &context,
                        channel_id,
                        false,
                        Some(last),
                        next_game,
                    ));
                }
            }
        }
        programmes
    }

    /// The instant a pregame block starts: the window it may use, capped to the
    /// configured minutes before the kickoff.
    fn pregame_start(&self, from_unix: i64, kickoff: i64) -> i64 {
        if self.options.pregame_buffer_minutes > 0 {
            from_unix.max(kickoff.saturating_sub(self.options.pregame_buffer_minutes.saturating_mul(60)))
        } else {
            from_unix
        }
    }

    /// The instant a postgame block ends: the window it may use, capped to the
    /// configured minutes after the game's end.
    fn postgame_end(&self, game_end: i64, day_end: i64) -> i64 {
        if self.options.postgame_buffer_minutes > 0 {
            day_end.min(game_end.saturating_add(self.options.postgame_buffer_minutes.saturating_mul(60)))
        } else {
            day_end
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn idle_day(
        &self,
        tz: &Tz,
        day_start_unix: i64,
        day_end_unix: i64,
        prev_day_last: Option<&Event>,
        next_future: Option<&Event>,
        last_past: Option<&Event>,
        channel_id: &str,
        team_config: &TeamChannelContext,
        team_stats: Option<&TeamStats>,
    ) -> Vec<Programme> {
        let mut programmes = Vec::new();
        let mut filler_start = day_start_unix;

        if let Some(previous) = prev_day_last {
            let previous_end = self.estimate_end(previous, tz);
            if previous_end > day_start_unix {
                // The game programme of the previous day spans the hours up to the
                // game's end, so this day's postgame starts after it.
                filler_start = previous_end;
                if self.options.midnight_crossover_mode == super::MidnightCrossover::Postgame
                    && self.config.postgame_enabled
                {
                    let postgame_end = self.postgame_end(previous_end, day_end_unix);
                    if previous_end < postgame_end {
                        let context =
                            self.build_context(team_config, team_stats, next_future, Some(previous), Some(previous));
                        programmes.extend(self.create_programmes(
                            tz,
                            previous_end,
                            postgame_end,
                            FillerType::Postgame,
                            &context,
                            channel_id,
                            false,
                            Some(previous),
                            next_future,
                        ));
                        filler_start = postgame_end;
                    }
                }
            }
        }

        if self.config.idle_enabled && filler_start < day_end_unix {
            let is_offseason = next_future.is_none();
            let reference = last_past.or(prev_day_last);
            let context = self.build_context(team_config, team_stats, next_future, reference, None);
            programmes.extend(self.create_programmes(
                tz,
                filler_start,
                day_end_unix,
                FillerType::Idle,
                &context,
                channel_id,
                is_offseason,
                reference,
                next_future,
            ));
        }
        programmes
    }

    #[allow(clippy::too_many_arguments)]
    fn create_programmes(
        &self,
        tz: &Tz,
        start_unix: i64,
        end_unix: i64,
        filler_type: FillerType,
        context: &TemplateContext,
        channel_id: &str,
        is_offseason: bool,
        last_event: Option<&Event>,
        next_event: Option<&Event>,
    ) -> Vec<Programme> {
        let chunks = filler_chunks_unix(tz, start_unix, end_unix);
        if chunks.is_empty() {
            return Vec::new();
        }
        let template = self.select_register_template(filler_type, context, is_offseason);
        let resolver = TemplateResolver::new(self.options.render_settings());
        let _variables = resolver.build_variables(context);

        let prepend_label = self.options.prepend_postponed_label
            && match filler_type {
                FillerType::Pregame => next_event.is_some_and(is_event_postponed),
                FillerType::Postgame | FillerType::Idle => last_event.is_some_and(is_event_postponed),
            };

        let mut programmes = Vec::new();
        for (start, stop) in chunks {
            let mut title = resolver.resolve(&template.title, context);
            let mut description = String::new();
            for candidate in template.description.iter().chain(template.description_fallbacks.iter()) {
                if candidate.is_empty() {
                    continue;
                }
                description = resolver.resolve(candidate, context);
                if !description.trim().is_empty() {
                    break;
                }
            }
            let mut subtitle =
                template.subtitle.as_deref().map(|subtitle| resolver.resolve(subtitle, context)).unwrap_or_default();

            if prepend_label {
                title = format!("{POSTPONED_LABEL}{title}");
                if !subtitle.is_empty() {
                    subtitle = format!("{POSTPONED_LABEL}{subtitle}");
                }
                if !description.is_empty() {
                    description = format!("{POSTPONED_LABEL}{description}");
                }
            }

            let icon = template
                .art_url
                .as_deref()
                .filter(|art| !art.trim().is_empty())
                .map(|art| resolver.resolve_art(art, context))
                .filter(|icon| !icon.trim().is_empty());

            let categories = self
                .config
                .xmltv_categories
                .iter()
                .map(
                    |category| {
                        if category.contains('{') {
                            resolver.resolve(category, context)
                        } else {
                            category.clone()
                        }
                    },
                )
                .collect();

            programmes.push(Programme {
                channel_id: channel_id.to_string(),
                start,
                stop,
                title,
                subtitle: (!subtitle.is_empty()).then_some(subtitle),
                description: (!description.is_empty()).then_some(description),
                categories,
                icon,
                is_live: false,
                is_new: false,
            });
        }
        programmes
    }

    /// Selects the register's template, applying condition rows per field.
    #[must_use]
    pub fn select_register_template(
        &self,
        filler_type: FillerType,
        context: &TemplateContext,
        is_offseason: bool,
    ) -> FillerTemplate {
        let (base, rows, reference) = match filler_type {
            FillerType::Pregame => {
                (&self.config.pregame_template, &self.config.pregame_rows, context.next_game.as_ref())
            }
            FillerType::Postgame => {
                (&self.config.postgame_template, &self.config.postgame_rows, context.last_game.as_ref())
            }
            FillerType::Idle => {
                if is_offseason && self.config.idle_offseason.enabled() {
                    return offseason_template(&self.config.idle_template, &self.config.idle_offseason);
                }
                (&self.config.idle_template, &self.config.idle_rows, context.last_game.as_ref())
            }
        };
        if rows.is_empty() {
            return base.clone();
        }
        let (selection, runner_ups) = ConditionSelector::new().select_filler_fields(rows, Some(context), reference);
        if selection.fields.is_empty() {
            return base.clone();
        }
        let description_selected = selection.fields.contains_key("description");
        let description = selection.fields.get("description").cloned().or_else(|| base.description.clone());
        let mut fallbacks = if description_selected { runner_ups } else { Vec::new() };
        if description_selected {
            if let Some(base_description) = base.description.as_deref().filter(|value| !value.is_empty()) {
                fallbacks.push(base_description.to_string());
            }
        }
        fallbacks.extend(base.description_fallbacks.iter().cloned());
        FillerTemplate {
            title: selection.fields.get("title").cloned().unwrap_or_else(|| base.title.clone()),
            subtitle: selection.fields.get("subtitle").cloned().or_else(|| base.subtitle.clone()),
            description,
            art_url: base.art_url.clone(),
            description_fallbacks: fallbacks,
        }
    }

    fn estimate_end(&self, event: &Event, tz: &Tz) -> i64 {
        event_end_unix(event, self.options.duration(&event.sport), tz)
    }

    fn build_context(
        &self,
        team_config: &TeamChannelContext,
        team_stats: Option<&TeamStats>,
        next_event: Option<&Event>,
        last_event: Option<&Event>,
        framed_event: Option<&Event>,
    ) -> TemplateContext {
        let mut config = team_config.clone();
        if let Some(framed) = framed_event.filter(|event| !event.league.is_empty() && event.league != config.league) {
            let primary = config.soccer_primary_league_id.clone().unwrap_or_else(|| config.league.clone());
            config.soccer_primary_league_id = Some(primary);
            config.league = framed.league.clone();
        }
        TemplateContext {
            game_context: None,
            next_game: next_event.map(|event| self.game_context(event, &config.team_id)),
            last_game: last_event.map(|event| self.game_context(event, &config.team_id)),
            team_config: config,
            team_stats: team_stats.cloned(),
            ..TemplateContext::default()
        }
    }

    fn game_context(&self, event: &Event, team_id: &str) -> GameContext {
        let mut game = game_context(event, team_id);
        game.opponent_stats =
            game.opponent.as_ref().and_then(|opponent| self.options.stats_by_team.get(&opponent.id).cloned());
        game
    }

    /// The unix end of one event, for callers building their own day windows.
    #[must_use]
    pub fn event_end(&self, event: &Event, tz: &Tz) -> i64 { self.estimate_end(event, tz) }
}

fn game_context(event: &Event, team_id: &str) -> GameContext {
    let is_home = event.home.id == team_id;
    let (team, opponent) = if is_home { (&event.home, &event.away) } else { (&event.away, &event.home) };
    GameContext {
        event: Some(event.clone()),
        is_home,
        team: Some(team.clone()),
        opponent: Some(opponent.clone()),
        ..GameContext::default()
    }
}

fn offseason_template(base: &FillerTemplate, offseason: &crate::templates::OffseasonTemplate) -> FillerTemplate {
    let pick = |enabled: bool, value: &Option<String>, fallback: &Option<String>| {
        if enabled {
            match value.as_deref().filter(|value| !value.is_empty()) {
                Some(value) => Some(value.to_string()),
                None => fallback.clone(),
            }
        } else {
            fallback.clone()
        }
    };
    FillerTemplate {
        title: pick(offseason.title_enabled, &offseason.title, &Some(base.title.clone())).unwrap_or_default(),
        subtitle: pick(offseason.subtitle_enabled, &offseason.subtitle, &base.subtitle),
        description: pick(offseason.description_enabled, &offseason.description, &base.description),
        art_url: base.art_url.clone(),
        description_fallbacks: Vec::new(),
    }
}

/// A row builder for tests and callers.
#[must_use]
pub fn row(condition: &str, priority: i64, template: &str) -> ConditionRow {
    ConditionRow {
        condition: Some(condition.to_string()),
        priority,
        template: template.to_string(),
        ..ConditionRow::default()
    }
}

/// One day's worth of team filler input.
#[derive(Debug, Clone, Copy)]
pub struct DayRequest<'a> {
    pub tz: &'a Tz,
    pub date: NaiveDate,
    pub events: &'a [Event],
    pub channel_id: &'a str,
    pub team_config: &'a TeamChannelContext,
    pub team_stats: Option<&'a TeamStats>,
    pub epg_start: i64,
}

/// The team from a schedule, when the caller only has an id and name.
#[must_use]
pub fn channel_context(team: &Team, league: &str) -> TeamChannelContext {
    TeamChannelContext {
        team_id: team.id.clone(),
        league: league.to_string(),
        sport: team.sport.clone(),
        team_name: team.name.clone(),
        team_abbrev: Some(team.abbreviation.clone()),
        team_short_name: Some(team.short_name.clone()),
        ..TeamChannelContext::default()
    }
}

/// `NaiveDateTime` helper for callers working in local wall time.
#[must_use]
pub fn local_time(date: NaiveDate, hour: u32) -> Option<NaiveDateTime> { date.and_hms_opt(hour, 0, 0) }
