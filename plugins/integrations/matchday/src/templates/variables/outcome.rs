//! Outcome variables: result letter/text and overtime.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    variables::util,
};

fn result(ctx: &TemplateContext, game: Option<&GameContext>) -> Option<&'static str> {
    let event = util::event(game)?;
    let (home_score, away_score) = (event.home_score?, event.away_score?);
    let home = util::is_home(ctx, game)?;
    let (team_score, opponent_score) = if home { (home_score, away_score) } else { (away_score, home_score) };
    if team_score > opponent_score {
        Some("win")
    } else if team_score < opponent_score {
        Some("loss")
    } else {
        Some("tie")
    }
}

pub fn result_letter(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    match result(ctx, game) {
        Some("win") => "W".into(),
        Some("loss") => "L".into(),
        Some("tie") => "T".into(),
        _ => String::new(),
    }
}

pub fn result_text(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    match result(ctx, game) {
        Some("win") => "defeated".into(),
        Some("loss") => "lost to".into(),
        Some("tie") => "tied".into(),
        _ => String::new(),
    }
}

fn overtime(game: Option<&GameContext>) -> bool {
    util::event(game).and_then(|event| event.status.detail.as_deref()).is_some_and(|detail| {
        let detail = detail.to_ascii_lowercase();
        detail.contains("ot") || detail.contains("overtime")
    })
}

pub fn overtime_text(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if overtime(game) {
        "in overtime".into()
    } else {
        String::new()
    }
}

pub fn overtime_short(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    if overtime(game) {
        "OT".into()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, final_event, team};

    fn ctx(score: (i64, i64)) -> (TemplateContext, Option<GameContext>) {
        let ev = final_event(
            event(
                team("1", "Home Heat", "Heat", "HH", "nba", "basketball"),
                team("2", "Away Aces", "Aces", "AA", "nba", "basketball"),
                "nba",
                "basketball",
                1_800_000_000,
            ),
            score.0,
            score.1,
        );
        let game = Some(GameContext::event(ev));
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = "2".into();
        (ctx, game)
    }

    #[test]
    fn results_are_from_the_teams_perspective() {
        let s = RenderSettings::default();
        let (c, g) = ctx((2, 3));
        assert_eq!(result_letter(&c, g.as_ref(), &s), "W");
        assert_eq!(result_text(&c, g.as_ref(), &s), "defeated");
        let (c, g) = ctx((3, 2));
        assert_eq!(result_letter(&c, g.as_ref(), &s), "L");
        assert_eq!(result_text(&c, g.as_ref(), &s), "lost to");
        let (c, g) = ctx((2, 2));
        assert_eq!(result_letter(&c, g.as_ref(), &s), "T");
        assert_eq!(result_text(&c, g.as_ref(), &s), "tied");
    }

    #[test]
    fn overtime_reads_the_status_detail() {
        let s = RenderSettings::default();
        let (c, mut g) = ctx((2, 3));
        if let Some(event) = g.as_mut().and_then(|g| g.event.as_mut()) {
            event.status.detail = Some("Final OT".into());
        }
        assert_eq!(overtime_text(&c, g.as_ref(), &s), "in overtime");
        assert_eq!(overtime_short(&c, g.as_ref(), &s), "OT");
    }

    #[test]
    fn no_scores_render_empty() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(event(
            team("1", "A", "A", "A", "nba", "basketball"),
            team("2", "B", "B", "B", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        )));
        assert_eq!(result_letter(&TemplateContext::empty(), game.as_ref(), &s), "");
        assert_eq!(overtime_short(&TemplateContext::empty(), game.as_ref(), &s), "");
    }
}
