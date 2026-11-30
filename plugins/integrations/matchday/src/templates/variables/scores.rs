//! Score variables.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    naming,
    variables::util,
};

fn team_is_home(ctx: &TemplateContext, game: Option<&GameContext>) -> Option<bool> { util::is_home(ctx, game) }

fn final_scores(game: Option<&GameContext>) -> Option<(i64, i64)> {
    let event = util::event(game)?;
    if !event.is_final() {
        return None;
    }
    Some((event.home_score?, event.away_score?))
}

pub fn team_score(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (Some(home), Some(event)) = (team_is_home(ctx, game), util::event(game)) else {
        return String::new();
    };
    let score = if home { event.home_score } else { event.away_score };
    score.map(|score| score.to_string()).unwrap_or_default()
}

pub fn opponent_score(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (Some(home), Some(event)) = (team_is_home(ctx, game), util::event(game)) else {
        return String::new();
    };
    let score = if home { event.away_score } else { event.home_score };
    score.map(|score| score.to_string()).unwrap_or_default()
}

pub fn score(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    match (event.home_score, event.away_score) {
        (Some(home), Some(away)) => format!("{home}-{away}"),
        _ => String::new(),
    }
}

pub fn final_score(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (Some(home), Some(event)) = (team_is_home(ctx, game), util::event(game)) else {
        return String::new();
    };
    let (Some(home_score), Some(away_score)) = (event.home_score, event.away_score) else {
        return String::new();
    };
    if home {
        format!("{home_score}-{away_score}")
    } else {
        format!("{away_score}-{home_score}")
    }
}

pub fn score_diff(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (Some(home), Some(event)) = (team_is_home(ctx, game), util::event(game)) else {
        return String::new();
    };
    let (Some(home_score), Some(away_score)) = (event.home_score, event.away_score) else {
        return String::new();
    };
    let diff = if home { home_score - away_score } else { away_score - home_score };
    if diff > 0 {
        format!("+{diff}")
    } else {
        diff.to_string()
    }
}

pub fn score_differential(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (Some(home), Some(event)) = (team_is_home(ctx, game), util::event(game)) else {
        return "0".into();
    };
    let (Some(home_score), Some(away_score)) = (event.home_score, event.away_score) else {
        return "0".into();
    };
    let diff = if home { home_score - away_score } else { away_score - home_score };
    diff.abs().to_string()
}

pub fn score_diff_text(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let (Some(home), Some(event)) = (team_is_home(ctx, game), util::event(game)) else {
        return String::new();
    };
    let (Some(home_score), Some(away_score)) = (event.home_score, event.away_score) else {
        return String::new();
    };
    let diff = (if home { home_score - away_score } else { away_score - home_score }).abs();
    if diff > 0 {
        format!("by {diff}")
    } else {
        "tie".into()
    }
}

pub fn home_team_score(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).and_then(|event| event.home_score).map(|score| score.to_string()).unwrap_or_default()
}

pub fn away_team_score(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).and_then(|event| event.away_score).map(|score| score.to_string()).unwrap_or_default()
}

pub fn event_result(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    let (Some(home), Some(away)) = (event.home_score, event.away_score) else {
        return String::new();
    };
    if !event.is_final() {
        return String::new();
    }
    format!("{} {home} - {} {away}", event.home.name, event.away.name)
}

pub fn event_result_abbrev(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    let (Some(home), Some(away)) = (event.home_score, event.away_score) else {
        return String::new();
    };
    if !event.is_final() {
        return String::new();
    }
    format!("{} {home} - {} {away}", event.home.abbreviation.to_uppercase(), event.away.abbreviation.to_uppercase())
}

fn winner_loser(event: &crate::model::Event) -> Option<(&crate::model::Team, &crate::model::Team)> {
    let (home, away) = (event.home_score?, event.away_score?);
    if home > away {
        Some((&event.home, &event.away))
    } else if away > home {
        Some((&event.away, &event.home))
    } else {
        None
    }
}

pub fn winner(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if !event.is_final() {
        return String::new();
    }
    winner_loser(event).map(|(winner, _)| winner.name.clone()).unwrap_or_default()
}

pub fn winner_abbrev(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if !event.is_final() {
        return String::new();
    }
    winner_loser(event).map(|(winner, _)| winner.abbreviation.to_uppercase()).unwrap_or_default()
}

pub fn loser(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if !event.is_final() {
        return String::new();
    }
    winner_loser(event).map(|(_, loser)| loser.name.clone()).unwrap_or_default()
}

pub fn loser_abbrev(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if !event.is_final() {
        return String::new();
    }
    winner_loser(event).map(|(_, loser)| loser.abbreviation.to_uppercase()).unwrap_or_default()
}

pub fn result_score(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    final_scores(game).map(|(home, away)| format!("{}-{}", home.max(away), home.min(away))).unwrap_or_default()
}

pub fn event_result_text(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    let Some((home_score, away_score)) = final_scores(game) else {
        return String::new();
    };
    let home = naming::team_with_article(&event.home.name, Some(&event.league), Some(&event.sport));
    let away = naming::team_with_article(&event.away.name, Some(&event.league), Some(&event.sport));
    let (high, low) = (home_score.max(away_score), home_score.min(away_score));
    let text = if home_score == away_score {
        format!("{away} and {home} drew, {high}-{low}.")
    } else {
        let (winner, loser) = if home_score > away_score { (home, away) } else { (away, home) };
        format!("{winner} beat {loser}, {high}-{low}.")
    };
    text.chars()
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + &text[first.len_utf8()..])
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, final_event, team};

    fn game(
        home_score: Option<i64>,
        away_score: Option<i64>,
        final_state: bool,
    ) -> (TemplateContext, Option<GameContext>) {
        let mut ev = event(
            team("29", "Carolina Panthers", "Panthers", "CAR", "nfl", "football"),
            team("8", "Detroit Lions", "Lions", "DET", "nfl", "football"),
            "nfl",
            "football",
            1_759_623_600,
        );
        if let (Some(h), Some(a)) = (home_score, away_score) {
            ev = final_event(ev, h, a);
            if !final_state {
                ev.status.state = crate::model::StatusState::Live;
            }
        }
        let game = Some(GameContext::event(ev));
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = "8".into();
        ctx.team_config.league = "nfl".into();
        ctx.team_config.sport = "football".into();
        (ctx, game)
    }

    #[test]
    fn result_score_names_the_winner_first() {
        let s = RenderSettings::default();
        let (ctx, g) = game(Some(32), Some(26), true);
        assert_eq!(result_score(&ctx, g.as_ref(), &s), "32-26");
        let (ctx, g) = game(Some(26), Some(32), true);
        assert_eq!(result_score(&ctx, g.as_ref(), &s), "32-26");
        let (ctx, g) = game(Some(1), Some(1), true);
        assert_eq!(result_score(&ctx, g.as_ref(), &s), "1-1");
        let (ctx, g) = game(Some(14), Some(7), false);
        assert_eq!(result_score(&ctx, g.as_ref(), &s), "");
        let (ctx, g) = game(None, None, false);
        assert_eq!(result_score(&ctx, g.as_ref(), &s), "");
    }

    #[test]
    fn event_result_text_names_the_winner_first() {
        let s = RenderSettings::default();
        let (ctx, g) = game(Some(32), Some(26), true);
        assert_eq!(event_result_text(&ctx, g.as_ref(), &s), "The Carolina Panthers beat the Detroit Lions, 32-26.");
        let (ctx, g) = game(Some(26), Some(32), true);
        assert_eq!(event_result_text(&ctx, g.as_ref(), &s), "The Detroit Lions beat the Carolina Panthers, 32-26.");
    }

    #[test]
    fn a_draw_and_bare_club_names() {
        let s = RenderSettings::default();
        let mut ev = event(
            team("1", "Chelsea", "Chelsea", "CHE", "eng.1", "soccer"),
            team("2", "Arsenal", "Arsenal", "ARS", "eng.1", "soccer"),
            "eng.1",
            "soccer",
            1_759_623_600,
        );
        ev = final_event(ev, 1, 1);
        let game = Some(GameContext::event(ev));
        assert_eq!(event_result_text(&TemplateContext::empty(), game.as_ref(), &s), "Arsenal and Chelsea drew, 1-1.");
    }

    #[test]
    fn team_perspective_scores() {
        let s = RenderSettings::default();
        let (ctx, g) = game(Some(24), Some(17), true);
        assert_eq!(team_score(&ctx, g.as_ref(), &s), "17");
        assert_eq!(opponent_score(&ctx, g.as_ref(), &s), "24");
        assert_eq!(score(&ctx, g.as_ref(), &s), "24-17");
        assert_eq!(final_score(&ctx, g.as_ref(), &s), "17-24");
        assert_eq!(score_diff(&ctx, g.as_ref(), &s), "-7");
        assert_eq!(score_differential(&ctx, g.as_ref(), &s), "7");
        assert_eq!(score_diff_text(&ctx, g.as_ref(), &s), "by 7");
        assert_eq!(home_team_score(&ctx, g.as_ref(), &s), "24");
        assert_eq!(away_team_score(&ctx, g.as_ref(), &s), "17");
        assert_eq!(winner(&ctx, g.as_ref(), &s), "Carolina Panthers");
        assert_eq!(loser(&ctx, g.as_ref(), &s), "Detroit Lions");
    }

    #[test]
    fn positional_results() {
        let s = RenderSettings::default();
        let (ctx, g) = game(Some(24), Some(17), true);
        assert_eq!(event_result(&ctx, g.as_ref(), &s), "Carolina Panthers 24 - Detroit Lions 17");
        assert_eq!(event_result_abbrev(&ctx, g.as_ref(), &s), "CAR 24 - DET 17");
        assert_eq!(winner_abbrev(&ctx, g.as_ref(), &s), "CAR");
        assert_eq!(loser_abbrev(&ctx, g.as_ref(), &s), "DET");
    }

    #[test]
    fn not_started_scores_are_empty() {
        let s = RenderSettings::default();
        let (ctx, g) = game(None, None, false);
        assert_eq!(team_score(&ctx, g.as_ref(), &s), "");
        assert_eq!(score(&ctx, g.as_ref(), &s), "");
        assert_eq!(score_differential(&ctx, g.as_ref(), &s), "0");
        assert_eq!(winner(&ctx, g.as_ref(), &s), "");
    }
}
