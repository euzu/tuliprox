//! Tennis variables: tournament context around one match.

use crate::{
    model::Event,
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        naming,
        variables::util,
    },
};

fn tennis_event(game: Option<&GameContext>) -> Option<&Event> {
    let event = util::event(game)?;
    (event.sport == "tennis").then_some(event)
}

pub fn tournament_name(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game).and_then(|event| event.tournament_name.clone()).unwrap_or_default()
}

pub fn tennis_round(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game).and_then(|event| event.round_name.clone()).unwrap_or_default()
}

pub fn tennis_court(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game).and_then(|event| event.court.clone()).unwrap_or_default()
}

pub fn player1(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game).map(|event| event.away.name.clone()).unwrap_or_default()
}

pub fn player2(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game).map(|event| event.home.name.clone()).unwrap_or_default()
}

pub fn player1_last(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game).map(|event| event.away.abbreviation.clone()).unwrap_or_default()
}

pub fn player2_last(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game).map(|event| event.home.abbreviation.clone()).unwrap_or_default()
}

pub fn tennis_draw(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game).and_then(|event| event.draw_type.clone()).unwrap_or_default()
}

pub fn tournament_name_the(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    tennis_event(game)
        .and_then(|event| event.tournament_name.as_deref())
        .map(naming::tournament_with_article)
        .unwrap_or_default()
}

pub fn tennis_result(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = tennis_event(game) else {
        return String::new();
    };
    let recap = event.game_recap.trim();
    if recap.is_empty() {
        return String::new();
    }
    let without_country = strip_country_codes(recap);
    let replaced = without_country.replace(" bt ", " defeats ");
    let tokens: Vec<&str> = replaced.split_whitespace().collect();
    let mut out = String::new();
    for (index, token) in tokens.iter().enumerate() {
        if index > 0 {
            let previous = tokens[index - 1];
            if is_set_score(previous) && is_set_score(token) {
                out.push(',');
            }
            out.push(' ');
        }
        out.push_str(token);
    }
    out.trim().to_string()
}

fn is_set_score(token: &str) -> bool {
    token.chars().next().is_some_and(|ch| ch.is_ascii_digit()) && token.contains('-')
}

/// Drops a trailing `(HUN)`-style country code and the space before it.
fn strip_country_codes(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == ' ' && chars.get(index + 1) == Some(&'(') {
            let mut end = index + 2;
            while end < chars.len() && chars[end].is_ascii_uppercase() {
                end += 1;
            }
            let letters = end - (index + 2);
            if (2..=3).contains(&letters) && chars.get(end) == Some(&')') {
                index = end + 1;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team};

    fn tennis_event(recap: &str) -> crate::model::Event {
        let mut ev = event(
            team("1", "A Zverev", "Zverev", "Zverev", "atp", "tennis"),
            team("2", "A Fery", "Fery", "Fery", "atp", "tennis"),
            "atp",
            "tennis",
            1_800_000_000,
        );
        ev.tournament_name = Some("Wimbledon".into());
        ev.round_name = Some("Round 4".into());
        ev.court = Some("Court 1".into());
        ev.draw_type = Some("Men's Singles".into());
        ev.game_recap = recap.to_string();
        ev
    }

    #[test]
    fn tournament_context() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(tennis_event("")));
        let ctx = TemplateContext::empty();
        assert_eq!(tournament_name(&ctx, game.as_ref(), &s), "Wimbledon");
        assert_eq!(tennis_round(&ctx, game.as_ref(), &s), "Round 4");
        assert_eq!(tennis_court(&ctx, game.as_ref(), &s), "Court 1");
        assert_eq!(tennis_draw(&ctx, game.as_ref(), &s), "Men's Singles");
        assert_eq!(player1(&ctx, game.as_ref(), &s), "A Fery");
        assert_eq!(player2(&ctx, game.as_ref(), &s), "A Zverev");
        assert_eq!(player1_last(&ctx, game.as_ref(), &s), "Fery");
        assert_eq!(tournament_name_the(&ctx, game.as_ref(), &s), "Wimbledon");
    }

    #[test]
    fn result_prose_drops_country_codes_and_expands_bt() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(tennis_event("Piros (HUN) bt Ivanov (BUL) 6-2 6-2")));
        let ctx = TemplateContext::empty();
        assert_eq!(tennis_result(&ctx, game.as_ref(), &s), "Piros defeats Ivanov 6-2, 6-2");

        let game = Some(GameContext::event(tennis_event("Zverev (GER) bt Fery (GBR) 6-3 6-4 7-6(5)")));
        assert_eq!(tennis_result(&ctx, game.as_ref(), &s), "Zverev defeats Fery 6-3, 6-4, 7-6(5)");
    }

    #[test]
    fn no_recap_no_result() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(tennis_event("")));
        assert_eq!(tennis_result(&TemplateContext::empty(), game.as_ref(), &s), "");
    }

    #[test]
    fn a_us_open_keeps_its_article() {
        let s = RenderSettings::default();
        let mut ev = tennis_event("");
        ev.tournament_name = Some("US Open".into());
        let game = Some(GameContext::event(ev));
        assert_eq!(tournament_name_the(&TemplateContext::empty(), game.as_ref(), &s), "the US Open");
    }
}
