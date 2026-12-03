//! Conference and division variables.

use crate::{
    model::TeamStats,
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        variables::util,
    },
};

fn read(stats: Option<&TeamStats>, field: fn(&TeamStats) -> Option<String>) -> String {
    stats.and_then(field).unwrap_or_default()
}

fn conference(stats: &TeamStats) -> Option<String> { stats.conference.clone() }
fn conference_abbrev(stats: &TeamStats) -> Option<String> { stats.conference_abbrev.clone() }
fn division(stats: &TeamStats) -> Option<String> { stats.division.clone() }

fn own(ctx: &TemplateContext, field: fn(&TeamStats) -> Option<String>) -> String {
    read(ctx.team_stats.as_ref(), field)
}

fn opponent(game: Option<&GameContext>, field: fn(&TeamStats) -> Option<String>) -> String {
    read(game.and_then(|game| game.opponent_stats.as_ref()), field)
}

fn home(ctx: &TemplateContext, game: Option<&GameContext>, field: fn(&TeamStats) -> Option<String>) -> String {
    read(util::home_stats(ctx, game), field)
}

fn away(ctx: &TemplateContext, game: Option<&GameContext>, field: fn(&TeamStats) -> Option<String>) -> String {
    read(util::away_stats(ctx, game), field)
}

pub fn college_conference(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    own(ctx, conference)
}
pub fn college_conference_abbrev(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    own(ctx, conference_abbrev)
}
pub fn pro_conference(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    own(ctx, conference)
}
pub fn pro_conference_abbrev(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    own(ctx, conference_abbrev)
}
pub fn pro_division(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String { own(ctx, division) }

pub fn opponent_college_conference(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent(game, conference)
}
pub fn opponent_college_conference_abbrev(
    _: &TemplateContext,
    game: Option<&GameContext>,
    _: &RenderSettings,
) -> String {
    opponent(game, conference_abbrev)
}
pub fn opponent_pro_conference(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent(game, conference)
}
pub fn opponent_pro_conference_abbrev(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent(game, conference_abbrev)
}
pub fn opponent_pro_division(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent(game, division)
}

pub fn home_team_college_conference(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home(ctx, game, conference)
}
pub fn home_team_college_conference_abbrev(
    ctx: &TemplateContext,
    game: Option<&GameContext>,
    _: &RenderSettings,
) -> String {
    home(ctx, game, conference_abbrev)
}
pub fn home_team_pro_conference(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home(ctx, game, conference)
}
pub fn home_team_pro_conference_abbrev(
    ctx: &TemplateContext,
    game: Option<&GameContext>,
    _: &RenderSettings,
) -> String {
    home(ctx, game, conference_abbrev)
}
pub fn home_team_pro_division(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home(ctx, game, division)
}

pub fn away_team_college_conference(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    away(ctx, game, conference)
}
pub fn away_team_college_conference_abbrev(
    ctx: &TemplateContext,
    game: Option<&GameContext>,
    _: &RenderSettings,
) -> String {
    away(ctx, game, conference_abbrev)
}
pub fn away_team_pro_conference(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    away(ctx, game, conference)
}
pub fn away_team_pro_conference_abbrev(
    ctx: &TemplateContext,
    game: Option<&GameContext>,
    _: &RenderSettings,
) -> String {
    away(ctx, game, conference_abbrev)
}
pub fn away_team_pro_division(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    away(ctx, game, division)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, stats, team};

    #[test]
    fn conference_variables_follow_the_sides() {
        let s = RenderSettings::default();
        let mut home = stats("10-2");
        home.conference = Some("Southeastern".into());
        home.conference_abbrev = Some("SEC".into());
        home.division = Some("SEC West".into());
        let mut away = stats("8-4");
        away.conference = Some("Big Ten".into());
        away.conference_abbrev = Some("B1G".into());
        let ev = event(
            team("1", "Home", "Home", "H", "college-football", "football"),
            team("2", "Away", "Away", "A", "college-football", "football"),
            "college-football",
            "football",
            1_800_000_000,
        );
        let mut game = GameContext::event(ev);
        game.opponent_stats = Some(away);
        let game = Some(game);
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = "2".into();
        ctx.team_stats = Some(home);
        assert_eq!(college_conference(&ctx, game.as_ref(), &s), "Southeastern");
        assert_eq!(college_conference_abbrev(&ctx, game.as_ref(), &s), "SEC");
        assert_eq!(pro_division(&ctx, game.as_ref(), &s), "SEC West");
        assert_eq!(opponent_college_conference(&ctx, game.as_ref(), &s), "Big Ten");
        assert_eq!(home_team_college_conference_abbrev(&ctx, game.as_ref(), &s), "B1G");
        assert_eq!(away_team_college_conference_abbrev(&ctx, game.as_ref(), &s), "SEC");
    }
}
