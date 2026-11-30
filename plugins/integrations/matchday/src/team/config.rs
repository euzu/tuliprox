//! The configured team channels and the team identity resolution.
//!
//! A `teams` entry names a league and a team, either by its provider id or by
//! the name, short name or abbreviation the cached team list carries. A channel
//! id may be set explicitly; otherwise it is rendered from `channel_id_format`.
//!
//! The defaults are the generation window of a team guide: a 30-day schedule
//! lookahead, 14 days of programmes ahead and a 6-hour lookback. Final games of
//! today stay in the guide; a game of an earlier day is gone.

use crate::model::{Event, Team};

/// How a configured team is published.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TeamMode {
    /// Only the guide channel and its programmes; the user's own playlist
    /// channel references the guide id.
    #[default]
    Guide,
    /// A managed channel carrying the team's matched game streams, plus the
    /// guide channel.
    Managed,
}

impl TeamMode {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Guide => "guide",
            Self::Managed => "managed",
        }
    }

    /// Parses a configured mode; an unknown value is `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "guide" | "" => Some(Self::Guide),
            "managed" => Some(Self::Managed),
            _ => None,
        }
    }
}

/// When a managed team channel exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TeamLifecycle {
    /// The channel is wanted at all times.
    #[default]
    Persistent,
    /// The channel is wanted while a game starts inside the team schedule
    /// lookahead.
    InSeason,
    /// The channel is wanted while a game sits inside its event-channel
    /// lifecycle window.
    GameDays,
}

impl TeamLifecycle {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Persistent => "persistent",
            Self::InSeason => "in_season",
            Self::GameDays => "game_days",
        }
    }

    /// Parses a configured lifecycle; an unknown value is `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "persistent" | "" => Some(Self::Persistent),
            "in_season" | "in-season" | "inseason" => Some(Self::InSeason),
            "game_days" | "game-days" | "gamedays" => Some(Self::GameDays),
            _ => None,
        }
    }
}

/// One configured team channel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamSettings {
    /// The league code the team plays in (`nfl`, `eng.1`).
    pub league: String,
    /// The provider team id, or a name/abbreviation the cached team list resolves.
    pub team: String,
    /// A channel id set by hand; `None` renders it from `channel_id_format`.
    pub channel_id: Option<String>,
    pub mode: TeamMode,
    pub lifecycle: TeamLifecycle,
    /// The team template's name; `None` uses the starter for the sport.
    pub template: Option<String>,
}

/// The generation window of a team guide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TeamParams {
    /// Days of schedule to keep, which decide `.next` and the season verdict.
    pub schedule_days_ahead: u32,
    /// Days of programmes to write ahead of today.
    pub output_days_ahead: u32,
    /// Hours of finished games to keep before now.
    pub lookback_hours: i64,
    /// Whether a game finished today keeps its programme.
    pub include_final_events: bool,
}

/// The narrowest and widest schedule lookahead.
pub const MIN_SCHEDULE_DAYS_AHEAD: u32 = 1;
pub const MAX_SCHEDULE_DAYS_AHEAD: u32 = 365;
/// The narrowest and widest programme window.
pub const MIN_OUTPUT_DAYS_AHEAD: u32 = 1;
pub const MAX_OUTPUT_DAYS_AHEAD: u32 = 60;
/// The widest lookback, in hours.
pub const MAX_LOOKBACK_HOURS: i64 = 24 * 7;

impl Default for TeamParams {
    fn default() -> Self {
        Self { schedule_days_ahead: 30, output_days_ahead: 14, lookback_hours: 6, include_final_events: true }
    }
}

impl TeamParams {
    /// The parameters of one run: the lookahead comes from the settings, the rest
    /// are the fixed guide window.
    #[must_use]
    pub fn new(schedule_days_ahead: u32) -> Self {
        let base = Self::default();
        Self {
            schedule_days_ahead: schedule_days_ahead.clamp(MIN_SCHEDULE_DAYS_AHEAD, MAX_SCHEDULE_DAYS_AHEAD),
            ..base
        }
    }

    /// The lookahead in days as an `i64`.
    #[must_use]
    pub fn schedule_days(&self) -> i64 { i64::from(self.schedule_days_ahead) }
}

/// Resolves the `team` of a configured entry against a cached team list.
///
/// The provider id wins, then the display name, the short name and the
/// abbreviation, each compared case-insensitively; the location ("Detroit")
/// answers last. The first match in list order is returned.
#[must_use]
pub fn resolve_team<'a>(needle: &str, teams: &'a [Team]) -> Option<&'a Team> {
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    let matches = |left: &str| left.trim().eq_ignore_ascii_case(needle);
    let fields: [fn(&Team) -> &str; 5] = [
        |team| &team.id,
        |team| &team.name,
        |team| &team.short_name,
        |team| &team.abbreviation,
        |team| team.location.as_deref().unwrap_or_default(),
    ];
    for field in fields {
        if let Some(team) = teams.iter().find(|team| !field(team).trim().is_empty() && matches(field(team))) {
            return Some(team);
        }
    }
    None
}

/// Resolves the `team` of a configured entry against the competitors of a
/// schedule, for a league whose team list is not cached.
#[must_use]
pub fn resolve_in_events(needle: &str, events: &[Event]) -> Option<Team> {
    let mut home: Vec<Team> = Vec::new();
    let mut away: Vec<Team> = Vec::new();
    for event in events {
        home.push(event.home.clone());
        away.push(event.away.clone());
    }
    let teams: Vec<Team> = home.into_iter().chain(away).collect();
    resolve_team(needle, &teams).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team(id: &str, name: &str, short: &str, abbreviation: &str, location: Option<&str>) -> Team {
        Team {
            id: id.to_string(),
            provider: "espn".to_string(),
            name: name.to_string(),
            short_name: short.to_string(),
            abbreviation: abbreviation.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            location: location.map(str::to_string),
            ..Team::default()
        }
    }

    #[test]
    fn a_team_resolves_by_id_name_short_name_and_abbreviation() {
        let teams = vec![
            team("12", "Kansas City Chiefs", "Chiefs", "KC", Some("Kansas City")),
            team("8", "Detroit Lions", "Lions", "DET", Some("Detroit")),
        ];
        for needle in ["8", "detroit lions", "LIONS", "det", "Detroit"] {
            assert_eq!(resolve_team(needle, &teams).map(|team| team.id.as_str()), Some("8"), "{needle}");
        }
        assert_eq!(resolve_team(" 12 ", &teams).map(|team| team.id.as_str()), Some("12"));
        assert_eq!(resolve_team("", &teams), None);
        assert_eq!(resolve_team("bears", &teams), None);
        assert_eq!(resolve_team("det", &[]), None);
    }

    #[test]
    fn the_modes_and_lifecycles_parse_with_their_defaults() {
        assert_eq!(TeamMode::parse(""), Some(TeamMode::Guide));
        assert_eq!(TeamMode::parse(" Managed "), Some(TeamMode::Managed));
        assert_eq!(TeamMode::parse("teams"), None);
        assert_eq!(TeamLifecycle::parse(""), Some(TeamLifecycle::Persistent));
        assert_eq!(TeamLifecycle::parse("in-season"), Some(TeamLifecycle::InSeason));
        assert_eq!(TeamLifecycle::parse("game_days"), Some(TeamLifecycle::GameDays));
        assert_eq!(TeamLifecycle::parse("weekly"), None);
        assert_eq!(TeamMode::default(), TeamMode::Guide);
        assert_eq!(TeamLifecycle::default(), TeamLifecycle::Persistent);
    }

    #[test]
    fn the_parameters_are_the_team_guide_defaults() {
        let params = TeamParams::default();
        assert_eq!(params.schedule_days_ahead, 30);
        assert_eq!(params.output_days_ahead, 14);
        assert_eq!(params.lookback_hours, 6);
        assert!(params.include_final_events);
        assert_eq!(TeamParams::new(0).schedule_days_ahead, MIN_SCHEDULE_DAYS_AHEAD);
        assert_eq!(TeamParams::new(5000).schedule_days_ahead, MAX_SCHEDULE_DAYS_AHEAD);
        assert_eq!(TeamParams::new(45).schedule_days(), 45);
    }
}
