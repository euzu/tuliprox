//! Keyword-table tests: custom regex extraction, date-format learning, league
//! name resolution, sport target parsing and the built-in data itself.

use crate::matching::{
    classifier::{
        extract_date_with_custom_regex, extract_fighters_with_custom_regex, extract_teams_with_custom_regex,
        infer_date_formats, parse_date_string, parse_time_string, CustomRegexConfig,
    },
    constants,
    detection::{
        parse_league_target, parse_sport_target, resolve_league_code, resolve_league_name, DetectionKeywords, Target,
    },
    tests::reference_day,
    Hint,
};
use chrono::{NaiveDate, NaiveTime};

fn date(year: i32, month: u32, day: u32) -> NaiveDate { NaiveDate::from_ymd_opt(year, month, day).expect("valid date") }

fn keywords() -> &'static DetectionKeywords { DetectionKeywords::builtin() }

#[test]
fn named_groups_take_precedence_over_numbered_groups() {
    let config = CustomRegexConfig::default().with_teams(r"(?P<team1>[\w ]+?) (vs|v) (?P<team2>[\w ]+)");
    assert_eq!(
        extract_teams_with_custom_regex("Lakers vs Celtics", &config),
        (Some("Lakers".to_string()), Some("Celtics".to_string()), true)
    );

    let config = CustomRegexConfig::default().with_teams(r"(ESPN|FOX): (?P<team1>[\w ]+?) vs (?P<team2>[\w ]+)");
    assert_eq!(
        extract_teams_with_custom_regex("ESPN: Yankees vs Red Sox", &config),
        (Some("Yankees".to_string()), Some("Red Sox".to_string()), true)
    );

    let config = CustomRegexConfig::default().with_fighters(r"(?P<fighter1>[\w ]+?) (vs|v) (?P<fighter2>[\w ]+)");
    assert_eq!(
        extract_fighters_with_custom_regex("Jones vs Miocic", &config),
        (Some("Jones".to_string()), Some("Miocic".to_string()), true)
    );
}

#[test]
fn an_unnamed_two_group_pattern_uses_the_first_two_groups() {
    let config = CustomRegexConfig::default().with_teams(r"([\w ]+?) vs ([\w ]+)");
    assert_eq!(
        extract_teams_with_custom_regex("Lakers vs Celtics", &config),
        (Some("Lakers".to_string()), Some("Celtics".to_string()), true)
    );
    let config = CustomRegexConfig::default().with_teams(r"(?P<away>[\w ]+?) at (?P<home>[\w ]+)");
    assert_eq!(
        extract_teams_with_custom_regex("Yankees at Red Sox", &config),
        (Some("Yankees".to_string()), Some("Red Sox".to_string()), true)
    );
}

#[test]
fn a_declared_named_group_that_captures_nothing_fails_closed() {
    let config = CustomRegexConfig::default().with_teams(r"(?P<team1>[\w ]+?) vs ?(?P<team2>[\w ]*)");
    assert_eq!(extract_teams_with_custom_regex("Lakers vs", &config), (None, None, false));
    let config = CustomRegexConfig::default().with_teams(r"(?P<team1>\w+) vs (?P<team2>\w+)");
    assert_eq!(extract_teams_with_custom_regex("Grand Prix Qualifying", &config), (None, None, false));
}

#[test]
fn javascript_named_groups_are_accepted() {
    let config = CustomRegexConfig::default().with_teams(r"(?<team1>[\w ]+?) vs (?<team2>[\w ]+)");
    assert_eq!(
        extract_teams_with_custom_regex("Lakers vs Celtics", &config),
        (Some("Lakers".to_string()), Some("Celtics".to_string()), true)
    );
}

#[test]
fn yearless_custom_dates_parse() {
    let today = reference_day();
    let config = CustomRegexConfig::default().with_date(r"(?P<date>\d{1,2}/\d{1,2})(?!\d)");
    assert_eq!(extract_date_with_custom_regex("MLB 7/15 Tigers vs Royals", &config, today).0, Some(date(2026, 7, 15)));
    assert_eq!(extract_date_with_custom_regex("EPL 15/7 Fulham vs Burnley", &config, today).0, Some(date(2026, 7, 15)));

    let config = CustomRegexConfig::default().with_date(r"(?P<date>\d{1,2}-\d{1,2})(?!\d)");
    assert_eq!(extract_date_with_custom_regex("NBA 7-15 Lakers vs Celtics", &config, today).0, Some(date(2026, 7, 15)));
}

#[test]
fn word_month_custom_dates_parse() {
    let today = reference_day();
    let config = CustomRegexConfig::default().with_date(r"(?P<date>[A-Za-z]+ \d{1,2},? \d{4})");
    assert_eq!(extract_date_with_custom_regex("UFC Jan 14 2026 Card", &config, today).0, Some(date(2026, 1, 14)));
    assert_eq!(
        extract_date_with_custom_regex("Boxing January 14, 2026 PPV", &config, today).0,
        Some(date(2026, 1, 14))
    );

    let config = CustomRegexConfig::default().with_date(r"(?P<date>\d{1,2}\.\d{1,2}\.\d{4})");
    assert_eq!(extract_date_with_custom_regex("DEL 15.07.2026 Spiel", &config, today).0, Some(date(2026, 7, 15)));
}

#[test]
fn a_month_and_day_only_configuration_extracts_a_trusted_date() {
    let config = CustomRegexConfig::default().with_month(r"m(?P<month>\d{2})").with_day(r"d(?P<day>\d{2})");
    let (extracted, trusted) = extract_date_with_custom_regex("A vs B m07 d16", &config, reference_day());
    assert_eq!(extracted, Some(date(2026, 7, 16)));
    assert!(trusted);
}

#[test]
fn a_learned_format_is_used_and_trusted() {
    let mut config = CustomRegexConfig::default().with_date(r"(?P<date>\d{2}/\d{2}/\d{4})");
    let samples = ["A vs B 16/07/2026".to_string(), "C vs D 05/07/2026".to_string()];
    config.learn_date_format(&samples, reference_day());
    assert_eq!(config.learned_date_formats(), Some(["%d/%m/%Y".to_string()].as_slice()));
    let (extracted, trusted) = extract_date_with_custom_regex("C vs D 05/07/2026", &config, reference_day());
    assert_eq!(extracted, Some(date(2026, 7, 5)));
    assert!(trusted);
}

#[test]
fn an_unlearned_blob_date_is_guessed_us_first_and_untrusted() {
    let config = CustomRegexConfig::default().with_date(r"(?P<date>\d{2}/\d{2}/\d{4})");
    let (extracted, trusted) = extract_date_with_custom_regex("C vs D 05/07/2026", &config, reference_day());
    assert_eq!(extracted, Some(date(2026, 5, 7)));
    assert!(!trusted);
}

#[test]
fn component_groups_are_declared_and_trusted() {
    let mut config = CustomRegexConfig::default().with_date(r"(?P<day>\d{2})/(?P<month>\d{2})/(?P<year>\d{4})");
    config.learn_date_format(&["C vs D 05/07/2026".to_string()], reference_day());
    assert_eq!(config.learned_date_formats(), None);
    let (extracted, trusted) = extract_date_with_custom_regex("C vs D 05/07/2026", &config, reference_day());
    assert_eq!(extracted, Some(date(2026, 7, 5)));
    assert!(trusted);
}

#[test]
fn infer_date_formats_prefers_the_reading_that_clusters_near_today() {
    assert_eq!(
        infer_date_formats(&["16/07/2026".to_string(), "05/07/2026".to_string()], 60, reference_day()),
        Some(vec!["%d/%m/%Y".to_string()])
    );
    let pinned = date(2026, 8, 9);
    assert_eq!(
        infer_date_formats(&["08/08/2026".to_string(), "09/08/2026".to_string(), "10/08/2026".to_string()], 60, pinned),
        Some(vec!["%d/%m/%Y".to_string()])
    );
    let pinned = date(2026, 6, 6);
    assert_eq!(
        infer_date_formats(&["05/05/2026".to_string(), "07/07/2026".to_string()], 60, pinned),
        Some(vec!["%m/%d/%Y".to_string()])
    );
    let pinned = date(2026, 3, 4);
    assert_eq!(
        infer_date_formats(&["03/03/2026".to_string(), "04/03/2026".to_string(), "05/03/2026".to_string()], 60, pinned),
        Some(vec!["%d/%m/%Y".to_string()])
    );
    assert_eq!(infer_date_formats(&["16/07/2026".to_string(), "July 5".to_string()], 60, reference_day()), None);
    assert_eq!(infer_date_formats(&[], 60, reference_day()), None);
}

#[test]
fn the_default_date_parser_tries_shapes_us_first() {
    let today = reference_day();
    assert_eq!(parse_date_string("14 Jan", None, today), Some(date(2026, 1, 14)));
    assert_eq!(parse_date_string("January 14, 2026", None, today), Some(date(2026, 1, 14)));
    assert_eq!(parse_date_string("01/14/2026", None, today), Some(date(2026, 1, 14)));
    assert_eq!(parse_date_string("1st Feb", None, today), Some(date(2026, 2, 1)));
    assert_eq!(parse_date_string("01/14/2026", Some(&["%d/%m/%Y".to_string()]), today), None);
}

#[test]
fn clock_strings_parse() {
    assert_eq!(parse_time_string("6:45pm"), NaiveTime::from_hms_opt(18, 45, 0));
    assert_eq!(parse_time_string("6 pm"), NaiveTime::from_hms_opt(18, 0, 0));
    assert_eq!(parse_time_string("18:45"), NaiveTime::from_hms_opt(18, 45, 0));
    assert_eq!(parse_time_string("1845"), NaiveTime::from_hms_opt(18, 45, 0));
    assert_eq!(parse_time_string("not a clock"), None);
}

#[test]
fn sport_targets_keep_the_shapes_the_store_accepts() {
    assert_eq!(parse_sport_target("Hockey"), Target::One("Hockey".to_string()));
    assert_eq!(
        parse_sport_target("[\"Soccer\", \"Football\"]"),
        Target::Many(vec!["Soccer".to_string(), "Football".to_string()])
    );
    assert_eq!(parse_sport_target("[\"Hockey\"]"), Target::One("Hockey".to_string()));
    assert_eq!(parse_sport_target(""), Target::One(String::new()));
    assert_eq!(parse_sport_target("[invalid"), Target::One("[invalid".to_string()));
    assert_eq!(parse_sport_target("{\"sport\": \"Hockey\"}"), Target::One("{\"sport\": \"Hockey\"}".to_string()));
    assert_eq!(
        parse_sport_target("[\"Hockey\", 123, \"Soccer\"]"),
        Target::One("[\"Hockey\", 123, \"Soccer\"]".to_string())
    );
}

#[test]
fn league_targets_collapse_a_single_code_and_keep_an_umbrella() {
    assert_eq!(parse_league_target("nfl"), Hint::One("nfl".to_string()));
    assert_eq!(
        parse_league_target("[\"eng.2\", \"eng.3\"]"),
        Hint::Many(vec!["eng.2".to_string(), "eng.3".to_string()])
    );
    assert_eq!(parse_league_target("[\"llb\"]"), Hint::One("llb".to_string()));
}

#[test]
fn a_captured_league_name_resolves_to_the_canonical_code() {
    for (captured, expected) in [
        ("Premier League", "eng.1"),
        ("Bundesliga", "ger.1"),
        ("Serie A", "ita.1"),
        ("English Premier League", "eng.1"),
        ("serie   a", "ita.1"),
        ("La Liga", "esp.1"),
        ("2. Bundesliga", "ger.2"),
        ("Brazilian Serie A", "bra.1"),
        ("EPL", "eng.1"),
        ("laliga", "esp.1"),
        ("eng.1", "eng.1"),
        ("ITA.1", "ita.1"),
        ("f1", "f1"),
        ("f1-jolpica", "f1-jolpica"),
        ("Super League", "super-league"),
        ("Betfred Super League", "super-league"),
        ("Rugby League Super League", "super-league"),
        ("RFL Championship", "rfl-championship"),
        ("Betfred Championship", "rfl-championship"),
        ("EFL Championship", "eng.2"),
        ("Championship", "eng.2"),
        ("Champions League", "uefa.champions"),
    ] {
        assert_eq!(resolve_league_name(captured, keywords()), Some(Hint::One(expected.to_string())), "{captured}");
    }
    assert_eq!(resolve_league_code("f1"), "f1");
    assert_eq!(resolve_league_code("F1"), "f1");
    assert_eq!(resolve_league_code("f1-jolpica"), "f1-jolpica");
    for captured in ["Totally Made Up League", "", "   "] {
        assert_eq!(resolve_league_name(captured, keywords()), None, "{captured}");
    }
}

#[test]
fn the_built_in_tables_hold_the_ported_rows() {
    assert_eq!(constants::city_translations().len(), 20);
    assert_eq!(constants::team_aliases().len(), 119);
    assert_eq!(constants::mojibake_patterns().len(), 22);
    assert_eq!(constants::provider_prefixes().len(), 52);
    assert_eq!(constants::live_status_prefixes().len(), 6);
    assert_eq!(constants::broadcast_networks().len(), 37);
    assert_eq!(constants::team_alias("Man Utd"), Some("manchester united"));
    assert_eq!(constants::team_alias("d-backs"), Some("arizona diamondbacks"));
    assert_eq!(constants::team_alias("not a team"), None);
    assert_eq!(constants::timezone_name("ET"), Some("America/New_York"));
    assert_eq!(constants::timezone_name("IST"), Some("Europe/Dublin"));
    assert_eq!(constants::timezone_name("Z"), Some("UTC"));
    assert_eq!(constants::timezone_name("NOPE"), None);
}

#[test]
fn a_user_alias_overrides_a_built_in_one() {
    let user = [("Man Utd".to_string(), "manchester utd".to_string()), ("x".to_string(), "y".to_string())];
    assert_eq!(constants::resolve_team_alias("man utd", &user), Some("manchester utd"));
    assert_eq!(constants::resolve_team_alias("MAN UTD", &user), Some("manchester utd"));
    assert_eq!(constants::resolve_team_alias("d-backs", &user), Some("arizona diamondbacks"));
    assert_eq!(constants::resolve_team_alias("nobody", &user), None);
    assert_eq!(constants::resolve_team_alias("man city", &[]), Some("manchester city"));
}

#[test]
fn every_built_in_detection_pattern_compiles() {
    assert_eq!(keywords().pattern_counts(), [3, 82, 50, 15, 12, 14, 10]);
}
