//! Rankings variables (college polls and seeds).

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    variables::util,
};

fn our_rank(ctx: &TemplateContext) -> Option<i64> { ctx.team_stats.as_ref().and_then(|stats| stats.rank) }

fn opponent_rank_value(game: Option<&GameContext>) -> Option<i64> {
    game.and_then(|game| game.opponent_stats.as_ref()).and_then(|stats| stats.rank)
}

/// The home side's rank in this game.
pub fn home_team_rank(ctx: &TemplateContext, game: Option<&GameContext>) -> Option<i64> {
    if util::is_home(ctx, game)? {
        our_rank(ctx)
    } else {
        opponent_rank_value(game)
    }
}

/// The away side's rank in this game.
pub fn away_team_rank(ctx: &TemplateContext, game: Option<&GameContext>) -> Option<i64> {
    if util::is_home(ctx, game)? {
        opponent_rank_value(game)
    } else {
        our_rank(ctx)
    }
}

pub fn team_rank(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    our_rank(ctx).map(|rank| rank.to_string()).unwrap_or_default()
}

pub fn team_rank_display(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    our_rank(ctx).map(|rank| format!("#{rank}")).unwrap_or_default()
}

pub fn opponent_rank(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent_rank_value(game).map(|rank| rank.to_string()).unwrap_or_default()
}

pub fn opponent_rank_display(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent_rank_value(game).map(|rank| format!("#{rank}")).unwrap_or_default()
}

pub fn is_ranked(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    if our_rank(ctx).is_some() {
        "true".into()
    } else {
        String::new()
    }
}

pub fn opponent_is_ranked(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if opponent_rank_value(game).is_some() {
        "true".into()
    } else {
        String::new()
    }
}

pub fn is_ranked_matchup(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if our_rank(ctx).is_some() && opponent_rank_value(game).is_some() {
        "true".into()
    } else {
        String::new()
    }
}

pub fn home_team_rank_var(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home_team_rank(ctx, game).map(|rank| rank.to_string()).unwrap_or_default()
}

pub fn away_team_rank_var(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    away_team_rank(ctx, game).map(|rank| rank.to_string()).unwrap_or_default()
}

pub fn home_team_rank_display(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home_team_rank(ctx, game).map(|rank| format!("No. {rank}")).unwrap_or_default()
}

pub fn away_team_rank_display(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    away_team_rank(ctx, game).map(|rank| format!("No. {rank}")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, stats, team};

    fn ctx(team_rank: Option<i64>, opponent_rank: Option<i64>) -> (TemplateContext, Option<GameContext>) {
        let ev = event(
            team("1", "Home Heat", "Heat", "HH", "nba", "basketball"),
            team("2", "Away Aces", "Aces", "AA", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        let mut game = GameContext::event(ev);
        game.opponent_stats = opponent_rank.map(|rank| crate::model::TeamStats { rank: Some(rank), ..stats("10-2") });
        let game = Some(game);
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = "2".into();
        ctx.team_stats = team_rank.map(|rank| crate::model::TeamStats { rank: Some(rank), ..stats("10-2") });
        (ctx, game)
    }

    #[test]
    fn ranks_and_display_forms() {
        let s = RenderSettings::default();
        let (c, g) = ctx(Some(5), Some(14));
        assert_eq!(team_rank(&c, g.as_ref(), &s), "5");
        assert_eq!(team_rank_display(&c, g.as_ref(), &s), "#5");
        assert_eq!(opponent_rank(&c, g.as_ref(), &s), "14");
        assert_eq!(opponent_rank_display(&c, g.as_ref(), &s), "#14");
        assert_eq!(is_ranked(&c, g.as_ref(), &s), "true");
        assert_eq!(is_ranked_matchup(&c, g.as_ref(), &s), "true");
        assert_eq!(away_team_rank_var(&c, g.as_ref(), &s), "5");
        assert_eq!(home_team_rank_var(&c, g.as_ref(), &s), "14");
        assert_eq!(away_team_rank_display(&c, g.as_ref(), &s), "No. 5");
    }

    #[test]
    fn unranked_is_empty() {
        let s = RenderSettings::default();
        let (c, g) = ctx(None, None);
        assert_eq!(team_rank(&c, g.as_ref(), &s), "");
        assert_eq!(is_ranked(&c, g.as_ref(), &s), "");
        assert_eq!(home_team_rank_display(&c, g.as_ref(), &s), "");
    }
}
