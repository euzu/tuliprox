//! Streak variables.

use crate::{
    model::TeamStats,
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        variables::util,
    },
};

fn streak_info(stats: Option<&TeamStats>) -> (String, i64, &'static str) {
    let Some(stats) = stats else {
        return (String::new(), 0, "");
    };
    if stats.streak.as_deref().unwrap_or("").is_empty() {
        return (String::new(), 0, "");
    }
    let count = stats.streak_count;
    let kind = if count > 0 {
        "win"
    } else if count < 0 {
        "loss"
    } else {
        ""
    };
    (stats.streak.clone().unwrap_or_default(), count.abs(), kind)
}

fn our_streak(ctx: &TemplateContext) -> (String, i64, &'static str) { streak_info(ctx.team_stats.as_ref()) }

fn their_streak(game: Option<&GameContext>) -> (String, i64, &'static str) {
    streak_info(game.and_then(|game| game.opponent_stats.as_ref()))
}

pub fn streak(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String { our_streak(ctx).0 }

pub fn streak_length(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    let (_, length, _) = our_streak(ctx);
    if length > 0 {
        length.to_string()
    } else {
        String::new()
    }
}

pub fn streak_type(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    our_streak(ctx).2.to_string()
}

pub fn win_streak(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    let (_, length, kind) = our_streak(ctx);
    if kind == "win" {
        length.to_string()
    } else {
        String::new()
    }
}

pub fn loss_streak(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    let (_, length, kind) = our_streak(ctx);
    if kind == "loss" {
        length.to_string()
    } else {
        String::new()
    }
}

pub fn opponent_streak(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    their_streak(game).0
}

pub fn opponent_streak_length(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (_, length, _) = their_streak(game);
    if length > 0 {
        length.to_string()
    } else {
        String::new()
    }
}

pub fn opponent_streak_type(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    their_streak(game).2.to_string()
}

pub fn opponent_win_streak(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (_, length, kind) = their_streak(game);
    if kind == "win" {
        length.to_string()
    } else {
        String::new()
    }
}

pub fn opponent_loss_streak(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (_, length, kind) = their_streak(game);
    if kind == "loss" {
        length.to_string()
    } else {
        String::new()
    }
}

fn home_side_stats<'a>(ctx: &'a TemplateContext, game: Option<&'a GameContext>) -> Option<&'a TeamStats> {
    util::home_stats(ctx, game)
}

fn away_side_stats<'a>(ctx: &'a TemplateContext, game: Option<&'a GameContext>) -> Option<&'a TeamStats> {
    util::away_stats(ctx, game)
}

fn side_streak(stats: Option<&TeamStats>, what: fn(&(String, i64, &'static str)) -> String) -> String {
    what(&streak_info(stats))
}

fn formatted(info: &(String, i64, &'static str)) -> String { info.0.clone() }
fn length_of(info: &(String, i64, &'static str)) -> String {
    if info.1 > 0 {
        info.1.to_string()
    } else {
        String::new()
    }
}
fn win_of(info: &(String, i64, &'static str)) -> String {
    if info.2 == "win" {
        info.1.to_string()
    } else {
        String::new()
    }
}
fn loss_of(info: &(String, i64, &'static str)) -> String {
    if info.2 == "loss" {
        info.1.to_string()
    } else {
        String::new()
    }
}

pub fn home_team_streak(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_streak(home_side_stats(ctx, game), formatted)
}

pub fn home_team_streak_length(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_streak(home_side_stats(ctx, game), length_of)
}

pub fn home_team_win_streak(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_streak(home_side_stats(ctx, game), win_of)
}

pub fn home_team_loss_streak(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_streak(home_side_stats(ctx, game), loss_of)
}

pub fn away_team_streak(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_streak(away_side_stats(ctx, game), formatted)
}

pub fn away_team_streak_length(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_streak(away_side_stats(ctx, game), length_of)
}

pub fn away_team_win_streak(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_streak(away_side_stats(ctx, game), win_of)
}

pub fn away_team_loss_streak(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_streak(away_side_stats(ctx, game), loss_of)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, stats, team};

    #[test]
    fn streaks_render_both_directions() {
        let s = RenderSettings::default();
        let mut team_stats = stats("10-2");
        team_stats.streak = Some("W3".into());
        team_stats.streak_count = 3;
        let mut opponent = stats("8-4");
        opponent.streak = Some("L2".into());
        opponent.streak_count = -2;
        let ev = event(
            team("1", "Home Heat", "Heat", "HH", "nba", "basketball"),
            team("2", "Away Aces", "Aces", "AA", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        let mut game = GameContext::event(ev);
        game.opponent_stats = Some(opponent);
        let game = Some(game);
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = "2".into();
        ctx.team_stats = Some(team_stats);
        assert_eq!(streak(&ctx, game.as_ref(), &s), "W3");
        assert_eq!(streak_length(&ctx, game.as_ref(), &s), "3");
        assert_eq!(streak_type(&ctx, game.as_ref(), &s), "win");
        assert_eq!(win_streak(&ctx, game.as_ref(), &s), "3");
        assert_eq!(loss_streak(&ctx, game.as_ref(), &s), "");
        assert_eq!(opponent_streak(&ctx, game.as_ref(), &s), "L2");
        assert_eq!(opponent_loss_streak(&ctx, game.as_ref(), &s), "2");
        assert_eq!(away_team_streak(&ctx, game.as_ref(), &s), "W3");
        assert_eq!(home_team_streak(&ctx, game.as_ref(), &s), "L2");
    }

    #[test]
    fn no_stats_is_empty() {
        let s = RenderSettings::default();
        let ctx = TemplateContext::empty();
        assert_eq!(streak(&ctx, None, &s), "");
        assert_eq!(streak_length(&ctx, None, &s), "");
    }
}
