//! Scoring-average variables.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    variables::util,
};

fn format_ppg(value: Option<f64>) -> String {
    match value {
        None | Some(0.0) => String::new(),
        Some(value) => format!("{value:.1}"),
    }
}

pub fn team_ppg(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    format_ppg(ctx.team_stats.as_ref().and_then(|stats| stats.ppg))
}

pub fn team_papg(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    format_ppg(ctx.team_stats.as_ref().and_then(|stats| stats.papg))
}

pub fn opponent_ppg(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    format_ppg(game.and_then(|game| game.opponent_stats.as_ref()).and_then(|stats| stats.ppg))
}

pub fn opponent_papg(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    format_ppg(game.and_then(|game| game.opponent_stats.as_ref()).and_then(|stats| stats.papg))
}

pub fn home_team_ppg(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if let Some(value) = util::event(game).map(|event| &event.home_team_ppg).filter(|v| !v.is_empty()) {
        return value.clone();
    }
    match util::home_stats(ctx, game) {
        Some(stats) => format_ppg(stats.ppg),
        None => String::new(),
    }
}

pub fn away_team_ppg(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if let Some(value) = util::event(game).map(|event| &event.away_team_ppg).filter(|v| !v.is_empty()) {
        return value.clone();
    }
    match util::away_stats(ctx, game) {
        Some(stats) => format_ppg(stats.ppg),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TeamStats;

    #[test]
    fn averages_use_one_decimal() {
        assert_eq!(format_ppg(None), "");
        assert_eq!(format_ppg(Some(0.0)), "");
        assert_eq!(format_ppg(Some(112.34)), "112.3");
        assert_eq!(format_ppg(Some(112.0)), "112.0");
    }

    #[test]
    fn event_averages_win_over_statistics() {
        let mut ev = crate::templates::testing::event(
            crate::templates::testing::team("1", "A", "A", "A", "nba", "basketball"),
            crate::templates::testing::team("2", "B", "B", "B", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        ev.home_team_ppg = "115.4".into();
        ev.away_team_ppg = "108.1".into();
        let game = Some(GameContext::event(ev));
        let s = RenderSettings::default();
        assert_eq!(home_team_ppg(&TemplateContext::empty(), game.as_ref(), &s), "115.4");
        assert_eq!(away_team_ppg(&TemplateContext::empty(), game.as_ref(), &s), "108.1");
        let mut ctx = TemplateContext::empty();
        ctx.team_stats = Some(TeamStats { ppg: Some(99.5), ..TeamStats::default() });
        assert_eq!(team_ppg(&ctx, None, &s), "99.5");
    }
}
