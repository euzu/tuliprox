//! Home/away variables: location, positional sides, feed separation.

use crate::{
    model::Team,
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        naming,
        variables::{rankings, util},
    },
};

fn home_state(ctx: &TemplateContext, game: Option<&GameContext>) -> Option<bool> { util::is_home(ctx, game) }

pub fn is_home(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home_state(ctx, game).map(|home| if home { "true" } else { "false" }.to_string()).unwrap_or_default()
}

pub fn is_away(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home_state(ctx, game).map(|home| if home { "false" } else { "true" }.to_string()).unwrap_or_default()
}

pub fn home_away_text(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home_state(ctx, game)
        .map(|home| if home { "at home".to_string() } else { "on the road".to_string() })
        .unwrap_or_default()
}

pub fn vs_at(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(home) = home_state(ctx, game) else {
        return String::new();
    };
    let neutral = util::event(game).is_some_and(|event| event.neutral_site);
    if neutral || home {
        "vs".to_string()
    } else {
        "at".to_string()
    }
}

pub fn vs_symbol(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(home) = home_state(ctx, game) else {
        return String::new();
    };
    let neutral = util::event(game).is_some_and(|event| event.neutral_site);
    if neutral || home {
        "vs".to_string()
    } else {
        "@".to_string()
    }
}

fn side(game: Option<&GameContext>, home: bool) -> Option<&Team> {
    let event = util::event(game)?;
    Some(if home { &event.home } else { &event.away })
}

fn side_name(game: Option<&GameContext>, home: bool, field: fn(&Team) -> &str) -> String {
    side(game, home).map(|team| field(team).to_string()).unwrap_or_default()
}

pub fn home_team(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_name(game, true, |team| &team.name)
}

pub fn away_team(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_name(game, false, |team| &team.name)
}

pub fn home_team_short(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_name(game, true, |team| &team.short_name)
}

pub fn away_team_short(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side_name(game, false, |team| &team.short_name)
}

pub fn home_team_abbrev(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side(game, true).map(util::abbrev_or_name).unwrap_or_default()
}

pub fn away_team_abbrev(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side(game, false).map(util::abbrev_or_name).unwrap_or_default()
}

pub fn home_team_logo(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side(game, true).and_then(|team| team.logo_url.clone()).unwrap_or_default()
}

pub fn away_team_logo(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    side(game, false).and_then(|team| team.logo_url.clone()).unwrap_or_default()
}

pub fn feed_team(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.feed_team.as_ref().map(|team| team.name.clone()).unwrap_or_default()
}

pub fn feed_team_short(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.feed_team
        .as_ref()
        .map(|team| if team.short_name.is_empty() { team.name.clone() } else { team.short_name.clone() })
        .unwrap_or_default()
}

pub fn feed_team_abbrev(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.feed_team.as_ref().map(|team| team.abbreviation.to_uppercase()).unwrap_or_default()
}

pub fn feed_team_logo(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.feed_team.as_ref().and_then(|team| team.logo_url.clone()).unwrap_or_default()
}

fn feed_is_home(ctx: &TemplateContext, game: Option<&GameContext>) -> Option<bool> {
    let feed = ctx.feed_team.as_ref()?;
    let event = util::event(game)?;
    Some(event.home.id == feed.id)
}

pub fn is_home_feed(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    feed_is_home(ctx, game).map(|home| if home { "true" } else { "false" }.to_string()).unwrap_or_default()
}

pub fn is_away_feed(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    feed_is_home(ctx, game).map(|home| if home { "false" } else { "true" }.to_string()).unwrap_or_default()
}

pub fn feed_home_away(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    feed_is_home(ctx, game).map(|home| if home { "Home" } else { "Away" }.to_string()).unwrap_or_default()
}

/// The feed-separation suffix label for `style`, or empty without a feed team.
#[must_use]
pub fn feed_label(
    ctx: &TemplateContext,
    game: Option<&GameContext>,
    settings: &RenderSettings,
    style: crate::lifecycle::FeedLabelStyle,
) -> String {
    match style {
        crate::lifecycle::FeedLabelStyle::TeamName => feed_team(ctx, game, settings),
        crate::lifecycle::FeedLabelStyle::ShortName => {
            if ctx.feed_team.as_ref().is_some_and(|team| team.short_name.is_empty() && !team.abbreviation.is_empty()) {
                feed_team_abbrev(ctx, game, settings)
            } else {
                feed_team_short(ctx, game, settings)
            }
        }
        crate::lifecycle::FeedLabelStyle::HomeAway => feed_home_away(ctx, game, settings),
    }
}

pub fn broadcast_feed(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    feed_is_home(ctx, game)
        .map(|home| if home { "Home Team Feed" } else { "Away Team Feed" }.to_string())
        .unwrap_or_default()
}

pub fn broadcast_feed_team(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.feed_team.as_ref().map(|team| format!("{} Feed", team.name)).unwrap_or_default()
}

pub fn broadcast_feed_team_short(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.feed_team
        .as_ref()
        .map(|team| {
            let name = if team.short_name.is_empty() { &team.name } else { &team.short_name };
            format!("{name} Feed")
        })
        .unwrap_or_default()
}

pub fn broadcast_feed_team_abbrev(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.feed_team.as_ref().map(|team| format!("{} Feed", team.abbreviation.to_uppercase())).unwrap_or_default()
}

pub fn home_team_the(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game)
        .map(|event| naming::team_with_article(&event.home.name, Some(&event.league), Some(&event.sport)))
        .unwrap_or_default()
}

pub fn away_team_the(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game)
        .map(|event| naming::team_with_article(&event.away.name, Some(&event.league), Some(&event.sport)))
        .unwrap_or_default()
}

pub fn home_team_ranked_the(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    let rank = rankings::home_team_rank(ctx, game);
    naming::ranked_with_article(&event.home.name, Some(&event.league), Some(&event.sport), rank)
}

pub fn away_team_ranked_the(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    let rank = rankings::away_team_rank(ctx, game);
    naming::ranked_with_article(&event.away.name, Some(&event.league), Some(&event.sport), rank)
}

pub fn at_vs(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game)
        .map(|event| naming::matchup_connector(Some(&event.sport), event.neutral_site).to_string())
        .unwrap_or_default()
}

pub fn home_away_verb(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    home_state(ctx, game).map(|home| if home { "host".to_string() } else { "visit".to_string() }).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team, team_with_logo};

    fn ctx_with(feed: Option<Team>, event: Option<crate::model::Event>) -> (TemplateContext, Option<GameContext>) {
        let game = event.map(GameContext::event);
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = "1".into();
        ctx.team_config.league = "mlb".into();
        ctx.team_config.sport = "baseball".into();
        ctx.team_config.team_name = "Baltimore Orioles".into();
        ctx.game_context = game.clone();
        ctx.feed_team = feed;
        (ctx, game)
    }

    fn mlb_event() -> crate::model::Event {
        event(
            team_with_logo(
                "1",
                "Baltimore Orioles",
                "Orioles",
                "BAL",
                "mlb",
                "baseball",
                "https://example.com/bal.png",
            ),
            team_with_logo("2", "New York Yankees", "Yankees", "NYY", "mlb", "baseball", "https://example.com/nyy.png"),
            "mlb",
            "baseball",
            1_800_000_000,
        )
    }

    #[test]
    fn feed_variable_grid() {
        let s = RenderSettings::default();
        let home = team_with_logo(
            "1",
            "Baltimore Orioles",
            "Orioles",
            "BAL",
            "mlb",
            "baseball",
            "https://example.com/bal.png",
        );
        let away =
            team_with_logo("2", "New York Yankees", "Yankees", "NYY", "mlb", "baseball", "https://example.com/nyy.png");
        for (feed, expected) in [
            (None, ["", "", "", "", "", "", "", "", ""]),
            (
                Some(home.clone()),
                [
                    "Baltimore Orioles",
                    "Orioles",
                    "BAL",
                    "https://example.com/bal.png",
                    "true",
                    "false",
                    "Home",
                    "Home Team Feed",
                    "Baltimore Orioles Feed",
                ],
            ),
            (
                Some(away.clone()),
                [
                    "New York Yankees",
                    "Yankees",
                    "NYY",
                    "https://example.com/nyy.png",
                    "false",
                    "true",
                    "Away",
                    "Away Team Feed",
                    "New York Yankees Feed",
                ],
            ),
        ] {
            let (ctx, game) = ctx_with(feed, Some(mlb_event()));
            let actual = [
                feed_team(&ctx, game.as_ref(), &s),
                feed_team_short(&ctx, game.as_ref(), &s),
                feed_team_abbrev(&ctx, game.as_ref(), &s),
                feed_team_logo(&ctx, game.as_ref(), &s),
                is_home_feed(&ctx, game.as_ref(), &s),
                is_away_feed(&ctx, game.as_ref(), &s),
                feed_home_away(&ctx, game.as_ref(), &s),
                broadcast_feed(&ctx, game.as_ref(), &s),
                broadcast_feed_team(&ctx, game.as_ref(), &s),
            ];
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn feed_basics_need_no_game_but_direction_does() {
        let s = RenderSettings::default();
        let feed = team("1", "Baltimore Orioles", "Orioles", "BAL", "mlb", "baseball");
        let (ctx, _) = ctx_with(Some(feed), None);
        assert_eq!(feed_team(&ctx, None, &s), "Baltimore Orioles");
        assert_eq!(feed_team_short(&ctx, None, &s), "Orioles");
        assert_eq!(feed_team_abbrev(&ctx, None, &s), "BAL");
        assert_eq!(is_home_feed(&ctx, None, &s), "");
        assert_eq!(broadcast_feed(&ctx, None, &s), "");
        assert_eq!(broadcast_feed_team(&ctx, None, &s), "Baltimore Orioles Feed");
    }

    #[test]
    fn feed_team_short_falls_back_to_the_full_name() {
        let s = RenderSettings::default();
        let feed = team("4", "Tampa Bay Rays", "", "TB", "mlb", "baseball");
        let (ctx, _) = ctx_with(Some(feed), None);
        assert_eq!(feed_team_short(&ctx, None, &s), "Tampa Bay Rays");
        assert_eq!(feed_team_logo(&ctx, None, &s), "");
    }

    #[test]
    fn home_away_direction_variables() {
        let s = RenderSettings::default();
        let (ctx, game) = ctx_with(None, Some(mlb_event()));
        assert_eq!(is_home(&ctx, game.as_ref(), &s), "true");
        assert_eq!(is_away(&ctx, game.as_ref(), &s), "false");
        assert_eq!(home_away_text(&ctx, game.as_ref(), &s), "at home");
        assert_eq!(vs_at(&ctx, game.as_ref(), &s), "vs");
        assert_eq!(vs_symbol(&ctx, game.as_ref(), &s), "vs");
        assert_eq!(home_away_verb(&ctx, game.as_ref(), &s), "host");
        assert_eq!(at_vs(&ctx, game.as_ref(), &s), "at");
        assert_eq!(home_team(&ctx, game.as_ref(), &s), "Baltimore Orioles");
        assert_eq!(away_team(&ctx, game.as_ref(), &s), "New York Yankees");
        assert_eq!(home_team_abbrev(&ctx, game.as_ref(), &s), "BAL");
        assert_eq!(away_team_abbrev(&ctx, game.as_ref(), &s), "NYY");
    }

    #[test]
    fn neutral_site_reads_vs() {
        let s = RenderSettings::default();
        let mut ev = mlb_event();
        ev.neutral_site = true;
        let (ctx, game) = ctx_with(None, Some(ev));
        assert_eq!(vs_at(&ctx, game.as_ref(), &s), "vs");
        assert_eq!(vs_symbol(&ctx, game.as_ref(), &s), "vs");
    }
}
