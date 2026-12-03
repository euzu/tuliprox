//! Soccer variables: primary and match league, knockout ties.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    league_info, naming,
    variables::util,
};

pub fn soccer_primary_league(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    if let Some(league) = ctx.team_config.soccer_primary_league.clone().filter(|v| !v.is_empty()) {
        return league;
    }
    ctx.team_config.league_name.clone().unwrap_or_default()
}

pub fn soccer_primary_league_id(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_config
        .soccer_primary_league_id
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ctx.team_config.league.clone())
}

pub fn soccer_match_league(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if event.league.is_empty() {
        return String::new();
    }
    league_info::league_alias(&event.league)
}

pub fn soccer_match_league_name(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if event.league.is_empty() {
        return String::new();
    }
    league_info::league_display_name(&event.league)
}

pub fn soccer_match_league_id(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.league.clone()).unwrap_or_default()
}

pub fn soccer_match_league_logo(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if event.league.is_empty() {
        return String::new();
    }
    league_info::league_logo(&event.league)
}

pub fn soccer_match_note(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.soccer_match_note.clone()).unwrap_or_default()
}

pub fn knockout_round(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.knockout_round.clone()).unwrap_or_default()
}

pub fn match_leg(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    match util::event(game).and_then(|event| event.match_leg) {
        Some(1) => "1st Leg".into(),
        Some(2) => "2nd Leg".into(),
        _ => String::new(),
    }
}

pub fn aggregate_score(_: &TemplateContext, game: Option<&GameContext>, settings: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    let (Some(home), Some(away)) = (event.aggregate_home, event.aggregate_away) else {
        return String::new();
    };
    if naming::matchup_home_first(Some(&event.sport), settings.matchup_order) {
        format!("{home}-{away}")
    } else {
        format!("{away}-{home}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::SeasonType,
        templates::testing::{event, team},
    };

    fn ucl() -> crate::model::Event {
        event(
            team("83", "Barcelona", "Barcelona", "BAR", "uefa.champions", "soccer"),
            team("361", "Newcastle United", "Newcastle", "NEW", "uefa.champions", "soccer"),
            "uefa.champions",
            "soccer",
            1_773_864_000,
        )
    }

    #[test]
    fn match_league_uses_the_built_in_table() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(ucl()));
        assert_eq!(soccer_match_league(&TemplateContext::empty(), game.as_ref(), &s), "UCL");
        assert_eq!(soccer_match_league_name(&TemplateContext::empty(), game.as_ref(), &s), "UEFA Champions League");
        assert_eq!(soccer_match_league_id(&TemplateContext::empty(), game.as_ref(), &s), "uefa.champions");
        assert!(soccer_match_league_logo(&TemplateContext::empty(), game.as_ref(), &s).contains("espncdn"));
    }

    #[test]
    fn knockout_variables() {
        let s = RenderSettings::default();
        let mut ev = ucl();
        ev.knockout_round = "Round of 16".into();
        ev.match_leg = Some(2);
        ev.match_legs_total = Some(2);
        ev.aggregate_home = Some(8);
        ev.aggregate_away = Some(3);
        ev.season_type = Some(SeasonType::Postseason);
        let game = Some(GameContext::event(ev));
        assert_eq!(knockout_round(&TemplateContext::empty(), game.as_ref(), &s), "Round of 16");
        assert_eq!(match_leg(&TemplateContext::empty(), game.as_ref(), &s), "2nd Leg");
        assert_eq!(aggregate_score(&TemplateContext::empty(), game.as_ref(), &s), "8-3");

        let away_first = RenderSettings { matchup_order: naming::MatchupOrder::AwayFirst, ..s.clone() };
        assert_eq!(aggregate_score(&TemplateContext::empty(), game.as_ref(), &away_first), "3-8");
    }

    #[test]
    fn first_leg_and_final_render_only_what_they_are() {
        let s = RenderSettings::default();
        let mut ev = ucl();
        ev.knockout_round = "Final".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(match_leg(&TemplateContext::empty(), game.as_ref(), &s), "");
        assert_eq!(aggregate_score(&TemplateContext::empty(), game.as_ref(), &s), "");
        assert_eq!(knockout_round(&TemplateContext::empty(), game.as_ref(), &s), "Final");
    }

    #[test]
    fn no_event_is_empty() {
        let s = RenderSettings::default();
        assert_eq!(soccer_match_league(&TemplateContext::empty(), None, &s), "");
        assert_eq!(match_leg(&TemplateContext::empty(), None, &s), "");
        assert_eq!(aggregate_score(&TemplateContext::empty(), None, &s), "");
    }
}
