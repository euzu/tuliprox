//! Identity variables: names, league, sport, matchup.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    league_info, naming,
    variables::util,
};

fn side(name: &str) -> String { name.to_string() }

pub fn team_name(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_config.team_name.clone()
}

pub fn team_abbrev(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_config.team_abbrev.as_deref().unwrap_or("").to_uppercase()
}

pub fn team_short(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_config.team_short_name.clone().unwrap_or_default()
}

pub fn opponent(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::opponent(ctx, game).map(|team| side(&team.name)).unwrap_or_default()
}

pub fn opponent_abbrev(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::opponent(ctx, game).map(|team| team.abbreviation.to_uppercase()).unwrap_or_default()
}

pub fn opponent_short(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::opponent(ctx, game).map(|team| side(&team.short_name)).unwrap_or_default()
}

fn ordered_field(
    game: Option<&GameContext>,
    settings: &RenderSettings,
    index: usize,
    field: fn(&crate::model::Team) -> String,
    upper: bool,
) -> String {
    util::ordered_teams(game, settings)
        .and_then(|teams| [teams.0, teams.1].get(index).copied())
        .map(|team| {
            let value = field(team);
            if upper {
                value.to_uppercase()
            } else {
                value
            }
        })
        .unwrap_or_default()
}

fn team_name_field(team: &crate::model::Team) -> String { team.name.clone() }
fn team_short_field(team: &crate::model::Team) -> String { team.short_name.clone() }
fn team_abbrev_field(team: &crate::model::Team) -> String { team.abbreviation.clone() }

pub fn team1(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    ordered_field(game, s, 0, team_name_field, false)
}

pub fn team2(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    ordered_field(game, s, 1, team_name_field, false)
}

pub fn team1_short(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    ordered_field(game, s, 0, team_short_field, false)
}

pub fn team2_short(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    ordered_field(game, s, 1, team_short_field, false)
}

pub fn team1_abbrev(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    ordered_field(game, s, 0, team_abbrev_field, true)
}

pub fn team2_abbrev(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    ordered_field(game, s, 1, team_abbrev_field, true)
}

fn matchup(
    game: Option<&GameContext>,
    settings: &RenderSettings,
    field: fn(&crate::model::Team) -> String,
    upper: bool,
) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    let mut away = field(&event.away);
    let mut home = field(&event.home);
    if upper {
        away = away.to_uppercase();
        home = home.to_uppercase();
    }
    naming::format_matchup(&away, &home, Some(&event.sport), event.neutral_site, settings.matchup_order)
}

pub fn matchup_var(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    matchup(game, s, team_name_field, false)
}

pub fn matchup_abbrev(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    matchup(game, s, team_abbrev_field, true)
}

pub fn matchup_short(_ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    matchup(game, s, team_short_field, false)
}

pub fn league(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    league_info::league_alias(&ctx.team_config.league)
}

pub fn league_abbrev(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    let name = league_info::league_alias(&ctx.team_config.league);
    let abbrev = league_info::construct_league_abbrev(&name);
    if abbrev.is_empty() {
        league_info::construct_league_abbrev(&ctx.team_config.league)
    } else {
        abbrev
    }
}

pub fn league_name(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    league_info::league_display_name(&ctx.team_config.league)
}

pub fn sport(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    if ctx.team_config.sport.is_empty() {
        return String::new();
    }
    league_info::sport_display_name(&ctx.team_config.sport)
}

pub fn league_id(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    league_info::league_id(&ctx.team_config.league)
}

pub fn league_code(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_config.league.clone()
}

pub fn gracenote_category(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    league_info::gracenote_category(&ctx.team_config.league)
}

pub fn exception_keyword(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.extra_vars.get("exception_keyword").cloned().unwrap_or_default()
}

pub fn team_name_the(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    naming::team_with_article(&ctx.team_config.team_name, Some(&ctx.team_config.league), Some(&ctx.team_config.sport))
}

pub fn opponent_the(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::opponent(ctx, game)
        .map(|team| naming::team_with_article(&team.name, Some(&team.league), Some(&team.sport)))
        .unwrap_or_default()
}

pub fn team_name_ranked_the(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    let rank = ctx.team_stats.as_ref().and_then(|stats| stats.rank);
    naming::ranked_with_article(
        &ctx.team_config.team_name,
        Some(&ctx.team_config.league),
        Some(&ctx.team_config.sport),
        rank,
    )
}

pub fn opponent_ranked_the(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(team) = util::opponent(ctx, game) else {
        return String::new();
    };
    let rank = game.and_then(|game| game.opponent_stats.as_ref()).and_then(|stats| stats.rank);
    naming::ranked_with_article(&team.name, Some(&team.league), Some(&team.sport), rank)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team};

    fn context(event: Option<crate::model::Event>, home_id: &str) -> (TemplateContext, Option<GameContext>) {
        let game = event.map(GameContext::event);
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = home_id.into();
        ctx.team_config.league = "nfl".into();
        ctx.team_config.sport = "football".into();
        ctx.team_config.team_name = "Detroit Lions".into();
        ctx.team_config.team_abbrev = Some("DET".into());
        ctx.team_config.team_short_name = Some("Lions".into());
        ctx.game_context = game.clone();
        (ctx, game)
    }

    fn nfl_event() -> crate::model::Event {
        event(
            team("1", "Detroit Lions", "Lions", "DET", "nfl", "football"),
            team("2", "Chicago Bears", "Bears", "CHI", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        )
    }

    #[test]
    fn team_perspective_names() {
        let (ctx, game) = context(Some(nfl_event()), "1");
        let s = RenderSettings::default();
        assert_eq!(team_name(&ctx, game.as_ref(), &s), "Detroit Lions");
        assert_eq!(team_abbrev(&ctx, game.as_ref(), &s), "DET");
        assert_eq!(team_short(&ctx, game.as_ref(), &s), "Lions");
        assert_eq!(opponent(&ctx, game.as_ref(), &s), "Chicago Bears");
        assert_eq!(opponent_abbrev(&ctx, game.as_ref(), &s), "CHI");
        assert_eq!(opponent_short(&ctx, game.as_ref(), &s), "Bears");
    }

    #[test]
    fn matchups_follow_the_sport() {
        let (ctx, game) = context(Some(nfl_event()), "1");
        let s = RenderSettings::default();
        assert_eq!(matchup_var(&ctx, game.as_ref(), &s), "Chicago Bears @ Detroit Lions");
        assert_eq!(matchup_short(&ctx, game.as_ref(), &s), "Bears @ Lions");
        assert_eq!(matchup_abbrev(&ctx, game.as_ref(), &s), "CHI @ DET");

        let soccer = event(
            team("1", "Arsenal", "Arsenal", "ARS", "eng.1", "soccer"),
            team("2", "Liverpool", "Liverpool", "LIV", "eng.1", "soccer"),
            "eng.1",
            "soccer",
            1_800_000_000,
        );
        let game = Some(GameContext::event(soccer));
        assert_eq!(matchup_var(&ctx, game.as_ref(), &s), "Arsenal v Liverpool");
        assert_eq!(matchup_abbrev(&ctx, game.as_ref(), &s), "ARS v LIV");
    }

    #[test]
    fn an_individual_sport_keeps_the_provider_order() {
        let tennis = event(
            team("1", "Carlos Alcaraz", "Alcaraz", "alc", "atp", "tennis"),
            team("2", "Jannik Sinner", "Sinner", "sin", "atp", "tennis"),
            "atp",
            "tennis",
            1_800_000_000,
        );
        let (ctx, game) = context(Some(tennis), "1");
        let s = RenderSettings::default();
        assert_eq!(matchup_short(&ctx, game.as_ref(), &s), "Sinner v Alcaraz");
    }

    #[test]
    fn no_event_renders_empty() {
        let s = RenderSettings::default();
        assert_eq!(matchup_var(&TemplateContext::empty(), None, &s), "");
        assert_eq!(opponent(&TemplateContext::empty(), None, &s), "");
    }

    #[test]
    fn league_fields_resolve() {
        let (mut ctx, _) = context(None, "1");
        ctx.team_config.league = "eng.1".into();
        ctx.team_config.sport = "soccer".into();
        let s = RenderSettings::default();
        assert_eq!(league(&ctx, None, &s), "EPL");
        assert_eq!(league_name(&ctx, None, &s), "English Premier League");
        assert_eq!(league_id(&ctx, None, &s), "epl");
        assert_eq!(league_code(&ctx, None, &s), "eng.1");
        assert_eq!(sport(&ctx, None, &s), "Soccer");
        assert_eq!(gracenote_category(&ctx, None, &s), "Premier League Soccer");
        assert_eq!(league_abbrev(&ctx, None, &s), "EPL");
    }

    #[test]
    fn article_and_rank_variables() {
        let (ctx, game) = context(Some(nfl_event()), "1");
        let s = RenderSettings::default();
        assert_eq!(team_name_the(&ctx, game.as_ref(), &s), "the Detroit Lions");
        assert_eq!(opponent_the(&ctx, game.as_ref(), &s), "the Chicago Bears");
        assert_eq!(team_name_ranked_the(&ctx, game.as_ref(), &s), "the Detroit Lions");
    }
}
