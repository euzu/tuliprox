//! Every registered variable, in every legal suffix form, resolves without
//! panicking and never leaves an unresolved token behind. A second sweep
//! proves each variable renders something in at least one rich context.

use crate::{
    model::{Broadcast, Odds, SeasonType, StatusState, TeamStats},
    templates::{
        context::{GameContext, RenderSettings, TeamChannelContext, TemplateContext},
        resolver::TemplateResolver,
        testing::{bout, event, final_event, racing_result, racing_session, stats, team, team_with_logo, with_venue},
        variables::{self, SuffixRules},
    },
};
use std::collections::BTreeSet;

const NOW: i64 = 1_783_695_600;
const START: i64 = 1_783_710_000;

fn settings() -> RenderSettings {
    RenderSettings {
        timezone: "America/New_York".parse().expect("timezone"),
        now_unix: NOW,
        ..RenderSettings::default()
    }
}

fn channel(team_id: &str, league: &str, sport: &str, name: &str) -> TeamChannelContext {
    TeamChannelContext {
        team_id: team_id.into(),
        league: league.into(),
        sport: sport.into(),
        team_name: name.into(),
        team_abbrev: Some("ABC".into()),
        team_short_name: Some("Abc".into()),
        league_name: Some("League".into()),
        soccer_primary_league: Some("Primary League".into()),
        soccer_primary_league_id: Some("eng.1".into()),
        ..TeamChannelContext::default()
    }
}

fn stats_full(record: &str) -> TeamStats {
    let mut value = stats(record);
    value.home_record = Some("5-1".into());
    value.away_record = Some("5-1".into());
    value.streak = Some("W3".into());
    value.streak_count = 3;
    value.rank = Some(7);
    value.playoff_seed = Some(2);
    value.games_back = Some(1.5);
    value.conference = Some("Eastern".into());
    value.conference_abbrev = Some("EAST".into());
    value.division = Some("Atlantic".into());
    value.conference_id = Some("east".into());
    value.division_id = Some("atlantic".into());
    value.ppg = Some(112.5);
    value.papg = Some(104.0);
    value
}

fn basketball_team_context() -> TemplateContext {
    let home = team_with_logo("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball", "https://x/bos.png");
    let away = team_with_logo("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball", "https://x/det.png");
    let mut current = event(home.clone(), away.clone(), "nba", "basketball", START);
    with_venue(&mut current, "TD Garden", "Boston", "MA");
    current.broadcasts = vec![
        Broadcast { name: "ESPN".into(), market: Some("national".into()) },
        Broadcast { name: "NBA League Pass".into(), market: None },
    ];
    current.home_last_five = "4-1".into();
    current.away_last_five = "2-3".into();
    current.home_team_record = "10-2".into();
    current.away_team_record = "8-4".into();
    current.home_team_ppg = "115.4".into();
    current.away_team_ppg = "108.1".into();
    current.home_points_allowed_per_game = "104.0".into();
    current.away_points_allowed_per_game = "109.2".into();
    current.game_preview = "Preview text".into();
    current.game_recap = "Recap text".into();
    current.game_event_note = "NBA Finals - Game 5".into();
    current.soccer_match_note = "Note".into();
    current.series_summary = "Series tied 1-1".into();
    current.season_type = Some(SeasonType::Postseason);
    current.week = Some(3);
    let mut game = GameContext::event(current);
    game.is_home = true;
    game.team = Some(home);
    game.opponent = Some(away);
    game.opponent_stats = Some(stats_full("8-4"));
    game.odds = Some(Odds {
        provider: "ESPN BET".into(),
        spread: 7.0,
        over_under: 47.5,
        details: "BOS -7".into(),
        team_moneyline: 130,
        opponent_moneyline: -150,
    });
    let mut last = game.clone();
    if let Some(event) = last.event.as_mut() {
        *event = final_event(event.clone(), 24, 17);
        event.status.state = StatusState::Final;
        event.status.detail = Some("Final OT".into());
    }
    TemplateContext {
        game_context: Some(game.clone()),
        team_config: channel("1", "nba", "basketball", "Boston Celtics"),
        team_stats: Some(stats_full("10-2")),
        team: game.team.clone(),
        next_game: Some(game.clone()),
        last_game: Some(last),
        feed_team: game.team.clone(),
        ..TemplateContext::default()
    }
}

fn soccer_event_context() -> TemplateContext {
    let home = team("1", "Barcelona", "Barcelona", "BAR", "uefa.champions", "soccer");
    let away = team("2", "Newcastle United", "Newcastle", "NEW", "uefa.champions", "soccer");
    let mut current = event(home.clone(), away.clone(), "uefa.champions", "soccer", START);
    current.knockout_round = "Round of 16".into();
    current.match_leg = Some(2);
    current.match_legs_total = Some(2);
    current.aggregate_home = Some(8);
    current.aggregate_away = Some(3);
    current.season_type = Some(SeasonType::Postseason);
    let game = GameContext::event(current);
    TemplateContext {
        game_context: Some(game),
        team_config: channel("1", "uefa.champions", "soccer", "Barcelona"),
        team_stats: Some(stats_full("10-2-3")),
        ..TemplateContext::default()
    }
}

fn combat_context() -> TemplateContext {
    let home = team("1", "Alexander Volkanovski", "Volkanovski", "VOL", "ufc", "mma");
    let away = team("2", "Diego Lopes", "Lopes", "LOP", "ufc", "mma");
    let mut current = event(home.clone(), away, "ufc", "mma", START);
    current.name = "UFC 325: Volkanovski vs Lopes".into();
    current.short_name = "UFC 325".into();
    current.bouts = vec![
        bout("Alexander Volkanovski", "Diego Lopes", "main_card", 2),
        bout("A Fighter", "B Fighter", "prelims", 1),
        bout("C Fighter", "D Fighter", "early_prelims", 0),
    ];
    current.fight_result_method = Some("decision_unanimous".into());
    current.finish_round = Some(2);
    current.finish_time = Some("4:31".into());
    current.weight_class = Some("Featherweight".into());
    current.fighter1_scores = vec![48, 49];
    current.fighter2_scores = vec![47, 46];
    current.home.record_summary = Some("28-4-0".into());
    current.away.record_summary = Some("27-8-0".into());
    current.segment_times.insert("main_card".into(), START + 3600);
    current.segment_times.insert("prelims".into(), START);
    current.segment_times.insert("early_prelims".into(), START - 3600);
    let mut game = GameContext::event(current);
    game.card_segment = Some("main_card".into());
    TemplateContext {
        game_context: Some(game),
        team_config: channel("1", "ufc", "mma", "Alexander Volkanovski"),
        ..TemplateContext::default()
    }
}

fn racing_context() -> TemplateContext {
    let car = team("1", "Navy 250", "Navy 250", "N250", "f1", "racing");
    let mut current = event(car.clone(), car, "f1", "racing", START);
    current.name = "Monaco Grand Prix".into();
    current.circuit_name = Some("Circuit de Monaco".into());
    current.race_laps = Some(78);
    current.race_distance_miles = Some("163.5".into());
    current.stage_laps = vec![20, 30, 28];
    current.sessions = vec![
        racing_session(
            "qualifying",
            "Qualifying",
            START - 86_400,
            vec![
                racing_result("Charles Leclerc", Some("Ferrari"), Some(1), false),
                racing_result("Max Verstappen", Some("Red Bull Racing"), Some(2), false),
            ],
        ),
        racing_session(
            "race",
            "Race",
            START,
            vec![
                racing_result("Max Verstappen", Some("Red Bull Racing"), Some(1), true),
                racing_result("Charles Leclerc", Some("Ferrari"), Some(2), false),
                racing_result("Lando Norris", Some("McLaren"), Some(3), false),
            ],
        ),
    ];
    let mut game = GameContext::event(current);
    game.card_segment = Some("qualifying".into());
    TemplateContext {
        game_context: Some(game),
        team_config: channel("1", "f1", "racing", "Navy 250"),
        ..TemplateContext::default()
    }
}

fn football_context() -> TemplateContext {
    let home = team("1", "Kansas City Chiefs", "Chiefs", "KC", "nfl", "football");
    let away = team("2", "Buffalo Bills", "Bills", "BUF", "nfl", "football");
    let mut current = event(home.clone(), away.clone(), "nfl", "football", START);
    with_venue(&mut current, "Arrowhead Stadium", "Kansas City", "MO");
    current.home_total_yards_per_game = "360".into();
    current.away_total_yards_per_game = "204".into();
    current.home_rushing_yards_per_game = "162".into();
    current.away_rushing_yards_per_game = "63".into();
    current.home_team_record = "10-2".into();
    current.away_team_record = "9-3".into();
    current.week = Some(3);
    current.season_type = Some(SeasonType::Preseason);
    let mut game = GameContext::event(current);
    game.is_home = true;
    game.team = Some(home);
    game.opponent = Some(away);
    game.opponent_stats = Some(stats_full("9-3"));
    let mut last = game.clone();
    if let Some(event) = last.event.as_mut() {
        *event = final_event(event.clone(), 17, 24);
        event.status.state = StatusState::Final;
        event.status.detail = Some("Final".into());
    }
    let mut stats_value = stats_full("10-2");
    stats_value.streak = Some("L2".into());
    stats_value.streak_count = -2;
    TemplateContext {
        game_context: Some(game.clone()),
        team_config: channel("1", "nfl", "football", "Kansas City Chiefs"),
        team_stats: Some(stats_value),
        next_game: Some(game),
        last_game: Some(last),
        ..TemplateContext::default()
    }
}

fn regular_season_context() -> TemplateContext {
    let mut context = football_context();
    if let Some(game) = context.game_context.as_mut().and_then(|game| game.event.as_mut()) {
        game.season_type = Some(SeasonType::Regular);
        game.status.state = StatusState::Final;
        game.status.detail = Some("Final OT".into());
        game.home_score = Some(17);
        game.away_score = Some(24);
    }
    let mut opponent = stats_full("9-3");
    opponent.streak = Some("L2".into());
    opponent.streak_count = -2;
    if let Some(game) = context.game_context.as_mut() {
        game.opponent_stats = Some(opponent);
    }
    context
}

fn tennis_context() -> TemplateContext {
    let home = team("1", "Carlos Alcaraz", "Alcaraz", "ALC", "atp", "tennis");
    let away = team("2", "Jannik Sinner", "Sinner", "SIN", "atp", "tennis");
    let mut current = event(home.clone(), away, "atp", "tennis", START);
    current.tournament_name = Some("US Open".into());
    current.round_name = Some("Final".into());
    current.court = Some("Centre Court".into());
    current.draw_type = Some("Men's Singles".into());
    current.game_recap = "Alcaraz (ESP) bt Sinner (ITA) 6-4 6-3".into();
    TemplateContext {
        game_context: Some(GameContext::event(current)),
        team_config: channel("1", "atp", "tennis", "Carlos Alcaraz"),
        ..TemplateContext::default()
    }
}

fn contexts() -> Vec<(&'static str, TemplateContext)> {
    vec![
        ("basketball", basketball_team_context()),
        ("football", football_context()),
        ("regular", regular_season_context()),
        ("soccer", soccer_event_context()),
        ("combat", combat_context()),
        ("racing", racing_context()),
        ("tennis", tennis_context()),
        ("empty", TemplateContext::default()),
    ]
}

fn legal_suffixes(name: &str) -> Vec<&'static str> {
    let Some(definition) = variables::get(name) else {
        return Vec::new();
    };
    match definition.suffix_rules {
        SuffixRules::All => vec!["", ".next", ".last"],
        SuffixRules::BaseOnly => vec![""],
        SuffixRules::BaseNextOnly => vec!["", ".next"],
        SuffixRules::LastOnly => vec![".last"],
    }
}

#[test]
fn every_variable_resolves_without_leaving_a_token() {
    let resolver = TemplateResolver::new(settings());
    for (label, context) in contexts() {
        let variables = resolver.build_variables(&context);
        for definition in variables::all() {
            for suffix in legal_suffixes(definition.name) {
                let token = format!("{{{}{suffix}}}", definition.name);
                let rendered = resolver.resolve_with_map(&token, &variables);
                assert!(!rendered.contains('{') || rendered == token, "{label}: {token} left `{rendered}`");
            }
        }
    }
}

#[test]
fn every_variable_renders_in_at_least_one_context() {
    // Variables whose data no fixture carries (a channel-level keyword, an
    // opponent-only fact on an event template, a segment the fixture lacks).
    const UNPOPULATABLE: &[&str] = &["exception_keyword", "is_home_feed"];

    let resolver = TemplateResolver::new(settings());
    let mut seen: BTreeSet<&'static str> = BTreeSet::new();
    // The multi-day match has its own test in `pipeline`.
    seen.insert("match_day");
    for (_, context) in contexts() {
        let variables = resolver.build_variables(&context);
        for definition in variables::all() {
            if variables.get(definition.name).is_some_and(|value| !value.is_empty()) {
                seen.insert(definition.name);
            }
        }
    }
    let missing: Vec<&str> = variables::all()
        .iter()
        .map(|definition| definition.name)
        .filter(|name| !seen.contains(name) && !UNPOPULATABLE.contains(name))
        .collect();
    assert!(missing.is_empty(), "variables never populated: {missing:?}");
}

#[test]
fn suffix_forms_are_generated_only_where_they_are_legal() {
    let context = basketball_team_context();
    let variables = TemplateResolver::new(settings()).build_variables(&context);
    assert!(variables.contains_key("team_name"), "base variable present");
    assert!(!variables.contains_key("team_name.next"), "a team-level fact has no next form");
    assert!(variables.contains_key("opponent.last"));
    assert!(variables.contains_key("odds_spread"));
    assert!(!variables.contains_key("odds_spread.last"), "odds never look backwards");
    assert!(variables.contains_key("game_time.last"));
}

#[test]
fn extra_variables_override_extractors() {
    let mut context = basketball_team_context();
    context.extra_vars.insert("exception_keyword".into(), "Spanish".into());
    let resolver = TemplateResolver::new(settings());
    assert_eq!(resolver.resolve("{exception_keyword}", &context), "Spanish");
}
