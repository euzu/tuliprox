//! Standings variables: seeds and games back.

use crate::templates::context::{GameContext, RenderSettings, TemplateContext};

fn games_back(value: f64) -> Option<String> {
    if value == 0.0 {
        Some("-".into())
    } else if value.fract() == 0.0 {
        Some((value as i64).to_string())
    } else {
        Some(value.to_string())
    }
}

pub fn playoff_seed(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().and_then(|stats| stats.playoff_seed).map(|seed| seed.to_string()).unwrap_or_default()
}

pub fn games_back_var(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().and_then(|stats| stats.games_back).and_then(games_back).unwrap_or_default()
}

pub fn opponent_playoff_seed(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.opponent_stats.as_ref())
        .and_then(|stats| stats.playoff_seed)
        .map(|seed| seed.to_string())
        .unwrap_or_default()
}

pub fn opponent_games_back(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.opponent_stats.as_ref())
        .and_then(|stats| stats.games_back)
        .and_then(games_back)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TeamStats;

    #[test]
    fn games_back_formats_like_a_standings_table() {
        assert_eq!(games_back(0.0).as_deref(), Some("-"));
        assert_eq!(games_back(2.0).as_deref(), Some("2"));
        assert_eq!(games_back(1.5).as_deref(), Some("1.5"));
    }

    #[test]
    fn seeds_render() {
        let s = RenderSettings::default();
        let mut ctx = TemplateContext::empty();
        ctx.team_stats = Some(TeamStats { playoff_seed: Some(1), games_back: Some(0.0), ..TeamStats::default() });
        assert_eq!(playoff_seed(&ctx, None, &s), "1");
        assert_eq!(games_back_var(&ctx, None, &s), "-");
    }
}
