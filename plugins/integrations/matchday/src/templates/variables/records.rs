//! Record variables: W-L-T, winning percentages, seeds.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    variables::util,
};

fn win_pct(wins: i64, losses: i64, ties: i64) -> String {
    let total = wins + losses + ties;
    if total == 0 {
        return ".000".into();
    }
    let pct = (wins as f64 + ties as f64 * 0.5) / total as f64;
    format!(".{:03}", (pct * 1000.0) as i64)
}

fn parse_record_for_pct(record: Option<&str>) -> (i64, i64, i64) {
    let Some(record) = record else {
        return (0, 0, 0);
    };
    let parts: Vec<&str> = record.split('-').collect();
    let numbers: Vec<i64> = parts.iter().filter_map(|part| part.parse().ok()).collect();
    match (parts.len(), numbers.len()) {
        (2, 2) => (numbers[0], numbers[1], 0),
        (3, 3) => (numbers[0], numbers[2], numbers[1]),
        _ => (0, 0, 0),
    }
}

pub fn team_record(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().map(|stats| stats.record.clone()).unwrap_or_default()
}

pub fn team_wins(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().map(|stats| stats.wins.to_string()).unwrap_or_default()
}

pub fn team_losses(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().map(|stats| stats.losses.to_string()).unwrap_or_default()
}

pub fn team_ties(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().map(|stats| stats.ties.to_string()).unwrap_or_default()
}

pub fn team_win_pct(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().map(|stats| win_pct(stats.wins, stats.losses, stats.ties)).unwrap_or_default()
}

fn opponent_stats(game: Option<&GameContext>) -> Option<&crate::model::TeamStats> {
    game.and_then(|game| game.opponent_stats.as_ref())
}

pub fn opponent_record(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent_stats(game).map(|stats| stats.record.clone()).unwrap_or_default()
}

pub fn opponent_wins(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent_stats(game).map(|stats| stats.wins.to_string()).unwrap_or_default()
}

pub fn opponent_losses(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent_stats(game).map(|stats| stats.losses.to_string()).unwrap_or_default()
}

pub fn opponent_ties(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent_stats(game).map(|stats| stats.ties.to_string()).unwrap_or_default()
}

pub fn opponent_win_pct(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    opponent_stats(game).map(|stats| win_pct(stats.wins, stats.losses, stats.ties)).unwrap_or_default()
}

pub fn home_record(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().and_then(|stats| stats.home_record.clone()).unwrap_or_default()
}

pub fn away_record(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats.as_ref().and_then(|stats| stats.away_record.clone()).unwrap_or_default()
}

pub fn home_team_record(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if !event.home_team_record.is_empty() {
        return event.home_team_record.clone();
    }
    if util::is_home(ctx, game) == Some(true) {
        ctx.team_stats.as_ref().and_then(|stats| non_empty(&stats.record))
    } else {
        opponent_stats(game).and_then(|stats| non_empty(&stats.record))
    }
    .unwrap_or_default()
}

pub fn away_team_record(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if !event.away_team_record.is_empty() {
        return event.away_team_record.clone();
    }
    if util::is_home(ctx, game) == Some(false) {
        ctx.team_stats.as_ref().and_then(|stats| non_empty(&stats.record))
    } else {
        opponent_stats(game).and_then(|stats| non_empty(&stats.record))
    }
    .unwrap_or_default()
}

fn non_empty(value: &str) -> Option<String> { (!value.is_empty()).then(|| value.to_string()) }

pub fn home_win_pct(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats
        .as_ref()
        .and_then(|stats| stats.home_record.as_deref())
        .map(|record| {
            let (wins, losses, ties) = parse_record_for_pct(Some(record));
            win_pct(wins, losses, ties)
        })
        .unwrap_or_default()
}

pub fn away_win_pct(ctx: &TemplateContext, _: Option<&GameContext>, _: &RenderSettings) -> String {
    ctx.team_stats
        .as_ref()
        .and_then(|stats| stats.away_record.as_deref())
        .map(|record| {
            let (wins, losses, ties) = parse_record_for_pct(Some(record));
            win_pct(wins, losses, ties)
        })
        .unwrap_or_default()
}

pub fn home_team_seed(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let side_stats =
        if util::is_home(ctx, game) == Some(true) { ctx.team_stats.as_ref() } else { opponent_stats(game) };
    side_stats.and_then(|stats| stats.playoff_seed).map(|seed| seed.to_string()).unwrap_or_default()
}

pub fn away_team_seed(ctx: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let side_stats =
        if util::is_home(ctx, game) == Some(false) { ctx.team_stats.as_ref() } else { opponent_stats(game) };
    side_stats.and_then(|stats| stats.playoff_seed).map(|seed| seed.to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, stats, team};

    fn ctx(
        team_stats: Option<crate::model::TeamStats>,
        opp: Option<crate::model::TeamStats>,
    ) -> (TemplateContext, Option<GameContext>) {
        let ev = event(
            team("1", "Home Heat", "Heat", "HH", "nba", "basketball"),
            team("2", "Away Aces", "Aces", "AA", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        let mut game = GameContext::event(ev);
        game.opponent_stats = opp;
        let game = Some(game);
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = "2".into();
        ctx.team_stats = team_stats;
        (ctx, game)
    }

    #[test]
    fn records_and_percentages() {
        let s = RenderSettings::default();
        let mut team_stats = stats("10-2");
        team_stats.home_record = Some("5-1".into());
        team_stats.away_record = Some("5-1".into());
        let (c, g) = ctx(Some(team_stats), Some(stats("8-3-1")));
        assert_eq!(team_record(&c, g.as_ref(), &s), "10-2");
        assert_eq!(team_wins(&c, g.as_ref(), &s), "10");
        assert_eq!(team_losses(&c, g.as_ref(), &s), "2");
        assert_eq!(team_ties(&c, g.as_ref(), &s), "0");
        assert_eq!(team_win_pct(&c, g.as_ref(), &s), ".833");
        assert_eq!(opponent_record(&c, g.as_ref(), &s), "8-3-1");
        assert_eq!(opponent_win_pct(&c, g.as_ref(), &s), ".708");
        assert_eq!(home_record(&c, g.as_ref(), &s), "5-1");
        assert_eq!(away_win_pct(&c, g.as_ref(), &s), ".833");
    }

    #[test]
    fn home_and_away_records_follow_the_perspective() {
        let s = RenderSettings::default();
        let (c, g) = ctx(Some(stats("10-2")), Some(stats("8-4")));
        // our team is away
        assert_eq!(home_team_record(&c, g.as_ref(), &s), "8-4");
        assert_eq!(away_team_record(&c, g.as_ref(), &s), "10-2");
    }

    #[test]
    fn event_records_win_over_statistics() {
        let s = RenderSettings::default();
        let mut ev = event(
            team("1", "Home Heat", "Heat", "HH", "nba", "basketball"),
            team("2", "Away Aces", "Aces", "AA", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        ev.home_team_record = "20-7".into();
        ev.away_team_record = "19-8".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(home_team_record(&TemplateContext::empty(), game.as_ref(), &s), "20-7");
        assert_eq!(away_team_record(&TemplateContext::empty(), game.as_ref(), &s), "19-8");
    }

    #[test]
    fn a_winless_record_is_zero() {
        assert_eq!(win_pct(0, 0, 0), ".000");
        assert_eq!(win_pct(0, 2, 0), ".000");
        assert_eq!(win_pct(2, 0, 0), ".1000");
        assert_eq!(parse_record_for_pct(Some("3-1-1")), (3, 1, 1));
        assert_eq!(parse_record_for_pct(Some("junk")), (0, 0, 0));
    }
}
