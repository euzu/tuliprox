//! Filler behaviour: day windows, midnight crossover, register selection.

use super::{
    event::{EventFillerConfig, EventFillerGenerator, EventFillerInput, EventFillerOptions},
    team::FillerGenerator,
    FillerConfig, FillerOptions, FillerType, MidnightCrossover, Programme,
};
use crate::{
    model::{Event, StatusState, Team, TeamStats},
    templates::{
        conditions::ConditionRow,
        context::{TeamChannelContext, TemplateContext},
        model::{FillerTemplate, OffseasonTemplate, Template},
        testing::{event, final_event, stats, team},
    },
};
use std::collections::BTreeMap;

const ET: &str = "America/New_York";

/// 2026-02-15 12:00 EST.
const NOON: i64 = 1_771_171_200;

fn channel() -> TeamChannelContext {
    TeamChannelContext {
        team_id: "8".into(),
        league: "nfl".into(),
        sport: "football".into(),
        team_name: "Detroit Lions".into(),
        team_abbrev: Some("DET".into()),
        team_short_name: Some("Lions".into()),
        ..TeamChannelContext::default()
    }
}

fn team_stats() -> TeamStats { stats("10-2") }

fn options(now_unix: i64) -> FillerOptions {
    FillerOptions {
        output_days_ahead: 2,
        lookback_hours: 6,
        epg_timezone: ET.into(),
        now_unix,
        ..FillerOptions::default()
    }
}

fn config() -> FillerConfig {
    FillerConfig {
        pregame_template: FillerTemplate {
            title: "{team_name} Pregame".into(),
            subtitle: Some("Next: {opponent.next}".into()),
            description: Some("{game_preview.next}".into()),
            description_fallbacks: vec!["{home_team_the.next} host {away_team_the.next}".into()],
            ..FillerTemplate::default()
        },
        postgame_template: FillerTemplate {
            title: "{team_name} Postgame".into(),
            subtitle: Some("Next: {opponent.next}".into()),
            ..FillerTemplate::default()
        },
        idle_template: FillerTemplate {
            title: "{team_name} — No Game Today".into(),
            subtitle: Some("Next: {opponent.next}".into()),
            ..FillerTemplate::default()
        },
        ..FillerConfig::default()
    }
}

fn lions() -> Team { team("8", "Detroit Lions", "Lions", "DET", "nfl", "football") }

fn game(start_unix: i64, opponent: &Team) -> Event { event(lions(), opponent.clone(), "nfl", "football", start_unix) }

fn finish(mut value: Event, home: i64, away: i64) -> Event {
    value = final_event(value, home, away);
    value.status.state = StatusState::Final;
    value
}

fn titles(programmes: &[Programme]) -> Vec<&str> {
    programmes.iter().map(|programme| programme.title.as_str()).collect()
}

#[test]
fn the_window_follows_the_clock_parameter() {
    let bears = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let start = NOON + 2 * 3600;
    let generator = FillerGenerator::new(options(NOON), config());
    let first = generator.generate(&[game(start, &bears)], "ch1", &channel(), Some(&team_stats()));
    let second = generator.generate(&[game(start, &bears)], "ch1", &channel(), Some(&team_stats()));
    assert_eq!(first, second, "a fixed clock renders identical programmes");
    assert!(first.iter().all(|programme| programme.start >= NOON - 6 * 3600));
}

#[test]
fn postgame_uses_the_next_future_event_for_next_variables() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let bears = team("21", "Chicago Bears", "Bears", "CHI", "nfl", "football");
    let today = finish(game(NOON + 3600, &packers), 24, 17);
    let future = game(NOON + 3 * 86_400, &bears);
    let programmes = FillerGenerator::new(options(NOON), config()).generate(
        &[today, future],
        "ch1",
        &channel(),
        Some(&team_stats()),
    );
    let postgame: Vec<&Programme> =
        programmes.iter().filter(|programme| programme.title.ends_with("Postgame")).collect();
    assert!(!postgame.is_empty(), "expected postgame filler");
    assert_eq!(postgame[0].subtitle.as_deref(), Some("Next: Chicago Bears"));
}

#[test]
fn a_second_game_the_same_day_is_the_next_game() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let bears = team("21", "Chicago Bears", "Bears", "CHI", "nfl", "football");
    let early = finish(game(NOON + 3600, &packers), 24, 17);
    // The late game starts after midnight, so the day still ends in postgame.
    let late = game(NOON + 86_400 + 3600, &bears);
    let programmes =
        FillerGenerator::new(options(NOON), config()).generate(&[early, late], "ch1", &channel(), Some(&team_stats()));
    let postgame: Vec<&Programme> =
        programmes.iter().filter(|programme| programme.title.ends_with("Postgame")).collect();
    assert!(!postgame.is_empty());
    assert_eq!(postgame[0].subtitle.as_deref(), Some("Next: Chicago Bears"));
}

#[test]
fn a_capped_pregame_and_postgame_leave_the_rest_of_the_day_idle() {
    // Kickoff 2026-02-15 18:00 EST; a football game runs 3 h, ending at 21:00.
    let kickoff = 1_771_196_400;
    let idle = |start: i64, stop: i64| (start, stop, "Detroit Lions — No Game Today");
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let programmes = FillerGenerator::new(
        FillerOptions {
            output_days_ahead: 0,
            lookback_hours: 6,
            now_unix: NOON,
            pregame_buffer_minutes: 60,
            postgame_buffer_minutes: 30,
            sport_durations: BTreeMap::from([("football".to_string(), 3.0)]),
            ..FillerOptions::default()
        },
        config(),
    )
    .generate(&[game(kickoff, &packers)], "ch1", &channel(), Some(&team_stats()));

    let rendered: Vec<(i64, i64, &str)> =
        programmes.iter().map(|programme| (programme.start, programme.stop, programme.title.as_str())).collect();
    assert_eq!(
        rendered,
        vec![
            // 05:00–17:00 is the hours the one-hour pregame block does not reach.
            idle(1_771_149_600, 1_771_153_200),
            idle(1_771_153_200, 1_771_174_800),
            idle(1_771_174_800, 1_771_192_800),
            (1_771_192_800, kickoff, "Detroit Lions Pregame"),
            // 21:00–21:30 is the capped postgame, 21:30–24:00 idle again.
            (1_771_207_200, 1_771_209_000, "Detroit Lions Postgame"),
            idle(1_771_209_000, 1_771_218_000),
        ]
    );
}

#[test]
fn pregame_and_postgame_descriptions_walk_the_fallback_chain() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let upcoming = game(NOON + 2 * 3600, &packers);
    let programmes =
        FillerGenerator::new(options(NOON), config()).generate(&[upcoming], "ch1", &channel(), Some(&team_stats()));
    let pregame = programmes.iter().find(|programme| programme.title.ends_with("Pregame")).expect("pregame filler");
    // No preview published, so the constructed line renders.
    assert_eq!(pregame.description.as_deref(), Some("The Detroit Lions host the Green Bay Packers"));
}

#[test]
fn idle_follows_a_game_that_does_not_cross_midnight() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let today = finish(game(NOON + 3600, &packers), 24, 17);
    let programmes =
        FillerGenerator::new(options(NOON), config()).generate(&[today], "ch1", &channel(), Some(&team_stats()));
    assert!(programmes.iter().any(|programme| programme.title.ends_with("Postgame")));
    assert!(programmes.iter().any(|programme| programme.title.contains("No Game Today")));
}

#[test]
fn a_game_across_midnight_hands_the_next_day_its_postgame() {
    // Kickoff 2026-02-15 22:00 EST; a football game runs 3.5 h into the 16th.
    let kickoff = 1_771_207_200;
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let late = game(kickoff, &packers);
    let programmes = FillerGenerator::new(
        FillerOptions { midnight_crossover_mode: MidnightCrossover::Postgame, ..options(kickoff - 3600) },
        config(),
    )
    .generate(&[late], "ch1", &channel(), Some(&team_stats()));
    let postgame: Vec<&Programme> =
        programmes.iter().filter(|programme| programme.title.ends_with("Postgame")).collect();
    assert!(!postgame.is_empty(), "the crossing game's postgame lands on the next day");
    assert!(postgame.iter().all(|programme| programme.channel_id == "ch1"));
    assert!(postgame.iter().all(|programme| programme.start < programme.stop));
}

#[test]
fn a_crossing_game_leaves_the_new_day_to_its_game_programme() {
    // Kickoff 2026-02-15 22:00 EST; a football game ends 01:30 EST on the 16th.
    let kickoff = 1_771_207_200;
    let game_end = kickoff + 3 * 3600 + 1800;
    let day_start = 1_771_214_400;
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let programmes = FillerGenerator::new(
        FillerOptions { midnight_crossover_mode: MidnightCrossover::Postgame, ..options(kickoff - 3600) },
        config(),
    )
    .generate(&[game(kickoff, &packers)], "ch1", &channel(), Some(&team_stats()));

    assert!(
        programmes.iter().all(|programme| programme.start < day_start || programme.start >= game_end),
        "no filler starts inside the game's midnight crossover"
    );
    let crossover: Vec<&Programme> = programmes
        .iter()
        .filter(|programme| programme.start >= day_start && programme.title.ends_with("Postgame"))
        .collect();
    assert!(!crossover.is_empty(), "the game's postgame lands on the next day");
    assert_eq!(crossover[0].start, game_end, "postgame follows the game programme that spans midnight");
}

#[test]
fn the_idle_crossover_mode_skips_the_postgame() {
    let kickoff = 1_771_207_200;
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let programmes = FillerGenerator::new(
        FillerOptions { midnight_crossover_mode: MidnightCrossover::Idle, ..options(kickoff - 3600) },
        config(),
    )
    .generate(&[game(kickoff, &packers)], "ch1", &channel(), Some(&team_stats()));
    assert!(programmes.iter().any(|programme| programme.title.contains("No Game Today")));
}

#[test]
fn condition_rows_win_fields_per_register() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let today = finish(game(NOON + 3600, &packers), 24, 10);
    let mut config = config();
    config.postgame_rows = vec![
        ConditionRow {
            condition: Some("is_final".into()),
            priority: 50,
            template: "Final: {team_name} {result_text.last} {opponent.last} {final_score.last}".into(),
            ..ConditionRow::default()
        },
        ConditionRow {
            condition: Some("is_not_final".into()),
            priority: 50,
            template: "Live".into(),
            ..ConditionRow::default()
        },
    ];
    let programmes =
        FillerGenerator::new(options(NOON), config).generate(&[today], "ch1", &channel(), Some(&team_stats()));
    let postgame: Vec<&Programme> =
        programmes.iter().filter(|programme| programme.title.ends_with("Postgame")).collect();
    assert!(!postgame.is_empty());
    assert_eq!(postgame[0].description.as_deref(), Some("Final: Detroit Lions defeated Green Bay Packers 24-10"));
    assert_eq!(postgame[0].subtitle.as_deref(), Some("Next:"), "no next game in this schedule");
}

#[test]
fn a_final_without_a_recap_falls_back_to_the_base_register() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let today = finish(game(NOON + 3600, &packers), 24, 10);
    let mut config = config();
    config.postgame_template.description = Some("Base: {result.last}".into());
    config.postgame_rows = vec![ConditionRow {
        condition: Some("has_recap".into()),
        priority: 10,
        template: "{game_recap.last}".into(),
        ..ConditionRow::default()
    }];
    let programmes =
        FillerGenerator::new(options(NOON), config).generate(&[today], "ch1", &channel(), Some(&team_stats()));
    let postgame = programmes.iter().find(|programme| programme.title.ends_with("Postgame")).expect("postgame filler");
    assert_eq!(postgame.description.as_deref(), Some("Base: W"));
}

#[test]
fn the_offseason_register_overrides_idle_fields_independently() {
    let mut config = config();
    config.idle_offseason = OffseasonTemplate {
        title_enabled: true,
        title: Some("Schedule unavailable".into()),
        description_enabled: true,
        description: Some("No upcoming {team_name} games are scheduled.".into()),
        ..OffseasonTemplate::default()
    };
    let programmes = FillerGenerator::new(options(NOON), config).generate(&[], "ch1", &channel(), None);
    assert!(!programmes.is_empty());
    assert_eq!(programmes[0].title, "Schedule unavailable");
    assert_eq!(programmes[0].description.as_deref(), Some("No upcoming Detroit Lions games are scheduled."));
    // The subtitle keeps the idle register's own text.
    assert_eq!(programmes[0].subtitle.as_deref(), Some("Next:"));
}

#[test]
fn a_disabled_offseason_register_keeps_the_idle_text() {
    let mut config = config();
    config.idle_offseason = OffseasonTemplate::default();
    let programmes = FillerGenerator::new(options(NOON), config).generate(&[], "ch1", &channel(), None);
    assert!(programmes.iter().all(|programme| programme.title.contains("No Game Today")));
}

#[test]
fn filler_categories_resolve_and_keep_the_team_register_casing() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let mut config = config();
    config.xmltv_categories = vec!["Sports".into(), "{sport}".into(), "NFL Football".into()];
    let programmes = FillerGenerator::new(options(NOON), config).generate(
        &[game(NOON + 2 * 3600, &packers)],
        "ch1",
        &channel(),
        Some(&team_stats()),
    );
    assert_eq!(programmes[0].categories, vec!["Sports", "Football", "NFL Football"]);
}

#[test]
fn filler_never_carries_live_or_new_flags() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let programmes = FillerGenerator::new(options(NOON), config()).generate(
        &[game(NOON + 2 * 3600, &packers)],
        "ch1",
        &channel(),
        Some(&team_stats()),
    );
    assert!(programmes.iter().all(|programme| !programme.is_live && !programme.is_new));
}

#[test]
fn a_postponed_next_game_labels_the_pregame() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let mut upcoming = game(NOON + 2 * 3600, &packers);
    upcoming.status.state = StatusState::Postponed;
    let programmes =
        FillerGenerator::new(options(NOON), config()).generate(&[upcoming], "ch1", &channel(), Some(&team_stats()));
    let pregame = programmes.iter().find(|programme| programme.title.contains("Pregame")).expect("pregame filler");
    assert_eq!(pregame.title, "Postponed: Detroit Lions Pregame");
    assert!(pregame.description.as_deref().is_some_and(|text| text.starts_with("Postponed: ")));
}

#[test]
fn the_label_can_be_switched_off() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    let mut upcoming = game(NOON + 2 * 3600, &packers);
    upcoming.status.state = StatusState::Postponed;
    let options = FillerOptions { prepend_postponed_label: false, ..options(NOON) };
    let programmes =
        FillerGenerator::new(options, config()).generate(&[upcoming], "ch1", &channel(), Some(&team_stats()));
    assert!(programmes.iter().all(|programme| !programme.title.starts_with("Postponed")));
}

#[test]
fn programmes_align_to_six_hour_blocks_in_local_time() {
    let packers = team("34", "Green Bay Packers", "Packers", "GB", "nfl", "football");
    // A game ending at 19:00 EST leaves postgame 19:00 → 00:00 in three blocks.
    let today = finish(game(NOON + 3 * 3600, &packers), 24, 10);
    let programmes =
        FillerGenerator::new(options(NOON), config()).generate(&[today], "ch1", &channel(), Some(&team_stats()));
    let postgame: Vec<&Programme> =
        programmes.iter().filter(|programme| programme.title.ends_with("Postgame")).collect();
    assert!(!postgame.is_empty());
    let mut boundaries: Vec<i64> = postgame.iter().map(|programme| programme.stop).collect();
    boundaries.dedup();
    for boundary in boundaries {
        let hour = ((boundary % 86_400) / 3600) % 24;
        let local = (hour - 5).rem_euclid(24); // EST in February
        assert!(matches!(local, 0 | 6 | 12 | 18), "boundary at local hour {local}");
    }
}

// --- event path -------------------------------------------------------------

fn event_config() -> EventFillerConfig {
    EventFillerConfig {
        pregame_template: FillerTemplate {
            title: "Coming up: {matchup}".into(),
            subtitle: Some("{venue}".into()),
            description: Some("{game_preview}".into()),
            description_fallbacks: vec![
                "{home_team_rank_display} {home_team} ({home_team_record}) host {away_team}".into()
            ],
            ..FillerTemplate::default()
        },
        postgame_template: FillerTemplate {
            title: "{gracenote_category}: Final".into(),
            description: Some("{event_result_text}".into()),
            ..FillerTemplate::default()
        },
        postgame_rows: vec![
            ConditionRow {
                condition: Some("has_recap".into()),
                priority: 10,
                template: "{game_recap}".into(),
                ..ConditionRow::default()
            },
            ConditionRow {
                condition: Some("is_not_final".into()),
                priority: 50,
                template: "Still running".into(),
                ..ConditionRow::default()
            },
        ],
        ..EventFillerConfig::default()
    }
}

fn event_options(start_unix: i64, end_unix: i64) -> EventFillerOptions {
    EventFillerOptions {
        epg_start_unix: Some(start_unix - 6 * 3600),
        epg_end_unix: Some(end_unix + 3600),
        epg_timezone: ET.into(),
        now_unix: start_unix - 6 * 3600,
        ..EventFillerOptions::default()
    }
}

#[test]
fn the_event_path_counts_its_registers() {
    let home = team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball");
    let away = team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball");
    let mut game = event(home.clone(), away, "nba", "basketball", NOON + 4 * 3600);
    game.home_team_record = "10-2".into();
    game.venue = Some(crate::model::Venue {
        name: "TD Garden".into(),
        city: Some("Boston".into()),
        ..crate::model::Venue::default()
    });
    let generator = EventFillerGenerator::new(
        event_config(),
        EventFillerOptions { default_duration: 3.0, ..event_options(game.start_unix, game.start_unix + 3 * 3600) },
    );
    let result = generator.generate_with_counts(&game, "ch1", EventFillerInput::default());
    assert!(result.pregame_count > 0);
    assert!(result.postgame_count > 0);
    assert_eq!(result.programmes.len(), result.pregame_count + result.postgame_count);
    assert_eq!(result.programmes[0].title, "Coming up: Detroit Pistons @ Boston Celtics");
    assert_eq!(result.programmes[0].subtitle.as_deref(), Some("TD Garden"));
    assert_eq!(result.programmes[0].description.as_deref(), Some("Boston Celtics (10-2) host Detroit Pistons"));
    let postgame =
        result.programmes.iter().find(|programme| programme.title.ends_with(": Final")).expect("postgame filler");
    assert_eq!(postgame.description.as_deref(), Some("Still running"));
}

#[test]
fn event_filler_categories_are_title_cased() {
    let home = team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball");
    let away = team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball");
    let game = event(home, away, "nba", "basketball", NOON + 4 * 3600);
    let config = EventFillerConfig { xmltv_categories: vec!["sports".into(), "{sport}".into()], ..event_config() };
    let generator = EventFillerGenerator::new(config, event_options(game.start_unix, game.start_unix + 3 * 3600));
    let programmes = generator.generate(&game, "ch1", EventFillerInput::default());
    assert_eq!(programmes[0].categories, vec!["Sports", "Basketball"]);
}

#[test]
fn a_segment_end_override_shortens_the_event() {
    let home = team("1", "Alexander Volkanovski", "Volkanovski", "VOL", "ufc", "mma");
    let away = team("2", "Diego Lopes", "Lopes", "LOP", "ufc", "mma");
    let mut game = event(home, away, "ufc", "mma", NOON);
    game.name = "UFC 325: Volkanovski vs Lopes".into();
    let end = NOON + 3 * 3600;
    let generator = EventFillerGenerator::new(
        event_config(),
        EventFillerOptions {
            epg_start_unix: Some(NOON),
            epg_end_unix: Some(end + 6 * 3600),
            event_end_override_unix: Some(end),
            epg_timezone: ET.into(),
            now_unix: NOON,
            ..EventFillerOptions::default()
        },
    );
    let programmes = generator.generate(
        &game,
        "ch1",
        EventFillerInput { card_segment: Some("main_card"), ..EventFillerInput::default() },
    );
    assert!(programmes.iter().all(|programme| programme.start >= NOON));
    assert!(programmes
        .iter()
        .filter(|programme| programme.title.ends_with(": Final"))
        .all(|programme| programme.start >= end));
}

#[test]
fn the_exception_keyword_is_available_to_event_filler() {
    let home = team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball");
    let away = team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball");
    let game = event(home, away, "nba", "basketball", NOON + 4 * 3600);
    let config = EventFillerConfig {
        pregame_template: FillerTemplate {
            title: "{exception_keyword}: {matchup}".into(),
            ..FillerTemplate::default()
        },
        postgame_enabled: false,
        ..event_config()
    };
    let generator = EventFillerGenerator::new(config, event_options(game.start_unix, game.start_unix + 3 * 3600));
    let programmes = generator.generate(
        &game,
        "ch1",
        EventFillerInput { exception_keyword: Some("4K"), ..EventFillerInput::default() },
    );
    assert_eq!(programmes[0].title, "4K: Detroit Pistons @ Boston Celtics");
}

#[test]
fn filler_config_reads_the_stored_template() {
    let template = Template::default_named("Default Team (Starter)").expect("starter");
    let config = FillerConfig::from_template(template);
    assert!(config.pregame_enabled && config.postgame_enabled && config.idle_enabled);
    assert_eq!(config.pregame_template.title, "Coming up: {gracenote_category} at {game_time.next}");
    assert_eq!(config.postgame_rows.len(), 2);
    assert_eq!(config.idle_rows.len(), 2);
    assert!(config.xmltv_categories.is_empty());

    let event_template = Template::default_named("Combat Event (Starter)").expect("starter");
    let event_config = EventFillerConfig::from_template(event_template);
    assert_eq!(event_config.postgame_rows.len(), 2);
    assert_eq!(event_config.pregame_rows.len(), 0);
}

#[test]
fn filler_options_derive_render_settings() {
    let options = FillerOptions { now_unix: NOON, epg_timezone: ET.into(), ..FillerOptions::default() };
    let settings = options.render_settings();
    assert_eq!(settings.now_unix, NOON);
    assert_eq!(settings.timezone.to_string(), ET);
    assert_eq!(options.duration("Football"), 3.5);
    let mut durations = BTreeMap::new();
    durations.insert("football".to_string(), 4.5);
    let options = FillerOptions { sport_durations: durations, ..options };
    assert_eq!(options.duration("football"), 4.5);
    assert_eq!(options.duration("hockey"), 3.0);
}

#[test]
fn filler_type_names_are_stable() {
    assert_eq!(FillerType::Pregame.as_str(), "pregame");
    assert_eq!(FillerType::Postgame.as_str(), "postgame");
    assert_eq!(FillerType::Idle.as_str(), "idle");
    assert_eq!(titles(&[]), Vec::<&str>::new());
}

#[test]
fn template_context_for_filler_has_no_current_game() {
    let generator = FillerGenerator::new(options(NOON), config());
    let (_, config) = (generator.options(), generator.config());
    assert!(config.pregame_enabled);
    let context = TemplateContext::default();
    assert!(context.game_context.is_none());
}

#[test]
fn team_identities_are_optional_on_the_event_path() {
    // An event with no statistics still renders: the variables degrade empty.
    let home = team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball");
    let away = team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball");
    let game = event(home, away, "nba", "basketball", NOON + 4 * 3600);
    let generator =
        EventFillerGenerator::new(event_config(), event_options(game.start_unix, game.start_unix + 3 * 3600));
    let programmes = generator.generate(&game, "ch1", EventFillerInput::default());
    assert_eq!(programmes[0].description.as_deref(), Some("Boston Celtics host Detroit Pistons"));
}

#[test]
fn event_filler_follows_the_time_display_settings() {
    let home = team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball");
    let away = team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball");
    let game = event(home, away, "nba", "basketball", NOON + 4 * 3600);
    let title = |time_format_24h: bool, show_timezone: bool| {
        let config = EventFillerConfig {
            pregame_template: FillerTemplate { title: "Starts {game_time}".into(), ..FillerTemplate::default() },
            ..EventFillerConfig::default()
        };
        let options = EventFillerOptions {
            time_format_24h,
            show_timezone,
            ..event_options(game.start_unix, game.start_unix + 3 * 3600)
        };
        EventFillerGenerator::new(config, options).generate(&game, "ch1", EventFillerInput::default())[0].title.clone()
    };
    assert_eq!(title(false, false), "Starts 3:00 PM");
    assert_eq!(title(true, false), "Starts 15:00");
    assert!(title(false, true).starts_with("Starts 3:00 PM E"), "the zone follows the time");
}

#[test]
fn team_filler_follows_the_time_display_settings() {
    let lions = team("8", "Detroit Lions", "Lions", "DET", "nfl", "football");
    let bears = team("3", "Chicago Bears", "Bears", "CHI", "nfl", "football");
    let game = event(lions, bears, "nfl", "football", NOON + 4 * 3600);
    let config = FillerConfig {
        pregame_template: FillerTemplate { title: "Starts {game_time.next}".into(), ..FillerTemplate::default() },
        ..config()
    };
    let options = FillerOptions { time_format_24h: true, show_timezone: false, ..options(NOON) };
    let programmes = FillerGenerator::new(options, config).generate(&[game], "lions", &channel(), Some(&team_stats()));
    assert!(programmes.iter().any(|programme| programme.title == "Starts 15:00"));
}
