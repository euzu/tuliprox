//! Pregame, postgame and idle filler programmes.
//!
//! Filler fills the gaps between a channel's events. Programmes align to
//! six-hour blocks (00/06/12/18) in the configured timezone, a game crossing
//! midnight hands the next day its postgame, and a day with no game gets idle
//! content (or the offseason register when no future game exists).

pub mod event;
pub mod team;

#[cfg(test)]
#[path = "behaviour.rs"]
mod behaviour;

pub mod time_blocks;

use crate::{
    model::{Event, StatusState},
    templates::{
        context::RenderSettings,
        model::{FillerTemplate, OffseasonTemplate, Template},
        naming::MatchupOrder,
    },
};
use std::collections::BTreeMap;

/// Prepended to filler text for a postponed event.
pub const POSTPONED_LABEL: &str = "Postponed: ";

/// Which register a filler programme comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillerType {
    Pregame,
    Postgame,
    Idle,
}

impl FillerType {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pregame => "pregame",
            Self::Postgame => "postgame",
            Self::Idle => "idle",
        }
    }
}

/// What fills the gap when a game crosses midnight and no game follows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MidnightCrossover {
    /// Continue the postgame until the game ends, then idle.
    #[default]
    Postgame,
    /// Skip straight to idle when the new day starts.
    Idle,
}

/// One programme a filler register produced. Times are UTC unix seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Programme {
    pub channel_id: String,
    pub start: i64,
    pub stop: i64,
    pub title: String,
    pub subtitle: Option<String>,
    pub description: Option<String>,
    pub categories: Vec<String>,
    pub icon: Option<String>,
    pub is_live: bool,
    pub is_new: bool,
}

/// Configuration of the team-channel filler registers.
#[derive(Debug, Clone, PartialEq)]
pub struct FillerConfig {
    pub pregame_enabled: bool,
    pub pregame_template: FillerTemplate,
    pub postgame_enabled: bool,
    pub postgame_template: FillerTemplate,
    pub idle_enabled: bool,
    pub idle_template: FillerTemplate,
    pub idle_offseason: OffseasonTemplate,
    pub pregame_rows: Vec<crate::templates::ConditionRow>,
    pub postgame_rows: Vec<crate::templates::ConditionRow>,
    pub idle_rows: Vec<crate::templates::ConditionRow>,
    /// Categories applied to filler programmes only.
    pub xmltv_categories: Vec<String>,
}

impl Default for FillerConfig {
    fn default() -> Self {
        Self {
            pregame_enabled: true,
            pregame_template: FillerTemplate { title: String::new(), ..FillerTemplate::default() },
            postgame_enabled: true,
            postgame_template: FillerTemplate { title: String::new(), ..FillerTemplate::default() },
            idle_enabled: true,
            idle_template: FillerTemplate { title: String::new(), ..FillerTemplate::default() },
            idle_offseason: OffseasonTemplate::default(),
            pregame_rows: Vec::new(),
            postgame_rows: Vec::new(),
            idle_rows: Vec::new(),
            xmltv_categories: Vec::new(),
        }
    }
}

impl FillerConfig {
    /// Reads the registers out of a stored template.
    #[must_use]
    pub fn from_template(template: &Template) -> Self {
        Self {
            pregame_enabled: template.pregame_enabled,
            pregame_template: template.pregame_fallback.clone(),
            postgame_enabled: template.postgame_enabled,
            postgame_template: template.postgame_fallback.clone(),
            idle_enabled: template.idle_enabled,
            idle_template: template.idle_content.clone(),
            idle_offseason: template.idle_offseason.clone(),
            pregame_rows: template.pregame_conditional_rows.clone(),
            postgame_rows: template.postgame_conditional_rows.clone(),
            idle_rows: template.idle_conditional_rows.clone(),
            xmltv_categories: template.xmltv_filler_categories.clone(),
        }
    }
}

/// Options for team-channel filler generation.
#[derive(Debug, Clone, PartialEq)]
pub struct FillerOptions {
    pub output_days_ahead: u32,
    pub lookback_hours: i64,
    /// IANA timezone name; empty reads as UTC.
    pub epg_timezone: String,
    pub midnight_crossover_mode: MidnightCrossover,
    /// Sport code to usual duration in hours.
    pub sport_durations: BTreeMap<String, f64>,
    /// Season statistics per provider team id, for the opponent variables.
    pub stats_by_team: BTreeMap<String, crate::model::TeamStats>,
    pub default_duration: f64,
    /// Minutes before an event the pregame filler reaches back; `0` fills the
    /// whole create-to-start window.
    pub pregame_buffer_minutes: i64,
    /// Minutes after an event the postgame filler reaches forward; `0` fills the
    /// whole end-to-delete window.
    pub postgame_buffer_minutes: i64,
    pub prepend_postponed_label: bool,
    /// UTC unix seconds of the run's "now".
    pub now_unix: i64,
    pub art_base_url: String,
    pub matchup_order: MatchupOrder,
    pub time_format_24h: bool,
    pub show_timezone: bool,
}

impl Default for FillerOptions {
    fn default() -> Self {
        Self {
            output_days_ahead: 14,
            lookback_hours: 6,
            epg_timezone: "America/New_York".to_string(),
            midnight_crossover_mode: MidnightCrossover::Postgame,
            sport_durations: BTreeMap::new(),
            stats_by_team: BTreeMap::new(),
            default_duration: crate::model::DEFAULT_DURATION_HOURS,
            pregame_buffer_minutes: 0,
            postgame_buffer_minutes: 0,
            prepend_postponed_label: true,
            now_unix: 0,
            art_base_url: String::new(),
            matchup_order: MatchupOrder::Auto,
            time_format_24h: false,
            show_timezone: true,
        }
    }
}

impl FillerOptions {
    /// The timezone the guide uses.
    #[must_use]
    pub fn timezone(&self) -> chrono_tz::Tz {
        crate::time::resolve_tz(&self.epg_timezone).unwrap_or(chrono_tz::Tz::UTC)
    }

    /// Render settings derived from these options.
    #[must_use]
    pub fn render_settings(&self) -> RenderSettings {
        RenderSettings {
            timezone: self.timezone(),
            now_unix: self.now_unix,
            matchup_order: self.matchup_order,
            art_base_url: self.art_base_url.clone(),
            time_format_24h: self.time_format_24h,
            show_timezone: self.show_timezone,
        }
    }

    /// How long `sport` usually runs.
    #[must_use]
    pub fn duration(&self, sport: &str) -> f64 { sport_duration(sport, &self.sport_durations, self.default_duration) }
}

/// Duration lookup: an explicit sport override wins; an empty table reads the
/// stored per-sport defaults; otherwise the caller's default applies.
#[must_use]
pub fn sport_duration(sport: &str, durations: &BTreeMap<String, f64>, default: f64) -> f64 {
    let key = sport.trim().to_ascii_lowercase();
    if let Some(duration) = durations.get(&key) {
        return *duration;
    }
    if durations.is_empty() {
        crate::model::sport_duration_hours(sport)
    } else {
        default
    }
}

/// Whether an event is postponed.
#[must_use]
pub fn is_event_postponed(event: &Event) -> bool { event.status.state == StatusState::Postponed }

/// When an event plausibly ends. A game with no announced start time runs to
/// the next local midnight.
#[must_use]
pub fn event_end_unix(event: &Event, duration_hours: f64, tz: &chrono_tz::Tz) -> i64 {
    if event.time_tbd {
        if let Some(date) = crate::time::local_date(tz, event.start_unix) {
            if let Some(next) = crate::time::shift(date, 1) {
                if let Some(end) = crate::time::day_start_unix(tz, next) {
                    return end;
                }
            }
        }
    }
    event.start_unix.saturating_add((duration_hours * 3600.0) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team};

    #[test]
    fn durations_come_from_the_table_or_the_override() {
        let mut options = FillerOptions::default();
        assert_eq!(options.duration("soccer"), 2.5);
        assert_eq!(options.duration("unknown"), 3.0);
        options.sport_durations.insert("soccer".into(), 2.0);
        assert_eq!(options.duration("soccer"), 2.0);
        options.sport_durations.insert("other".into(), 1.0);
        assert_eq!(options.duration("unknown"), 3.0);
    }

    #[test]
    fn an_unannounced_time_runs_to_the_next_midnight() {
        let mut ev = event(
            team("1", "A", "A", "A", "nfl", "football"),
            team("2", "B", "B", "B", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        ev.time_tbd = true;
        let utc = chrono_tz::Tz::UTC;
        let end = event_end_unix(&ev, 3.0, &utc);
        assert_eq!(end, 1_800_057_600);
    }

    #[test]
    fn postponed_events_are_recognised() {
        let mut ev = event(
            team("1", "A", "A", "A", "nfl", "football"),
            team("2", "B", "B", "B", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        assert!(!is_event_postponed(&ev));
        ev.status.state = StatusState::Postponed;
        assert!(is_event_postponed(&ev));
    }
}
