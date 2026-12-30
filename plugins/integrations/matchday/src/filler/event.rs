//! Event-channel filler: pregame and postgame around one event.

use super::{
    event_end_unix, is_event_postponed, sport_duration, time_blocks::filler_chunks_unix, FillerType, Programme,
    POSTPONED_LABEL,
};
use crate::{
    model::{Event, Odds, TeamStats},
    templates::{
        conditions::ConditionRow,
        context::{GameContext, TeamChannelContext, TemplateContext},
        model::{FillerTemplate, Template},
        naming::MatchupOrder,
        resolver::TemplateResolver,
    },
};
use chrono_tz::Tz;

/// Configuration of the event-channel filler registers.
#[derive(Debug, Clone, PartialEq)]
pub struct EventFillerConfig {
    pub pregame_enabled: bool,
    pub pregame_template: FillerTemplate,
    pub postgame_enabled: bool,
    pub postgame_template: FillerTemplate,
    pub pregame_rows: Vec<ConditionRow>,
    pub postgame_rows: Vec<ConditionRow>,
    /// Categories applied to filler programmes only.
    pub xmltv_categories: Vec<String>,
}

impl Default for EventFillerConfig {
    fn default() -> Self {
        Self {
            pregame_enabled: true,
            pregame_template: FillerTemplate { title: String::new(), ..FillerTemplate::default() },
            postgame_enabled: true,
            postgame_template: FillerTemplate { title: String::new(), ..FillerTemplate::default() },
            pregame_rows: Vec::new(),
            postgame_rows: Vec::new(),
            xmltv_categories: Vec::new(),
        }
    }
}

impl EventFillerConfig {
    /// Reads the registers out of a stored template.
    #[must_use]
    pub fn from_template(template: &Template) -> Self {
        Self {
            pregame_enabled: template.pregame_enabled,
            pregame_template: template.pregame_fallback.clone(),
            postgame_enabled: template.postgame_enabled,
            postgame_template: template.postgame_fallback.clone(),
            pregame_rows: template.pregame_conditional_rows.clone(),
            postgame_rows: template.postgame_conditional_rows.clone(),
            xmltv_categories: template.xmltv_filler_categories.clone(),
        }
    }
}

/// Options for event-channel filler generation.
#[derive(Debug, Clone, PartialEq)]
pub struct EventFillerOptions {
    /// Start of the guide window; defaults to `now_unix`.
    pub epg_start_unix: Option<i64>,
    /// End of the guide window; defaults to the event end plus the buffer.
    pub epg_end_unix: Option<i64>,
    pub epg_timezone: String,
    pub sport_durations: std::collections::BTreeMap<String, f64>,
    pub default_duration: f64,
    /// Hours of postgame filler after the event.
    pub postgame_buffer_hours: f64,
    /// Known end of the event (a fight card's last segment).
    pub event_end_override_unix: Option<i64>,
    pub prepend_postponed_label: bool,
    /// UTC unix seconds of the run's "now".
    pub now_unix: i64,
    pub art_base_url: String,
    pub matchup_order: MatchupOrder,
    pub time_format_24h: bool,
    pub show_timezone: bool,
}

impl Default for EventFillerOptions {
    fn default() -> Self {
        Self {
            epg_start_unix: None,
            epg_end_unix: None,
            epg_timezone: "America/New_York".to_string(),
            sport_durations: std::collections::BTreeMap::new(),
            default_duration: crate::model::DEFAULT_DURATION_HOURS,
            postgame_buffer_hours: 24.0,
            event_end_override_unix: None,
            prepend_postponed_label: true,
            now_unix: 0,
            art_base_url: String::new(),
            matchup_order: MatchupOrder::Auto,
            time_format_24h: false,
            show_timezone: true,
        }
    }
}

impl EventFillerOptions {
    /// The timezone the guide uses.
    #[must_use]
    pub fn timezone(&self) -> Tz { crate::time::resolve_tz(&self.epg_timezone).unwrap_or(Tz::UTC) }

    fn duration(&self, sport: &str) -> f64 { sport_duration(sport, &self.sport_durations, self.default_duration) }

    fn render_settings(&self) -> crate::templates::context::RenderSettings {
        crate::templates::context::RenderSettings {
            timezone: self.timezone(),
            now_unix: self.now_unix,
            matchup_order: self.matchup_order,
            art_base_url: self.art_base_url.clone(),
            time_format_24h: self.time_format_24h,
            show_timezone: self.show_timezone,
        }
    }
}

/// The per-channel data an event's filler renders from.
#[derive(Debug, Clone, Copy, Default)]
pub struct EventFillerInput<'a> {
    pub home_stats: Option<&'a TeamStats>,
    pub away_stats: Option<&'a TeamStats>,
    pub odds: Option<&'a Odds>,
    /// The card segment or racing session this channel carries.
    pub card_segment: Option<&'a str>,
    /// The channel's `{exception_keyword}` value.
    pub exception_keyword: Option<&'a str>,
}

/// Filler counts by register.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventFillerResult {
    pub programmes: Vec<Programme>,
    pub pregame_count: usize,
    pub postgame_count: usize,
}

/// Generates event-channel filler.
#[derive(Debug, Clone, Default)]
pub struct EventFillerGenerator {
    config: EventFillerConfig,
    options: EventFillerOptions,
}

impl EventFillerGenerator {
    /// A generator with the given configuration.
    #[must_use]
    pub fn new(config: EventFillerConfig, options: EventFillerOptions) -> Self { Self { config, options } }

    /// Generates pregame and postgame filler for one event.
    #[must_use]
    pub fn generate(&self, event: &Event, channel_id: &str, input: EventFillerInput<'_>) -> Vec<Programme> {
        self.generate_with_counts(event, channel_id, input).programmes
    }

    /// Generates filler with separate pregame/postgame counts.
    #[must_use]
    pub fn generate_with_counts(
        &self,
        event: &Event,
        channel_id: &str,
        input: EventFillerInput<'_>,
    ) -> EventFillerResult {
        let tz = self.options.timezone();
        let event_end = self
            .options
            .event_end_override_unix
            .unwrap_or_else(|| event_end_unix(event, self.options.duration(&event.sport), &tz));
        let epg_start = self.options.epg_start_unix.unwrap_or(self.options.now_unix);
        let epg_end = self
            .options
            .epg_end_unix
            .unwrap_or_else(|| event_end.saturating_add((self.options.postgame_buffer_hours * 3600.0) as i64));

        let context = self.build_context(event, input);
        let mut result = EventFillerResult::default();

        if self.config.pregame_enabled && epg_start < event.start_unix {
            let template =
                self.select_register_template(&self.config.pregame_template, &self.config.pregame_rows, &context);
            let programmes =
                self.create_programmes(&tz, epg_start, event.start_unix, &template, &context, channel_id, event);
            result.pregame_count = programmes.len();
            result.programmes.extend(programmes);
        }

        if self.config.postgame_enabled && event_end < epg_end {
            let template =
                self.select_register_template(&self.config.postgame_template, &self.config.postgame_rows, &context);
            let programmes = self.create_programmes(&tz, event_end, epg_end, &template, &context, channel_id, event);
            result.postgame_count = programmes.len();
            result.programmes.extend(programmes);
        }
        result
    }

    fn build_context(&self, event: &Event, input: EventFillerInput<'_>) -> TemplateContext {
        let team_config = TeamChannelContext {
            team_id: event.home.id.clone(),
            league: event.league.clone(),
            sport: event.sport.clone(),
            team_name: event.home.name.clone(),
            team_abbrev: Some(event.home.abbreviation.clone()),
            team_short_name: Some(event.home.short_name.clone()),
            ..TeamChannelContext::default()
        };
        let game = GameContext {
            event: Some(event.clone()),
            is_home: true,
            team: Some(event.home.clone()),
            opponent: Some(event.away.clone()),
            opponent_stats: input.away_stats.cloned(),
            odds: input.odds.cloned(),
            card_segment: input.card_segment.map(str::to_string),
        };
        let mut extra_vars = std::collections::BTreeMap::new();
        extra_vars.insert("exception_keyword".to_string(), input.exception_keyword.unwrap_or("").to_string());
        TemplateContext {
            game_context: Some(game),
            team_config,
            team_stats: input.home_stats.cloned(),
            team: Some(event.home.clone()),
            extra_vars,
            ..TemplateContext::default()
        }
    }

    fn select_register_template(
        &self,
        base: &FillerTemplate,
        rows: &[ConditionRow],
        context: &TemplateContext,
    ) -> FillerTemplate {
        if rows.is_empty() {
            return base.clone();
        }
        let (selection, runner_ups) = crate::templates::ConditionSelector::new().select_filler_fields(
            rows,
            Some(context),
            context.game_context.as_ref(),
        );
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

    #[allow(clippy::too_many_arguments)]
    fn create_programmes(
        &self,
        tz: &Tz,
        start_unix: i64,
        end_unix: i64,
        template: &FillerTemplate,
        context: &TemplateContext,
        channel_id: &str,
        event: &Event,
    ) -> Vec<Programme> {
        // The blocks align to the guide's local clock, not UTC: a 12:00 local
        // pregame run splits at 18:00 local whatever the zone offset.
        let chunks = filler_chunks_unix(tz, start_unix, end_unix);
        if chunks.is_empty() {
            return Vec::new();
        }
        let resolver = TemplateResolver::new(self.options.render_settings());
        let _variables = resolver.build_variables(context);
        let prepend_label = self.options.prepend_postponed_label && is_event_postponed(event);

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
                .map(|category| {
                    if category.contains('{') {
                        title_case_words(&resolver.resolve(category, context))
                    } else {
                        title_case_words(category)
                    }
                })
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
}

fn title_case_words(value: &str) -> String {
    value
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The filler type names an event programme can carry.
#[must_use]
pub fn filler_name(kind: FillerType) -> &'static str { kind.as_str() }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team};

    const ET: &str = "America/New_York";

    fn game(start_unix: i64) -> Event {
        let home = team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball");
        let away = team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball");
        event(home, away, "nba", "basketball", start_unix)
    }

    fn options(tz: &str, epg_start_unix: i64, now_unix: i64) -> EventFillerOptions {
        EventFillerOptions {
            epg_start_unix: Some(epg_start_unix),
            epg_timezone: tz.to_string(),
            default_duration: 2.5,
            now_unix,
            ..EventFillerOptions::default()
        }
    }

    fn local_hms(unix: i64, tz: &str) -> String {
        let zone: chrono_tz::Tz = tz.parse().expect("a valid zone");
        chrono::DateTime::from_timestamp(unix, 0)
            .map(|instant| instant.with_timezone(&zone).format("%H:%M").to_string())
            .unwrap_or_default()
    }

    #[test]
    fn pregame_blocks_align_to_local_six_hour_boundaries() {
        // 2026-02-15 12:00 EST.
        let noon: i64 = 1_771_174_800;
        // Kickoff 19:05 local: the pregame run 12:00 -> 19:05 splits at 18:00 local.
        let kickoff = noon + 7 * 3600 + 5 * 60;
        let generator = EventFillerGenerator::new(EventFillerConfig::default(), options(ET, noon, noon));
        let result = generator.generate_with_counts(&game(kickoff), "ch1", EventFillerInput::default());

        for p in &result.programmes {
            eprintln!("{} -> {} ({})", local_hms(p.start, ET), local_hms(p.stop, ET), p.title);
        }
        assert!(result.pregame_count >= 2, "the pregame run crosses the 18:00 local block");
        let pregame: Vec<(i64, i64)> =
            result.programmes.iter().take(result.pregame_count).map(|p| (p.start, p.stop)).collect();
        assert_eq!(pregame[0].0, noon);
        assert_eq!(local_hms(pregame[0].0, ET), "12:00");
        assert_eq!(local_hms(pregame[0].1, ET), "18:00", "the first pregame block ends at 18:00 local");
        assert_eq!(pregame[1].0, pregame[0].1);
        assert_eq!(pregame[1].1, kickoff, "the second block runs to kickoff");
    }

    #[test]
    fn a_pregame_span_inside_the_fall_back_hour_keeps_its_bounds() {
        // 2026-11-01 is the US fall-back day. 05:30Z is 01:30 EDT, 06:15Z is
        // 01:15 EST: the local wall clock runs backwards inside the span.
        let start: i64 = 1_793_511_000;
        let end: i64 = 1_793_513_700;
        let generator = EventFillerGenerator::new(EventFillerConfig::default(), options(ET, start, start));
        let result = generator.generate_with_counts(&game(end), "ch1", EventFillerInput::default());
        let pregame: Vec<(i64, i64)> = result
            .programmes
            .iter()
            .take(result.pregame_count)
            .map(|programme| (programme.start, programme.stop))
            .collect();
        assert_eq!(pregame, vec![(start, end)], "the span keeps its length and its bounds");
    }

    #[test]
    fn a_pregame_span_across_the_fall_back_hour_ends_at_the_kickoff() {
        // 04:00Z is midnight EDT, 06:30Z is 01:30 EST on the fall-back day.
        let start: i64 = 1_793_505_600;
        let kickoff: i64 = 1_793_514_600;
        let generator = EventFillerGenerator::new(EventFillerConfig::default(), options(ET, start, start));
        let result = generator.generate_with_counts(&game(kickoff), "ch1", EventFillerInput::default());
        let pregame: Vec<(i64, i64)> = result
            .programmes
            .iter()
            .take(result.pregame_count)
            .map(|programme| (programme.start, programme.stop))
            .collect();
        assert_eq!(pregame, vec![(start, kickoff)], "the block ends at the kickoff, not an hour early");
    }

    #[test]
    fn a_fall_back_day_produces_increasing_non_overlapping_blocks() {
        // 2026-11-01 is the US fall-back day: 01:00-02:00 local happens twice.
        // Kickoff 16:05 EST = 21:05Z; pregame from 00:00 local.
        let midnight = 1_793_505_600; // 2026-11-01T04:00:00Z, 00:00 EDT
        let kickoff = 1_793_567_100; // 2026-11-01T21:05:00Z, 16:05 EST
        let generator = EventFillerGenerator::new(EventFillerConfig::default(), options(ET, midnight, midnight));
        let result = generator.generate_with_counts(&game(kickoff), "ch1", EventFillerInput::default());

        let mut previous_stop = i64::MIN;
        for programme in &result.programmes {
            assert!(programme.start >= previous_stop, "no block overlaps the one before it");
            assert!(programme.stop > programme.start, "every block has a positive length");
            previous_stop = programme.stop;
        }
        assert_eq!(result.programmes.first().map(|p| p.start), Some(midnight));
        // Every pregame block but the last ends on a 00/06/12/18 local boundary.
        for programme in result.programmes.iter().take(result.pregame_count.saturating_sub(1)) {
            let hour = local_hms(programme.stop, ET);
            assert!(
                matches!(hour.as_str(), "00:00" | "06:00" | "12:00" | "18:00"),
                "the block ends on a local boundary, got {hour}"
            );
        }
        let total: i64 =
            result.programmes.iter().take(result.pregame_count).map(|programme| programme.stop - programme.start).sum();
        assert_eq!(total, kickoff - midnight, "the blocks cover the whole pregame run exactly once");
    }
}
