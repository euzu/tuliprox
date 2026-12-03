//! Betting-odds variables.

use crate::templates::context::{GameContext, RenderSettings, TemplateContext};

fn number(value: f64) -> String {
    if value.fract() == 0.0 {
        (value as i64).to_string()
    } else {
        value.to_string()
    }
}

fn moneyline(value: i64) -> String {
    if value > 0 {
        format!("+{value}")
    } else {
        value.to_string()
    }
}

pub fn odds_provider(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.odds.as_ref()).map(|odds| odds.provider.clone()).unwrap_or_default()
}

pub fn odds_spread(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.odds.as_ref())
        .filter(|odds| odds.spread != 0.0)
        .map(|odds| number(odds.spread))
        .unwrap_or_default()
}

pub fn odds_over_under(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.odds.as_ref())
        .filter(|odds| odds.over_under != 0.0)
        .map(|odds| number(odds.over_under))
        .unwrap_or_default()
}

pub fn odds_details(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.odds.as_ref()).map(|odds| odds.details.clone()).unwrap_or_default()
}

pub fn odds_moneyline(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.odds.as_ref())
        .filter(|odds| odds.team_moneyline != 0)
        .map(|odds| moneyline(odds.team_moneyline))
        .unwrap_or_default()
}

pub fn odds_opponent_moneyline(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    game.and_then(|game| game.odds.as_ref())
        .filter(|odds| odds.opponent_moneyline != 0)
        .map(|odds| moneyline(odds.opponent_moneyline))
        .unwrap_or_default()
}

pub fn has_odds(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if game.is_some_and(|game| game.odds.is_some()) {
        "true".into()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Odds;

    #[test]
    fn odds_render_with_signs_and_no_trailing_zeros() {
        let s = RenderSettings::default();
        let game = GameContext {
            odds: Some(Odds {
                provider: "ESPN BET".into(),
                spread: 7.0,
                over_under: 47.5,
                details: "DET -7".into(),
                team_moneyline: 130,
                opponent_moneyline: -150,
            }),
            ..GameContext::default()
        };
        let game = Some(game);
        assert_eq!(odds_provider(&TemplateContext::empty(), game.as_ref(), &s), "ESPN BET");
        assert_eq!(odds_spread(&TemplateContext::empty(), game.as_ref(), &s), "7");
        assert_eq!(odds_over_under(&TemplateContext::empty(), game.as_ref(), &s), "47.5");
        assert_eq!(odds_moneyline(&TemplateContext::empty(), game.as_ref(), &s), "+130");
        assert_eq!(odds_opponent_moneyline(&TemplateContext::empty(), game.as_ref(), &s), "-150");
        assert_eq!(has_odds(&TemplateContext::empty(), game.as_ref(), &s), "true");
    }

    #[test]
    fn no_odds_is_empty() {
        let s = RenderSettings::default();
        assert_eq!(has_odds(&TemplateContext::empty(), None, &s), "");
        assert_eq!(odds_provider(&TemplateContext::empty(), None, &s), "");
    }
}
