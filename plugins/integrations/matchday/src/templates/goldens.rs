//! Starter goldens: each starter template rendered against the fixture
//! families and compared field by field with the stored guide snapshots under
//! `tests/fixtures/templates`.

use crate::{
    filler::{
        event::{EventFillerConfig, EventFillerInput, EventFillerOptions},
        team::FillerGenerator,
        FillerConfig, FillerOptions, Programme,
    },
    model::{Event, SeasonType, Team, TeamStats, Venue},
    templates::{
        conditions::ConditionSelector,
        context::{GameContext, RenderSettings, TeamChannelContext, TemplateContext},
        model::Template,
        resolver::TemplateResolver,
    },
};

/// Frozen clock: 2026-07-10 11:00 EDT (15:00 UTC).
const NOW_UNIX: i64 = 1_783_695_600;
/// The 19:00 UTC family event.
const EVENT_START: i64 = 1_783_710_000;
const TZ: &str = "America/New_York";

fn team(id: &str, name: &str, short: &str, abbrev: &str, league: &str, sport: &str) -> Team {
    crate::templates::testing::team(id, name, short, abbrev, league, sport)
}

fn stats(record: &str) -> TeamStats { crate::templates::testing::stats(record) }

fn venue(name: &str, city: &str, state: &str) -> Option<Venue> {
    Some(Venue {
        name: name.to_string(),
        city: Some(city.to_string()),
        state: (!state.is_empty()).then(|| state.to_string()),
        ..Venue::default()
    })
}

fn event(home: Team, away: Team, league: &str, sport: &str, start_unix: i64) -> Event {
    let mut event = crate::templates::testing::event(home, away, league, sport, start_unix);
    event.name = String::new();
    event.short_name = String::new();
    event
}

fn settings() -> RenderSettings {
    RenderSettings { timezone: TZ.parse().expect("timezone"), now_unix: NOW_UNIX, ..RenderSettings::default() }
}

/// The rendered surfaces of one programme.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fields {
    title: String,
    subtitle: String,
    description: String,
    categories: Vec<String>,
    icon: String,
}

fn resolve_fields(
    template: &Template,
    game: Option<&GameContext>,
    context: &TemplateContext,
    include_categories: bool,
    render: &RenderSettings,
) -> Fields {
    let resolver = TemplateResolver::new(render.clone());
    let selection = ConditionSelector::new().select_fields(&template.conditional_descriptions, Some(context), game);
    let pick = |field: &str, fallback: &str| {
        let chosen = selection.fields.get(field).filter(|value| !value.is_empty()).map_or(fallback, String::as_str);
        resolver.resolve(chosen, context)
    };
    let categories = if include_categories {
        template
            .xmltv_categories
            .iter()
            .map(|category| resolver.resolve(category, context))
            .filter(|category| !category.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    Fields {
        title: pick("title", &template.title_format),
        subtitle: pick("subtitle", &template.subtitle_template),
        description: selection
            .fields
            .get("description")
            .map_or_else(String::new, |value| resolver.resolve(value, context)),
        categories,
        icon: resolver.resolve_art(template.art(), context),
    }
}

fn select(
    filler_type: crate::filler::FillerType,
    config: &FillerConfig,
    context: &TemplateContext,
    is_offseason: bool,
) -> crate::templates::model::FillerTemplate {
    FillerGenerator::new(FillerOptions::default(), config.clone()).select_register_template(
        filler_type,
        context,
        is_offseason,
    )
}

fn filler_fields(
    template: &crate::templates::model::FillerTemplate,
    context: &TemplateContext,
    render: &RenderSettings,
) -> Fields {
    let resolver = TemplateResolver::new(render.clone());
    let description = template
        .description
        .iter()
        .chain(template.description_fallbacks.iter())
        .find_map(|candidate| {
            if candidate.is_empty() {
                return None;
            }
            let value = resolver.resolve(candidate, context);
            (!value.trim().is_empty()).then_some(value)
        })
        .unwrap_or_default();
    Fields {
        title: resolver.resolve(&template.title, context),
        subtitle: template.subtitle.as_deref().map(|subtitle| resolver.resolve(subtitle, context)).unwrap_or_default(),
        description,
        categories: Vec::new(),
        icon: template
            .art_url
            .as_deref()
            .filter(|art| !art.is_empty())
            .map(|art| resolver.resolve_art(art, context))
            .unwrap_or_default(),
    }
}

/// Parses the `<programme>` blocks of a guide snapshot.
fn parse_golden(xml: &str) -> Vec<Fields> {
    let unescape = |value: &str| {
        value
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
    };
    let mut blocks = Vec::new();
    let mut current: Option<Fields> = None;
    for line in xml.lines() {
        let line = line.trim();
        if line.starts_with("<programme ") {
            current = Some(Fields {
                title: String::new(),
                subtitle: String::new(),
                description: String::new(),
                categories: Vec::new(),
                icon: String::new(),
            });
            continue;
        }
        let Some(fields) = current.as_mut() else {
            continue;
        };
        let text_of = |tag: &str| {
            let open = format!("<{tag}");
            let close = format!("</{tag}>");
            line.strip_prefix(open.as_str())
                .and_then(|rest| rest.split_once('>'))
                .and_then(|(_, tail)| tail.strip_suffix(close.as_str()))
                .map(unescape)
        };
        if let Some(value) = text_of("title") {
            fields.title = value;
        } else if let Some(value) = text_of("sub-title") {
            fields.subtitle = value;
        } else if let Some(value) = text_of("desc") {
            fields.description = value;
        } else if let Some(value) = text_of("category") {
            fields.categories.push(value);
        } else if let Some(src) = line.strip_prefix("<icon src=\"").and_then(|rest| rest.split_once('"')) {
            fields.icon = unescape(src.0);
        } else if line.starts_with("</programme>") {
            blocks.push(current.take().expect("a block is open"));
        }
    }
    blocks
}

fn golden(name: &str) -> Vec<Fields> {
    let path = format!("tests/fixtures/templates/{name}.xml");
    let xml = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path}: {err}"));
    parse_golden(&xml)
}

fn first_where(blocks: &[Fields], predicate: impl Fn(&Fields) -> bool) -> Fields {
    blocks
        .iter()
        .find(|block| predicate(block))
        .cloned()
        .unwrap_or_else(|| panic!("no matching programme in the golden"))
}

// --- fixture families -------------------------------------------------------

fn nba_fixture() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats) {
    let home = team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball");
    let away = team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball");
    let mut current = event(home.clone(), away.clone(), "nba", "basketball", EVENT_START);
    current.venue = venue("The Palace", "Auburn Hills", "MI");
    current.home_last_five = "4-1".into();
    current.away_last_five = "2-3".into();
    current.series_summary = "Series tied 1-1".into();
    event_context(&home, current, stats("10-2"), stats("8-4"))
}

fn soccer_fixture() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats) {
    let home = team("1", "Chelsea", "Chelsea", "CHE", "eng.1", "soccer");
    let away = team("2", "Arsenal", "Arsenal", "ARS", "eng.1", "soccer");
    let mut current = event(home.clone(), away, "eng.1", "soccer", EVENT_START);
    current.venue = venue("Stamford Bridge", "London", "");
    current.home_last_five = "3-2".into();
    current.away_last_five = "4-1".into();
    event_context(&home, current, stats("10-2-5"), stats("12-3-2"))
}

fn college_fixture() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats) {
    let home = team("1", "Arkansas Razorbacks", "Razorbacks", "ARK", "mens-college-basketball", "basketball");
    let away = team("2", "Texas A&M Aggies", "Aggies", "TAMU", "mens-college-basketball", "basketball");
    let mut current = event(home.clone(), away, "mens-college-basketball", "basketball", EVENT_START);
    current.venue = venue("Bud Walton Arena", "Fayetteville", "AR");
    current.home_last_five = "4-1".into();
    current.away_last_five = "3-2".into();
    let mut ours = stats("20-7");
    ours.rank = Some(20);
    ours.conference = Some("Southeastern Conference".into());
    ours.conference_abbrev = Some("SEC".into());
    ours.conference_id = Some("8".into());
    let mut theirs = stats("19-8");
    theirs.rank = Some(15);
    theirs.conference = Some("Southeastern Conference".into());
    theirs.conference_abbrev = Some("SEC".into());
    theirs.conference_id = Some("8".into());
    event_context(&home, current, ours, theirs)
}

fn national_fixture() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats) {
    let home = team("1", "Spain", "Spain", "ESP", "fifa.world", "soccer");
    let away = team("2", "Belgium", "Belgium", "BEL", "fifa.world", "soccer");
    let mut current = event(home.clone(), away, "fifa.world", "soccer", EVENT_START);
    current.venue = venue("MetLife Stadium", "East Rutherford", "");
    current.home_last_five = "4-1".into();
    current.away_last_five = "3-2".into();
    event_context(&home, current, stats("10-2-5"), stats("9-3-4"))
}

fn combat_fixture() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats) {
    let home = team("1", "Alexander Volkanovski", "Volkanovski", "VOL", "ufc", "mma");
    let away = team("2", "Diego Lopes", "Lopes", "LOP", "ufc", "mma");
    // A fight card's own programme starts with the segment this channel carries.
    let mut current = event(home.clone(), away, "ufc", "mma", EVENT_START + 6 * 3600);
    current.name = "UFC 325: Volkanovski vs Lopes".into();
    current.short_name = "UFC 325".into();
    current.venue = venue("T-Mobile Arena", "Las Vegas", "");
    let mut game = GameContext::event(current.clone());
    game.card_segment = Some("main_card".into());
    let config = TeamChannelContext {
        team_id: home.id.clone(),
        league: "ufc".into(),
        sport: "mma".into(),
        team_name: home.name.clone(),
        team_abbrev: Some(home.abbreviation.clone()),
        team_short_name: Some(home.short_name.clone()),
        ..TeamChannelContext::default()
    };
    let context = TemplateContext {
        game_context: Some(game.clone()),
        team_config: config.clone(),
        next_game: Some(game.clone()),
        last_game: Some(game),
        ..TemplateContext::default()
    };
    (context, config, vec![current], stats("1-0"))
}

fn tennis_fixture() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats) {
    let home = team("1", "Carlos Alcaraz", "Alcaraz", "ALC", "atp", "tennis");
    let away = team("2", "Jannik Sinner", "Sinner", "SIN", "atp", "tennis");
    let mut current = event(home.clone(), away, "atp", "tennis", EVENT_START);
    current.venue = venue("Centre Court", "London", "");
    current.tournament_name = Some("Wimbledon".into());
    current.round_name = Some("Final".into());
    current.draw_type = Some("Men's Singles".into());
    current.is_major = true;
    event_context(&home, current, stats("10-2"), stats("9-3"))
}

fn racing_fixture() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats) {
    let car = team("1", "Navy 250", "Navy 250", "N250", "nascar-cup", "racing");
    let mut current = event(car.clone(), car.clone(), "nascar-cup", "racing", EVENT_START);
    current.name = "Navy 250".into();
    current.short_name = "Navy 250".into();
    current.circuit_name = Some("Nashville Superspeedway".into());
    current.venue = venue("Nashville Superspeedway", "Lebanon", "TN");
    current.sessions = vec![
        crate::templates::testing::racing_session("fp1", "Practice 1", EVENT_START, vec![]),
        crate::templates::testing::racing_session("qualifying", "Qualifying", EVENT_START + 86_400, vec![]),
        crate::templates::testing::racing_session("race", "Race", EVENT_START + 172_800, vec![]),
    ];
    let mut game = GameContext::event(current.clone());
    game.card_segment = Some("fp1".into());
    let config = TeamChannelContext {
        team_id: car.id.clone(),
        league: "nascar-cup".into(),
        sport: "racing".into(),
        team_name: car.name.clone(),
        team_abbrev: Some(car.abbreviation.clone()),
        team_short_name: Some(car.short_name.clone()),
        ..TeamChannelContext::default()
    };
    let context = TemplateContext {
        game_context: Some(game.clone()),
        team_config: config.clone(),
        next_game: Some(game.clone()),
        last_game: Some(game),
        ..TemplateContext::default()
    };
    (context, config, vec![current], stats("0-0"))
}

/// A team channel's context plus last/current/next schedule around the clock.
fn event_context(
    home: &Team,
    current: Event,
    ours: TeamStats,
    theirs: TeamStats,
) -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats) {
    let league = current.league.clone();
    let sport = current.sport.clone();
    let last_opponent = team("3", "New York Knicks", "Knicks", "NYK", &league, &sport);
    let next_opponent = team("4", "Chicago Bulls", "Bulls", "CHI", &league, &sport);
    let mut last = crate::templates::testing::final_event(
        event(home.clone(), last_opponent, &league, &sport, EVENT_START - 172_800),
        104,
        112,
    );
    last.status.state = crate::model::StatusState::Final;
    let next = event(home.clone(), next_opponent, &league, &sport, EVENT_START + 172_800);
    let schedule = vec![last, current.clone(), next];

    let mut game = GameContext::event(current);
    game.is_home = true;
    game.team = Some(home.clone());
    game.opponent = Some(schedule[1].away.clone());
    game.opponent_stats = Some(theirs);
    let config = TeamChannelContext {
        team_id: home.id.clone(),
        league: league.clone(),
        sport: sport.clone(),
        team_name: home.name.clone(),
        team_abbrev: Some(home.abbreviation.clone()),
        team_short_name: Some(home.short_name.clone()),
        ..TeamChannelContext::default()
    };
    let context = TemplateContext {
        game_context: Some(game.clone()),
        team_config: config.clone(),
        team_stats: Some(ours.clone()),
        team: Some(home.clone()),
        next_game: Some(game.clone()),
        last_game: Some(game),
        ..TemplateContext::default()
    };
    (context, config, schedule, ours)
}

fn template(name: &str) -> &'static Template {
    Template::default_named(name).unwrap_or_else(|| panic!("{name} is seeded"))
}

// --- expectations -----------------------------------------------------------

fn event_block(golden_blocks: &[Fields]) -> Fields { first_where(golden_blocks, |block| !block.categories.is_empty()) }

fn pregame_block(golden_blocks: &[Fields]) -> Fields {
    first_where(golden_blocks, |block| block.title.starts_with("Coming up"))
}

fn event_starter_case(
    name: &str,
    golden_name: &str,
    fixture: fn() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats),
) {
    let template = template(name);
    let (context, _, _, _) = fixture();
    let golden_blocks = golden(golden_name);
    let expected = event_block(&golden_blocks);
    let render = settings();
    let rendered = resolve_fields(template, context.game_context.as_ref(), &context, true, &render);
    assert_eq!(rendered.title, expected.title, "{name}: event title");
    assert_eq!(rendered.subtitle, expected.subtitle, "{name}: event subtitle");
    assert_eq!(rendered.description, expected.description, "{name}: event description");
    assert_eq!(rendered.categories, expected.categories, "{name}: event categories");
    // The golden icon records the starter template's relative path; with the
    // default empty base URL the resolver omits it.
    assert_eq!(rendered.icon, "", "{name}: event icon with an empty base URL");

    // Filler registers, rendered from the same context.
    let config = EventFillerConfig {
        pregame_template: template.pregame_fallback.clone(),
        postgame_template: template.postgame_fallback.clone(),
        postgame_rows: template.postgame_conditional_rows.clone(),
        ..EventFillerConfig::default()
    };
    let pregame = filler_fields(
        &select(crate::filler::FillerType::Pregame, &to_team_config(&config), &context, false),
        &context,
        &render,
    );
    let expected = pregame_block(&golden_blocks);
    assert_eq!(pregame.title, expected.title, "{name}: pregame title");
    assert_eq!(pregame.subtitle, expected.subtitle, "{name}: pregame subtitle");
    assert_eq!(pregame.description, expected.description, "{name}: pregame description");
    assert_eq!(pregame.icon, "", "{name}: pregame icon with an empty base URL");

    // With a base URL the golden relative paths resolve under the prefix,
    // while a golden with no icon stays empty.
    let with_base = RenderSettings { art_base_url: "https://art.example".into(), ..render.clone() };
    let rendered = resolve_fields(template, context.game_context.as_ref(), &context, true, &with_base);
    let expected_event = event_block(&golden_blocks);
    let expected_event_icon = if expected_event.icon.is_empty() {
        String::new()
    } else {
        format!("https://art.example/{}", expected_event.icon)
    };
    assert_eq!(rendered.icon, expected_event_icon, "{name}: event icon with a base URL");
    let pregame = filler_fields(
        &select(crate::filler::FillerType::Pregame, &to_team_config(&config), &context, false),
        &context,
        &with_base,
    );
    let expected_pregame = pregame_block(&golden_blocks);
    let expected_pregame_icon = if expected_pregame.icon.is_empty() {
        String::new()
    } else {
        format!("https://art.example/{}", expected_pregame.icon)
    };
    assert_eq!(pregame.icon, expected_pregame_icon, "{name}: pregame icon with a base URL");
}

fn to_team_config(config: &EventFillerConfig) -> FillerConfig {
    FillerConfig {
        pregame_enabled: config.pregame_enabled,
        pregame_template: config.pregame_template.clone(),
        postgame_enabled: config.postgame_enabled,
        postgame_template: config.postgame_template.clone(),
        postgame_rows: config.postgame_rows.clone(),
        ..FillerConfig::default()
    }
}

#[test]
fn default_event_starter_matches_its_golden() {
    event_starter_case("Default Event (Starter)", "default_event", nba_fixture);
}

#[test]
fn college_event_starter_matches_its_golden() {
    event_starter_case("College Event (Starter)", "college_event", college_fixture);
}

#[test]
fn soccer_club_event_starter_matches_its_golden() {
    event_starter_case("Soccer Club Event (Starter)", "soccer_club_event", soccer_fixture);
}

#[test]
fn international_event_starter_matches_its_golden() {
    event_starter_case("International Event (Starter)", "international_event", national_fixture);
}

#[test]
fn combat_event_starter_matches_its_golden() {
    event_starter_case("Combat Event (Starter)", "combat_event", combat_fixture);
}

#[test]
fn tennis_event_starter_matches_its_golden() {
    event_starter_case("Tennis Event (Starter)", "tennis_event", tennis_fixture);
}

#[test]
fn racing_event_starter_matches_its_golden() {
    event_starter_case("Racing Event (Starter)", "racing_event", racing_fixture);
}

#[test]
fn default_team_starter_matches_its_golden() {
    event_starter_case("Default Team (Starter)", "default_team", nba_fixture);
}

#[test]
fn soccer_team_starter_matches_its_golden() {
    event_starter_case("Soccer Team (Starter)", "soccer_team", soccer_fixture);
}

#[test]
fn college_team_starter_matches_its_golden() {
    event_starter_case("College Team (Starter)", "college_team", college_fixture);
}

// --- team filler windowing --------------------------------------------------

fn team_filler_options() -> FillerOptions {
    FillerOptions {
        output_days_ahead: 3,
        lookback_hours: 6,
        epg_timezone: TZ.to_string(),
        now_unix: NOW_UNIX,
        pregame_buffer_minutes: 0,
        ..FillerOptions::default()
    }
}

fn day_fillers(
    template: &Template,
    fixture: fn() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats),
) -> Vec<Programme> {
    day_fillers_with_base(template, fixture, "")
}

fn day_fillers_with_base(
    template: &Template,
    fixture: fn() -> (TemplateContext, TeamChannelContext, Vec<Event>, TeamStats),
    art_base_url: &str,
) -> Vec<Programme> {
    let (context, config, schedule, stats) = fixture();
    let mut options = team_filler_options();
    options.art_base_url = art_base_url.to_string();
    options.stats_by_team.insert(config.team_id.clone(), stats.clone());
    if let Some(game) = context.game_context.as_ref() {
        if let (Some(opponent), Some(opponent_stats)) = (game.opponent.as_ref(), game.opponent_stats.as_ref()) {
            options.stats_by_team.insert(opponent.id.clone(), opponent_stats.clone());
        }
    }
    let generator = FillerGenerator::new(options, FillerConfig::from_template(template));
    generator.generate(&schedule, "ch1", &config, Some(&stats))
}

#[test]
fn team_filler_uses_six_hour_blocks_and_covers_the_day() {
    let programme = day_fillers(template("Default Team (Starter)"), nba_fixture);
    assert!(!programme.is_empty());
    for window in programme.windows(2) {
        if window[0].channel_id == window[1].channel_id {
            assert!(window[0].stop <= window[1].start, "filler programmes must not overlap");
        }
    }
    let pregame: Vec<&Programme> = programme.iter().filter(|p| p.title.starts_with("Coming up")).collect();
    assert!(!pregame.is_empty(), "a game day must open with pregame filler");
    assert_eq!(pregame[0].title, "Coming up: NBA Basketball at 3:00 PM EDT");
    assert_eq!(pregame[0].subtitle.as_deref(), Some("Detroit Pistons at Boston Celtics"));
    assert_eq!(
        pregame[0].description.as_deref(),
        Some("The Boston Celtics (10-2) host the Detroit Pistons (8-4) today at 3:00 PM EDT.")
    );
    assert_eq!(pregame[0].icon, None);

    // With a base URL the same filler resolves under the prefix.
    let with_base = day_fillers_with_base(template("Default Team (Starter)"), nba_fixture, "https://art.example");
    let pregame: Vec<&Programme> = with_base.iter().filter(|p| p.title.starts_with("Coming up")).collect();
    assert!(!pregame.is_empty());
    assert_eq!(
        pregame[0].icon.as_deref(),
        Some("https://art.example/nba/DetroitPistons/BostonCeltics/cover.png?style=1&logo=true&fallback=true")
    );
}

#[test]
fn an_idle_day_renders_the_next_game_line() {
    let golden_blocks = golden("default_team");
    let expected = first_where(&golden_blocks, |block| block.title.starts_with("No "));
    let programme = day_fillers(template("Default Team (Starter)"), nba_fixture);
    let idle = first_where(
        &programme
            .iter()
            .map(|p| Fields {
                title: p.title.clone(),
                subtitle: p.subtitle.clone().unwrap_or_default(),
                description: p.description.clone().unwrap_or_default(),
                categories: Vec::new(),
                icon: String::new(),
            })
            .collect::<Vec<_>>(),
        |block| block.title.starts_with("No "),
    );
    assert_eq!(idle.title, expected.title);
    assert_eq!(idle.subtitle, expected.subtitle);
    assert_eq!(idle.description, expected.description);
}

#[test]
fn a_day_without_a_game_becomes_idle() {
    let (_, config, _, stats) = nba_fixture();
    let template = template("Default Team (Starter)");
    let generator = FillerGenerator::new(team_filler_options(), FillerConfig::from_template(template));
    let next = crate::templates::testing::event(
        team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball"),
        team("4", "Chicago Bulls", "Bulls", "CHI", "nba", "basketball"),
        "nba",
        "basketball",
        EVENT_START + 172_800,
    );
    let programmes = generator.generate(&[next], "ch1", &config, Some(&stats));
    let idle: Vec<&Programme> = programmes.iter().filter(|p| p.title.starts_with("No ")).collect();
    assert!(!idle.is_empty(), "an idle day must be filled");
    assert_eq!(idle[0].title, "No Boston Celtics Game Today");
    assert!(idle[0].description.as_deref().is_some_and(|text| text.starts_with("Next game: vs the Chicago Bulls")));
}

#[test]
fn the_offseason_register_replaces_idle_when_no_game_follows() {
    let (_, config, _, stats) = nba_fixture();
    let template = template("Default Team (Starter)");
    let generator = FillerGenerator::new(team_filler_options(), FillerConfig::from_template(template));
    let programmes = generator.generate(&[], "ch1", &config, Some(&stats));
    assert!(!programmes.is_empty());
    assert!(programmes.iter().all(|p| p.title.starts_with("No ")));
    assert!(programmes.iter().any(|p| p.subtitle.as_deref() == Some("No upcoming games scheduled")));
    assert!(programmes
        .iter()
        .any(|p| p.description.as_deref() == Some("No upcoming Boston Celtics games are scheduled.")));
}

#[test]
fn event_filler_wraps_a_single_event() {
    use crate::filler::event::EventFillerGenerator;

    let (context, _, schedule, _) = nba_fixture();
    let template = template("Default Event (Starter)");
    let event = schedule[1].clone();
    let options = EventFillerOptions {
        epg_start_unix: Some(NOW_UNIX - 21_600),
        epg_end_unix: Some(event.start_unix + 108_000),
        epg_timezone: TZ.to_string(),
        now_unix: NOW_UNIX,
        ..EventFillerOptions::default()
    };
    let generator = EventFillerGenerator::new(EventFillerConfig::from_template(template), options);
    let _ = &context;
    let result = generator.generate_with_counts(
        &event,
        "guide-event-e1",
        EventFillerInput { away_stats: Some(&stats("8-4")), ..EventFillerInput::default() },
    );
    assert!(result.pregame_count > 0, "pregame filler expected");
    assert!(result.postgame_count > 0, "postgame filler expected");
    assert_eq!(result.programmes.len(), result.pregame_count + result.postgame_count);
    let pregame = &result.programmes[0];
    assert_eq!(pregame.title, "Coming up: NBA Basketball at 3:00 PM EDT");
    assert_eq!(pregame.start, NOW_UNIX - 21_600);
    // The blocks align to 00/06/12/18 local time: the run starts at 05:00 EDT, so
    // the first block ends at 06:00 and the next one spans the full six hours.
    assert_eq!(pregame.stop, pregame.start + 3600);
    assert_eq!(result.programmes[1].stop - result.programmes[1].start, 6 * 3600);
    assert_eq!(result.programmes[2].stop, event.start_unix, "the last pregame block ends at kickoff");
    assert!(result.programmes.iter().all(|programme| programme.start < programme.stop));
    assert!(result.programmes.iter().all(|programme| programme.channel_id == "guide-event-e1"));
}

#[test]
fn a_postponed_event_prefixes_its_filler() {
    use crate::filler::event::EventFillerGenerator;

    let (_, _, schedule, _) = nba_fixture();
    let template = template("Default Event (Starter)");
    let mut event = schedule[1].clone();
    event.status.state = crate::model::StatusState::Postponed;
    let options = EventFillerOptions {
        epg_start_unix: Some(NOW_UNIX - 3600),
        epg_end_unix: Some(event.start_unix + 3600),
        epg_timezone: TZ.to_string(),
        now_unix: NOW_UNIX,
        ..EventFillerOptions::default()
    };
    let generator = EventFillerGenerator::new(EventFillerConfig::from_template(template), options);
    let programmes = generator.generate(&event, "ch1", EventFillerInput::default());
    assert!(!programmes.is_empty());
    assert!(programmes.iter().all(|programme| programme.title.starts_with("Postponed: ")));
}

#[test]
fn the_exception_keyword_reaches_filler_text() {
    use crate::filler::event::EventFillerGenerator;

    let (_, _, schedule, _) = nba_fixture();
    let mut template = template("Default Event (Starter)").clone();
    template.pregame_fallback.title = "{exception_keyword}: {matchup}".into();
    let event = schedule[1].clone();
    let options = EventFillerOptions {
        epg_start_unix: Some(NOW_UNIX - 3600),
        epg_end_unix: Some(event.start_unix),
        epg_timezone: TZ.to_string(),
        now_unix: NOW_UNIX,
        ..EventFillerOptions::default()
    };
    let generator = EventFillerGenerator::new(EventFillerConfig::from_template(&template), options);
    let programmes = generator.generate(
        &event,
        "ch1",
        EventFillerInput { exception_keyword: Some("4K"), ..EventFillerInput::default() },
    );
    assert!(!programmes.is_empty());
    assert_eq!(programmes[0].title, "4K: Detroit Pistons @ Boston Celtics");
}

#[test]
fn seasonal_and_playoff_templates_share_the_engine() {
    // A postseason event gets the season-type variables.
    let mut current = crate::templates::testing::event(
        team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball"),
        team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball"),
        "nba",
        "basketball",
        EVENT_START,
    );
    current.season_type = Some(SeasonType::Postseason);
    current.game_event_note = "NBA Finals - Game 5".into();
    let context = TemplateContext { game_context: Some(GameContext::event(current)), ..TemplateContext::default() };
    let resolver = TemplateResolver::new(settings());
    assert_eq!(resolver.resolve("{is_playoff}/{season_type}/{series_game}", &context), "true/postseason/Game 5");
}
