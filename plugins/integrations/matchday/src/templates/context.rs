//! Typed context for template resolution.
//!
//! A [`GameContext`] wraps one event from the perspective of the channel's
//! team. A [`TemplateContext`] holds up to three game contexts (current,
//! next, last) plus team-level configuration and statistics.

use crate::model::{Odds, Team, TeamStats};
use std::collections::BTreeMap;

/// One game, from one team's perspective.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GameContext {
    pub event: Option<crate::model::Event>,
    /// True when the channel's team is the home side.
    pub is_home: bool,
    /// "Our team" in this game.
    pub team: Option<Team>,
    /// The other side.
    pub opponent: Option<Team>,
    pub opponent_stats: Option<TeamStats>,
    pub odds: Option<Odds>,
    /// Combat card segment or racing session code of this channel.
    pub card_segment: Option<String>,
}

impl GameContext {
    /// A context for `event` with no team perspective (event channels).
    #[must_use]
    pub fn event(event: crate::model::Event) -> Self { Self { event: Some(event), is_home: true, ..Self::default() } }

    /// The event's home team, when there is an event.
    #[must_use]
    pub fn home_team(&self) -> Option<&Team> { self.event.as_ref().map(|event| &event.home) }

    /// The event's away team, when there is an event.
    #[must_use]
    pub fn away_team(&self) -> Option<&Team> { self.event.as_ref().map(|event| &event.away) }
}

/// The channel's team, as configured at channel creation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamChannelContext {
    pub team_id: String,
    pub league: String,
    pub sport: String,
    pub team_name: String,
    pub team_abbrev: Option<String>,
    pub team_short_name: Option<String>,
    pub team_logo_url: Option<String>,
    pub league_name: Option<String>,
    pub channel_id: Option<String>,
    /// The team's home competition when it plays in several (soccer).
    pub soccer_primary_league: Option<String>,
    pub soccer_primary_league_id: Option<String>,
}

/// Everything one resolution pass can read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TemplateContext {
    /// The current game (base variables). `None` for filler programmes.
    pub game_context: Option<GameContext>,
    pub team_config: TeamChannelContext,
    pub team_stats: Option<TeamStats>,
    pub team: Option<Team>,
    /// The next scheduled game (`.next`).
    pub next_game: Option<GameContext>,
    /// The last completed game (`.last`).
    pub last_game: Option<GameContext>,
    /// The team whose broadcast feed this channel carries.
    pub feed_team: Option<Team>,
    /// Values injected at resolution time, overriding extractors.
    pub extra_vars: BTreeMap<String, String>,
}

impl TemplateContext {
    /// A context with no game and no team configuration.
    #[must_use]
    pub fn empty() -> Self { Self::default() }

    /// The channel's team id, empty when unconfigured.
    #[must_use]
    pub fn team_id(&self) -> &str { &self.team_config.team_id }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_empty_not_missing() {
        let ctx = TemplateContext::empty();
        assert!(ctx.game_context.is_none());
        assert_eq!(ctx.team_id(), "");
        assert!(ctx.extra_vars.is_empty());
    }
}

/// How rendered dates, times and matchup order are produced.
///
/// Time is a parameter, never read from a clock: the caller passes the run's
/// `now` and the configured timezone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderSettings {
    /// Timezone that dates and times render in.
    pub timezone: chrono_tz::Tz,
    /// UTC unix seconds of "now".
    pub now_unix: i64,
    /// 24-hour clock when true, 12-hour clock otherwise.
    pub time_format_24h: bool,
    /// Append the timezone abbreviation to rendered times.
    pub show_timezone: bool,
    /// Matchup ordering mode.
    pub matchup_order: crate::templates::naming::MatchupOrder,
    /// Base URL prefixed to relative art paths.
    pub art_base_url: String,
}

impl Default for RenderSettings {
    fn default() -> Self {
        Self {
            timezone: chrono_tz::Tz::UTC,
            now_unix: 0,
            time_format_24h: false,
            show_timezone: true,
            matchup_order: crate::templates::naming::MatchupOrder::Auto,
            art_base_url: String::new(),
        }
    }
}
