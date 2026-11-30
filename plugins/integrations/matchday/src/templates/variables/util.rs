//! Shared accessors for the variable extractors.

use crate::{
    model::{Event, Team, TeamStats},
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        naming::matchup_home_first,
    },
};

/// The event of `game`.
pub fn event(game: Option<&GameContext>) -> Option<&Event> { game.and_then(|game| game.event.as_ref()) }

/// Whether the channel's team is the home side, from the event ids.
pub fn is_home(ctx: &TemplateContext, game: Option<&GameContext>) -> Option<bool> {
    let event = event(game)?;
    Some(event.home.id == ctx.team_config.team_id)
}

/// The channel's team from `game`'s event, when it takes part.
pub fn our_team<'a>(ctx: &TemplateContext, game: Option<&'a GameContext>) -> Option<&'a Team> {
    let event = event(game)?;
    if event.home.id == ctx.team_config.team_id {
        Some(&event.home)
    } else if event.away.id == ctx.team_config.team_id {
        Some(&event.away)
    } else {
        None
    }
}

/// The other side of `game`'s event, from the channel's team perspective.
pub fn opponent<'a>(ctx: &TemplateContext, game: Option<&'a GameContext>) -> Option<&'a Team> {
    let event = event(game)?;
    if event.home.id == ctx.team_config.team_id {
        Some(&event.away)
    } else {
        Some(&event.home)
    }
}

/// The two sides in the effective matchup order.
pub fn ordered_teams<'a>(game: Option<&'a GameContext>, settings: &RenderSettings) -> Option<(&'a Team, &'a Team)> {
    let event = event(game)?;
    if matchup_home_first(Some(&event.sport), settings.matchup_order) {
        Some((&event.home, &event.away))
    } else {
        Some((&event.away, &event.home))
    }
}

/// Statistics of the home side in `game`.
pub fn home_stats<'a>(ctx: &'a TemplateContext, game: Option<&'a GameContext>) -> Option<&'a TeamStats> {
    if is_home(ctx, game)? {
        ctx.team_stats.as_ref()
    } else {
        game?.opponent_stats.as_ref()
    }
}

/// Statistics of the away side in `game`.
pub fn away_stats<'a>(ctx: &'a TemplateContext, game: Option<&'a GameContext>) -> Option<&'a TeamStats> {
    if is_home(ctx, game)? {
        game?.opponent_stats.as_ref()
    } else {
        ctx.team_stats.as_ref()
    }
}

/// The abbreviation, falling back to the short then the full name for leagues
/// whose teams have none.
pub fn abbrev_or_name(team: &Team) -> String {
    if !team.abbreviation.is_empty() {
        return team.abbreviation.to_uppercase();
    }
    if !team.short_name.is_empty() {
        return team.short_name.clone();
    }
    team.name.clone()
}
